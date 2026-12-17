//! Live embedded VT100/xterm terminal rendered straight into `vellum`'s
//! single Vulkan draw call (`DrawList` + `TextEngine`).
//!
//! Features:
//! - Direct framed binary PTY attach stream over `veltermd`'s Unix socket multiplexed in `epoll`
//! - Display-local VT100 replies (`OSC 4/10/11/12` live theme colors, `CSI 14 t` pixel area,
//!   `OSC 52` Wayland clipboard) and `DEC ?1004` focus reporting (`\x1b[I` / `\x1b[O`)
//! - Pixel-perfect geometric box-drawing & block elements (`U+2500..=U+259F`)
//! - Bundled `Mono`, `MonoBold`, `MonoItalic`, and `MonoBoldItalic` styling
//! - Mouse drag-to-select text + `Ctrl+Shift+C` copy selection + `Ctrl+Shift+V` bracketed paste

use velterm_core::protocol::{
    PTY_FRAME_DATA, PTY_FRAME_ERROR, PTY_FRAME_EXITED, Request, drain_pty_frames,
    encode_pty_frame, encode_pty_resize, socket_path,
};
use velterm_core::vt_shim::{VtShimEvent, VtStreamShim};
use alacritty_terminal::event::{Event, EventListener, WindowSize};
use alacritty_terminal::grid::{Dimensions, Scroll};
use alacritty_terminal::index::{Column, Line};
use alacritty_terminal::term::cell::{Cell, Flags};
use alacritty_terminal::term::color::{self, Colors};
use alacritty_terminal::term::{Config, Osc52, TermMode};
use alacritty_terminal::vte::ansi::{
    Color, CursorShape, CursorStyle, NamedColor, Processor, Rgb, StdSyncHandler,
};
use alacritty_terminal::{Grid, Term};
use std::cell::RefCell;
use std::io::{self, Write};
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::net::UnixStream;
use std::process::{Command, Stdio};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};
use vellum::clipboard::write_clipboard;
use vellum::event::{
    KEY_BACKSPACE, KEY_DELETE, KEY_DOWN, KEY_END, KEY_ENTER, KEY_ESC, KEY_HOME, KEY_KPENTER,
    KEY_LEFT, KEY_PAGEDOWN, KEY_PAGEUP, KEY_RIGHT, KEY_TAB, KEY_UP, Modifiers, evdev_to_ascii,
};
use vellum::prim::{DrawList, modulate_alpha, rgba};
use vellum::text::{FontFace, TextEngine};
use vellum::theme::{Palette, to_u32, with_alpha};

const SCROLLBACK_LINES: usize = 1000;
const TERM_PRIM_HEADROOM: usize = 2048;
const MAX_READ_BYTES_PER_TICK: usize = 256 * 1024;
const WRITE_BUF_SHRINK_THRESHOLD: usize = 4096;
const WRITE_BUF_SHRINK_TARGET: usize = 256;
const SYNC_UPDATE_TIMEOUT: Duration = Duration::from_millis(600);
const CURSOR_HIDE_COALESCE: Duration = Duration::from_millis(16);
const ATTACH_HANDSHAKE_TIMEOUT: Duration = Duration::from_millis(250);

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PtyPollOutcome {
    pub changed: bool,
    pub sync_completed: bool,
}

static NEXT_TERM_ID: AtomicU64 = AtomicU64::new(1);

// Additional evdev keycodes for terminal F-keys and Insert.
const KEY_F1: u32 = 59;
const KEY_F2: u32 = 60;
const KEY_F3: u32 = 61;
const KEY_F4: u32 = 62;
const KEY_F5: u32 = 63;
const KEY_F6: u32 = 64;
const KEY_F7: u32 = 65;
const KEY_F8: u32 = 66;
const KEY_F9: u32 = 67;
const KEY_F10: u32 = 68;
const KEY_F11: u32 = 87;
const KEY_F12: u32 = 88;
const KEY_INSERT: u32 = 110;

type ColorFormatter = Arc<dyn Fn(Rgb) -> String + Sync + Send + 'static>;

enum PendingReply {
    Bytes(Vec<u8>),
    ColorQuery(usize, ColorFormatter),
}

struct VtShared {
    pending: Vec<PendingReply>,
    replies: Vec<u8>,
    fg_rgb: [u8; 3],
    bg_rgb: [u8; 3],
    cursor_rgb: [u8; 3],
    ansi_rgb: [[u8; 3]; 16],
    cols: u16,
    rows: u16,
    cell_px: (u16, u16),
}

impl VtShared {
    fn flush_pending_replies(&mut self, colors: &Colors) {
        let pending = std::mem::take(&mut self.pending);
        for item in pending {
            match item {
                PendingReply::Bytes(b) => self.replies.extend_from_slice(&b),
                PendingReply::ColorQuery(index, formatter) => {
                    if let Some(rgb) = lookup_query_color(colors, self, index) {
                        self.replies.extend_from_slice(formatter(rgb).as_bytes());
                    }
                }
            }
        }
    }
}

fn term_config() -> Config {
    Config {
        scrolling_history: SCROLLBACK_LINES,
        osc52: Osc52::OnlyCopy,
        kitty_keyboard: true,
        ..Config::default()
    }
}

struct TermDimensions {
    cols: usize,
    rows: usize,
}

impl Dimensions for TermDimensions {
    fn total_lines(&self) -> usize {
        self.rows
    }

    fn screen_lines(&self) -> usize {
        self.rows
    }

    fn columns(&self) -> usize {
        self.cols
    }
}

struct TermSnapshot {
    grid: Grid<Cell>,
    mode: TermMode,
    cursor_style: CursorStyle,
    colors: Colors,
}

struct VisibleView<'a> {
    grid: &'a Grid<Cell>,
    mode: TermMode,
    cursor_style: CursorStyle,
    colors: &'a Colors,
}

struct UiListener {
    shared: Rc<RefCell<VtShared>>,
}

impl EventListener for UiListener {
    fn send_event(&self, event: Event) {
        match event {
            Event::ClipboardStore(_, text) => {
                if !text.is_empty() {
                    write_clipboard(&text);
                }
            }
            Event::ColorRequest(index, formatter) => {
                self.shared
                    .borrow_mut()
                    .pending
                    .push(PendingReply::ColorQuery(index, formatter));
            }
            Event::TextAreaSizeRequest(formatter) => {
                let mut sh = self.shared.borrow_mut();
                let ws = WindowSize {
                    num_lines: sh.rows,
                    num_cols: sh.cols,
                    cell_width: sh.cell_px.0,
                    cell_height: sh.cell_px.1,
                };
                sh.pending
                    .push(PendingReply::Bytes(formatter(ws).into_bytes()));
            }
            // Authoritative daemon (`veltermd`) is the single responder for `Event::PtyWrite`
            // (DA1/DA2/DSR/DECRQM/CSI 18 t/XTVERSION/XTGETTCAP) so multi-client attach never
            // emits duplicate replies; all other UI-irrelevant events are ignored as well.
            _ => {}
        }
    }
}

fn lookup_query_color(colors: &Colors, sh: &VtShared, index: usize) -> Option<Rgb> {
    if index < color::COUNT
        && let Some(rgb) = colors[index]
    {
        return Some(rgb);
    }
    let from_arr = |[r, g, b]: [u8; 3]| Rgb { r, g, b };
    if index == NamedColor::Foreground as usize {
        Some(from_arr(sh.fg_rgb))
    } else if index == NamedColor::Background as usize {
        Some(from_arr(sh.bg_rgb))
    } else if index == NamedColor::Cursor as usize {
        Some(from_arr(sh.cursor_rgb))
    } else if index < 16 {
        Some(from_arr(sh.ansi_rgb[index]))
    } else if index < 256 {
        Some(xterm_256_rgb(index as u8))
    } else {
        None
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TermSelection {
    pub anchor: (u16, u16), // (row, col)
    pub end: (u16, u16),    // (row, col)
    pub dragging: bool,
}

impl TermSelection {
    pub fn ordered(&self) -> ((u16, u16), (u16, u16)) {
        if self.anchor <= self.end {
            (self.anchor, self.end)
        } else {
            (self.end, self.anchor)
        }
    }

    pub fn is_non_empty(&self) -> bool {
        self.anchor != self.end
    }
}

pub struct EmbeddedTerm {
    /// Monotonic instance ID so `FdEpoll` detects session switches even when Linux reuses FD numbers.
    pub id: u64,
    stream: Option<UnixStream>,
    term: Term<UiListener>,
    processor: Processor<StdSyncHandler>,
    vt_shim: VtStreamShim,
    vt_shared: Rc<RefCell<VtShared>>,
    sync_active: bool,
    sync_started_at: Option<Instant>,
    sync_snapshot: Option<TermSnapshot>,
    cursor_hide_snapshot: Option<TermSnapshot>,
    cursor_hide_started_at: Option<Instant>,
    has_painted_frame: bool,
    pub cols: u16,
    pub rows: u16,
    pub exited: bool,
    pub exit_error: Option<String>,
    read_buf: Vec<u8>,
    write_buf: Vec<u8>,
    wheel_accum: f32,
    last_mouse_cell: Option<(u16, u16)>,
    hovered_hyperlink: Option<String>,
    pub selection: Option<TermSelection>,
}

impl EmbeddedTerm {
    /// Connects to `veltermd` over `$XDG_RUNTIME_DIR/velterm.sock` and upgrades the connection
    /// into a live framed binary PTY attach stream for `session_id`.
    pub fn attach(
        host_id: Option<String>,
        session_id: &str,
        cols: u16,
        rows: u16,
        xpixel: u16,
        ypixel: u16,
        pal: &Palette,
    ) -> io::Result<Self> {
        let cols = cols.max(20);
        let rows = rows.max(5);
        let mut stream = UnixStream::connect(socket_path())?;
        stream.set_read_timeout(Some(ATTACH_HANDSHAKE_TIMEOUT))?;
        stream.set_write_timeout(Some(ATTACH_HANDSHAKE_TIMEOUT))?;
        let req = Request::Attach {
            host_id,
            session_id: session_id.to_owned(),
            cols,
            rows,
            xpixel,
            ypixel,
            mirror: false,
        };
        let mut line = serde_json::to_vec(&req)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        line.push(b'\n');
        stream.write_all(&line)?;
        stream.set_nonblocking(true)?;
        let _ = stream.set_read_timeout(None);
        let _ = stream.set_write_timeout(None);

        let vt_shared = Rc::new(RefCell::new(VtShared {
            pending: Vec::with_capacity(8),
            replies: Vec::with_capacity(64),
            fg_rgb: pal_rgb8(pal.fg),
            bg_rgb: pal_rgb8(pal.bg),
            cursor_rgb: pal_rgb8(pal.acc),
            ansi_rgb: ansi_16_rgb(pal.light),
            cols,
            rows,
            cell_px: (
                (xpixel / cols.max(1)).max(6),
                (ypixel / rows.max(1)).max(10),
            ),
        }));
        let config = term_config();
        let dims = TermDimensions {
            cols: cols as usize,
            rows: rows as usize,
        };
        let term = Term::new(
            config,
            &dims,
            UiListener {
                shared: Rc::clone(&vt_shared),
            },
        );

        Ok(Self {
            id: NEXT_TERM_ID.fetch_add(1, Ordering::Relaxed),
            stream: Some(stream),
            term,
            processor: Processor::<StdSyncHandler>::new(),
            vt_shim: VtStreamShim::new(),
            vt_shared,
            sync_active: false,
            sync_started_at: None,
            sync_snapshot: None,
            cursor_hide_snapshot: None,
            cursor_hide_started_at: None,
            has_painted_frame: false,
            cols,
            rows,
            exited: false,
            exit_error: None,
            read_buf: Vec::with_capacity(8192),
            write_buf: Vec::with_capacity(256),
            wheel_accum: 0.0,
            last_mouse_cell: None,
            hovered_hyperlink: None,
            selection: None,
        })
    }

    /// Returns the earliest safety-timeout deadline while `DEC ?2026h` synchronized output
    /// OR implicit DECTCEM (`?25l` -> `?25h`) cursor-hide coalescing is active.
    pub fn sync_deadline(&self) -> Option<Instant> {
        let sync_dl = if self.sync_active {
            self.sync_started_at.map(|t| t + SYNC_UPDATE_TIMEOUT)
        } else {
            None
        };
        let hide_dl = if self.cursor_hide_snapshot.is_some() {
            self.cursor_hide_started_at.map(|t| t + CURSOR_HIDE_COALESCE)
        } else {
            None
        };
        match (sync_dl, hide_dl) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    }

    /// Expires an unclosed `DEC ?2026h` synchronized update or `16ms` `?25l` cursor-hide snapshot
    /// once due. Returns `true` if either expired and a redraw is now needed.
    pub fn expire_sync_if_due(&mut self, now: Instant) -> bool {
        let mut expired = false;
        if self.sync_active
            && self
                .sync_started_at
                .is_some_and(|t| now >= t + SYNC_UPDATE_TIMEOUT)
        {
            self.sync_active = false;
            self.sync_started_at = None;
            self.sync_snapshot = None;
            expired = true;
        }
        if self.cursor_hide_snapshot.is_some()
            && self
                .cursor_hide_started_at
                .is_some_and(|t| now >= t + CURSOR_HIDE_COALESCE)
        {
            self.cursor_hide_snapshot = None;
            self.cursor_hide_started_at = None;
            expired = true;
        }
        expired
    }

    #[cfg(test)]
    pub fn is_sync_active(&self) -> bool {
        self.sync_active
    }

    fn visible_view(&self) -> VisibleView<'_> {
        if let Some(snap) = self
            .sync_snapshot
            .as_ref()
            .or(self.cursor_hide_snapshot.as_ref())
        {
            VisibleView {
                grid: &snap.grid,
                mode: snap.mode,
                cursor_style: snap.cursor_style,
                colors: &snap.colors,
            }
        } else {
            VisibleView {
                grid: self.term.grid(),
                mode: *self.term.mode(),
                cursor_style: self.term.cursor_style(),
                colors: self.term.colors(),
            }
        }
    }

    fn feed_pty_output(&mut self, data: &[u8]) -> PtyPollOutcome {
        let mut visual_change = false;
        let mut sync_completed = false;
        let term = &mut self.term;
        let processor = &mut self.processor;
        let sync_active = &mut self.sync_active;
        let sync_started_at = &mut self.sync_started_at;
        let sync_snapshot = &mut self.sync_snapshot;
        let cursor_hide_snapshot = &mut self.cursor_hide_snapshot;
        let cursor_hide_started_at = &mut self.cursor_hide_started_at;
        let has_painted_frame = &mut self.has_painted_frame;
        let vt_shared = &self.vt_shared;

        self.vt_shim.process(data, |ev| match ev {
            VtShimEvent::BeforeCursorHide => {
                if *has_painted_frame
                    && !*sync_active
                    && term.mode().contains(TermMode::SHOW_CURSOR)
                    && cursor_hide_snapshot.is_none()
                {
                    *cursor_hide_snapshot = Some(capture_snapshot(term));
                    *cursor_hide_started_at = Some(Instant::now());
                }
            }
            VtShimEvent::Bytes(b) => {
                processor.advance(term, b);
                if !*has_painted_frame && !b.is_empty() && grid_has_content(term.grid()) {
                    *has_painted_frame = true;
                }
                if cursor_hide_snapshot.is_some() && term.mode().contains(TermMode::SHOW_CURSOR) {
                    *cursor_hide_snapshot = None;
                    *cursor_hide_started_at = None;
                    if !*sync_active {
                        visual_change = true;
                        sync_completed = true;
                    }
                } else if !*sync_active && cursor_hide_snapshot.is_none() {
                    visual_change = true;
                }
            }
            VtShimEvent::SyncBegin => {
                if !*sync_active {
                    let snap = cursor_hide_snapshot
                        .take()
                        .unwrap_or_else(|| capture_snapshot(term));
                    *cursor_hide_started_at = None;
                    *sync_snapshot = Some(snap);
                    *sync_active = true;
                    *sync_started_at = Some(Instant::now());
                }
            }
            VtShimEvent::SyncEnd => {
                if *sync_active {
                    *sync_active = false;
                    *sync_started_at = None;
                    *sync_snapshot = None;
                    visual_change = true;
                    sync_completed = true;
                }
            }
            VtShimEvent::CellSizeRequest => {
                let mut sh = vt_shared.borrow_mut();
                let (cw, ch) = sh.cell_px;
                sh.pending
                    .push(PendingReply::Bytes(format!("\x1b[6;{ch};{cw}t").into_bytes()));
            }
            VtShimEvent::Decrqm { .. }
            | VtShimEvent::InBandResize(_)
            | VtShimEvent::Xtgettcap(_)
            | VtShimEvent::Xtversion => {}
        });

        vt_shared.borrow_mut().flush_pending_replies(term.colors());

        PtyPollOutcome {
            changed: visual_change,
            sync_completed,
        }
    }

    /// Sends xterm `DEC ?1004` focus-in (`\x1b[I`) or focus-out (`\x1b[O`) reporting
    /// when enabled by the running application.
    pub fn send_focus(&mut self, focused: bool) {
        if !self.term.mode().contains(TermMode::FOCUS_IN_OUT) || self.exited {
            return;
        }
        let seq: &[u8] = if focused { b"\x1b[I" } else { b"\x1b[O" };
        encode_pty_frame(&mut self.write_buf, PTY_FRAME_DATA, seq);
        self.flush_writes();
    }

    pub fn update_theme_colors(&self, pal: &Palette) {
        let mut sh = self.vt_shared.borrow_mut();
        sh.fg_rgb = pal_rgb8(pal.fg);
        sh.bg_rgb = pal_rgb8(pal.bg);
        sh.cursor_rgb = pal_rgb8(pal.acc);
        sh.ansi_rgb = ansi_16_rgb(pal.light);
    }

    pub fn raw_fd(&self) -> Option<RawFd> {
        self.stream.as_ref().map(AsRawFd::as_raw_fd)
    }

    pub fn wants_write(&self) -> bool {
        !self.write_buf.is_empty()
    }

    pub fn mouse_reporting_active(&self) -> bool {
        self.term.mode().intersects(TermMode::MOUSE_MODE)
    }

    pub fn scrollback_offset(&self) -> usize {
        self.visible_view().grid.display_offset()
    }

    pub fn resize(&mut self, cols: u16, rows: u16, xpixel: u16, ypixel: u16) {
        let cols = cols.max(20);
        let rows = rows.max(5);
        if cols == self.cols && rows == self.rows {
            return;
        }
        self.cols = cols;
        self.rows = rows;
        self.selection = None;
        self.last_mouse_cell = None;
        self.hovered_hyperlink = None;
        self.sync_active = false;
        self.sync_started_at = None;
        self.sync_snapshot = None;
        self.cursor_hide_snapshot = None;
        self.cursor_hide_started_at = None;
        {
            let mut sh = self.vt_shared.borrow_mut();
            sh.cols = cols;
            sh.rows = rows;
            if xpixel > 0 && ypixel > 0 {
                sh.cell_px = (
                    (xpixel / cols.max(1)).max(6),
                    (ypixel / rows.max(1)).max(10),
                );
            }
        }
        self.term.resize(TermDimensions {
            cols: cols as usize,
            rows: rows as usize,
        });
        if !self.exited {
            encode_pty_resize(&mut self.write_buf, cols, rows, xpixel, ypixel);
            self.flush_writes();
        }
    }

    /// Reads up to `MAX_READ_BYTES_PER_TICK` from the daemon attach stream, decodes binary
    /// PTY frames into the VT100 parser, and flushes any generated DA1/DSR/OSC query replies.
    pub fn poll_read(&mut self) -> PtyPollOutcome {
        let Some(fd) = self.raw_fd() else {
            self.exited = true;
            return PtyPollOutcome {
                changed: true,
                sync_completed: false,
            };
        };
        let mut buf = [0u8; 32768];
        let mut total = 0usize;
        let mut got_any = false;
        let mut sync_completed = false;
        while total < MAX_READ_BYTES_PER_TICK {
            let n = unsafe { libc::read(fd, buf.as_mut_ptr().cast(), buf.len()) };
            if n > 0 {
                let len = n as usize;
                self.read_buf.extend_from_slice(&buf[..len]);
                total += len;
            } else if n == 0 {
                self.exited = true;
                break;
            } else {
                let err = io::Error::last_os_error();
                match err.kind() {
                    io::ErrorKind::WouldBlock => break,
                    io::ErrorKind::Interrupted => continue,
                    _ => {
                        self.exited = true;
                        break;
                    }
                }
            }
        }

        let mut read_buf = std::mem::take(&mut self.read_buf);
        let decode_res = drain_pty_frames(&mut read_buf, |tag, payload| match tag {
            PTY_FRAME_DATA => {
                if !payload.is_empty() {
                    let out = self.feed_pty_output(payload);
                    got_any |= out.changed;
                    sync_completed |= out.sync_completed;
                }
                true
            }
            PTY_FRAME_EXITED => {
                self.exited = true;
                false
            }
            PTY_FRAME_ERROR => {
                let msg = String::from_utf8_lossy(payload).trim().to_owned();
                self.exit_error = Some(if msg.is_empty() {
                    "daemon rejected PTY attach".to_owned()
                } else {
                    msg
                });
                self.exited = true;
                false
            }
            _ => true,
        });
        if let Err(e) = decode_res {
            let msg = if read_buf.starts_with(b"{\"type\":\"error\"") {
                "Older veltermd is running — reload with `velterm quit && velterm`"
                    .to_owned()
            } else {
                format!("PTY attach stream error: {e}")
            };
            self.exit_error = Some(msg);
            self.exited = true;
        }
        self.read_buf = read_buf;
        if self.exited {
            return PtyPollOutcome {
                changed: true,
                sync_completed: false,
            };
        }

        if self.read_buf.is_empty() && self.read_buf.capacity() > 64 * 1024 {
            self.read_buf.shrink_to(8192);
        }

        // Drain any display-local VT100 query replies (OSC 4/10/11/12 / CSI 14 t) generated during parsing.
        {
            let mut sh = self.vt_shared.borrow_mut();
            if !sh.replies.is_empty() {
                encode_pty_frame(&mut self.write_buf, PTY_FRAME_DATA, &sh.replies);
                sh.replies.clear();
            }
        }
        if !self.write_buf.is_empty() {
            self.flush_writes();
        }

        PtyPollOutcome {
            changed: got_any || self.exited,
            sync_completed,
        }
    }

    /// Writes raw bytes to the PTY. Returns `true` only if local visual state changed
    /// (cleared a non-empty text selection or snapped scrollback back to bottom).
    pub fn send_bytes(&mut self, bytes: &[u8]) -> bool {
        if self.exited || bytes.is_empty() {
            return false;
        }
        let mut local_visual_change = self.selection.take().is_some_and(|s| s.is_non_empty());
        if self.term.grid().display_offset() > 0 {
            self.term.scroll_display(Scroll::Bottom);
            local_visual_change = true;
        }
        encode_pty_frame(&mut self.write_buf, PTY_FRAME_DATA, bytes);
        self.flush_writes();
        local_visual_change
    }

    pub fn flush_writes(&mut self) {
        if self.write_buf.is_empty() || self.exited {
            return;
        }
        let Some(fd) = self.raw_fd() else {
            self.write_buf.clear();
            self.exited = true;
            return;
        };
        while !self.write_buf.is_empty() {
            let n = unsafe { libc::write(fd, self.write_buf.as_ptr().cast(), self.write_buf.len()) };
            if n > 0 {
                self.write_buf.drain(..n as usize);
            } else {
                let err = io::Error::last_os_error();
                match err.kind() {
                    io::ErrorKind::WouldBlock => break,
                    io::ErrorKind::Interrupted => continue,
                    _ => {
                        self.write_buf.clear();
                        self.exited = true;
                        break;
                    }
                }
            }
        }
        if self.write_buf.is_empty() && self.write_buf.capacity() > WRITE_BUF_SHRINK_THRESHOLD {
            self.write_buf.shrink_to(WRITE_BUF_SHRINK_TARGET);
        }
    }

    /// Encodes and writes a key event to the PTY. Returns `true` only if local visual state
    /// changed (cleared a non-empty selection or snapped scrollback back to bottom).
    pub fn send_key(&mut self, keycode: u32, modifiers: Modifiers, text: Option<char>) -> bool {
        if self.exited {
            return false;
        }
        let mut local_visual_change = self.selection.take().is_some_and(|s| s.is_non_empty());
        if self.term.grid().display_offset() > 0 {
            self.term.scroll_display(Scroll::Bottom);
            local_visual_change = true;
        }
        let mode = *self.term.mode();
        let app_cursor = mode.contains(TermMode::APP_CURSOR);
        let mut raw = Vec::with_capacity(16);
        encode_key_into(&mut raw, keycode, modifiers, text, app_cursor, mode);
        if !raw.is_empty() {
            encode_pty_frame(&mut self.write_buf, PTY_FRAME_DATA, &raw);
            self.flush_writes();
        }
        local_visual_change
    }

    pub fn paste_text(&mut self, text: &str) {
        if text.is_empty() || self.exited {
            return;
        }
        self.selection = None;
        if self.term.grid().display_offset() > 0 {
            self.term.scroll_display(Scroll::Bottom);
        }
        if self.term.mode().contains(TermMode::BRACKETED_PASTE) {
            let sanitized = text.replace("\x1b[201~", "").replace("\x1b[200~", "");
            let mut raw = Vec::with_capacity(sanitized.len() + 12);
            raw.extend_from_slice(b"\x1b[200~");
            raw.extend_from_slice(sanitized.as_bytes());
            raw.extend_from_slice(b"\x1b[201~");
            encode_pty_frame(&mut self.write_buf, PTY_FRAME_DATA, &raw);
            self.flush_writes();
        } else {
            let normalized = text.replace("\r\n", "\r").replace('\n', "\r");
            self.send_bytes(normalized.as_bytes());
        }
    }

    // ── Drag-to-Select & Copy ────────────────────────────────────────────────
    pub fn start_selection(&mut self, row: u16, col: u16) {
        let r = row.min(self.rows.saturating_sub(1));
        let c = col.min(self.cols.saturating_sub(1));
        self.selection = Some(TermSelection {
            anchor: (r, c),
            end: (r, c),
            dragging: true,
        });
    }

    pub fn update_selection(&mut self, row: u16, col: u16) -> bool {
        let Some(sel) = self.selection.as_mut() else {
            return false;
        };
        if !sel.dragging {
            return false;
        }
        let r = row.min(self.rows.saturating_sub(1));
        let c = col.min(self.cols.saturating_sub(1));
        if sel.end != (r, c) {
            sel.end = (r, c);
            return true;
        }
        false
    }

    pub fn finish_selection(&mut self) -> Option<String> {
        let sel = self.selection.as_mut()?;
        sel.dragging = false;
        if !sel.is_non_empty() {
            self.selection = None;
            return None;
        }
        self.selected_text()
    }

    pub fn selected_text(&self) -> Option<String> {
        let sel = self.selection.filter(TermSelection::is_non_empty)?;
        let ((sr, sc), (er, ec)) = sel.ordered();
        let end_col = ec.saturating_add(1).min(self.cols);
        let text = extract_grid_text(
            self.visible_view().grid,
            sr as usize,
            sc as usize,
            er as usize,
            end_col as usize,
        );
        (!text.is_empty()).then_some(text)
    }

    pub fn copy_selection_or_visible(&self) -> (String, bool) {
        if let Some(sel_txt) = self.selected_text() {
            (sel_txt, true)
        } else {
            (grid_visible_contents(self.visible_view().grid), false)
        }
    }

    /// Scrolls scrollback — works in normal screen, mouse-reporting apps, AND alt-screen apps
    /// without mouse reporting (via Up/Down arrow alternate-scroll keys).
    pub fn scroll_lines(&mut self, delta_lines: isize) {
        if delta_lines == 0 {
            return;
        }
        self.selection = None;
        let mode = *self.term.mode();
        if mode.intersects(TermMode::MOUSE_MODE) {
            let btn = if delta_lines > 0 { 64u8 } else { 65u8 };
            let steps = (delta_lines.unsigned_abs() / 3).clamp(1, 8);
            let cx = (self.cols / 2).max(1);
            let cy = (self.rows / 2).max(1);
            for _ in 0..steps {
                self.emit_mouse(btn, cx, cy, true);
            }
            self.flush_writes();
            return;
        }
        if mode.contains(TermMode::ALT_SCREEN) {
            let app_cursor = mode.contains(TermMode::APP_CURSOR);
            let seq: &[u8] = match (delta_lines > 0, app_cursor) {
                (true, true) => b"\x1bOA",
                (true, false) => b"\x1b[A",
                (false, true) => b"\x1bOB",
                (false, false) => b"\x1b[B",
            };
            let steps = delta_lines.unsigned_abs().clamp(1, 8);
            let mut raw = Vec::with_capacity(steps * seq.len());
            for _ in 0..steps {
                raw.extend_from_slice(seq);
            }
            encode_pty_frame(&mut self.write_buf, PTY_FRAME_DATA, &raw);
            self.flush_writes();
            return;
        }
        let delta = delta_lines.clamp(i32::MIN as isize, i32::MAX as isize) as i32;
        self.term.scroll_display(Scroll::Delta(delta));
    }

    pub fn handle_mouse_button(
        &mut self,
        button_code: u8,
        pressed: bool,
        col: u16,
        row: u16,
        mods: Modifiers,
    ) {
        if !self.term.mode().intersects(TermMode::MOUSE_MODE) {
            return;
        }
        let col = col.min(self.cols.saturating_sub(1));
        let row = row.min(self.rows.saturating_sub(1));
        if pressed {
            self.last_mouse_cell = Some((col, row));
        } else {
            self.last_mouse_cell = None;
        }
        let cx = col.saturating_add(1);
        let cy = row.saturating_add(1);
        self.emit_mouse(button_code | mouse_mod_bits(mods), cx, cy, pressed);
        self.flush_writes();
    }

    pub fn handle_mouse_motion(
        &mut self,
        col: u16,
        row: u16,
        held_button: Option<u8>,
        mods: Modifiers,
    ) -> bool {
        let mode = *self.term.mode();
        let btn = if mode.contains(TermMode::MOUSE_MOTION) {
            held_button.unwrap_or(3) + 32
        } else if mode.contains(TermMode::MOUSE_DRAG) {
            let Some(b) = held_button else {
                return false;
            };
            b + 32
        } else {
            return false;
        };
        let col = col.min(self.cols.saturating_sub(1));
        let row = row.min(self.rows.saturating_sub(1));
        if self.last_mouse_cell == Some((col, row)) {
            return false;
        }
        self.last_mouse_cell = Some((col, row));
        let cx = col.saturating_add(1);
        let cy = row.saturating_add(1);
        self.emit_mouse(btn | mouse_mod_bits(mods), cx, cy, true);
        self.flush_writes();
        true
    }

    pub fn reset_mouse_motion(&mut self) {
        self.last_mouse_cell = None;
    }

    pub fn hyperlink_at(&self, row: u16, col: u16) -> Option<String> {
        let view = self.visible_view();
        let grid = view.grid;
        let rows = grid.screen_lines().min(self.rows as usize);
        let cols = grid.columns().min(self.cols as usize);
        if (row as usize) >= rows || (col as usize) >= cols {
            return None;
        }
        let display_offset = grid.display_offset().min(grid.history_size());
        let cell = &grid[Line(row as i32 - display_offset as i32)][Column(col as usize)];
        cell.hyperlink().map(|h| h.uri().to_owned())
    }

    pub fn set_hovered_hyperlink(&mut self, uri: Option<String>) -> bool {
        if self.hovered_hyperlink == uri {
            return false;
        }
        self.hovered_hyperlink = uri;
        true
    }

    pub fn open_hyperlink(uri: &str) -> bool {
        if !is_safe_hyperlink_uri(uri) {
            return false;
        }
        let owned = uri.to_owned();
        std::thread::Builder::new()
            .name("open-url".into())
            .spawn(move || {
                #[cfg(target_os = "macos")]
                let opener = "open";
                #[cfg(not(target_os = "macos"))]
                let opener = "xdg-open";
                if let Ok(mut child) = Command::new(opener)
                    .arg(&owned)
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .spawn()
                {
                    let _ = child.wait();
                }
            })
            .is_ok()
    }

    pub fn handle_wheel(&mut self, dy: f32, col: u16, row: u16, mods: Modifiers) -> bool {
        if dy == 0.0 {
            return false;
        }
        // Reset stale opposite-direction accumulator on scroll reversal.
        if self.wheel_accum * dy < 0.0 {
            self.wheel_accum = 0.0;
        }
        self.wheel_accum += dy;
        let step_thresh = 10.0;
        let ticks = (self.wheel_accum / step_thresh).trunc() as isize;
        if ticks == 0 {
            return false;
        }
        self.wheel_accum -= ticks as f32 * step_thresh;
        self.apply_wheel_ticks(-ticks, col, row, mods)
    }

    fn apply_wheel_ticks(
        &mut self,
        ticks_up: isize,
        col: u16,
        row: u16,
        mods: Modifiers,
    ) -> bool {
        if self.term.mode().intersects(TermMode::MOUSE_MODE) {
            let btn = (if ticks_up > 0 { 64u8 } else { 65u8 }) | mouse_mod_bits(mods);
            let cx = col.min(self.cols.saturating_sub(1)).saturating_add(1);
            let cy = row.min(self.rows.saturating_sub(1)).saturating_add(1);
            for _ in 0..ticks_up.unsigned_abs().min(6) {
                self.emit_mouse(btn, cx, cy, true);
            }
            self.flush_writes();
            return true;
        }
        self.scroll_lines(ticks_up * 3);
        true
    }

    fn emit_mouse(&mut self, btn: u8, cx: u16, cy: u16, pressed: bool) {
        let mut raw = Vec::with_capacity(20);
        if self.term.mode().contains(TermMode::SGR_MOUSE) {
            let suffix = if pressed { 'M' } else { 'm' };
            let _ = write!(raw, "\x1b[<{btn};{cx};{cy}{suffix}");
        } else if cx <= 223 && cy <= 223 {
            let b = if pressed { btn } else { 3 | (btn & 28) };
            raw.extend_from_slice(&[
                0x1b,
                b'[',
                b'M',
                b.saturating_add(32),
                (cx as u8).saturating_add(32),
                (cy as u8).saturating_add(32),
            ]);
        }
        if !raw.is_empty() {
            encode_pty_frame(&mut self.write_buf, PTY_FRAME_DATA, &raw);
        }
    }

    /// Renders the live VT100 grid into `vellum`'s single-pass `DrawList`.
    #[allow(clippy::too_many_arguments)]
    pub fn draw(
        &self,
        text: &mut TextEngine,
        dl: &mut DrawList,
        pal: &Palette,
        rect: [f32; 4],
        font_px: f32,
        scale: f32,
        focused: bool,
        pane_bg_alpha: f32,
        cell_bg_alpha: f32,
    ) {
        let (cell_w, cell_h) = cell_metrics(text, font_px);
        let baseline_off = (cell_h * 0.78).round();
        {
            let mut sh = self.vt_shared.borrow_mut();
            sh.cell_px = (
                cell_w.round().clamp(1.0, u16::MAX as f32) as u16,
                cell_h.round().clamp(1.0, u16::MAX as f32) as u16,
            );
        }

        let view = self.visible_view();
        let grid = view.grid;
        let rows = grid.screen_lines().min(self.rows as usize);
        let cols = grid.columns().min(self.cols as usize);
        let display_offset = grid.display_offset().min(grid.history_size());

        // Detect opaque focused block cursor cell upfront so Pass 2 skips drawing the
        // underlying glyph underneath it (preventing anti-aliased ghosting / bleed-through).
        let cursor_pt = grid.cursor.point;
        let cursor_vis_row = cursor_pt.line.0 + display_offset as i32;
        let cursor_visible = view.mode.contains(TermMode::SHOW_CURSOR)
            && view.cursor_style.shape != CursorShape::Hidden
            && cursor_vis_row >= 0
            && (cursor_vis_row as usize) < rows
            && cols > 0;
        let cursor_pos =
            cursor_visible.then(|| (cursor_vis_row as usize, cursor_pt.column.0.min(cols - 1)));
        let block_cursor_pos = if focused && view.cursor_style.shape == CursorShape::Block {
            cursor_pos
        } else {
            None
        };

        let colors = view.colors;
        let rgb_u32 = |c: Rgb| rgba(c.r, c.g, c.b, 255);
        // Keep `default_bg` at full 1.0 alpha because `resolve_cell_fg` uses it as the
        // foreground glyph color under `Flags::INVERSE`.
        let theme_bg = to_u32(with_alpha(pal.bg, 1.0));
        let default_fg = colors[NamedColor::Foreground].map_or_else(|| to_u32(pal.fg), rgb_u32);
        let default_bg = colors[NamedColor::Background].map_or(theme_bg, rgb_u32);
        let cursor_col = colors[NamedColor::Cursor].map_or_else(|| to_u32(pal.acc), rgb_u32);
        let ansi_pal = ansi_16_palette(pal.light);
        let hovered_uri = self.hovered_hyperlink.as_deref();
        let link_ul_col = to_u32(pal.acc);
        let pane_a = pane_bg_alpha.clamp(0.0, 1.0);
        let cell_a = cell_bg_alpha.clamp(0.0, 1.0);

        let sel_range = self
            .selection
            .filter(TermSelection::is_non_empty)
            .map(|s| s.ordered());
        let sel_bg = to_u32(with_alpha(pal.acc, if pal.light { 0.28 } else { 0.34 }));

        let budget = dl.max_prims.saturating_sub(TERM_PRIM_HEADROOM);
        dl.push_clip(rect[0], rect[1], rect[2], rect[3]);

        // Honor runtime OSC 11 default background override across the terminal pane.
        if let Some(rgb) = colors[NamedColor::Background]
            && default_bg != theme_bg
            && dl.prims.len() < budget
        {
            dl.rect(
                rect[0],
                rect[1],
                rect[2],
                rect[3],
                0.0,
                modulate_alpha(rgba(rgb.r, rgb.g, rgb.b, 255), pane_a),
            );
        }

        // Pass 1: Coalesced background runs (guarded against primitive budget).
        let emit_bg_run = |dl: &mut DrawList, start: usize, end: usize, y: f32, color: u32| {
            let draw_bg = if cell_a < 0.999 {
                modulate_alpha(color, cell_a)
            } else {
                color
            };
            dl.rect(
                rect[0] + start as f32 * cell_w,
                y,
                (end - start) as f32 * cell_w,
                cell_h,
                0.0,
                draw_bg,
            );
        };
        'bg_rows: for r in 0..rows {
            let y = rect[1] + r as f32 * cell_h;
            if y > rect[1] + rect[3] {
                break;
            }
            let row = &grid[Line(r as i32 - display_offset as i32)];
            let mut run_start: Option<usize> = None;
            let mut run_color: u32 = 0;

            for c in 0..cols {
                let bg_col = resolve_cell_bg(
                    &row[Column(c)],
                    default_fg,
                    default_bg,
                    cursor_col,
                    &ansi_pal,
                    colors,
                );
                let is_custom = bg_col != default_bg;
                match (run_start, is_custom) {
                    (Some(_), true) if bg_col == run_color => {}
                    (Some(start), true) => {
                        if dl.prims.len() >= budget {
                            break 'bg_rows;
                        }
                        emit_bg_run(dl, start, c, y, run_color);
                        run_start = Some(c);
                        run_color = bg_col;
                    }
                    (Some(start), false) => {
                        if dl.prims.len() >= budget {
                            break 'bg_rows;
                        }
                        emit_bg_run(dl, start, c, y, run_color);
                        run_start = None;
                    }
                    (None, true) => {
                        run_start = Some(c);
                        run_color = bg_col;
                    }
                    (None, false) => {}
                }
            }
            if let Some(start) = run_start {
                if dl.prims.len() >= budget {
                    break 'bg_rows;
                }
                emit_bg_run(dl, start, cols, y, run_color);
            }

            // Selection highlight overlay for this row (1 rect per selected row!).
            if let Some(((sr, sc), (er, ec))) = sel_range
                && r >= sr as usize
                && r <= er as usize
                && dl.prims.len() < budget
            {
                let c0 = if r == sr as usize { sc as usize } else { 0 };
                let c1 = if r == er as usize {
                    (ec as usize).saturating_add(1).min(cols)
                } else {
                    cols
                };
                if c1 > c0 {
                    dl.rect(
                        rect[0] + c0 as f32 * cell_w,
                        y,
                        (c1 - c0) as f32 * cell_w,
                        cell_h,
                        0.0,
                        sel_bg,
                    );
                }
            }
        }

        // Pass 2: Geometric box-drawing/blocks + styled glyphs + underlines + strikeout.
        'rows: for r in 0..rows {
            let y = rect[1] + r as f32 * cell_h;
            if y > rect[1] + rect[3] {
                break;
            }
            let by = y + baseline_off;
            let row = &grid[Line(r as i32 - display_offset as i32)];
            for c in 0..cols {
                if dl.prims.len() >= budget {
                    break 'rows;
                }
                let cell = &row[Column(c)];
                if cell
                    .flags
                    .intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER)
                {
                    continue;
                }
                // Hidden (`SGR 8`): Pass 1 already painted cell background & selection highlight.
                if cell.flags.contains(Flags::HIDDEN) {
                    continue;
                }
                let is_hovered_link = hovered_uri
                    .is_some_and(|uri| cell.hyperlink().is_some_and(|h| h.uri() == uri));
                let has_underline = cell.flags.intersects(Flags::ALL_UNDERLINES);
                let has_strikeout = cell.flags.contains(Flags::STRIKEOUT);
                let ch = (cell.c != ' ' && cell.c != '\0').then_some(cell.c);
                if !has_underline && !is_hovered_link && !has_strikeout && ch.is_none() {
                    continue;
                }

                let fg =
                    resolve_cell_fg(cell, default_fg, default_bg, cursor_col, &ansi_pal, colors);
                let is_dim = cell.flags.contains(Flags::DIM);
                let draw_col = if is_dim {
                    modulate_alpha(fg, 0.58)
                } else {
                    fg
                };
                let x = rect[0] + c as f32 * cell_w;
                let cw = if cell.flags.contains(Flags::WIDE_CHAR) {
                    cell_w * 2.0
                } else {
                    cell_w
                };

                if is_hovered_link {
                    draw_cell_underline(
                        dl,
                        Flags::UNDERLINE,
                        x,
                        y,
                        cw,
                        cell_h,
                        scale,
                        link_ul_col,
                        budget,
                    );
                } else if has_underline {
                    let ul_col = cell.underline_color().map_or(draw_col, |uc| {
                        let resolved = map_ansi_color(
                            uc,
                            default_fg,
                            default_bg,
                            cursor_col,
                            &ansi_pal,
                            colors,
                            false,
                        );
                        if is_dim {
                            modulate_alpha(resolved, 0.58)
                        } else {
                            resolved
                        }
                    });
                    draw_cell_underline(dl, cell.flags, x, y, cw, cell_h, scale, ul_col, budget);
                }

                if has_strikeout && dl.prims.len() < budget {
                    let st = (1.0 * scale).max(1.0);
                    let sy = y + (cell_h * 0.52).round();
                    dl.rect(x, sy, cw, st, 0.0, draw_col);
                }

                if let Some(ch) = ch
                    && dl.prims.len() < budget
                {
                    // Skip glyph under an opaque focused block cursor; Pass 3 renders it cleanly.
                    if block_cursor_pos == Some((r, c)) {
                        continue;
                    }
                    // Render box-drawing & block elements geometrically for zero-seam TUI borders.
                    if ('\u{2500}'..='\u{259F}').contains(&ch)
                        && draw_box_or_block(dl, ch, x, y, cell_w, cell_h, scale, draw_col)
                    {
                        continue;
                    }
                    let face = match (
                        cell.flags.contains(Flags::BOLD),
                        cell.flags.contains(Flags::ITALIC),
                    ) {
                        (true, true) => FontFace::MonoBoldItalic,
                        (true, false) => FontFace::MonoBold,
                        (false, true) => FontFace::MonoItalic,
                        (false, false) => FontFace::Mono,
                    };
                    text.draw_char(dl, face, font_px, x, by, draw_col, ch);
                    if let Some(zw) = cell.zerowidth() {
                        for &mark in zw {
                            if dl.prims.len() >= budget {
                                break;
                            }
                            if is_visible_combining_mark(mark) {
                                text.draw_char(dl, face, font_px, x, by, draw_col, mark);
                            }
                        }
                    }
                }
            }
        }

        // Pass 3: Terminal cursor respecting CursorShape, wide cells, and display_offset.
        if let Some((cr, cc)) = cursor_pos {
            let cell = &grid[Line(cr as i32 - display_offset as i32)][Column(cc)];
            let cw = if cell.flags.contains(Flags::WIDE_CHAR) {
                cell_w * 2.0
            } else {
                cell_w
            };
            let cx = rect[0] + cc as f32 * cell_w;
            let cy = rect[1] + cr as f32 * cell_h;
            if focused {
                let acc = modulate_alpha(cursor_col, 0.88);
                match view.cursor_style.shape {
                    CursorShape::Beam => {
                        dl.rect(cx, cy, (2.0 * scale).max(2.0), cell_h, 0.0, acc);
                    }
                    CursorShape::Underline => {
                        let uh = (2.0 * scale).max(2.0);
                        dl.rect(cx, cy + cell_h - uh, cw, uh, 0.0, acc);
                    }
                    CursorShape::HollowBlock => {
                        dl.rect_bordered(
                            cx,
                            cy,
                            cw,
                            cell_h,
                            1.0 * scale,
                            0,
                            (1.0 * scale).max(1.0),
                            acc,
                        );
                    }
                    CursorShape::Block => {
                        let solid_acc = cursor_col;
                        let inv_fg = if colors[NamedColor::Cursor].is_some() {
                            default_bg
                        } else {
                            to_u32(pal.acc_fg)
                        };
                        dl.rect(cx, cy, cw, cell_h, 0.0, solid_acc);
                        let ch = cell.c;
                        if !cell.flags.contains(Flags::HIDDEN) && ch != ' ' && ch != '\0' {
                            if ('\u{2500}'..='\u{259F}').contains(&ch)
                                && draw_box_or_block(dl, ch, cx, cy, cw, cell_h, scale, inv_fg)
                            {
                                // Drawn geometrically in cursor contrast color.
                            } else {
                                let face = match (
                                    cell.flags.contains(Flags::BOLD),
                                    cell.flags.contains(Flags::ITALIC),
                                ) {
                                    (true, true) => FontFace::MonoBoldItalic,
                                    (true, false) => FontFace::MonoBold,
                                    (false, true) => FontFace::MonoItalic,
                                    (false, false) => FontFace::Mono,
                                };
                                text.draw_char(
                                    dl,
                                    face,
                                    font_px,
                                    cx,
                                    cy + baseline_off,
                                    inv_fg,
                                    ch,
                                );
                                if let Some(zw) = cell.zerowidth() {
                                    for &mark in zw {
                                        if dl.prims.len() >= budget {
                                            break;
                                        }
                                        if is_visible_combining_mark(mark) {
                                            text.draw_char(
                                                dl,
                                                face,
                                                font_px,
                                                cx,
                                                cy + baseline_off,
                                                inv_fg,
                                                mark,
                                            );
                                        }
                                    }
                                }
                            }
                        }
                    }
                    CursorShape::Hidden => {}
                }
            } else {
                dl.rect_bordered(
                    cx,
                    cy,
                    cw,
                    cell_h,
                    1.0 * scale,
                    0,
                    (1.0 * scale).max(1.0),
                    to_u32(with_alpha(pal.mut_fg, 0.65)),
                );
            }
        }

        dl.pop_clip();
    }
}

fn capture_snapshot(term: &Term<UiListener>) -> TermSnapshot {
    TermSnapshot {
        grid: term.grid().clone(),
        mode: *term.mode(),
        cursor_style: term.cursor_style(),
        colors: *term.colors(),
    }
}

fn mouse_mod_bits(mods: Modifiers) -> u8 {
    (if mods.shift { 4 } else { 0 })
        | (if mods.alt { 8 } else { 0 })
        | (if mods.ctrl { 16 } else { 0 })
}

/// Returns `true` for visible combining marks/diacritics and `false` for invisible
/// format/joiner/variation-selector codepoints that would otherwise render as tofu boxes.
fn is_visible_combining_mark(ch: char) -> bool {
    if ch.is_control() {
        return false;
    }
    !matches!(
        ch,
        '\u{00AD}'
            | '\u{034F}'
            | '\u{061C}'
            | '\u{200B}'..='\u{200F}'
            | '\u{202A}'..='\u{202E}'
            | '\u{2060}'..='\u{206F}'
            | '\u{FE00}'..='\u{FE0F}'
            | '\u{FEFF}'
            | '\u{E0100}'..='\u{E01EF}'
    )
}

/// Validates that an `OSC 8` hyperlink URI uses a safe scheme (`http://`, `https://`, or `file://`)
/// and contains no control characters.
pub fn is_safe_hyperlink_uri(uri: &str) -> bool {
    if uri.is_empty() || uri.chars().any(char::is_control) {
        return false;
    }
    let lower = uri.to_ascii_lowercase();
    (lower.starts_with("http://") && uri.len() > "http://".len())
        || (lower.starts_with("https://") && uri.len() > "https://".len())
        || (lower.starts_with("file://") && uri.len() > "file://".len())
}

fn grid_has_content(grid: &Grid<Cell>) -> bool {
    let rows = grid.screen_lines();
    let cols = grid.columns();
    let offset = grid.display_offset().min(grid.history_size()) as i32;
    for r in 0..rows {
        let row = &grid[Line(r as i32 - offset)];
        for c in 0..cols {
            let cell = &row[Column(c)];
            if cell.c != ' ' && cell.c != '\0' {
                return true;
            }
        }
    }
    false
}

fn grid_visible_contents(grid: &Grid<Cell>) -> String {
    let rows = grid.screen_lines();
    let cols = grid.columns();
    if rows == 0 || cols == 0 {
        return String::new();
    }
    extract_grid_text(grid, 0, 0, rows - 1, cols)
}

fn extract_grid_text(
    grid: &Grid<Cell>,
    start_row: usize,
    start_col: usize,
    end_row: usize,
    end_col_excl: usize,
) -> String {
    let rows = grid.screen_lines();
    let cols = grid.columns();
    if rows == 0 || cols == 0 || start_row >= rows || start_row > end_row {
        return String::new();
    }
    let last_row = end_row.min(rows - 1);
    let offset = grid.display_offset().min(grid.history_size()) as i32;
    let mut out = String::new();

    for r in start_row..=last_row {
        let row = &grid[Line(r as i32 - offset)];
        let mut c0 = if r == start_row {
            start_col.min(cols)
        } else {
            0
        };
        let c1 = if r == last_row {
            end_col_excl.min(cols)
        } else {
            cols
        };

        if c0 > 0 && c0 < cols && row[Column(c0)].flags.contains(Flags::WIDE_CHAR_SPACER) {
            c0 -= 1;
        }

        let wrapped = row[Column(cols - 1)].flags.contains(Flags::WRAPLINE);
        let line_start = out.len();

        for c in c0..c1 {
            let cell = &row[Column(c)];
            if cell
                .flags
                .intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER)
            {
                continue;
            }
            out.push(cell.c);
            if let Some(zw) = cell.zerowidth() {
                for &ch in zw {
                    out.push(ch);
                }
            }
        }

        if !wrapped || r == last_row {
            let trimmed = out[line_start..].trim_end_matches(' ').len();
            out.truncate(line_start + trimmed);
        }

        if r < last_row && !wrapped {
            out.push('\n');
        }
    }

    while out.ends_with('\n') {
        out.pop();
    }
    out
}

#[allow(clippy::too_many_arguments)]
fn draw_cell_underline(
    dl: &mut DrawList,
    flags: Flags,
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    scale: f32,
    col: u32,
    budget: usize,
) {
    let t = (1.0 * scale).round().max(1.0);
    let y_bot = y + h - (1.2 * scale).max(1.0);
    if flags.contains(Flags::DOUBLE_UNDERLINE) {
        if dl.prims.len() < budget {
            dl.rect(x, y_bot, w, t, 0.0, col);
        }
        if dl.prims.len() < budget {
            dl.rect(x, y_bot - t * 2.0, w, t, 0.0, col);
        }
    } else if flags.contains(Flags::DOTTED_UNDERLINE) {
        let dot = t;
        let step = (t * 2.0).max(2.0);
        let mut dx = 0.0;
        while dx < w && dl.prims.len() < budget {
            dl.rect(x + dx, y_bot, dot.min(w - dx), t, 0.0, col);
            dx += step;
        }
    } else if flags.contains(Flags::DASHED_UNDERLINE) {
        let dash = (w * 0.36).max(t);
        let step = (w * 0.54).max(t * 2.0);
        let mut dx = 0.0;
        while dx < w && dl.prims.len() < budget {
            dl.rect(x + dx, y_bot, dash.min(w - dx), t, 0.0, col);
            dx += step;
        }
    } else if flags.contains(Flags::UNDERCURL) {
        let segs = 4usize;
        let sw = (w / segs as f32).max(t);
        for i in 0..segs {
            if dl.prims.len() >= budget {
                break;
            }
            let sx = x + i as f32 * sw;
            if sx >= x + w {
                break;
            }
            let sy = if i % 2 == 0 { y_bot } else { y_bot - t };
            dl.rect(sx, sy, sw.min((x + w) - sx), t, 0.0, col);
        }
    } else if dl.prims.len() < budget {
        dl.rect(x, y_bot, w, t, 0.0, col);
    }
}

/// Pixel-perfect geometric renderer for common Unicode box-drawing (`U+2500..=U+257F`)
/// and block elements (`U+2580..=U+259F`) aligned seamlessly to integer cell edges.
#[allow(clippy::too_many_arguments)]
fn draw_box_or_block(
    dl: &mut DrawList,
    ch: char,
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    scale: f32,
    col: u32,
) -> bool {
    let t = (1.0 * scale).round().max(1.0);
    let tb = (2.0 * scale).round().max(2.0);
    let mx = x + ((w - t) * 0.5).floor();
    let my = y + ((h - t) * 0.5).floor();
    let mxb = x + ((w - tb) * 0.5).floor();
    let myb = y + ((h - tb) * 0.5).floor();

    // Block elements (`U+2580..=U+259F`).
    match ch {
        '▀' => {
            dl.rect(x, y, w, (h * 0.5).round(), 0.0, col);
            return true;
        }
        '▄' => {
            let hh = (h * 0.5).round();
            dl.rect(x, y + h - hh, w, hh, 0.0, col);
            return true;
        }
        '█' => {
            dl.rect(x, y, w, h, 0.0, col);
            return true;
        }
        '▌' => {
            dl.rect(x, y, (w * 0.5).round(), h, 0.0, col);
            return true;
        }
        '▐' => {
            let hw = (w * 0.5).round();
            dl.rect(x + w - hw, y, hw, h, 0.0, col);
            return true;
        }
        '▁'..='▇' => {
            let eights = (ch as u32 - '▁' as u32 + 1) as f32 / 8.0;
            let bh = (h * eights).round().max(1.0);
            dl.rect(x, y + h - bh, w, bh, 0.0, col);
            return true;
        }
        '▉'..='▏' => {
            let eights = (8 - (ch as u32 - '▉' as u32 + 1)) as f32 / 8.0;
            let bw = (w * eights).round().max(1.0);
            dl.rect(x, y, bw, h, 0.0, col);
            return true;
        }
        '░' => {
            dl.rect(x, y, w, h, 0.0, modulate_alpha(col, 0.25));
            return true;
        }
        '▒' => {
            dl.rect(x, y, w, h, 0.0, modulate_alpha(col, 0.50));
            return true;
        }
        '▓' => {
            dl.rect(x, y, w, h, 0.0, modulate_alpha(col, 0.75));
            return true;
        }
        _ => {}
    }

    // Rounded corners (`╭ ╮ ╰ ╯`): crisp chamfered corner aligned with `─` and `│`.
    let x1 = x + w;
    let y1 = y + h;
    let half_t = (t * 0.5).floor();
    match ch {
        '╭' => {
            dl.rect(mx + t, my, (x1 - (mx + t)).max(0.0), t, 0.0, col);
            dl.rect(mx, my + t, t, (y1 - (my + t)).max(0.0), 0.0, col);
            if half_t >= 1.0 {
                dl.rect(mx + half_t, my + half_t, half_t, half_t, 0.0, col);
            }
            return true;
        }
        '╮' => {
            dl.rect(x, my, (mx - x).max(0.0), t, 0.0, col);
            dl.rect(mx, my + t, t, (y1 - (my + t)).max(0.0), 0.0, col);
            if half_t >= 1.0 {
                dl.rect(mx, my + half_t, half_t, half_t, 0.0, col);
            }
            return true;
        }
        '╰' => {
            dl.rect(mx + t, my, (x1 - (mx + t)).max(0.0), t, 0.0, col);
            dl.rect(mx, y, t, (my - y).max(0.0), 0.0, col);
            if half_t >= 1.0 {
                dl.rect(mx + half_t, my, half_t, half_t, 0.0, col);
            }
            return true;
        }
        '╯' => {
            dl.rect(x, my, (mx - x).max(0.0), t, 0.0, col);
            dl.rect(mx, y, t, (my - y).max(0.0), 0.0, col);
            if half_t >= 1.0 {
                dl.rect(mx, my, half_t, half_t, 0.0, col);
            }
            return true;
        }
        _ => {}
    }

    // Box drawing segments: (left, right, up, down) stroke widths (`0.0`, `t`, `tb`).
    let arms: Option<(f32, f32, f32, f32)> = match ch {
        '─' => Some((t, t, 0.0, 0.0)),
        '━' => Some((tb, tb, 0.0, 0.0)),
        '│' => Some((0.0, 0.0, t, t)),
        '┃' => Some((0.0, 0.0, tb, tb)),
        '┌' => Some((0.0, t, 0.0, t)),
        '┏' => Some((0.0, tb, 0.0, tb)),
        '┐' => Some((t, 0.0, 0.0, t)),
        '┓' => Some((tb, 0.0, 0.0, tb)),
        '└' => Some((0.0, t, t, 0.0)),
        '┗' => Some((0.0, tb, tb, 0.0)),
        '┘' => Some((t, 0.0, t, 0.0)),
        '┛' => Some((tb, 0.0, tb, 0.0)),
        '├' => Some((0.0, t, t, t)),
        '┣' => Some((0.0, tb, tb, tb)),
        '┤' => Some((t, 0.0, t, t)),
        '┫' => Some((tb, 0.0, tb, tb)),
        '┬' => Some((t, t, 0.0, t)),
        '┳' => Some((tb, tb, 0.0, tb)),
        '┴' => Some((t, t, t, 0.0)),
        '┻' => Some((tb, tb, tb, 0.0)),
        '┼' => Some((t, t, t, t)),
        '╋' => Some((tb, tb, tb, tb)),
        '╴' => Some((t, 0.0, 0.0, 0.0)),
        '╵' => Some((0.0, 0.0, t, 0.0)),
        '╶' => Some((0.0, t, 0.0, 0.0)),
        '╷' => Some((0.0, 0.0, 0.0, t)),
        '╸' => Some((tb, 0.0, 0.0, 0.0)),
        '╹' => Some((0.0, 0.0, tb, 0.0)),
        '╺' => Some((0.0, tb, 0.0, 0.0)),
        '╻' => Some((0.0, 0.0, 0.0, tb)),
        _ => None,
    };

    if let Some((l, r, u, d)) = arms {
        let cx = if u > t || d > t { mxb } else { mx };
        let cy = if l > t || r > t { myb } else { my };
        let cw = u.max(d).max(t);
        let ch_s = l.max(r).max(t);
        if l > 0.0 && r > 0.0 && (l - r).abs() < 0.01 {
            dl.rect(x, cy, w, l, 0.0, col);
        } else {
            if l > 0.0 {
                dl.rect(x, cy, (cx + cw) - x, l, 0.0, col);
            }
            if r > 0.0 {
                dl.rect(cx, cy, (x + w) - cx, r, 0.0, col);
            }
        }
        if u > 0.0 && d > 0.0 && (u - d).abs() < 0.01 {
            dl.rect(cx, y, u, h, 0.0, col);
        } else {
            if u > 0.0 {
                dl.rect(cx, y, u, (cy + ch_s) - y, 0.0, col);
            }
            if d > 0.0 {
                dl.rect(cx, cy, d, (y + h) - cy, 0.0, col);
            }
        }
        return true;
    }

    // Double horizontal / vertical lines, corners, and junctions (`═ ║ ╔ ╗ ╚ ╝ ╠ ╣ ╦ ╩ ╬`).
    let g = t.max(1.0);
    let lx = mx - g;
    let rx = mx + g;
    let ty = my - g;
    let by = my + g;
    match ch {
        '═' => {
            dl.rect(x, ty, w, t, 0.0, col);
            dl.rect(x, by, w, t, 0.0, col);
            return true;
        }
        '║' => {
            dl.rect(lx, y, t, h, 0.0, col);
            dl.rect(rx, y, t, h, 0.0, col);
            return true;
        }
        '╔' => {
            dl.rect(lx, ty, x1 - lx, t, 0.0, col);
            dl.rect(lx, ty, t, y1 - ty, 0.0, col);
            dl.rect(rx, by, x1 - rx, t, 0.0, col);
            dl.rect(rx, by, t, y1 - by, 0.0, col);
            return true;
        }
        '╗' => {
            dl.rect(x, ty, (rx + t) - x, t, 0.0, col);
            dl.rect(rx, ty, t, y1 - ty, 0.0, col);
            dl.rect(x, by, (lx + t) - x, t, 0.0, col);
            dl.rect(lx, by, t, y1 - by, 0.0, col);
            return true;
        }
        '╚' => {
            dl.rect(lx, by, x1 - lx, t, 0.0, col);
            dl.rect(lx, y, t, (by + t) - y, 0.0, col);
            dl.rect(rx, ty, x1 - rx, t, 0.0, col);
            dl.rect(rx, y, t, (ty + t) - y, 0.0, col);
            return true;
        }
        '╝' => {
            dl.rect(x, by, (rx + t) - x, t, 0.0, col);
            dl.rect(rx, y, t, (by + t) - y, 0.0, col);
            dl.rect(x, ty, (lx + t) - x, t, 0.0, col);
            dl.rect(lx, y, t, (ty + t) - y, 0.0, col);
            return true;
        }
        '╠' => {
            dl.rect(lx, y, t, h, 0.0, col);
            dl.rect(rx, y, t, (ty + t) - y, 0.0, col);
            dl.rect(rx, ty, x1 - rx, t, 0.0, col);
            dl.rect(rx, by, t, y1 - by, 0.0, col);
            dl.rect(rx, by, x1 - rx, t, 0.0, col);
            return true;
        }
        '╣' => {
            dl.rect(rx, y, t, h, 0.0, col);
            dl.rect(lx, y, t, (ty + t) - y, 0.0, col);
            dl.rect(x, ty, (lx + t) - x, t, 0.0, col);
            dl.rect(lx, by, t, y1 - by, 0.0, col);
            dl.rect(x, by, (lx + t) - x, t, 0.0, col);
            return true;
        }
        '╦' => {
            dl.rect(x, ty, w, t, 0.0, col);
            dl.rect(x, by, (lx + t) - x, t, 0.0, col);
            dl.rect(lx, by, t, y1 - by, 0.0, col);
            dl.rect(rx, by, x1 - rx, t, 0.0, col);
            dl.rect(rx, by, t, y1 - by, 0.0, col);
            return true;
        }
        '╩' => {
            dl.rect(x, by, w, t, 0.0, col);
            dl.rect(x, ty, (lx + t) - x, t, 0.0, col);
            dl.rect(lx, y, t, (ty + t) - y, 0.0, col);
            dl.rect(rx, ty, x1 - rx, t, 0.0, col);
            dl.rect(rx, y, t, (ty + t) - y, 0.0, col);
            return true;
        }
        '╬' => {
            dl.rect(x, ty, (lx + t) - x, t, 0.0, col);
            dl.rect(lx, y, t, (ty + t) - y, 0.0, col);
            dl.rect(rx, ty, x1 - rx, t, 0.0, col);
            dl.rect(rx, y, t, (ty + t) - y, 0.0, col);
            dl.rect(x, by, (lx + t) - x, t, 0.0, col);
            dl.rect(lx, by, t, y1 - by, 0.0, col);
            dl.rect(rx, by, x1 - rx, t, 0.0, col);
            dl.rect(rx, by, t, y1 - by, 0.0, col);
            return true;
        }
        _ => {}
    }

    false
}

fn pal_rgb8(c: [f32; 4]) -> [u8; 3] {
    [
        (c[0].clamp(0.0, 1.0) * 255.0).round() as u8,
        (c[1].clamp(0.0, 1.0) * 255.0).round() as u8,
        (c[2].clamp(0.0, 1.0) * 255.0).round() as u8,
    ]
}

/// Centralized integer-aligned monospace cell metrics shared by rendering, resize, and mouse mapping.
pub fn cell_metrics(text: &mut TextEngine, font_px: f32) -> (f32, f32) {
    let cell_w = text.measure(FontFace::Mono, font_px, "M").round().max(6.0);
    let cell_h = (font_px * 1.34).round().max(10.0);
    (cell_w, cell_h)
}

/// Computes `(cols, rows)` for a given terminal content rect & font size.
pub fn compute_grid_size(
    text: &mut TextEngine,
    rect_w: f32,
    rect_h: f32,
    font_px: f32,
) -> (u16, u16) {
    let (cell_w, cell_h) = cell_metrics(text, font_px);
    let cols = ((rect_w / cell_w).floor() as i32).clamp(20, 260) as u16;
    let rows = ((rect_h / cell_h).floor() as i32).clamp(5, 120) as u16;
    (cols, rows)
}

#[inline]
fn resolve_cell_bg(
    cell: &Cell,
    default_fg: u32,
    default_bg: u32,
    cursor_col: u32,
    ansi: &[u32; 16],
    colors: &Colors,
) -> u32 {
    if !cell.flags.contains(Flags::INVERSE) {
        if cell.bg == Color::Named(NamedColor::Background) {
            return default_bg;
        }
        return map_ansi_color(cell.bg, default_fg, default_bg, cursor_col, ansi, colors, false);
    }
    let bold = cell.flags.contains(Flags::BOLD);
    map_ansi_color(cell.fg, default_fg, default_bg, cursor_col, ansi, colors, bold)
}

#[inline]
fn resolve_cell_fg(
    cell: &Cell,
    default_fg: u32,
    default_bg: u32,
    cursor_col: u32,
    ansi: &[u32; 16],
    colors: &Colors,
) -> u32 {
    if cell.flags.contains(Flags::INVERSE) {
        map_ansi_color(cell.bg, default_fg, default_bg, cursor_col, ansi, colors, false)
    } else {
        let bold = cell.flags.contains(Flags::BOLD);
        map_ansi_color(cell.fg, default_fg, default_bg, cursor_col, ansi, colors, bold)
    }
}

fn xterm_256_rgb(idx: u8) -> Rgb {
    if idx < 232 {
        let n = idx.saturating_sub(16);
        let r = n / 36;
        let g = (n % 36) / 6;
        let b = n % 6;
        let cv = |v: u8| if v == 0 { 0 } else { 55 + v * 40 };
        Rgb {
            r: cv(r),
            g: cv(g),
            b: cv(b),
        }
    } else {
        let v = 8 + (idx - 232) * 10;
        Rgb { r: v, g: v, b: v }
    }
}

fn map_ansi_color(
    c: Color,
    default_fg: u32,
    default_bg: u32,
    cursor_col: u32,
    ansi: &[u32; 16],
    colors: &Colors,
    bold_bright: bool,
) -> u32 {
    let lookup_idx = |idx: u8| -> u32 {
        if let Some(rgb) = colors[idx as usize] {
            rgba(rgb.r, rgb.g, rgb.b, 255)
        } else if idx < 16 {
            ansi[idx as usize]
        } else {
            let rgb = xterm_256_rgb(idx);
            rgba(rgb.r, rgb.g, rgb.b, 255)
        }
    };
    match c {
        Color::Named(named) => match named {
            NamedColor::Black => lookup_idx(if bold_bright { 8 } else { 0 }),
            NamedColor::Red => lookup_idx(if bold_bright { 9 } else { 1 }),
            NamedColor::Green => lookup_idx(if bold_bright { 10 } else { 2 }),
            NamedColor::Yellow => lookup_idx(if bold_bright { 11 } else { 3 }),
            NamedColor::Blue => lookup_idx(if bold_bright { 12 } else { 4 }),
            NamedColor::Magenta => lookup_idx(if bold_bright { 13 } else { 5 }),
            NamedColor::Cyan => lookup_idx(if bold_bright { 14 } else { 6 }),
            NamedColor::White => lookup_idx(if bold_bright { 15 } else { 7 }),
            NamedColor::BrightBlack => lookup_idx(8),
            NamedColor::BrightRed => lookup_idx(9),
            NamedColor::BrightGreen => lookup_idx(10),
            NamedColor::BrightYellow => lookup_idx(11),
            NamedColor::BrightBlue => lookup_idx(12),
            NamedColor::BrightMagenta => lookup_idx(13),
            NamedColor::BrightCyan => lookup_idx(14),
            NamedColor::BrightWhite => lookup_idx(15),
            NamedColor::Foreground | NamedColor::BrightForeground => colors[named]
                .map_or(default_fg, |rgb| rgba(rgb.r, rgb.g, rgb.b, 255)),
            NamedColor::Background => default_bg,
            NamedColor::Cursor => cursor_col,
            NamedColor::DimBlack => colors[named]
                .map_or_else(|| modulate_alpha(lookup_idx(0), 0.58), |rgb| rgba(rgb.r, rgb.g, rgb.b, 255)),
            NamedColor::DimRed => colors[named]
                .map_or_else(|| modulate_alpha(lookup_idx(1), 0.58), |rgb| rgba(rgb.r, rgb.g, rgb.b, 255)),
            NamedColor::DimGreen => colors[named]
                .map_or_else(|| modulate_alpha(lookup_idx(2), 0.58), |rgb| rgba(rgb.r, rgb.g, rgb.b, 255)),
            NamedColor::DimYellow => colors[named]
                .map_or_else(|| modulate_alpha(lookup_idx(3), 0.58), |rgb| rgba(rgb.r, rgb.g, rgb.b, 255)),
            NamedColor::DimBlue => colors[named]
                .map_or_else(|| modulate_alpha(lookup_idx(4), 0.58), |rgb| rgba(rgb.r, rgb.g, rgb.b, 255)),
            NamedColor::DimMagenta => colors[named]
                .map_or_else(|| modulate_alpha(lookup_idx(5), 0.58), |rgb| rgba(rgb.r, rgb.g, rgb.b, 255)),
            NamedColor::DimCyan => colors[named]
                .map_or_else(|| modulate_alpha(lookup_idx(6), 0.58), |rgb| rgba(rgb.r, rgb.g, rgb.b, 255)),
            NamedColor::DimWhite => colors[named]
                .map_or_else(|| modulate_alpha(lookup_idx(7), 0.58), |rgb| rgba(rgb.r, rgb.g, rgb.b, 255)),
            NamedColor::DimForeground => colors[named]
                .map_or_else(|| modulate_alpha(default_fg, 0.58), |rgb| rgba(rgb.r, rgb.g, rgb.b, 255)),
        },
        Color::Indexed(idx) => {
            let idx = if bold_bright && idx < 8 { idx + 8 } else { idx };
            lookup_idx(idx)
        }
        Color::Spec(Rgb { r, g, b }) => rgba(r, g, b, 255),
    }
}

fn ansi_16_rgb(light: bool) -> [[u8; 3]; 16] {
    if light {
        [
            [0x1b, 0x19, 0x17],
            [0xb9, 0x38, 0x2c],
            [0x28, 0x73, 0x48],
            [0x9a, 0x67, 0x15],
            [0x2a, 0x5c, 0x99],
            [0x7c, 0x47, 0x8a],
            [0x1f, 0x6e, 0x73],
            [0x6b, 0x65, 0x5c],
            [0x8c, 0x85, 0x79],
            [0xd1, 0x44, 0x36],
            [0x2e, 0x85, 0x55],
            [0xb5, 0x78, 0x14],
            [0x36, 0x72, 0xb8],
            [0x94, 0x54, 0xa3],
            [0x26, 0x85, 0x8b],
            [0x1b, 0x19, 0x17],
        ]
    } else {
        [
            [0x1e, 0x20, 0x24],
            [0xe0, 0x6c, 0x60],
            [0x6b, 0xc7, 0x82],
            [0xe2, 0xb2, 0x63],
            [0x6f, 0xa3, 0xd8],
            [0xb8, 0x8c, 0xd9],
            [0x66, 0xc0, 0xb8],
            [0xd2, 0xd0, 0xc8],
            [0x68, 0x6a, 0x70],
            [0xf0, 0x80, 0x75],
            [0x82, 0xd9, 0x97],
            [0xf0, 0xc6, 0x7a],
            [0x8a, 0xb9, 0xe8],
            [0xcc, 0xa3, 0xeb],
            [0x80, 0xd6, 0xcf],
            [0xf4, 0xf3, 0xef],
        ]
    }
}

fn ansi_16_palette(light: bool) -> [u32; 16] {
    ansi_16_rgb(light).map(|[r, g, b]| rgba(r, g, b, 255))
}

/// Encodes a Linux evdev key event into VT100/xterm/Kitty CSI-u bytes directly into `out`.
pub fn encode_key_into(
    out: &mut Vec<u8>,
    keycode: u32,
    mods: Modifiers,
    text: Option<char>,
    app_cursor: bool,
    kitty_mode: TermMode,
) {
    let mod_param = xterm_mod_param(mods);
    let kitty_disambiguate =
        kitty_mode.intersects(TermMode::DISAMBIGUATE_ESC_CODES | TermMode::REPORT_ALL_KEYS_AS_ESC);
    let kitty_all = kitty_mode.contains(TermMode::REPORT_ALL_KEYS_AS_ESC);
    let kitty_alt = kitty_mode.contains(TermMode::REPORT_ALTERNATE_KEYS);
    let kitty_text = kitty_mode.contains(TermMode::REPORT_ASSOCIATED_TEXT);

    match keycode {
        KEY_ENTER | KEY_KPENTER => {
            if kitty_disambiguate {
                if mod_param > 1 {
                    let _ = write!(out, "\x1b[13;{mod_param}u");
                } else if kitty_all {
                    out.extend_from_slice(b"\x1b[13u");
                } else {
                    out.push(b'\r');
                }
            } else if mods.shift || mods.ctrl {
                let _ = write!(out, "\x1b[13;{mod_param}u");
            } else if mods.alt {
                out.extend_from_slice(b"\x1b\r");
            } else {
                out.push(b'\r');
            }
            return;
        }
        KEY_BACKSPACE => {
            if kitty_disambiguate {
                if mod_param > 1 {
                    let _ = write!(out, "\x1b[127;{mod_param}u");
                } else if kitty_all {
                    out.extend_from_slice(b"\x1b[127u");
                } else {
                    out.push(0x7f);
                }
            } else if mods.alt && mods.ctrl {
                out.extend_from_slice(b"\x1b\x08");
            } else if mods.alt {
                out.extend_from_slice(b"\x1b\x7f");
            } else if mods.ctrl {
                out.push(0x08);
            } else {
                out.push(0x7f);
            }
            return;
        }
        KEY_TAB => {
            if kitty_disambiguate {
                if mod_param > 1 {
                    let _ = write!(out, "\x1b[9;{mod_param}u");
                } else if kitty_all {
                    out.extend_from_slice(b"\x1b[9u");
                } else {
                    out.push(b'\t');
                }
            } else if mods.shift {
                out.extend_from_slice(b"\x1b[Z");
            } else if mods.alt {
                out.extend_from_slice(b"\x1b\t");
            } else {
                out.push(b'\t');
            }
            return;
        }
        KEY_ESC => {
            if kitty_disambiguate {
                if mod_param > 1 {
                    let _ = write!(out, "\x1b[27;{mod_param}u");
                } else {
                    out.extend_from_slice(b"\x1b[27u");
                }
            } else {
                out.push(0x1b);
            }
            return;
        }
        KEY_UP => return csi_cursor_into(out, b'A', mod_param, app_cursor),
        KEY_DOWN => return csi_cursor_into(out, b'B', mod_param, app_cursor),
        KEY_RIGHT => return csi_cursor_into(out, b'C', mod_param, app_cursor),
        KEY_LEFT => return csi_cursor_into(out, b'D', mod_param, app_cursor),
        KEY_HOME => return csi_cursor_into(out, b'H', mod_param, app_cursor),
        KEY_END => return csi_cursor_into(out, b'F', mod_param, app_cursor),
        KEY_INSERT => return csi_tilde_into(out, 2, mod_param),
        KEY_DELETE => return csi_tilde_into(out, 3, mod_param),
        KEY_PAGEUP => return csi_tilde_into(out, 5, mod_param),
        KEY_PAGEDOWN => return csi_tilde_into(out, 6, mod_param),
        KEY_F1 => return ss3_or_csi_into(out, b'P', mod_param),
        KEY_F2 => return ss3_or_csi_into(out, b'Q', mod_param),
        KEY_F3 => return ss3_or_csi_into(out, b'R', mod_param),
        KEY_F4 => return ss3_or_csi_into(out, b'S', mod_param),
        KEY_F5 => return csi_tilde_into(out, 15, mod_param),
        KEY_F6 => return csi_tilde_into(out, 17, mod_param),
        KEY_F7 => return csi_tilde_into(out, 18, mod_param),
        KEY_F8 => return csi_tilde_into(out, 19, mod_param),
        KEY_F9 => return csi_tilde_into(out, 20, mod_param),
        KEY_F10 => return csi_tilde_into(out, 21, mod_param),
        KEY_F11 => return csi_tilde_into(out, 23, mod_param),
        KEY_F12 => return csi_tilde_into(out, 24, mod_param),
        _ => {}
    }

    if kitty_disambiguate && (mods.ctrl || mods.alt || kitty_all) {
        let base_and_shifted = if let Some(unshifted) = evdev_to_ascii(keycode, false) {
            let shifted = if mods.shift {
                evdev_to_ascii(keycode, true).filter(|&s| s != unshifted)
            } else {
                None
            };
            Some((unshifted, shifted))
        } else if let Some(ch) = text.filter(|c| !c.is_control()) {
            let lower = ch.to_lowercase().next().unwrap_or(ch);
            let shifted = (mods.shift && ch != lower).then_some(ch);
            Some((lower, shifted))
        } else {
            None
        };
        if let Some((base, shifted)) = base_and_shifted {
            let assoc_text = if kitty_text && !mods.ctrl && !mods.alt {
                text.filter(|c| !c.is_control())
            } else {
                None
            };
            encode_kitty_csi_u(
                out,
                base as u32,
                kitty_alt.then_some(shifted).flatten().map(|c| c as u32),
                mod_param,
                assoc_text.map(|c| c as u32),
            );
            return;
        }
    }

    if mods.ctrl {
        if let Some(ch) = evdev_to_ascii(keycode, mods.shift) {
            let lower = ch.to_ascii_lowercase();
            let ctrl_byte = match lower {
                'a'..='z' => Some((lower as u8) - b'a' + 1),
                '[' | '3' => Some(0x1b),
                '\\' | '4' => Some(0x1c),
                ']' | '5' => Some(0x1d),
                '^' | '6' => Some(0x1e),
                '_' | '-' | '/' | '7' => Some(0x1f),
                '?' | '8' => Some(0x7f),
                ' ' | '@' | '2' => Some(0x00),
                _ => None,
            };
            if let Some(b) = ctrl_byte {
                if mods.alt {
                    out.push(0x1b);
                }
                out.push(b);
            }
        }
        return;
    }

    if mods.alt {
        if let Some(ch) = evdev_to_ascii(keycode, mods.shift) {
            out.push(0x1b);
            let mut tmp = [0u8; 4];
            out.extend_from_slice(ch.encode_utf8(&mut tmp).as_bytes());
        }
        return;
    }

    if let Some(ch) = text {
        let mut tmp = [0u8; 4];
        out.extend_from_slice(ch.encode_utf8(&mut tmp).as_bytes());
    }
}

fn encode_kitty_csi_u(
    out: &mut Vec<u8>,
    codepoint: u32,
    shifted_cp: Option<u32>,
    mod_param: u8,
    assoc_text_cp: Option<u32>,
) {
    let _ = write!(out, "\x1b[{codepoint}");
    if let Some(sh) = shifted_cp {
        let _ = write!(out, ":{sh}");
    }
    if let Some(txt) = assoc_text_cp {
        let _ = write!(out, ";{mod_param};{txt}u");
    } else if mod_param > 1 {
        let _ = write!(out, ";{mod_param}u");
    } else {
        out.push(b'u');
    }
}

fn xterm_mod_param(m: Modifiers) -> u8 {
    let mut v = 1u8;
    if m.shift {
        v += 1;
    }
    if m.alt {
        v += 2;
    }
    if m.ctrl {
        v += 4;
    }
    v
}

fn csi_cursor_into(out: &mut Vec<u8>, final_byte: u8, mod_param: u8, app_cursor: bool) {
    if mod_param > 1 {
        let _ = write!(out, "\x1b[1;{mod_param}{}", final_byte as char);
    } else if app_cursor {
        out.extend_from_slice(&[0x1b, b'O', final_byte]);
    } else {
        out.extend_from_slice(&[0x1b, b'[', final_byte]);
    }
}

fn ss3_or_csi_into(out: &mut Vec<u8>, final_byte: u8, mod_param: u8) {
    if mod_param > 1 {
        let _ = write!(out, "\x1b[1;{mod_param}{}", final_byte as char);
    } else {
        out.extend_from_slice(&[0x1b, b'O', final_byte]);
    }
}

fn csi_tilde_into(out: &mut Vec<u8>, code: u8, mod_param: u8) {
    if mod_param > 1 {
        let _ = write!(out, "\x1b[{code};{mod_param}~");
    } else {
        let _ = write!(out, "\x1b[{code}~");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;
    use vellum::clipboard::run_command_with_timeout;
    use vellum::event::{KEY_1, KEY_A, KEY_C, KEY_SLASH, KEY_X};

    fn enc(keycode: u32, mods: Modifiers, text: Option<char>, app_cursor: bool) -> Vec<u8> {
        let mut out = Vec::new();
        encode_key_into(&mut out, keycode, mods, text, app_cursor, TermMode::NONE);
        out
    }

    fn enc_kitty(
        keycode: u32,
        mods: Modifiers,
        text: Option<char>,
        kitty_mode: TermMode,
    ) -> Vec<u8> {
        let mut out = Vec::new();
        encode_key_into(&mut out, keycode, mods, text, false, kitty_mode);
        out
    }

    fn drain_socket_payloads(stream: &mut UnixStream) -> Vec<u8> {
        let mut wire = [0u8; 1024];
        let mut raw_buf = Vec::new();
        while let Ok(n) = stream.read(&mut wire) {
            if n == 0 {
                break;
            }
            raw_buf.extend_from_slice(&wire[..n]);
        }
        let mut decoded = Vec::new();
        drain_pty_frames(&mut raw_buf, |tag, payload| {
            assert_eq!(tag, PTY_FRAME_DATA);
            decoded.extend_from_slice(payload);
            true
        })
        .unwrap();
        decoded
    }

    #[test]
    fn encodes_ctrl_shift_enter_and_arrows() {
        let ctrl = Modifiers {
            shift: false,
            ctrl: true,
            alt: false,
        };
        let shift = Modifiers {
            shift: true,
            ctrl: false,
            alt: false,
        };
        assert_eq!(enc(KEY_C, ctrl, None, false), vec![0x03]);
        assert_eq!(enc(KEY_A, ctrl, None, false), vec![0x01]);
        assert_eq!(enc(KEY_SLASH, ctrl, None, false), vec![0x1f]);
        assert_eq!(enc(KEY_ENTER, shift, None, false), b"\x1b[13;2u");
        assert_eq!(enc(KEY_ENTER, ctrl, None, false), b"\x1b[13;5u");
        assert_eq!(enc(KEY_UP, Modifiers::default(), None, false), b"\x1b[A");
        assert_eq!(enc(KEY_UP, Modifiers::default(), None, true), b"\x1bOA");
        assert_eq!(enc(KEY_HOME, Modifiers::default(), None, true), b"\x1bOH");
        assert_eq!(enc(KEY_TAB, shift, None, false), b"\x1b[Z");
    }

    #[test]
    fn decodes_osc52_clipboard_via_alacritty_event() {
        struct ClipCapture(Rc<RefCell<Vec<String>>>);
        impl EventListener for ClipCapture {
            fn send_event(&self, event: Event) {
                if let Event::ClipboardStore(_, text) = event {
                    self.0.borrow_mut().push(text);
                }
            }
        }
        let captured = Rc::new(RefCell::new(Vec::new()));
        let cfg = Config {
            scrolling_history: 100,
            osc52: Osc52::OnlyCopy,
            ..Config::default()
        };
        let dims = TermDimensions { cols: 80, rows: 24 };
        let mut term = Term::new(cfg, &dims, ClipCapture(Rc::clone(&captured)));
        let mut proc = Processor::<StdSyncHandler>::new();
        proc.advance(&mut term, b"\x1b]52;c;aGVsbG8gd29ybGQ=\x07");
        assert_eq!(captured.borrow().as_slice(), ["hello world"]);
    }

    #[test]
    fn ui_listener_answers_osc_colors_and_pixel_size_without_duplicating_pty_write_queries() {
        let sh = Rc::new(RefCell::new(VtShared {
            pending: Vec::new(),
            replies: Vec::new(),
            fg_rgb: [0xf4, 0xf3, 0xef],
            bg_rgb: [0x0a, 0x0a, 0x0b],
            cursor_rgb: [0x6f, 0xa3, 0xd8],
            ansi_rgb: ansi_16_rgb(false),
            cols: 80,
            rows: 24,
            cell_px: (9, 18),
        }));
        let cfg = Config {
            scrolling_history: 100,
            ..term_config()
        };
        let dims = TermDimensions { cols: 80, rows: 24 };
        let mut term = Term::new(
            cfg,
            &dims,
            UiListener {
                shared: Rc::clone(&sh),
            },
        );
        let mut proc = Processor::<StdSyncHandler>::new();
        // DA1 (`\x1b[c`), DSR (`\x1b[6n`), DA2 (`\x1b[>c`), DECRQM (`\x1b[?25$p`), CSI 18 t (`\x1b[18t`)
        // all emit `Event::PtyWrite` and MUST be ignored by `UiListener` (daemon is single responder).
        // CSI 14 t (`\x1b[14t`) emits `Event::TextAreaSizeRequest`, and OSC 10/11/12/4 emit `Event::ColorRequest`.
        proc.advance(
            &mut term,
            b"\x1b[c\x1b[6n\x1b[>c\x1b[?25$p\x1b[18t\x1b[14t\x1b]10;?\x1b\\\x1b]11;?\x1b\\\x1b]12;?\x1b\\\x1b]4;1;?\x1b\\",
        );
        sh.borrow_mut().flush_pending_replies(term.colors());
        let rep = String::from_utf8(sh.borrow().replies.clone()).unwrap();
        assert_eq!(
            rep,
            concat!(
                "\x1b[4;432;720t",
                "\x1b]10;rgb:f4f4/f3f3/efef\x1b\\",
                "\x1b]11;rgb:0a0a/0a0a/0b0b\x1b\\",
                "\x1b]12;rgb:6f6f/a3a3/d8d8\x1b\\",
                "\x1b]4;1;rgb:e0e0/6c6c/6060\x1b\\",
            )
        );
    }

    fn make_test_term(cols: u16, rows: u16) -> EmbeddedTerm {
        let vt_shared = Rc::new(RefCell::new(VtShared {
            pending: Vec::new(),
            replies: Vec::new(),
            fg_rgb: [0xf4, 0xf3, 0xef],
            bg_rgb: [0x0a, 0x0a, 0x0b],
            cursor_rgb: [0x6f, 0xa3, 0xd8],
            ansi_rgb: ansi_16_rgb(false),
            cols,
            rows,
            cell_px: (8, 16),
        }));
        let config = Config {
            scrolling_history: 100,
            ..term_config()
        };
        let dims = TermDimensions {
            cols: cols as usize,
            rows: rows as usize,
        };
        let term = Term::new(
            config,
            &dims,
            UiListener {
                shared: Rc::clone(&vt_shared),
            },
        );
        EmbeddedTerm {
            id: 999,
            stream: None,
            term,
            processor: Processor::<StdSyncHandler>::new(),
            vt_shim: VtStreamShim::new(),
            vt_shared,
            sync_active: false,
            sync_started_at: None,
            sync_snapshot: None,
            cursor_hide_snapshot: None,
            cursor_hide_started_at: None,
            has_painted_frame: false,
            cols,
            rows,
            exited: false,
            exit_error: None,
            read_buf: Vec::new(),
            write_buf: Vec::new(),
            wheel_accum: 0.0,
            last_mouse_cell: None,
            hovered_hyperlink: None,
            selection: None,
        }
    }

    fn visible_contents(term: &EmbeddedTerm) -> String {
        grid_visible_contents(term.visible_view().grid)
    }

    fn visible_cursor_pos(term: &EmbeddedTerm) -> (i32, usize) {
        let pt = term.visible_view().grid.cursor.point;
        (pt.line.0, pt.column.0)
    }

    fn visible_hide_cursor(term: &EmbeddedTerm) -> bool {
        !term.visible_view().mode.contains(TermMode::SHOW_CURSOR)
    }

    #[test]
    fn synchronized_output_freezes_snapshot_and_expires_after_600ms() {
        assert_eq!(SYNC_UPDATE_TIMEOUT, Duration::from_millis(600));
        let mut term = make_test_term(40, 6);
        let r1 = term.feed_pty_output(b"frame-1");
        assert!(r1.changed && !r1.sync_completed);
        assert_eq!(visible_contents(&term).trim(), "frame-1");

        // DECRQM is answered authoritatively by daemon; UI emits no duplicate reply.
        term.feed_pty_output(b"\x1b[?2026$p");
        assert!(term.vt_shared.borrow().replies.is_empty());

        // Enter sync mode and write half-frame: visible screen stays frozen at frame-1,
        // and feed_pty_output reports no visual change to avoid intermediate redraws!
        let r2 = term.feed_pty_output(b"\x1b[?2026h\x1b[2J\x1b[Hhalf-");
        assert!(!r2.changed);
        assert!(term.is_sync_active());
        let dl = term.sync_deadline().unwrap();
        let started = term.sync_started_at.unwrap();
        assert_eq!(dl.duration_since(started), Duration::from_millis(600));
        assert_eq!(visible_contents(&term).trim(), "frame-1");

        // End sync mode -> reveals complete frame atomically and flags sync_completed.
        let r3 = term.feed_pty_output(b"frame-2\x1b[?2026l");
        assert!(r3.changed && r3.sync_completed);
        assert!(!term.is_sync_active());
        assert!(term.sync_deadline().is_none());
        assert_eq!(visible_contents(&term).trim(), "half-frame-2");

        // Safety timeout expiry when an app forgets to send ?2026l (or legacy DCS =1s).
        term.feed_pty_output(b"\x1bP=1s\x1b\\\x1b[2J\x1b[Hstuck");
        assert!(term.is_sync_active());
        assert_eq!(visible_contents(&term).trim(), "half-frame-2");
        let deadline = term.sync_deadline().unwrap();
        assert!(!term.expire_sync_if_due(deadline - Duration::from_millis(1)));
        assert!(term.expire_sync_if_due(deadline));
        assert!(!term.is_sync_active());
        assert_eq!(visible_contents(&term).trim(), "stuck");
    }

    #[test]
    fn focus_reporting_sends_csi_i_and_o_only_when_enabled() {
        let (a, mut b) = UnixStream::pair().unwrap();
        a.set_nonblocking(true).unwrap();
        b.set_nonblocking(true).unwrap();

        let mut term = make_test_term(40, 6);
        term.stream = Some(a);

        // Disabled by default -> nothing written.
        term.send_focus(true);
        term.send_focus(false);
        let mut wire = [0u8; 64];
        assert!(b.read(&mut wire).is_err());

        // Enable DEC ?1004h -> sends \x1b[I and \x1b[O.
        term.feed_pty_output(b"\x1b[?1004h");
        term.send_focus(true);
        term.send_focus(false);
        let n = b.read(&mut wire).unwrap();
        let mut buf = wire[..n].to_vec();
        let mut decoded = Vec::new();
        drain_pty_frames(&mut buf, |tag, payload| {
            assert_eq!(tag, PTY_FRAME_DATA);
            decoded.extend_from_slice(payload);
            true
        })
        .unwrap();
        assert_eq!(decoded, b"\x1b[I\x1b[O");

        // Disable DEC ?1004l -> silent again.
        term.feed_pty_output(b"\x1b[?1004l");
        term.send_focus(true);
        assert!(b.read(&mut wire).is_err());
    }

    #[test]
    fn cursor_hide_coalesces_mid_redraw_until_show_or_16ms_timeout() {
        let mut term = make_test_term(40, 6);
        let _ = term.feed_pty_output(b"prompt> hi");
        assert_eq!(visible_cursor_pos(&term), (0, 10));
        assert!(!visible_hide_cursor(&term));

        // TUI hides cursor and jumps to row 3 to draw a spinner (without ?2026):
        // visible_view stays frozen at the pre-hide snapshot with cursor still at (0, 10)!
        let mid = term.feed_pty_output(b"\x1b[?25l\x1b[4;1Hspinner...");
        assert!(!mid.changed);
        assert!(term.sync_deadline().is_some());
        assert_eq!(visible_cursor_pos(&term), (0, 10));
        assert!(!visible_hide_cursor(&term));

        // TUI moves cursor back to input and shows cursor (?25h): reveals atomically with sync_completed!
        let done = term.feed_pty_output(b"\x1b[1;12H\x1b[?25h");
        assert!(done.changed && done.sync_completed);
        assert!(term.sync_deadline().is_none());
        assert_eq!(visible_cursor_pos(&term), (0, 11));
        assert!(!visible_hide_cursor(&term));

        // If an app intentionally keeps cursor hidden (e.g. fullscreen viewer), 16ms timeout reveals it.
        let _ = term.feed_pty_output(b"\x1b[?25l\x1b[2;1Hmenu");
        let dl = term.sync_deadline().unwrap();
        assert!(!term.expire_sync_if_due(dl - Duration::from_millis(1)));
        assert!(term.expire_sync_if_due(dl));
        assert!(visible_hide_cursor(&term));
        assert!(visible_contents(&term).contains("menu"));
    }

    #[test]
    fn initial_cursor_hide_replay_does_not_snapshot_blank_screen() {
        let mut term = make_test_term(40, 6);
        let out = term.feed_pty_output(b"\x1b[?1049h\x1b[?25lhello TUI");
        assert!(out.changed);
        assert!(term.sync_deadline().is_none());
        assert!(visible_contents(&term).contains("hello TUI"));
    }

    #[test]
    fn send_key_returns_true_only_when_clearing_selection_or_scrollback() {
        let mut term = make_test_term(40, 6);
        let (a, _b) = UnixStream::pair().unwrap();
        a.set_nonblocking(true).unwrap();
        term.stream = Some(a);

        // Normal keystroke without selection or scrollback -> false (no forced render).
        assert!(!term.send_key(30, Modifiers::default(), Some('a')));

        // Keystroke that clears an active selection -> true.
        term.start_selection(0, 0);
        term.update_selection(0, 4);
        assert!(term.send_key(30, Modifiers::default(), Some('b')));
        assert!(term.selection.is_none());
    }

    #[test]
    fn alt_screen_wheel_without_mouse_mode_sends_arrow_keys_and_accumulates_smoothly() {
        use std::io::Read;
        let (a, mut b) = UnixStream::pair().unwrap();
        a.set_nonblocking(true).unwrap();
        b.set_nonblocking(true).unwrap();

        let mut term = make_test_term(40, 10);
        term.stream = Some(a);
        term.feed_pty_output(b"\x1b[?1049h\x1b[?1h");
        assert!(term.term.mode().contains(TermMode::ALT_SCREEN));
        assert!(!term.mouse_reporting_active());

        // Small touchpad deltas accumulate without firing prematurely.
        assert!(!term.handle_wheel(-3.0, 5, 5, Modifiers::default()));
        assert!(!term.handle_wheel(-3.0, 5, 5, Modifiers::default()));
        let mut wire = [0u8; 64];
        assert!(b.read(&mut wire).is_err());

        // Crossing threshold (-10.0) triggers 1 tick = 3 Up arrows in app-cursor mode (\x1bOA).
        assert!(term.handle_wheel(-5.0, 5, 5, Modifiers::default()));
        assert!((term.wheel_accum - (-1.0)).abs() < 0.01);

        let n = b.read(&mut wire).unwrap();
        let mut buf = wire[..n].to_vec();
        let mut decoded = Vec::new();
        drain_pty_frames(&mut buf, |tag, payload| {
            assert_eq!(tag, PTY_FRAME_DATA);
            decoded.extend_from_slice(payload);
            true
        })
        .unwrap();
        assert_eq!(decoded, b"\x1bOA\x1bOA\x1bOA");
    }

    #[test]
    fn irm_insert_mode_and_cht_cbt_tab_motion_render_cleanly() {
        let mut term = make_test_term(40, 4);
        // Write "world", return to column 1, enable IRM (`CSI 4 h`), insert "hello ", disable IRM (`CSI 4 l`).
        term.feed_pty_output(b"world\x1b[1G\x1b[4hhello \x1b[4l");
        assert_eq!(visible_contents(&term), "hello world");

        // Move to row 2 col 1, advance 2 tab stops via CHT (`CSI 2 I`) -> col 16, write 'A',
        // then move backward 1 tab stop via CBT (`CSI 1 Z`) -> col 16 -> col 8 (after 'A' cursor is at 17, so CBT 1 lands on col 16, CBT 2 lands on col 8).
        term.feed_pty_output(b"\x1b[2;1H\x1b[2IA\x1b[2ZB");
        let grid = term.visible_view().grid;
        assert_eq!(grid[Line(1)][Column(16)].c, 'A');
        assert_eq!(grid[Line(1)][Column(8)].c, 'B');
    }

    #[test]
    fn sgr_strikeout_hidden_double_underline_and_underline_color_parse_onto_cells() {
        let mut term = make_test_term(40, 4);
        term.feed_pty_output(
            b"\x1b[9mS\x1b[0m\x1b[8mH\x1b[0m\x1b[4:2;58:2::10:20:30mD\x1b[0m\x1b[4:3mU\x1b[0m",
        );
        let row = &term.visible_view().grid[Line(0)];

        assert_eq!(row[Column(0)].c, 'S');
        assert!(row[Column(0)].flags.contains(Flags::STRIKEOUT));

        assert_eq!(row[Column(1)].c, 'H');
        assert!(row[Column(1)].flags.contains(Flags::HIDDEN));

        assert_eq!(row[Column(2)].c, 'D');
        assert!(row[Column(2)].flags.contains(Flags::DOUBLE_UNDERLINE));
        assert_eq!(
            row[Column(2)].underline_color(),
            Some(Color::Spec(Rgb {
                r: 10,
                g: 20,
                b: 30,
            }))
        );

        assert_eq!(row[Column(3)].c, 'U');
        assert!(row[Column(3)].flags.contains(Flags::UNDERCURL));
    }

    #[test]
    fn command_with_timeout_returns_output_and_kills_stalled_child() {
        let mut fast = Command::new("sh");
        fast.args(["-c", "printf 'clip-ok'"]);
        assert_eq!(
            run_command_with_timeout(&mut fast, Duration::from_millis(500), 1024).as_deref(),
            Some(b"clip-ok".as_slice())
        );

        let started = Instant::now();
        let mut slow = Command::new("sh");
        slow.args(["-c", "sleep 5"]);
        assert!(run_command_with_timeout(&mut slow, Duration::from_millis(120), 1024).is_none());
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    #[test]
    fn csi_16_t_replies_with_cell_pixel_dimensions() {
        let mut term = make_test_term(80, 24);
        term.vt_shared.borrow_mut().cell_px = (9, 19);
        term.feed_pty_output(b"\x1b[16t");
        assert_eq!(term.vt_shared.borrow().replies.as_slice(), b"\x1b[6;19;9t");
    }

    #[test]
    fn kitty_keyboard_protocol_negotiation_and_csi_u_encoding() {
        let mut term = make_test_term(80, 24);
        assert!(!term.term.mode().intersects(TermMode::KITTY_KEYBOARD_PROTOCOL));

        // Push DISAMBIGUATE_ESC_CODES (flag 1), then push 1|4|8=13, then pop back.
        term.feed_pty_output(b"\x1b[>1u");
        assert!(term.term.mode().contains(TermMode::DISAMBIGUATE_ESC_CODES));
        assert!(!term.term.mode().contains(TermMode::REPORT_ALL_KEYS_AS_ESC));

        term.feed_pty_output(b"\x1b[>13u");
        assert!(term.term.mode().contains(TermMode::DISAMBIGUATE_ESC_CODES));
        assert!(term.term.mode().contains(TermMode::REPORT_ALTERNATE_KEYS));
        assert!(term.term.mode().contains(TermMode::REPORT_ALL_KEYS_AS_ESC));

        term.feed_pty_output(b"\x1b[<u");
        assert!(term.term.mode().contains(TermMode::DISAMBIGUATE_ESC_CODES));
        assert!(!term.term.mode().contains(TermMode::REPORT_ALL_KEYS_AS_ESC));

        term.feed_pty_output(b"\x1b[<u");
        assert!(!term.term.mode().intersects(TermMode::KITTY_KEYBOARD_PROTOCOL));

        let none = Modifiers::default();
        let shift = Modifiers {
            shift: true,
            ctrl: false,
            alt: false,
        };
        let alt = Modifiers {
            shift: false,
            ctrl: false,
            alt: true,
        };
        let ctrl = Modifiers {
            shift: false,
            ctrl: true,
            alt: false,
        };
        let ctrl_shift = Modifiers {
            shift: true,
            ctrl: true,
            alt: false,
        };

        // Legacy mode preserves VT100/xterm bytes.
        assert_eq!(enc(KEY_ESC, none, None, false), b"\x1b");
        assert_eq!(enc(KEY_C, ctrl, None, false), vec![0x03]);
        assert_eq!(enc(KEY_X, alt, None, false), b"\x1bx");
        assert_eq!(enc(KEY_BACKSPACE, ctrl, None, false), vec![0x08]);
        assert_eq!(enc(KEY_ENTER, alt, None, false), b"\x1b\r");

        // DISAMBIGUATE_ESC_CODES encodes ESC + modified special/printable keys in CSI u.
        let dis = TermMode::DISAMBIGUATE_ESC_CODES;
        assert_eq!(enc_kitty(KEY_ESC, none, None, dis), b"\x1b[27u");
        assert_eq!(enc_kitty(KEY_ESC, alt, None, dis), b"\x1b[27;3u");
        assert_eq!(enc_kitty(KEY_ENTER, none, None, dis), b"\r");
        assert_eq!(enc_kitty(KEY_ENTER, shift, None, dis), b"\x1b[13;2u");
        assert_eq!(enc_kitty(KEY_ENTER, alt, None, dis), b"\x1b[13;3u");
        assert_eq!(enc_kitty(KEY_TAB, none, None, dis), b"\t");
        assert_eq!(enc_kitty(KEY_TAB, shift, None, dis), b"\x1b[9;2u");
        assert_eq!(enc_kitty(KEY_TAB, ctrl, None, dis), b"\x1b[9;5u");
        assert_eq!(enc_kitty(KEY_BACKSPACE, none, None, dis), b"\x7f");
        assert_eq!(enc_kitty(KEY_BACKSPACE, ctrl, None, dis), b"\x1b[127;5u");
        assert_eq!(enc_kitty(KEY_C, ctrl, None, dis), b"\x1b[99;5u");
        assert_eq!(enc_kitty(KEY_X, alt, None, dis), b"\x1b[120;3u");
        assert_eq!(enc_kitty(KEY_C, ctrl_shift, None, dis), b"\x1b[99;6u");
        assert_eq!(enc_kitty(KEY_A, none, Some('a'), dis), b"a");

        // REPORT_ALTERNATE_KEYS adds `:shifted` codepoint when Shift is held.
        let dis_alt = TermMode::DISAMBIGUATE_ESC_CODES | TermMode::REPORT_ALTERNATE_KEYS;
        assert_eq!(enc_kitty(KEY_C, ctrl_shift, None, dis_alt), b"\x1b[99:67;6u");
        assert_eq!(enc_kitty(KEY_1, ctrl_shift, None, dis_alt), b"\x1b[49:33;6u");

        // REPORT_ALL_KEYS_AS_ESC encodes unmodified Enter/Tab/Backspace and printable keys as CSI u.
        let all = TermMode::REPORT_ALL_KEYS_AS_ESC;
        assert_eq!(enc_kitty(KEY_ENTER, none, None, all), b"\x1b[13u");
        assert_eq!(enc_kitty(KEY_TAB, none, None, all), b"\x1b[9u");
        assert_eq!(enc_kitty(KEY_BACKSPACE, none, None, all), b"\x1b[127u");
        assert_eq!(enc_kitty(KEY_A, none, Some('a'), all), b"\x1b[97u");
        assert_eq!(
            enc_kitty(
                KEY_A,
                none,
                Some('a'),
                all | TermMode::REPORT_ASSOCIATED_TEXT
            ),
            b"\x1b[97;1;97u"
        );
    }

    #[test]
    fn mouse_motion_modes_deduplication_and_modifier_bits() {
        let (a, mut b) = UnixStream::pair().unwrap();
        a.set_nonblocking(true).unwrap();
        b.set_nonblocking(true).unwrap();

        let mut term = make_test_term(40, 12);
        term.stream = Some(a);

        let shift_ctrl = Modifiers {
            shift: true,
            ctrl: true,
            alt: false,
        };
        let alt = Modifiers {
            shift: false,
            ctrl: false,
            alt: true,
        };
        let shift = Modifiers {
            shift: true,
            ctrl: false,
            alt: false,
        };
        let ctrl = Modifiers {
            shift: false,
            ctrl: true,
            alt: false,
        };

        // Enable SGR mouse + ?1002h (button-event drag motion).
        term.feed_pty_output(b"\x1b[?1002h\x1b[?1006h");

        // Without held button, ?1002 ignores motion.
        assert!(!term.handle_mouse_motion(4, 2, None, Modifiers::default()));
        assert!(drain_socket_payloads(&mut b).is_empty());

        // Press left button (0) with Shift+Ctrl (+4 +16 = 20) at (4, 2) -> 1-based (5, 3).
        term.handle_mouse_button(0, true, 4, 2, shift_ctrl);
        assert_eq!(drain_socket_payloads(&mut b), b"\x1b[<20;5;3M");

        // Motion in the same cell (4, 2) is deduplicated.
        assert!(!term.handle_mouse_motion(4, 2, Some(0), alt));
        assert!(drain_socket_payloads(&mut b).is_empty());

        // Moving to (5, 2) with held left button (0) + 32 + Alt(8) = 40 emits motion once.
        assert!(term.handle_mouse_motion(5, 2, Some(0), alt));
        assert_eq!(drain_socket_payloads(&mut b), b"\x1b[<40;6;3M");
        assert!(!term.handle_mouse_motion(5, 2, Some(0), alt));
        assert!(drain_socket_payloads(&mut b).is_empty());

        // Release resets last_mouse_cell and sends 'm' suffix with modifier bits.
        term.handle_mouse_button(0, false, 5, 2, alt);
        assert_eq!(drain_socket_payloads(&mut b), b"\x1b[<8;6;3m");

        // Switch to ?1003h (any-event motion): motion with no held button uses 3 + 32 | mod_bits.
        term.feed_pty_output(b"\x1b[?1003h");
        assert!(term.handle_mouse_motion(5, 2, None, shift));
        assert_eq!(drain_socket_payloads(&mut b), b"\x1b[<39;6;3M");
        assert!(!term.handle_mouse_motion(5, 2, None, shift));

        // reset_mouse_motion clears dedup so the same cell reports again after re-entry.
        term.reset_mouse_motion();
        assert!(term.handle_mouse_motion(5, 2, None, Modifiers::default()));
        assert_eq!(drain_socket_payloads(&mut b), b"\x1b[<35;6;3M");

        // Wheel up with Ctrl (64 | 16 = 80).
        assert!(term.handle_wheel(-10.0, 5, 2, ctrl));
        assert_eq!(drain_socket_payloads(&mut b), b"\x1b[<80;6;3M");
    }

    #[test]
    fn extract_grid_text_handles_wrapline_cjk_wide_chars_and_scrollback_offset() {
        let mut term = make_test_term(10, 3);
        // Line 1 wraps across two 10-col rows (`WRAPLINE`), line 2 has CJK wide chars.
        term.feed_pty_output("abcdefghijklmno\r\n中A文".as_bytes());
        let grid = term.visible_view().grid;
        assert!(grid[Line(0)][Column(9)].flags.contains(Flags::WRAPLINE));
        assert_eq!(extract_grid_text(grid, 0, 0, 2, 10), "abcdefghijklmno\n中A文");

        // Starting selection on the WIDE_CHAR_SPACER column (col 1 of '中') backs up to include '中'.
        assert_eq!(extract_grid_text(grid, 2, 1, 2, 5), "中A文");

        // Push earlier wrapped lines into scrollback and verify display_offset extraction.
        term.feed_pty_output(b"\r\nrow-3\r\nrow-4\r\nrow-5");
        term.scroll_lines(3);
        assert!(term.scrollback_offset() >= 2);
        let scrolled = grid_visible_contents(term.visible_view().grid);
        assert!(
            scrolled.contains("abcdefghijklmno"),
            "expected wrapped scrollback line, got: {scrolled:?}"
        );
    }

    #[test]
    fn osc8_hyperlink_detection_hover_state_and_uri_safety() {
        let mut term = make_test_term(60, 4);
        term.feed_pty_output(b"open \x1b]8;;https://example.com/docs\x1b\\link text\x1b]8;;\x1b\\ now");

        assert_eq!(term.hyperlink_at(0, 0), None);
        assert_eq!(
            term.hyperlink_at(0, 5).as_deref(),
            Some("https://example.com/docs")
        );
        // Space inside hyperlink span still carries the OSC 8 URI.
        assert_eq!(
            term.hyperlink_at(0, 9).as_deref(),
            Some("https://example.com/docs")
        );
        assert_eq!(
            term.hyperlink_at(0, 13).as_deref(),
            Some("https://example.com/docs")
        );
        assert_eq!(term.hyperlink_at(0, 14), None);
        assert_eq!(term.hyperlink_at(99, 99), None);

        // Hover state setter reports change only on transitions.
        assert!(term.set_hovered_hyperlink(Some("https://example.com/docs".into())));
        assert!(!term.set_hovered_hyperlink(Some("https://example.com/docs".into())));
        assert!(term.set_hovered_hyperlink(None));
        assert!(!term.set_hovered_hyperlink(None));

        // URI scheme & control-character validation.
        assert!(is_safe_hyperlink_uri("https://example.com/path?x=1"));
        assert!(is_safe_hyperlink_uri("http://localhost:8080"));
        assert!(is_safe_hyperlink_uri("HTTPS://Example.ORG/a"));
        assert!(is_safe_hyperlink_uri("file:///home/user/readme.md"));
        assert!(!is_safe_hyperlink_uri(""));
        assert!(!is_safe_hyperlink_uri("https://"));
        assert!(!is_safe_hyperlink_uri("javascript:alert(1)"));
        assert!(!is_safe_hyperlink_uri("data:text/html,<h1>hi</h1>"));
        assert!(!is_safe_hyperlink_uri("ftp://example.com/file"));
        assert!(!is_safe_hyperlink_uri("https://example.com/a\nb"));
        assert!(!is_safe_hyperlink_uri("https://example.com/\x1b]0;bad"));
        assert!(!EmbeddedTerm::open_hyperlink("javascript:alert(1)"));
    }

    #[test]
    fn osc4_osc10_osc11_runtime_palette_overrides_update_resolved_colors_and_queries() {
        let mut term = make_test_term(40, 4);
        // Set ANSI index 1 (Red), default FG (OSC 10), default BG (OSC 11), and cursor (OSC 12),
        // then query them back in the same stream.
        term.feed_pty_output(
            b"\x1b]4;1;rgb:11/22/33\x1b\\\x1b]10;rgb:aa/bb/cc\x1b\\\x1b]11;rgb:01/02/03\x1b\\\x1b]12;rgb:de/ad/be\x1b\\\x1b[31mR\x1b[0mD\x1b]4;1;?\x1b\\\x1b]10;?\x1b\\\x1b]11;?\x1b\\\x1b]12;?\x1b\\",
        );

        let rep = String::from_utf8(term.vt_shared.borrow().replies.clone()).unwrap();
        assert_eq!(
            rep,
            concat!(
                "\x1b]4;1;rgb:1111/2222/3333\x1b\\",
                "\x1b]10;rgb:aaaa/bbbb/cccc\x1b\\",
                "\x1b]11;rgb:0101/0202/0303\x1b\\",
                "\x1b]12;rgb:dede/adad/bebe\x1b\\",
            )
        );

        let view = term.visible_view();
        let ansi = ansi_16_palette(false);
        let default_fg = view.colors[NamedColor::Foreground]
            .map_or(rgba(0xf4, 0xf3, 0xef, 255), |c| rgba(c.r, c.g, c.b, 255));
        let default_bg = view.colors[NamedColor::Background]
            .map_or(rgba(0x0a, 0x0a, 0x0b, 255), |c| rgba(c.r, c.g, c.b, 255));
        let cursor_col = view.colors[NamedColor::Cursor]
            .map_or(rgba(0x6f, 0xa3, 0xd8, 255), |c| rgba(c.r, c.g, c.b, 255));

        let row = &view.grid[Line(0)];
        // Cell 0 ('R' with SGR 31 Red) uses OSC 4 index 1 override (0x11, 0x22, 0x33).
        assert_eq!(
            resolve_cell_fg(&row[Column(0)], default_fg, default_bg, cursor_col, &ansi, view.colors),
            rgba(0x11, 0x22, 0x33, 255)
        );
        // Cell 1 ('D' with default FG/BG) uses OSC 10 & OSC 11 overrides.
        assert_eq!(
            resolve_cell_fg(&row[Column(1)], default_fg, default_bg, cursor_col, &ansi, view.colors),
            rgba(0xaa, 0xbb, 0xcc, 255)
        );
        assert_eq!(
            resolve_cell_bg(&row[Column(1)], default_fg, default_bg, cursor_col, &ansi, view.colors),
            rgba(0x01, 0x02, 0x03, 255)
        );

        // Reset via OSC 104/110/111 restores fallback static palette colors.
        term.vt_shared.borrow_mut().replies.clear();
        term.feed_pty_output(b"\x1b]104;1\x1b\\\x1b]110\x1b\\\x1b]111\x1b\\\x1b]4;1;?\x1b\\\x1b]10;?\x1b\\\x1b]11;?\x1b\\");
        let rep2 = String::from_utf8(term.vt_shared.borrow().replies.clone()).unwrap();
        assert_eq!(
            rep2,
            concat!(
                "\x1b]4;1;rgb:e0e0/6c6c/6060\x1b\\",
                "\x1b]10;rgb:f4f4/f3f3/efef\x1b\\",
                "\x1b]11;rgb:0a0a/0a0a/0b0b\x1b\\",
            )
        );
    }

    #[test]
    fn draw_renders_combining_marks_hovered_hyperlinks_and_osc11_bg() {
        let mut term = make_test_term(30, 4);
        // Combining acute accent (visible) + ZWJ/VS16 (filtered), plus OSC 8 link and OSC 11 bg.
        term.feed_pty_output(
            "\x1b]11;rgb:12/34/56\x1b\\e\u{0301}a\u{200d}\u{fe0f} \x1b]8;;https://example.com\x1b\\hi there\x1b]8;;\x1b\\"
                .as_bytes(),
        );
        assert!(is_visible_combining_mark('\u{0301}'));
        assert!(!is_visible_combining_mark('\u{200d}'));
        assert!(!is_visible_combining_mark('\u{fe0e}'));
        assert!(!is_visible_combining_mark('\u{fe0f}'));

        let mut text = TextEngine::new();
        let pal = vellum::theme::ThemeKind::Monolith.palette();

        let mut dl_plain = DrawList::new(4096);
        term.draw(
            &mut text,
            &mut dl_plain,
            &pal,
            [0.0, 0.0, 320.0, 100.0],
            13.0,
            1.0,
            true,
            1.0,
            1.0,
        );
        let plain_prims = dl_plain.prims.len();
        assert!(plain_prims > 0);

        // Hovering the OSC 8 hyperlink adds accent underline prims across the link span (including space).
        assert!(term.set_hovered_hyperlink(Some("https://example.com".into())));
        let mut dl_hover = DrawList::new(4096);
        term.draw(
            &mut text,
            &mut dl_hover,
            &pal,
            [0.0, 0.0, 320.0, 100.0],
            13.0,
            1.0,
            true,
            1.0,
            1.0,
        );
        assert!(
            dl_hover.prims.len() >= plain_prims + 8,
            "expected underline rects for all 8 cells of 'hi there', got {} vs {}",
            dl_hover.prims.len(),
            plain_prims
        );
    }

    #[test]
    fn draw_modulates_osc11_and_cell_bg_alpha_while_keeping_inverse_glyphs_opaque() {
        let mut term = make_test_term(20, 4);
        // OSC 11 bg (#123456), explicit RGB cell bg (#204060) on "A", and INVERSE video on "B".
        term.feed_pty_output(b"\x1b]11;rgb:12/34/56\x1b\\\x1b[48;2;32;64;96mA\x1b[0;7mB\x1b[0m");

        let mut text = TextEngine::new();
        let pal = vellum::theme::ThemeKind::Monolith.palette();
        let mut dl = DrawList::new(4096);
        term.draw(
            &mut text,
            &mut dl,
            &pal,
            [0.0, 0.0, 200.0, 80.0],
            13.0,
            1.0,
            false,
            0.75,
            0.60,
        );

        let expected_osc11 = modulate_alpha(rgba(0x12, 0x34, 0x56, 255), 0.75);
        assert!(
            dl.prims
                .iter()
                .any(|p| p.rect == [0.0, 0.0, 200.0, 80.0] && p.color0 == expected_osc11),
            "expected OSC 11 pane bg with alpha 0.75"
        );

        let expected_cell_bg = modulate_alpha(rgba(0x20, 0x40, 0x60, 255), 0.60);
        assert!(
            dl.prims.iter().any(|p| p.color0 == expected_cell_bg),
            "expected custom RGB cell bg with alpha 0.60"
        );

        // All emitted glyphs (including INVERSE 'B', whose fg comes from `default_bg`) stay 100% opaque.
        let glyph_prims: Vec<_> = dl
            .prims
            .iter()
            .filter(|p| ((p.rbk >> 16) & 0xFF) == vellum::prim::KIND_GLYPH)
            .collect();
        assert!(!glyph_prims.is_empty());
        assert!(
            glyph_prims.iter().all(|p| (p.color0 & 0xFF) == 255),
            "all terminal glyphs must remain 100% opaque"
        );
    }
}
