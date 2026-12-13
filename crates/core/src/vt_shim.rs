//! Streaming VT100/xterm byte-stream pre-processor (`VtStreamShim`).
//!
//! Runs in front of `alacritty_terminal`'s `vte::ansi::Processor` (preserving escape-sequence
//! state across arbitrary chunk boundaries) to handle the modern terminal extensions that
//! `alacritty_terminal` does not expose directly via `Event`:
//! - Synchronized Output: `CSI ? 2026 h/l` and legacy `DCS = 1 s ST` / `DCS = 2 s ST`
//! - `DECRQM` overrides for shim-owned modes (`CSI ? 2026 $ p`, `CSI ? 2048 $ p`) — all other
//!   private & ANSI `DECRQM` queries pass straight through to `alacritty_terminal`
//! - In-Band Window Resize notifications (`CSI ? 2048 h/l`)
//! - `XTGETTCAP` termcap/terminfo queries (`DCS + q <hex> ST`)
//! - `XTVERSION` (`CSI > q` / `CSI > 0 q`)
//! - Pre-cursor-hide hook (`BeforeCursorHide` before `CSI ? 25 l`) for 16ms un-synced TUI coalescing.

const MAX_CSI_LEN: usize = 256;
const MAX_DCS_LEN: usize = 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VtShimEvent<'a> {
    /// Bytes ready for `alacritty_terminal`'s `vte::ansi::Processor::advance`.
    Bytes(&'a [u8]),
    /// `CSI ? 2026 h` or legacy `DCS = 1 s ST` — Begin Synchronized Update.
    SyncBegin,
    /// `CSI ? 2026 l` or legacy `DCS = 2 s ST` — End Synchronized Update.
    SyncEnd,
    /// `CSI ? 2026 $ p` or `CSI ? 2048 $ p` — DECRQM query for shim-managed modes.
    Decrqm { mode: u16 },
    /// `CSI ? 2048 h/l` — In-Band Window Resize Notifications.
    InBandResize(bool),
    /// `DCS + q <hex_payload> ST` — XTGETTCAP termcap/terminfo query.
    Xtgettcap(&'a [u8]),
    /// `CSI > q` / `CSI > 0 q` — XTVERSION terminal name/version query.
    Xtversion,
    /// `CSI 16 t` — Report cell size in pixels (`\x1b[6;{ch};{cw}t`).
    CellSizeRequest,
    /// Fired immediately before emitting a `CSI ? 25 l` (DECTCEM cursor hide) sequence.
    BeforeCursorHide,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ShimState {
    Ground,
    Esc,
    Csi,
    Dcs,
    DcsEsc,
    StringSeq { allow_bel: bool },
    StringEsc,
}

pub struct VtStreamShim {
    state: ShimState,
    csi_buf: Vec<u8>,
    dcs_buf: Vec<u8>,
    out_buf: Vec<u8>,
}

impl Default for VtStreamShim {
    fn default() -> Self {
        Self::new()
    }
}

impl VtStreamShim {
    pub fn new() -> Self {
        Self {
            state: ShimState::Ground,
            csi_buf: Vec::with_capacity(64),
            dcs_buf: Vec::with_capacity(64),
            out_buf: Vec::with_capacity(4096),
        }
    }

    /// Streams `input` through the shim, invoking `on_event` in exact stream order.
    pub fn process(&mut self, input: &[u8], mut on_event: impl FnMut(VtShimEvent<'_>)) {
        if input.is_empty() {
            return;
        }
        self.out_buf.clear();
        let mut i = 0usize;
        let len = input.len();

        while i < len {
            match self.state {
                ShimState::Ground => {
                    // Fast path: bulk copy up to the next ESC byte.
                    let rest = &input[i..];
                    match rest.iter().position(|&b| b == 0x1b) {
                        Some(esc_off) => {
                            if esc_off > 0 {
                                self.out_buf.extend_from_slice(&rest[..esc_off]);
                            }
                            self.state = ShimState::Esc;
                            i += esc_off + 1;
                        }
                        None => {
                            self.out_buf.extend_from_slice(rest);
                            break;
                        }
                    }
                }
                ShimState::Esc => {
                    let b = input[i];
                    i += 1;
                    self.handle_esc_byte(b);
                }
                ShimState::Dcs => {
                    let b = input[i];
                    i += 1;
                    if b == 0x1b {
                        self.state = ShimState::DcsEsc;
                    } else if b == 0x18 || b == 0x1a {
                        // CAN / SUB aborts DCS.
                        self.out_buf.extend_from_slice(b"\x1bP");
                        self.out_buf.extend_from_slice(&self.dcs_buf);
                        self.out_buf.push(b);
                        self.dcs_buf.clear();
                        self.state = ShimState::Ground;
                    } else {
                        let keep = match self.dcs_buf.as_slice() {
                            [] => b == b'+' || b == b'=',
                            [b'+'] => b == b'q',
                            [b'='] => b == b'1' || b == b'2',
                            [b'=', b'1' | b'2'] => b == b's',
                            [b'+', b'q', ..] => self.dcs_buf.len() < MAX_DCS_LEN,
                            _ => false,
                        };
                        if keep {
                            self.dcs_buf.push(b);
                        } else {
                            // Not XTGETTCAP or legacy sync DCS: pass through untouched with zero buffering.
                            self.out_buf.extend_from_slice(b"\x1bP");
                            self.out_buf.extend_from_slice(&self.dcs_buf);
                            self.out_buf.push(b);
                            self.dcs_buf.clear();
                            self.state = ShimState::StringSeq { allow_bel: false };
                        }
                    }
                }
                ShimState::DcsEsc => {
                    let b = input[i];
                    i += 1;
                    if b == b'\\' {
                        self.state = ShimState::Ground;
                        match self.dcs_buf.as_slice() {
                            b"=1s" => {
                                self.flush_out(&mut on_event);
                                on_event(VtShimEvent::SyncBegin);
                            }
                            b"=2s" => {
                                self.flush_out(&mut on_event);
                                on_event(VtShimEvent::SyncEnd);
                            }
                            s if s.starts_with(b"+q") => {
                                self.flush_out(&mut on_event);
                                on_event(VtShimEvent::Xtgettcap(&self.dcs_buf[2..]));
                            }
                            _ => {
                                self.out_buf.extend_from_slice(b"\x1bP");
                                self.out_buf.extend_from_slice(&self.dcs_buf);
                                self.out_buf.extend_from_slice(b"\x1b\\");
                            }
                        }
                        self.dcs_buf.clear();
                    } else {
                        // Aborted DCS followed by new ESC: close DCS with ST so downstream exits string mode.
                        self.out_buf.extend_from_slice(b"\x1bP");
                        self.out_buf.extend_from_slice(&self.dcs_buf);
                        self.out_buf.extend_from_slice(b"\x1b\\");
                        self.dcs_buf.clear();
                        self.handle_esc_byte(b);
                    }
                }
                ShimState::StringSeq { allow_bel } => {
                    let rest = &input[i..];
                    let stop = rest.iter().position(|&b| {
                        b == 0x1b || (allow_bel && b == 0x07) || b == 0x18 || b == 0x1a
                    });
                    match stop {
                        Some(off) => {
                            if off > 0 {
                                self.out_buf.extend_from_slice(&rest[..off]);
                            }
                            let b = rest[off];
                            i += off + 1;
                            if b == 0x1b {
                                self.state = ShimState::StringEsc;
                            } else {
                                self.out_buf.push(b);
                                self.state = ShimState::Ground;
                            }
                        }
                        None => {
                            self.out_buf.extend_from_slice(rest);
                            break;
                        }
                    }
                }
                ShimState::StringEsc => {
                    let b = input[i];
                    i += 1;
                    if b == b'\\' {
                        self.out_buf.extend_from_slice(b"\x1b\\");
                        self.state = ShimState::Ground;
                    } else {
                        // VTE rule: ESC followed by non-'\' aborts string and dispatches ESC.
                        // Emit ST (`\x1b\\`) explicitly so downstream exits OSC/DCS mode even
                        // when the following CSI (e.g. `?2026h/l/$p`) is intercepted.
                        self.out_buf.extend_from_slice(b"\x1b\\");
                        self.handle_esc_byte(b);
                    }
                }
                ShimState::Csi => {
                    let b = input[i];
                    i += 1;
                    if (0x20..=0x3f).contains(&b) {
                        if self.csi_buf.len() < MAX_CSI_LEN {
                            self.csi_buf.push(b);
                        } else {
                            self.out_buf.extend_from_slice(b"\x1b[");
                            self.out_buf.extend_from_slice(&self.csi_buf);
                            self.out_buf.push(b);
                            self.csi_buf.clear();
                            self.state = ShimState::Ground;
                        }
                    } else if (0x40..=0x7e).contains(&b) {
                        self.state = ShimState::Ground;
                        self.dispatch_csi(b, &mut on_event);
                        self.csi_buf.clear();
                    } else if b == 0x1b {
                        self.out_buf.extend_from_slice(b"\x1b[");
                        self.out_buf.extend_from_slice(&self.csi_buf);
                        self.csi_buf.clear();
                        self.state = ShimState::Esc;
                    } else if b == 0x18 || b == 0x1a {
                        self.out_buf.extend_from_slice(b"\x1b[");
                        self.out_buf.extend_from_slice(&self.csi_buf);
                        self.out_buf.push(b);
                        self.csi_buf.clear();
                        self.state = ShimState::Ground;
                    } else if b < 0x20 {
                        // C0 control inside CSI executes immediately without aborting CSI.
                        self.out_buf.push(b);
                    } else {
                        self.out_buf.extend_from_slice(b"\x1b[");
                        self.out_buf.extend_from_slice(&self.csi_buf);
                        self.out_buf.push(b);
                        self.csi_buf.clear();
                        self.state = ShimState::Ground;
                    }
                }
            }
        }

        if !self.out_buf.is_empty() {
            on_event(VtShimEvent::Bytes(&self.out_buf));
            self.out_buf.clear();
        }
    }

    #[inline]
    fn handle_esc_byte(&mut self, b: u8) {
        match b {
            b'[' => {
                self.csi_buf.clear();
                self.state = ShimState::Csi;
            }
            b']' => {
                self.out_buf.extend_from_slice(b"\x1b]");
                self.state = ShimState::StringSeq { allow_bel: true };
            }
            b'P' => {
                self.dcs_buf.clear();
                self.state = ShimState::Dcs;
            }
            b'X' | b'^' | b'_' => {
                self.out_buf.push(0x1b);
                self.out_buf.push(b);
                self.state = ShimState::StringSeq { allow_bel: false };
            }
            0x1b => {
                self.out_buf.push(0x1b);
                self.state = ShimState::Esc;
            }
            _ => {
                self.out_buf.push(0x1b);
                self.out_buf.push(b);
                self.state = ShimState::Ground;
            }
        }
    }

    fn flush_out(&mut self, on_event: &mut impl FnMut(VtShimEvent<'_>)) {
        if !self.out_buf.is_empty() {
            on_event(VtShimEvent::Bytes(&self.out_buf));
            self.out_buf.clear();
        }
    }

    fn dispatch_csi(&mut self, final_byte: u8, on_event: &mut impl FnMut(VtShimEvent<'_>)) {
        // 1. XTVERSION: `CSI > q` or `CSI > 0 q`.
        if final_byte == b'q' && matches!(self.csi_buf.as_slice(), b">" | b">0") {
            self.flush_out(on_event);
            on_event(VtShimEvent::Xtversion);
            return;
        }

        // 1b. Cell pixel size query: `CSI 16 t` (not emitted by `alacritty_terminal 0.26`).
        if final_byte == b't' && self.csi_buf.as_slice() == b"16" {
            self.flush_out(on_event);
            on_event(VtShimEvent::CellSizeRequest);
            return;
        }

        // 2. DECRQM overrides for shim-owned modes (`?2026$p` and `?2048$p`).
        //    All other `CSI ? Ps $ p` and `CSI Ps $ p` pass straight to `alacritty_terminal`.
        if final_byte == b'p' {
            match self.csi_buf.as_slice() {
                b"?2026$" => {
                    self.flush_out(on_event);
                    on_event(VtShimEvent::Decrqm { mode: 2026 });
                    return;
                }
                b"?2048$" => {
                    self.flush_out(on_event);
                    on_event(VtShimEvent::Decrqm { mode: 2048 });
                    return;
                }
                _ => {}
            }
        }

        // 3. DEC private mode hooks: `?2026h/l`, `?2048h/l`, and `?25l` (`BeforeCursorHide`).
        if (final_byte == b'h' || final_byte == b'l')
            && self.csi_buf.first() == Some(&b'?')
            && self.csi_buf[1..].iter().all(|&c| c.is_ascii_digit() || c == b';')
        {
            let is_set = final_byte == b'h';
            // Zero-alloc fast path for single-param DEC private modes.
            if !self.csi_buf[1..].contains(&b';') {
                match (&self.csi_buf[1..], is_set) {
                    (b"2026", true) => {
                        self.flush_out(on_event);
                        on_event(VtShimEvent::SyncBegin);
                    }
                    (b"2026", false) => {
                        self.flush_out(on_event);
                        on_event(VtShimEvent::SyncEnd);
                    }
                    (b"2048", _) => {
                        self.flush_out(on_event);
                        on_event(VtShimEvent::InBandResize(is_set));
                    }
                    (b"25", false) => {
                        self.flush_out(on_event);
                        on_event(VtShimEvent::BeforeCursorHide);
                        self.out_buf.extend_from_slice(b"\x1b[?25l");
                    }
                    _ => {
                        self.out_buf.extend_from_slice(b"\x1b[");
                        self.out_buf.extend_from_slice(&self.csi_buf);
                        self.out_buf.push(final_byte);
                    }
                }
                return;
            }

            let needs_special = self.csi_buf[1..].split(|&c| c == b';').any(|p| {
                matches!(p, b"2026" | b"2048") || (!is_set && p == b"25")
            });
            if !needs_special {
                self.out_buf.extend_from_slice(b"\x1b[");
                self.out_buf.extend_from_slice(&self.csi_buf);
                self.out_buf.push(final_byte);
                return;
            }

            let params_raw = self.csi_buf[1..].to_vec();
            let mut batch: Vec<&[u8]> = Vec::new();
            let flush_batch = |batch: &mut Vec<&[u8]>, out: &mut Vec<u8>| {
                if batch.is_empty() {
                    return;
                }
                out.extend_from_slice(b"\x1b[?");
                for (idx, p) in batch.iter().enumerate() {
                    if idx > 0 {
                        out.push(b';');
                    }
                    out.extend_from_slice(p);
                }
                out.push(final_byte);
                batch.clear();
            };

            for p in params_raw.split(|&c| c == b';') {
                match (p, is_set) {
                    (b"2026", true) => {
                        flush_batch(&mut batch, &mut self.out_buf);
                        self.flush_out(on_event);
                        on_event(VtShimEvent::SyncBegin);
                    }
                    (b"2026", false) => {
                        flush_batch(&mut batch, &mut self.out_buf);
                        self.flush_out(on_event);
                        on_event(VtShimEvent::SyncEnd);
                    }
                    (b"2048", _) => {
                        flush_batch(&mut batch, &mut self.out_buf);
                        self.flush_out(on_event);
                        on_event(VtShimEvent::InBandResize(is_set));
                    }
                    (b"25", false) => {
                        flush_batch(&mut batch, &mut self.out_buf);
                        self.flush_out(on_event);
                        on_event(VtShimEvent::BeforeCursorHide);
                        self.out_buf.extend_from_slice(b"\x1b[?25l");
                    }
                    _ => batch.push(p),
                }
            }
            flush_batch(&mut batch, &mut self.out_buf);
            return;
        }

        // Default: pass CSI sequence straight through to `alacritty_terminal`.
        self.out_buf.extend_from_slice(b"\x1b[");
        self.out_buf.extend_from_slice(&self.csi_buf);
        self.out_buf.push(final_byte);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug, PartialEq, Eq)]
    enum OwnedEvent {
        Bytes(Vec<u8>),
        SyncBegin,
        SyncEnd,
        Decrqm(u16),
        InBandResize(bool),
        Xtgettcap(Vec<u8>),
        Xtversion,
        CellSizeRequest,
        BeforeCursorHide,
    }

    fn run_chunks(chunks: &[&[u8]]) -> Vec<OwnedEvent> {
        let mut shim = VtStreamShim::new();
        let mut events = Vec::new();
        for chunk in chunks {
            shim.process(chunk, |ev| match ev {
                VtShimEvent::Bytes(b) => {
                    if let Some(OwnedEvent::Bytes(prev)) = events.last_mut() {
                        prev.extend_from_slice(b);
                    } else {
                        events.push(OwnedEvent::Bytes(b.to_vec()));
                    }
                }
                VtShimEvent::SyncBegin => events.push(OwnedEvent::SyncBegin),
                VtShimEvent::SyncEnd => events.push(OwnedEvent::SyncEnd),
                VtShimEvent::Decrqm { mode } => events.push(OwnedEvent::Decrqm(mode)),
                VtShimEvent::InBandResize(on) => events.push(OwnedEvent::InBandResize(on)),
                VtShimEvent::Xtgettcap(q) => events.push(OwnedEvent::Xtgettcap(q.to_vec())),
                VtShimEvent::Xtversion => events.push(OwnedEvent::Xtversion),
                VtShimEvent::CellSizeRequest => events.push(OwnedEvent::CellSizeRequest),
                VtShimEvent::BeforeCursorHide => events.push(OwnedEvent::BeforeCursorHide),
            });
        }
        events
    }

    #[test]
    fn intercepts_sync_output_and_decrqm_across_byte_by_byte_splits() {
        let stream = b"hi\x1b[?2026$p\x1b[?2026hmid\x1b[?2026lbye";
        let one_byte_chunks: Vec<&[u8]> = stream.chunks(1).collect();
        let evs = run_chunks(&one_byte_chunks);
        assert_eq!(
            evs,
            vec![
                OwnedEvent::Bytes(b"hi".to_vec()),
                OwnedEvent::Decrqm(2026),
                OwnedEvent::SyncBegin,
                OwnedEvent::Bytes(b"mid".to_vec()),
                OwnedEvent::SyncEnd,
                OwnedEvent::Bytes(b"bye".to_vec()),
            ]
        );
    }

    #[test]
    fn passes_native_alacritty_sequences_untouched() {
        // CSI s/u, ?1004h/l, ?1049h/l, colon SGR 4:3 undercurl, non-2026/2048 DECRQM, IRM 4h/4l, CHT/CBT.
        let stream = b"\x1b[s\x1b[u\x1b[?1004h\x1b[?1049h\x1b[4:3;38:2::10:20:30m\x1b[?25$p\x1b[4h\x1b[3I\x1b[2Z";
        let evs = run_chunks(&[stream]);
        assert_eq!(evs, vec![OwnedEvent::Bytes(stream.to_vec())]);
    }

    #[test]
    fn intercepts_xtversion_in_band_resize_and_before_cursor_hide() {
        let stream = b"\x1b[>0q\x1b[>q\x1b[16t\x1b[?2048$p\x1b[?2048h\x1b[?25;2048l";
        let evs = run_chunks(&stream.chunks(2).collect::<Vec<_>>());
        assert_eq!(
            evs,
            vec![
                OwnedEvent::Xtversion,
                OwnedEvent::Xtversion,
                OwnedEvent::CellSizeRequest,
                OwnedEvent::Decrqm(2048),
                OwnedEvent::InBandResize(true),
                OwnedEvent::BeforeCursorHide,
                OwnedEvent::Bytes(b"\x1b[?25l".to_vec()),
                OwnedEvent::InBandResize(false),
            ]
        );
    }

    #[test]
    fn intercepts_xtgettcap_and_legacy_dcs_sync_while_preserving_other_dcs() {
        let stream = b"a\x1bP+q544e;524742\x1b\\\x1bP=1s\x1b\\mid\x1bP=2s\x1b\\\x1bP$qm\x1b\\b";
        let evs = run_chunks(&stream.chunks(2).collect::<Vec<_>>());
        assert_eq!(
            evs,
            vec![
                OwnedEvent::Bytes(b"a".to_vec()),
                OwnedEvent::Xtgettcap(b"544e;524742".to_vec()),
                OwnedEvent::SyncBegin,
                OwnedEvent::Bytes(b"mid".to_vec()),
                OwnedEvent::SyncEnd,
                OwnedEvent::Bytes(b"\x1bP$qm\x1b\\b".to_vec()),
            ]
        );
    }

    #[test]
    fn osc_string_aborted_by_sync_csi_closes_osc_with_st() {
        let input = b"\x1b]0;title \x1b[?2026h end\x07ok";
        let evs = run_chunks(&[input]);
        assert_eq!(
            evs,
            vec![
                OwnedEvent::Bytes(b"\x1b]0;title \x1b\\".to_vec()),
                OwnedEvent::SyncBegin,
                OwnedEvent::Bytes(b" end\x07ok".to_vec()),
            ]
        );
    }
}
