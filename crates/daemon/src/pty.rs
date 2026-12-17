//! Native in-daemon PTY multiplexer (`veltermd`).
//!
//! Replaces `tmux` completely:
//! - Owns Linux PTYs (`posix_openpt` + `setsid` + `TIOCSCTTY`) directly in `veltermd`'s `epoll` runtime
//! - Zero OS threads per session (`tokio::io::unix::AsyncFd<OwnedFd>`)
//! - In-memory `alacritty_terminal::Term` (2000-line scrollback) per live session for instant `read_pane`,
//!   zero-fork status classification, and seamless client attach/detach state replay
//! - Authoritative single-responder VT100/xterm queries (`DA1`/`DA2`/`DSR`/`DECRQM`/`XTVERSION`/`XTGETTCAP`/`CSI 18 t`/`?2048`),
//!   plus headless `OSC 10/11` and `CSI 14 t` / `CSI 16 t` fallback when no UI client is attached
//!   (mirror clients don't answer terminal queries, so they don't count as UI clients here)
//! - Zero-fork foreground process lookup via `tcgetpgrp` + `/proc/<pgid>/comm`

use velterm_core::vt_shim::{VtShimEvent, VtStreamShim};
use alacritty_terminal::event::{Event, EventListener, WindowSize};
use alacritty_terminal::grid::{Dimensions, Row};
use alacritty_terminal::index::{Column, Line};
use alacritty_terminal::term::cell::{Cell, Flags, Hyperlink};
use alacritty_terminal::term::{Config, Osc52, TermMode};
use alacritty_terminal::vte::ansi::{
    Color, CursorShape, NamedColor, Processor, Rgb, StdSyncHandler,
};
use alacritty_terminal::{Grid, Term};
use anyhow::{Context, Result, bail};
use std::collections::{HashMap, HashSet, VecDeque};
use std::ffi::CStr;
use std::fmt::Write as _;
use std::fs::File;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, IntoRawFd, OwnedFd};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::unix::AsyncFd;
use tokio::process::Command as TokioCommand;
use tokio::sync::{Notify, mpsc, watch};

const DEFAULT_COLS: u16 = 120;
const DEFAULT_ROWS: u16 = 36;
const SCROLLBACK_LINES: usize = 2000;
const REPLAY_MAX_SCROLLBACK: usize = 1000;
/// Most scrollback rows a media scan looks back over (beyond the visible screen).
const MEDIA_MAX_SCROLLBACK: usize = 1000;
/// Most extra rows walked upwards to find the start of a soft-wrapped line.
const MEDIA_MAX_WRAP_BACKTRACK: i32 = 64;
const CLIENT_MAX_CHUNKS: usize = 256;
const CLIENT_MAX_QUEUED_BYTES: usize = 2 * 1024 * 1024;
const READER_MAX_READS_PER_TICK: usize = 8;
const READER_MAX_BYTES_PER_TICK: usize = 64 * 1024;
const EXIT_DRAIN_WINDOW: Duration = Duration::from_millis(50);
const PTY_WRITE_TIMEOUT: Duration = Duration::from_secs(2);
const KILL_WAIT_TIMEOUT: Duration = Duration::from_millis(600);

/// Maximum payload bytes per `PTY_FRAME_DATA` frame when streaming replay / resync snapshots.
pub const PTY_REPLAY_CHUNK_SIZE: usize = 64 * 1024;

#[derive(Debug, Clone)]
pub struct PtySnapshot {
    pub alive: bool,
    pub output_seq: u64,
    pub current_command: Option<String>,
    pub visible_plain: String,
}

/// A session's terminal size in cells plus (optional, 0 = unknown) pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PtySize {
    pub cols: u16,
    pub rows: u16,
    pub xpixel: u16,
    pub ypixel: u16,
}

#[derive(Clone, Copy)]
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

fn compute_window_size(cols: u16, rows: u16, xpixel: u16, ypixel: u16) -> WindowSize {
    let cell_width = if cols > 0 && xpixel >= cols {
        xpixel / cols
    } else {
        8
    };
    let cell_height = if rows > 0 && ypixel >= rows {
        ypixel / rows
    } else {
        16
    };
    WindowSize {
        num_lines: rows,
        num_cols: cols,
        cell_width,
        cell_height,
    }
}

fn daemon_term_config(scrolling_history: usize) -> Config {
    Config {
        scrolling_history,
        osc52: Osc52::Disabled,
        kitty_keyboard: true,
        ..Config::default()
    }
}

struct DaemonListener {
    replies: Arc<Mutex<Vec<u8>>>,
    headless_replies: Arc<Mutex<Vec<u8>>>,
    window_size: Arc<Mutex<WindowSize>>,
}

impl EventListener for DaemonListener {
    fn send_event(&self, event: Event) {
        match event {
            // Authoritative single-responder replies (DA1, DA2, DSR 5n/6n, CSI 18 t, native DECRQM).
            Event::PtyWrite(text) => {
                if let Ok(mut replies) = self.replies.lock() {
                    replies.extend_from_slice(text.as_bytes());
                }
            }
            // Default dark theme fallback when headless so agents pick dark palette cleanly.
            Event::ColorRequest(index, formatter) => {
                let rgb = if index == NamedColor::Foreground as usize {
                    Some(Rgb {
                        r: 0xe6,
                        g: 0xed,
                        b: 0xf3,
                    })
                } else if index == NamedColor::Background as usize {
                    Some(Rgb {
                        r: 0x0d,
                        g: 0x11,
                        b: 0x17,
                    })
                } else {
                    None
                };
                if let Some(rgb) = rgb
                    && let Ok(mut replies) = self.headless_replies.lock()
                {
                    replies.extend_from_slice(formatter(rgb).as_bytes());
                }
            }
            // Pixel area query (CSI 14 t): answered when headless; attached UI clients answer live.
            Event::TextAreaSizeRequest(formatter) => {
                let ws = self.window_size.lock().map_or(
                    WindowSize {
                        num_lines: DEFAULT_ROWS,
                        num_cols: DEFAULT_COLS,
                        cell_width: 8,
                        cell_height: 16,
                    },
                    |g| *g,
                );
                if let Ok(mut replies) = self.headless_replies.lock() {
                    replies.extend_from_slice(formatter(ws).as_bytes());
                }
            }
            _ => {}
        }
    }
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn decode_hex_bytes(hex: &[u8]) -> Option<Vec<u8>> {
    let (pairs, rem) = hex.as_chunks::<2>();
    if pairs.is_empty() || !rem.is_empty() {
        return None;
    }
    let mut out = Vec::with_capacity(pairs.len());
    for &[hi_b, lo_b] in pairs {
        let hi = hex_nibble(hi_b)?;
        let lo = hex_nibble(lo_b)?;
        out.push((hi << 4) | lo);
    }
    Some(out)
}

fn push_hex(out: &mut Vec<u8>, bytes: &[u8]) {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize]);
        out.push(HEX[(b & 0x0f) as usize]);
    }
}

fn write_xtgettcap_replies(payload: &[u8], out: &mut Vec<u8>) {
    for hex_name in payload.split(|&b| b == b';') {
        let val: Option<&[u8]> = decode_hex_bytes(hex_name).and_then(|name| match name.as_slice() {
            b"RGB" | b"Tc" | b"Sync" => Some(b"1".as_slice()),
            b"TN" => Some(b"xterm-256color".as_slice()),
            b"Co" | b"colors" => Some(b"256".as_slice()),
            _ => None,
        });
        if let Some(v) = val {
            out.extend_from_slice(b"\x1bP1+r");
            out.extend_from_slice(hex_name);
            out.push(b'=');
            push_hex(out, v);
            out.extend_from_slice(b"\x1b\\");
        } else {
            out.extend_from_slice(b"\x1bP0+r\x1b\\");
        }
    }
}

/// One entry in an attached client's queue, kept in PTY output order.
enum QueueItem {
    /// Raw PTY output bytes.
    Bytes(Vec<u8>),
    /// The session's cols/rows changed (queued for mirror clients only).
    Size(PtySize),
}

struct ClientQueueState {
    chunks: VecDeque<QueueItem>,
    queued_bytes: usize,
    needs_resync: bool,
    closed: bool,
}

struct ClientChannel {
    state: Mutex<ClientQueueState>,
    notify: Notify,
    /// Mirror clients watch at the session's size and are told about every size change.
    mirror: bool,
}

impl ClientChannel {
    fn new(mirror: bool) -> Arc<Self> {
        Arc::new(Self {
            mirror,
            state: Mutex::new(ClientQueueState {
                chunks: VecDeque::with_capacity(16),
                queued_bytes: 0,
                needs_resync: false,
                closed: false,
            }),
            notify: Notify::new(),
        })
    }

    /// Pushes a live PTY output chunk. Returns `false` only if the client disconnected.
    /// On queue overflow, clears stale chunks and flags `needs_resync` instead of dropping
    /// a live client with a false `PTY_FRAME_EXITED`.
    fn push_chunk(&self, chunk: &[u8]) -> bool {
        let Ok(mut st) = self.state.lock() else {
            return false;
        };
        if st.closed {
            return false;
        }
        if st.needs_resync {
            self.notify.notify_one();
            return true;
        }
        if st.chunks.len() >= CLIENT_MAX_CHUNKS
            || st.queued_bytes.saturating_add(chunk.len()) > CLIENT_MAX_QUEUED_BYTES
        {
            st.chunks.clear();
            st.queued_bytes = 0;
            st.needs_resync = true;
            self.notify.notify_one();
            return true;
        }
        st.queued_bytes += chunk.len();
        st.chunks.push_back(QueueItem::Bytes(chunk.to_vec()));
        self.notify.notify_one();
        true
    }

    /// Queues a size-change marker behind any output already queued. A client already
    /// waiting for a resync gets the current size with the resync instead.
    fn push_size(&self, size: PtySize) {
        let Ok(mut st) = self.state.lock() else {
            return;
        };
        if st.closed || st.needs_resync {
            return;
        }
        if st.chunks.len() >= CLIENT_MAX_CHUNKS {
            st.chunks.clear();
            st.queued_bytes = 0;
            st.needs_resync = true;
        } else {
            st.chunks.push_back(QueueItem::Size(size));
        }
        self.notify.notify_one();
    }

    fn close(&self) {
        if let Ok(mut st) = self.state.lock() {
            st.closed = true;
        }
        self.notify.notify_one();
    }
}

pub enum ClientBatch {
    /// Normal coalesced live PTY output bytes.
    Data(Vec<u8>),
    /// The session's cols/rows changed to this size (mirror clients only). Output after
    /// this batch is produced at the new size.
    Size(PtySize),
    /// Slow-client overflow resync: the session's current size, then full RIS + fresh attach
    /// replay snapshot rendered at that size.
    Resync(PtySize, Vec<u8>),
    /// The child PTY process actually exited.
    Exited,
}

struct PtyInner {
    term: Term<DaemonListener>,
    processor: Processor<StdSyncHandler>,
    vt_shim: VtStreamShim,
    sync_active: bool,
    in_band_resize: bool,
    vt_replies: Arc<Mutex<Vec<u8>>>,
    headless_replies: Arc<Mutex<Vec<u8>>>,
    window_size: Arc<Mutex<WindowSize>>,
    cols: u16,
    rows: u16,
    xpixel: u16,
    ypixel: u16,
    output_seq: u64,
    /// Upper bound on rows scrolled into scrollback since the last media scan
    /// (newlines plus long-line wraps fed since then).
    media_rows_hint: u64,
    exited: bool,
    exit_code: Option<i32>,
    clients: Vec<(u64, Arc<ClientChannel>)>,
}

impl PtyInner {
    fn feed_pty_bytes(&mut self, chunk: &[u8]) {
        let newlines = chunk.iter().filter(|&&b| b == b'\n').count() as u64;
        let wraps = chunk.len() as u64 / u64::from(self.cols.max(1));
        self.media_rows_hint = self.media_rows_hint.saturating_add(newlines + wraps);
        let term = &mut self.term;
        let processor = &mut self.processor;
        let sync_active = &mut self.sync_active;
        let in_band_resize = &mut self.in_band_resize;
        let vt_replies = &self.vt_replies;
        let headless_replies = &self.headless_replies;
        let window_size = &self.window_size;
        let rows = self.rows;
        let cols = self.cols;
        let xpixel = self.xpixel;
        let ypixel = self.ypixel;

        self.vt_shim.process(chunk, |ev| match ev {
            VtShimEvent::Bytes(b) => processor.advance(term, b),
            VtShimEvent::SyncBegin => *sync_active = true,
            VtShimEvent::SyncEnd => *sync_active = false,
            VtShimEvent::InBandResize(enabled) => {
                *in_band_resize = enabled;
                if enabled && let Ok(mut rep) = vt_replies.lock() {
                    let mut tmp = String::new();
                    let _ = write!(tmp, "\x1b[48;{rows};{cols};{ypixel};{xpixel}t");
                    rep.extend_from_slice(tmp.as_bytes());
                }
            }
            VtShimEvent::Decrqm { mode } => {
                if let Ok(mut rep) = vt_replies.lock() {
                    let status: u8 = match mode {
                        2026 => {
                            if *sync_active {
                                1
                            } else {
                                2
                            }
                        }
                        2048 => {
                            if *in_band_resize {
                                1
                            } else {
                                2
                            }
                        }
                        _ => 0,
                    };
                    let mut tmp = String::new();
                    let _ = write!(tmp, "\x1b[?{mode};{status}$y");
                    rep.extend_from_slice(tmp.as_bytes());
                }
            }
            VtShimEvent::Xtgettcap(payload) => {
                if let Ok(mut rep) = vt_replies.lock() {
                    write_xtgettcap_replies(payload, &mut rep);
                }
            }
            VtShimEvent::Xtversion => {
                if let Ok(mut rep) = vt_replies.lock() {
                    rep.extend_from_slice(b"\x1bP>|velterm 0.1.0\x1b\\");
                }
            }
            VtShimEvent::CellSizeRequest => {
                if let (Ok(ws), Ok(mut rep)) = (window_size.lock(), headless_replies.lock()) {
                    let mut tmp = String::new();
                    let _ = write!(tmp, "\x1b[6;{};{}t", ws.cell_height, ws.cell_width);
                    rep.extend_from_slice(tmp.as_bytes());
                }
            }
            VtShimEvent::BeforeCursorHide => {}
        });
    }

    fn resize_inner(&mut self, cols: u16, rows: u16, xpixel: u16, ypixel: u16) -> Option<Vec<u8>> {
        let changed = self.cols != cols
            || self.rows != rows
            || self.xpixel != xpixel
            || self.ypixel != ypixel;
        let cells_changed = self.cols != cols || self.rows != rows;
        if cells_changed {
            self.cols = cols;
            self.rows = rows;
            self.term.resize(TermDimensions {
                cols: (cols as usize).max(2),
                rows: (rows as usize).max(1),
            });
        }
        self.xpixel = xpixel;
        self.ypixel = ypixel;
        if cells_changed {
            // Under the session lock, so mirror clients see the marker before any output
            // produced at the new size (including the child's SIGWINCH redraw).
            let size = self.size();
            for (_, ch) in self.clients.iter().filter(|(_, ch)| ch.mirror) {
                ch.push_size(size);
            }
        }
        if changed && let Ok(mut ws) = self.window_size.lock() {
            *ws = compute_window_size(cols, rows, xpixel, ypixel);
        }
        if changed && self.in_band_resize {
            Some(format!("\x1b[48;{rows};{cols};{ypixel};{xpixel}t").into_bytes())
        } else {
            None
        }
    }

    fn take_media_lines(&mut self, keep: fn(&str) -> bool) -> Vec<String> {
        let back = std::mem::take(&mut self.media_rows_hint);
        let history = if self.term.mode().contains(TermMode::ALT_SCREEN) {
            0
        } else {
            self.term.grid().history_size()
        };
        let back = usize::try_from(back)
            .unwrap_or(usize::MAX)
            .min(MEDIA_MAX_SCROLLBACK);
        grid_logical_lines(self.term.grid(), history, back, keep)
    }

    fn size(&self) -> PtySize {
        PtySize {
            cols: self.cols,
            rows: self.rows,
            xpixel: self.xpixel,
            ypixel: self.ypixel,
        }
    }

    fn drain_replies(&self, dst: &mut Vec<u8>) {
        // Mirror clients never answer terminal queries, so only non-mirror clients count.
        let has_ui_clients = self.clients.iter().any(|(_, ch)| !ch.mirror);
        // Authoritative daemon replies (DA1/DA2/DSR/DECRQM/XTVERSION/XTGETTCAP/CSI 18t/?2048)
        // are ALWAYS emitted once by the daemon regardless of attached client count.
        if let Ok(mut rep) = self.vt_replies.lock()
            && !rep.is_empty()
        {
            dst.extend_from_slice(&rep);
            rep.clear();
        }
        // Headless-only fallback replies (OSC 10/11 default dark theme, CSI 14 t / CSI 16 t
        // pixel sizes) are only emitted when no non-mirror UI client is attached (attached UI
        // clients answer live; mirror clients don't answer at all).
        if let Ok(mut rep) = self.headless_replies.lock()
            && !rep.is_empty()
        {
            if !has_ui_clients {
                dst.extend_from_slice(&rep);
            }
            rep.clear();
        }
    }
}

pub struct PtySession {
    pub session_id: String,
    master: AsyncFd<OwnedFd>,
    child_pid: libc::pid_t,
    inner: Mutex<PtyInner>,
    write_lock: tokio::sync::Mutex<()>,
    kill_notify: Notify,
    done_tx: watch::Sender<bool>,
}

pub struct AttachHandle {
    pub initial_replay: Vec<u8>,
    pub in_band_resize_notify: Option<Vec<u8>>,
    /// For a mirror attach: the session's size the `initial_replay` was rendered at.
    /// `None` for a normal attach.
    pub mirror_size: Option<PtySize>,
    channel: Arc<ClientChannel>,
    pub session: Arc<PtySession>,
    client_id: u64,
}

impl AttachHandle {
    /// Awaits the next coalesced batch of live bytes (up to `max_bytes`), a full resync snapshot
    /// if the client fell behind, or `ClientBatch::Exited` when the child actually exited.
    pub async fn next_batch(&mut self, max_bytes: usize) -> ClientBatch {
        loop {
            let notified = self.channel.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();

            let mut do_resync = false;
            {
                let Ok(mut st) = self.channel.state.lock() else {
                    return ClientBatch::Exited;
                };
                if st.needs_resync {
                    do_resync = true;
                } else if let Some(first) = st.chunks.pop_front() {
                    let mut batch = match first {
                        QueueItem::Size(size) => return ClientBatch::Size(size),
                        QueueItem::Bytes(bytes) => bytes,
                    };
                    st.queued_bytes = st.queued_bytes.saturating_sub(batch.len());
                    // Coalesce following output, stopping at a size marker so it stays ordered.
                    while batch.len() < max_bytes {
                        let Some(QueueItem::Bytes(front)) = st.chunks.front() else {
                            break;
                        };
                        if !batch.is_empty() && batch.len() + front.len() > max_bytes {
                            break;
                        }
                        let Some(QueueItem::Bytes(next)) = st.chunks.pop_front() else {
                            break;
                        };
                        st.queued_bytes = st.queued_bytes.saturating_sub(next.len());
                        batch.extend_from_slice(&next);
                    }
                    return ClientBatch::Data(batch);
                } else if st.closed {
                    return ClientBatch::Exited;
                }
            }

            if do_resync {
                if let Some((size, replay)) = self.session.build_resync_replay(&self.channel) {
                    return ClientBatch::Resync(size, replay);
                }
                return ClientBatch::Exited;
            }

            notified.await;
        }
    }
}

impl Drop for AttachHandle {
    fn drop(&mut self) {
        self.channel.close();
        self.session.detach_client(self.client_id);
    }
}

static NEXT_CLIENT_ID: AtomicU64 = AtomicU64::new(1);

impl PtySession {
    pub fn is_exited(&self) -> bool {
        self.inner.lock().map_or(true, |g| g.exited)
    }

    pub fn exit_code(&self) -> Option<i32> {
        self.inner.lock().ok().and_then(|g| g.exit_code)
    }

    pub fn detach_client(&self, client_id: u64) {
        if let Ok(mut g) = self.inner.lock() {
            g.clients.retain(|(id, _)| *id != client_id);
        }
    }

    fn build_resync_replay(&self, channel: &ClientChannel) -> Option<(PtySize, Vec<u8>)> {
        let mut g = self.inner.lock().ok()?;
        if g.exited {
            return None;
        }
        // Reset queue atomically under `self.inner` so zero bytes are lost or duplicated
        // between this snapshot and subsequent live reader chunks.
        if let Ok(mut st) = channel.state.lock() {
            st.chunks.clear();
            st.queued_bytes = 0;
            st.needs_resync = false;
        }
        let mut out = Vec::with_capacity(8192);
        out.extend_from_slice(b"\x1bc");
        if !g.term.mode().contains(TermMode::FOCUS_IN_OUT) {
            out.extend_from_slice(b"\x1b[?1004l");
        }
        out.extend_from_slice(&build_attach_replay(&mut g.term));
        Some((g.size(), out))
    }

    pub fn resize(&self, cols: u16, rows: u16, xpixel: u16, ypixel: u16) -> Option<Vec<u8>> {
        let cols = cols.max(20);
        let rows = rows.max(5);
        let in_band_notify = if let Ok(mut g) = self.inner.lock() {
            if g.exited {
                return None;
            }
            g.resize_inner(cols, rows, xpixel, ypixel)
        } else {
            None
        };
        let ws = libc::winsize {
            ws_row: rows,
            ws_col: cols,
            ws_xpixel: xpixel,
            ws_ypixel: ypixel,
        };
        unsafe {
            libc::ioctl(self.master.as_raw_fd(), libc::TIOCSWINSZ, &ws);
        }
        in_band_notify
    }

    pub async fn write_all(&self, data: &[u8]) -> Result<()> {
        if data.is_empty() {
            return Ok(());
        }
        if self.is_exited() {
            bail!("session PTY has exited");
        }
        let _guard = self.write_lock.lock().await;
        let fd = self.master.as_raw_fd();
        let mut off = 0usize;
        while off < data.len() {
            let mut ready = self
                .master
                .writable()
                .await
                .context("PTY master closed while writing")?;
            let n = unsafe {
                libc::write(
                    fd,
                    data[off..].as_ptr().cast(),
                    data.len() - off,
                )
            };
            if n > 0 {
                off += n as usize;
            } else if n < 0 {
                let err = io::Error::last_os_error();
                match err.kind() {
                    io::ErrorKind::WouldBlock => {
                        ready.clear_ready();
                    }
                    io::ErrorKind::Interrupted => continue,
                    _ => bail!("PTY write failed: {err}"),
                }
            } else {
                bail!("PTY write returned 0");
            }
        }
        Ok(())
    }

    pub fn foreground_command(&self) -> Option<String> {
        let pgid = unsafe { libc::tcgetpgrp(self.master.as_raw_fd()) };
        if pgid > 0 {
            if let Some(comm) = read_proc_comm(pgid) {
                return Some(comm);
            }
            // In shell pipelines (`echo a | long_cmd`), the pipeline leader (`pgid`) may exit
            // while downstream stages remain active in that same foreground process group.
            // Never fall back to the shell's own `comm` while `pgid != child_pid`.
            if pgid != self.child_pid {
                if let Some(comm) = find_child_comm_in_pgrp(self.child_pid, pgid) {
                    return Some(comm);
                }
                return Some("pipeline".to_owned());
            }
        }
        if self.child_pid > 0 {
            return read_proc_comm(self.child_pid);
        }
        None
    }

    pub fn snapshot(&self) -> PtySnapshot {
        let cmd = self.foreground_command();
        let Ok(g) = self.inner.lock() else {
            return PtySnapshot {
                alive: false,
                output_seq: 0,
                current_command: None,
                visible_plain: String::new(),
            };
        };
        PtySnapshot {
            alive: !g.exited,
            output_seq: g.output_seq,
            current_command: cmd,
            visible_plain: grid_visible_plain(g.term.grid()),
        }
    }

    pub fn capture_pane(&self, lines: usize, ansi: bool) -> String {
        let Ok(g) = self.inner.lock() else {
            return String::new();
        };
        capture_screen_lines(&g.term, lines.clamp(1, 2000), ansi)
    }

    /// Logical lines (soft-wrapped rows joined, OSC 8 link targets appended) that `keep`
    /// accepts, from the visible screen plus the scrollback rows that may have scrolled in
    /// since the previous call (bounded by `MEDIA_MAX_SCROLLBACK`).
    pub fn media_lines(&self, keep: fn(&str) -> bool) -> Vec<String> {
        self.inner
            .lock()
            .map(|mut g| g.take_media_lines(keep))
            .unwrap_or_default()
    }

    /// Processes whose cwd relative paths resolve against: the foreground process group
    /// leader, then the session's own child.
    pub fn cwd_pids(&self) -> Vec<i32> {
        let pgid = unsafe { libc::tcgetpgrp(self.master.as_raw_fd()) };
        let mut pids = Vec::with_capacity(2);
        if pgid > 0 {
            pids.push(pgid);
        }
        if self.child_pid > 0 && self.child_pid != pgid {
            pids.push(self.child_pid);
        }
        pids
    }

    pub fn bracketed_paste_active(&self) -> bool {
        self.inner
            .lock()
            .is_ok_and(|g| g.term.mode().contains(TermMode::BRACKETED_PASTE))
    }

    pub fn application_cursor_active(&self) -> bool {
        self.inner
            .lock()
            .is_ok_and(|g| g.term.mode().contains(TermMode::APP_CURSOR))
    }

    pub fn has_clients(&self) -> bool {
        self.inner.lock().is_ok_and(|g| !g.clients.is_empty())
    }

    /// Test probe: `((term cols, term rows), (TIOCGWINSZ cols, rows))`.
    #[cfg(test)]
    pub fn term_and_winsize(&self) -> ((usize, usize), (u16, u16)) {
        let term = self.inner.lock().map_or((0, 0), |g| {
            (g.term.grid().columns(), g.term.grid().screen_lines())
        });
        let mut ws = libc::winsize {
            ws_row: 0,
            ws_col: 0,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        unsafe {
            libc::ioctl(self.master.as_raw_fd(), libc::TIOCGWINSZ, &mut ws);
        }
        (term, (ws.ws_col, ws.ws_row))
    }

    pub fn request_kill(&self) {
        self.kill_notify.notify_waiters();
    }

    pub async fn wait_done(&self, timeout: Duration) {
        let mut rx = self.done_tx.subscribe();
        if *rx.borrow() {
            return;
        }
        let _ = tokio::time::timeout(timeout, rx.wait_for(|&done| done)).await;
    }
}

pub struct PtyExit {
    pub session_id: String,
    pub final_plain: String,
}

pub struct PtyManager {
    sessions: Mutex<HashMap<String, Arc<PtySession>>>,
    dirty: Mutex<HashSet<String>>,
    dirty_notify: Notify,
    exited_tx: mpsc::UnboundedSender<PtyExit>,
}

impl PtyManager {
    pub fn new(exited_tx: mpsc::UnboundedSender<PtyExit>) -> Arc<Self> {
        Arc::new(Self {
            sessions: Mutex::new(HashMap::new()),
            dirty: Mutex::new(HashSet::new()),
            dirty_notify: Notify::new(),
            exited_tx,
        })
    }

    fn mark_dirty(&self, session_id: &str) {
        if let Ok(mut set) = self.dirty.lock() {
            let was_empty = set.is_empty();
            set.insert(session_id.to_owned());
            if was_empty {
                self.dirty_notify.notify_one();
            }
        }
    }

    pub async fn wait_activity(&self) {
        loop {
            let notified = self.dirty_notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.dirty.lock().is_ok_and(|s| !s.is_empty()) {
                return;
            }
            notified.await;
        }
    }

    pub fn take_dirty_into(&self, dst: &mut HashSet<String>) -> bool {
        let Ok(mut set) = self.dirty.lock() else {
            return false;
        };
        if set.is_empty() {
            return false;
        }
        dst.extend(set.drain());
        true
    }

    /// Spawns a new interactive PTY session inside `veltermd` and registers it under `session_id`.
    pub fn spawn(
        self: &Arc<Self>,
        session_id: &str,
        cwd: &str,
        shell_command: &str,
        env_vars: &[(&str, &str)],
    ) -> Result<Arc<PtySession>> {
        // Kill any stale PTY previously registered under the same session_id.
        self.kill(session_id);

        let (master, slave) = open_pty(DEFAULT_COLS, DEFAULT_ROWS, 0, 0)
            .context("failed to allocate Linux PTY")?;

        let flags = unsafe { libc::fcntl(master.as_raw_fd(), libc::F_GETFL) };
        if flags >= 0 {
            unsafe {
                libc::fcntl(
                    master.as_raw_fd(),
                    libc::F_SETFL,
                    flags | libc::O_NONBLOCK,
                );
            }
        }

        let slave_raw = slave.into_raw_fd();
        let stdin_fd = unsafe { libc::fcntl(slave_raw, libc::F_DUPFD_CLOEXEC, 0) };
        let stdout_fd = unsafe { libc::fcntl(slave_raw, libc::F_DUPFD_CLOEXEC, 0) };
        let stderr_fd = slave_raw;
        if stdin_fd < 0 || stdout_fd < 0 {
            let err = io::Error::last_os_error();
            unsafe {
                if stdin_fd >= 0 {
                    libc::close(stdin_fd);
                }
                if stdout_fd >= 0 {
                    libc::close(stdout_fd);
                }
                libc::close(stderr_fd);
            }
            return Err(err).context("failed to duplicate PTY slave fds");
        }

        let stdin = unsafe { Stdio::from(File::from_raw_fd(stdin_fd)) };
        let stdout = unsafe { Stdio::from(File::from_raw_fd(stdout_fd)) };
        let stderr = unsafe { Stdio::from(File::from_raw_fd(stderr_fd)) };

        let mut cmd = if shell_command.trim().is_empty() {
            let sh = std::env::var("SHELL")
                .ok()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| "/bin/sh".to_owned());
            TokioCommand::new(sh)
        } else {
            let mut c = TokioCommand::new("/bin/sh");
            c.args(["-c", shell_command]);
            c
        };

        cmd.current_dir(cwd)
            .env_remove("TMUX")
            .env_remove("TMUX_PANE")
            .stdin(stdin)
            .stdout(stdout)
            .stderr(stderr);
        for (k, v) in env_vars {
            cmd.env(k, v);
        }

        unsafe {
            cmd.pre_exec(|| {
                if libc::setsid() < 0 {
                    return Err(io::Error::last_os_error());
                }
                if libc::ioctl(0, libc::TIOCSCTTY as libc::c_ulong, 0) < 0 {
                    return Err(io::Error::last_os_error());
                }
                // Reset SIGPIPE / SIGHUP to defaults for spawned shells/agents.
                libc::signal(libc::SIGPIPE, libc::SIG_DFL);
                libc::signal(libc::SIGHUP, libc::SIG_DFL);
                Ok(())
            });
        }

        let child = cmd
            .spawn()
            .with_context(|| format!("failed to spawn session command in {cwd}"))?;
        let child_pid = child.id().unwrap_or(0) as libc::pid_t;

        // SAFETY: `master` is a freshly allocated, exclusively owned PTY master `OwnedFd`.
        let async_master = unsafe { AsyncFd::register(master) }
            .context("failed to register PTY master with epoll")?;

        let vt_replies = Arc::new(Mutex::new(Vec::with_capacity(64)));
        let headless_replies = Arc::new(Mutex::new(Vec::with_capacity(64)));
        let window_size = Arc::new(Mutex::new(compute_window_size(
            DEFAULT_COLS,
            DEFAULT_ROWS,
            0,
            0,
        )));
        let dims = TermDimensions {
            cols: DEFAULT_COLS as usize,
            rows: DEFAULT_ROWS as usize,
        };
        let term = Term::new(
            daemon_term_config(SCROLLBACK_LINES),
            &dims,
            DaemonListener {
                replies: Arc::clone(&vt_replies),
                headless_replies: Arc::clone(&headless_replies),
                window_size: Arc::clone(&window_size),
            },
        );

        let (done_tx, _) = watch::channel(false);
        let session = Arc::new(PtySession {
            session_id: session_id.to_owned(),
            master: async_master,
            child_pid,
            inner: Mutex::new(PtyInner {
                term,
                processor: Processor::new(),
                vt_shim: VtStreamShim::new(),
                sync_active: false,
                in_band_resize: false,
                vt_replies,
                headless_replies,
                window_size,
                cols: DEFAULT_COLS,
                rows: DEFAULT_ROWS,
                xpixel: 0,
                ypixel: 0,
                output_seq: 0,
                media_rows_hint: 0,
                exited: false,
                exit_code: None,
                clients: Vec::new(),
            }),
            write_lock: tokio::sync::Mutex::new(()),
            kill_notify: Notify::new(),
            done_tx,
        });

        if let Ok(mut map) = self.sessions.lock() {
            map.insert(session_id.to_owned(), Arc::clone(&session));
        }

        let mgr = Arc::clone(self);
        let sess_for_task = Arc::clone(&session);
        tokio::spawn(async move {
            run_pty_reader(mgr, sess_for_task, child).await;
        });

        Ok(session)
    }

    pub fn get(&self, session_id: &str) -> Option<Arc<PtySession>> {
        self.sessions.lock().ok()?.get(session_id).cloned()
    }

    pub fn is_live(&self, session_id: &str) -> bool {
        self.get(session_id).is_some_and(|s| !s.is_exited())
    }

    pub fn has_clients(&self, session_id: &str) -> bool {
        self.get(session_id).is_some_and(|s| s.has_clients())
    }

    pub fn is_empty(&self) -> bool {
        self.sessions.lock().is_ok_and(|m| m.is_empty())
    }

    /// Attaches a client atomically: resizes the PTY, registers the subscriber channel before
    /// releasing the lock (zero missed bytes), and returns the initial screen/scrollback replay.
    ///
    /// A `mirror` attach leaves the PTY and screen at their current size (`cols`/`rows`/pixels
    /// are ignored), renders the replay at that size and returns it in `mirror_size`; the
    /// client's queue then also carries every later size change.
    pub fn attach(
        &self,
        session_id: &str,
        cols: u16,
        rows: u16,
        xpixel: u16,
        ypixel: u16,
        mirror: bool,
    ) -> Result<AttachHandle> {
        let session = self
            .get(session_id)
            .ok_or_else(|| anyhow::anyhow!("session is not running"))?;
        let cols = cols.max(20);
        let rows = rows.max(5);
        let client_id = NEXT_CLIENT_ID.fetch_add(1, Ordering::Relaxed);
        let channel = ClientChannel::new(mirror);

        let (initial_replay, in_band_resize_notify, mirror_size) = {
            let mut g = session
                .inner
                .lock()
                .map_err(|_| anyhow::anyhow!("PTY lock poisoned"))?;
            if g.exited {
                bail!("session PTY has exited");
            }
            let (notify, mirror_size) = if mirror {
                (None, Some(g.size()))
            } else {
                (g.resize_inner(cols, rows, xpixel, ypixel), None)
            };
            let replay = build_attach_replay(&mut g.term);
            g.clients.push((client_id, Arc::clone(&channel)));
            (replay, notify, mirror_size)
        };

        if mirror {
            return Ok(AttachHandle {
                initial_replay,
                in_band_resize_notify,
                mirror_size,
                channel,
                session,
                client_id,
            });
        }

        // Issue TIOCSWINSZ after registering so any SIGWINCH redraw goes directly to the new client.
        let ws = libc::winsize {
            ws_row: rows,
            ws_col: cols,
            ws_xpixel: xpixel,
            ws_ypixel: ypixel,
        };
        unsafe {
            libc::ioctl(session.master.as_raw_fd(), libc::TIOCSWINSZ, &ws);
        }

        Ok(AttachHandle {
            initial_replay,
            in_band_resize_notify,
            mirror_size,
            channel,
            session,
            client_id,
        })
    }

    /// Delivers a prompt string (using bracketed paste when the app enabled it) and presses Enter.
    pub async fn send_prompt(&self, session_id: &str, prompt: &str) -> Result<()> {
        if prompt.is_empty() {
            bail!("prompt cannot be empty");
        }
        let session = self
            .get(session_id)
            .ok_or_else(|| anyhow::anyhow!("session is not running"))?;
        if session.bracketed_paste_active() {
            let sanitized = prompt.replace("\x1b[201~", "").replace("\x1b[200~", "");
            let mut payload = Vec::with_capacity(sanitized.len() + 12);
            payload.extend_from_slice(b"\x1b[200~");
            payload.extend_from_slice(sanitized.as_bytes());
            payload.extend_from_slice(b"\x1b[201~");
            tokio::time::timeout(PTY_WRITE_TIMEOUT, session.write_all(&payload))
                .await
                .map_err(|_| anyhow::anyhow!("PTY write timed out (child may be stopped or wedged)"))??;
            // Give bracketed-paste TUIs (Claude/Agy/OpenCode/Codex) a moment to absorb the paste.
            tokio::time::sleep(Duration::from_millis(45)).await;
            tokio::time::timeout(PTY_WRITE_TIMEOUT, session.write_all(b"\r"))
                .await
                .map_err(|_| anyhow::anyhow!("PTY write timed out (child may be stopped or wedged)"))??;
        } else {
            let normalized = prompt.replace("\r\n", "\r").replace('\n', "\r");
            let mut payload = Vec::with_capacity(normalized.len() + 1);
            payload.extend_from_slice(normalized.as_bytes());
            payload.push(b'\r');
            tokio::time::timeout(PTY_WRITE_TIMEOUT, session.write_all(&payload))
                .await
                .map_err(|_| anyhow::anyhow!("PTY write timed out (child may be stopped or wedged)"))??;
        }
        Ok(())
    }

    /// Sends tmux-compatible named keys (e.g. `C-c`, `Enter`, `Up`, `Escape`) directly to the PTY.
    pub async fn send_keys(&self, session_id: &str, keys: &[String]) -> Result<()> {
        if keys.is_empty() {
            return Ok(());
        }
        let session = self
            .get(session_id)
            .ok_or_else(|| anyhow::anyhow!("session is not running"))?;
        let app_cursor = session.application_cursor_active();
        let mut bytes = Vec::with_capacity(keys.len() * 4);
        for key in keys {
            encode_named_key(&mut bytes, key, app_cursor);
        }
        tokio::time::timeout(PTY_WRITE_TIMEOUT, session.write_all(&bytes))
            .await
            .map_err(|_| anyhow::anyhow!("PTY write timed out (child may be stopped or wedged)"))?
    }

    pub fn capture_pane(&self, session_id: &str, lines: usize, ansi: bool) -> Result<String> {
        let session = self
            .get(session_id)
            .ok_or_else(|| anyhow::anyhow!("session is not running"))?;
        Ok(session.capture_pane(lines, ansi))
    }

    pub fn snapshot(&self, session_id: &str) -> Option<PtySnapshot> {
        Some(self.get(session_id)?.snapshot())
    }

    /// Candidate lines for media detection and the pids to resolve relative paths with
    /// (see `PtySession::media_lines` / `cwd_pids`).
    pub fn media_scan(&self, session_id: &str, keep: fn(&str) -> bool) -> Option<(Vec<String>, Vec<i32>)> {
        let session = self.get(session_id)?;
        let lines = session.media_lines(keep);
        if lines.is_empty() {
            return None;
        }
        Some((lines, session.cwd_pids()))
    }

    pub fn child_pid(&self, session_id: &str) -> Option<i32> {
        Some(self.get(session_id)?.child_pid)
    }

    pub fn is_alive(&self, session_id: &str) -> bool {
        self.get(session_id)
            .is_some_and(|s| s.inner.lock().is_ok_and(|g| !g.exited))
    }

    pub fn kill(&self, session_id: &str) {
        let removed = self
            .sessions
            .lock()
            .ok()
            .and_then(|mut m| m.remove(session_id));
        if let Some(sess) = removed {
            terminate_process_group(sess.child_pid);
            sess.request_kill();
        }
    }

    pub async fn kill_and_wait(&self, session_id: &str) {
        let removed = self
            .sessions
            .lock()
            .ok()
            .and_then(|mut m| m.remove(session_id));
        if let Some(sess) = removed {
            terminate_process_group(sess.child_pid);
            sess.request_kill();
            sess.wait_done(KILL_WAIT_TIMEOUT).await;
        }
    }

    pub async fn kill_all_and_wait(&self) {
        let all: Vec<Arc<PtySession>> = self
            .sessions
            .lock()
            .ok()
            .map(|mut m| m.drain().map(|(_, v)| v).collect())
            .unwrap_or_default();
        if all.is_empty() {
            return;
        }
        for sess in &all {
            terminate_process_group(sess.child_pid);
            sess.request_kill();
        }
        let deadline = tokio::time::Instant::now() + KILL_WAIT_TIMEOUT;
        for sess in all {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                break;
            }
            sess.wait_done(remaining).await;
        }
    }
}

fn ingest_pty_chunk(
    session: &PtySession,
    chunk: &[u8],
    pending_replies: &mut Vec<u8>,
) {
    if let Ok(mut g) = session.inner.lock() {
        g.feed_pty_bytes(chunk);
        g.output_seq = g.output_seq.wrapping_add(1);
        g.drain_replies(pending_replies);

        // Fan out raw bytes to all attached clients (marking overflowed clients for resync
        // instead of dropping them with a false exit).
        if !g.clients.is_empty() {
            let mut i = 0;
            while i < g.clients.len() {
                if g.clients[i].1.push_chunk(chunk) {
                    i += 1;
                } else {
                    g.clients.swap_remove(i);
                }
            }
        }
    }
}

async fn run_pty_reader(
    mgr: Arc<PtyManager>,
    session: Arc<PtySession>,
    mut child: tokio::process::Child,
) {
    let mut buf = vec![0u8; 32 * 1024];
    let mut killed = false;
    let mut reaped_exit_code: Option<Option<i32>> = None;

    loop {
        enum ReaderWake<'a> {
            Killed,
            ChildExited(io::Result<std::process::ExitStatus>),
            Readable(io::Result<tokio::io::unix::AsyncFdReadyGuard<'a, OwnedFd>>),
        }

        let wake = tokio::select! {
            biased;
            _ = session.kill_notify.notified() => ReaderWake::Killed,
            res = session.master.readable() => ReaderWake::Readable(res),
            status = child.wait() => ReaderWake::ChildExited(status),
        };

        let mut guard = match wake {
            ReaderWake::Killed => {
                killed = true;
                break;
            }
            ReaderWake::ChildExited(status) => {
                reaped_exit_code = Some(status.ok().and_then(|s| s.code()));
                // Short bounded drain so trailing bytes printed right before exit are delivered
                // without hanging forever if a grandchild holds the slave fd open.
                let drain_deadline = tokio::time::Instant::now() + EXIT_DRAIN_WINDOW;
                let fd = session.master.as_raw_fd();
                let mut dummy_replies = Vec::new();
                let mut total_drained = 0usize;
                'drain: while tokio::time::Instant::now() < drain_deadline
                    && total_drained < READER_MAX_BYTES_PER_TICK * 4
                {
                    let Ok(Ok(mut g)) =
                        tokio::time::timeout_at(drain_deadline, session.master.readable()).await
                    else {
                        break 'drain;
                    };
                    let n = unsafe { libc::read(fd, buf.as_mut_ptr().cast(), buf.len()) };
                    if n > 0 {
                        let len = n as usize;
                        total_drained += len;
                        ingest_pty_chunk(&session, &buf[..len], &mut dummy_replies);
                        continue;
                    }
                    if n == 0 {
                        break 'drain;
                    }
                    let err = io::Error::last_os_error();
                    match err.kind() {
                        io::ErrorKind::Interrupted => continue,
                        io::ErrorKind::WouldBlock => {
                            g.clear_ready();
                        }
                        _ => break 'drain,
                    }
                }
                break;
            }
            ReaderWake::Readable(Ok(g)) => g,
            ReaderWake::Readable(Err(_)) => break,
        };

        let mut eof = false;
        let mut emitted = false;
        let mut reads = 0usize;
        let mut bytes_this_tick = 0usize;
        let mut headless_replies: Vec<u8> = Vec::new();
        let fd = session.master.as_raw_fd();

        while reads < READER_MAX_READS_PER_TICK && bytes_this_tick < READER_MAX_BYTES_PER_TICK {
            let n = unsafe { libc::read(fd, buf.as_mut_ptr().cast(), buf.len()) };
            if n > 0 {
                let len = n as usize;
                reads += 1;
                bytes_this_tick += len;
                emitted = true;
                ingest_pty_chunk(&session, &buf[..len], &mut headless_replies);
            } else if n == 0 {
                eof = true;
                break;
            } else {
                let err = io::Error::last_os_error();
                match err.kind() {
                    io::ErrorKind::WouldBlock => {
                        guard.clear_ready();
                        break;
                    }
                    io::ErrorKind::Interrupted => continue,
                    _ => {
                        // On Linux, EIO on master_fd means all slave fds closed.
                        eof = true;
                        break;
                    }
                }
            }
        }
        drop(guard);

        if !headless_replies.is_empty() {
            let _ = tokio::time::timeout(
                Duration::from_millis(100),
                session.write_all(&headless_replies),
            )
            .await;
        }

        if emitted {
            mgr.mark_dirty(&session.session_id);
        }

        if eof {
            break;
        }

        // Yield cooperatively on single-threaded Tokio so attach stream tasks drain promptly.
        if emitted {
            tokio::task::yield_now().await;
        }
    }

    // Reap child process cleanly (force-killing process group if requested or stuck).
    if killed {
        terminate_process_group(session.child_pid);
    }
    let exit_code = if let Some(code) = reaped_exit_code {
        code
    } else {
        match tokio::time::timeout(Duration::from_millis(350), child.wait()).await {
            Ok(Ok(status)) => status.code(),
            _ => {
                if session.child_pid > 0 {
                    unsafe {
                        libc::kill(-session.child_pid, libc::SIGKILL);
                    }
                }
                let _ = child.kill().await;
                child.wait().await.ok().and_then(|s| s.code())
            }
        }
    };

    let final_plain = if let Ok(mut g) = session.inner.lock() {
        g.exited = true;
        g.exit_code = exit_code;
        for (_, ch) in g.clients.drain(..) {
            ch.close();
        }
        grid_visible_plain(g.term.grid())
    } else {
        String::new()
    };

    // Only remove our exact session instance from the map (protects against restart races).
    if let Ok(mut map) = mgr.sessions.lock() {
        let matches = map
            .get(&session.session_id)
            .is_some_and(|cur| Arc::ptr_eq(cur, &session));
        if matches {
            map.remove(&session.session_id);
        }
    }

    let _ = session.done_tx.send(true);
    let _ = mgr.exited_tx.send(PtyExit {
        session_id: session.session_id.clone(),
        final_plain,
    });
}

fn terminate_process_group(pgid: libc::pid_t) {
    if pgid > 0 {
        unsafe {
            libc::kill(-pgid, libc::SIGHUP);
            libc::kill(-pgid, libc::SIGTERM);
        }
    }
}

#[cfg(target_os = "linux")]
fn read_proc_comm(pid: libc::pid_t) -> Option<String> {
    let raw = std::fs::read_to_string(format!("/proc/{pid}/comm")).ok()?;
    let trimmed = raw.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

#[cfg(target_os = "macos")]
fn read_proc_comm(pid: libc::pid_t) -> Option<String> {
    unsafe extern "C" {
        fn proc_name(pid: libc::c_int, buffer: *mut libc::c_void, buffersize: u32) -> libc::c_int;
    }
    let mut buf = [0u8; 256];
    let n = unsafe { proc_name(pid, buf.as_mut_ptr().cast(), buf.len() as u32) };
    if n <= 0 {
        return None;
    }
    let len = (n as usize).min(buf.len());
    let name = std::str::from_utf8(&buf[..len])
        .ok()?
        .trim_end_matches('\0')
        .trim();
    (!name.is_empty()).then(|| name.to_owned())
}

#[cfg(target_os = "linux")]
fn read_proc_pgrp(pid: libc::pid_t) -> Option<libc::pid_t> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    // Fields after `)` are: state(0) ppid(1) pgrp(2) ...
    let after_comm = stat.rsplit_once(')')?.1;
    let mut fields = after_comm.split_whitespace();
    let _state = fields.next()?;
    let _ppid = fields.next()?;
    fields.next()?.parse::<libc::pid_t>().ok()
}

#[cfg(target_os = "linux")]
fn find_child_comm_in_pgrp(parent_pid: libc::pid_t, target_pgid: libc::pid_t) -> Option<String> {
    let raw = std::fs::read_to_string(format!("/proc/{parent_pid}/task/{parent_pid}/children")).ok()?;
    for tok in raw.split_whitespace() {
        let Ok(pid) = tok.parse::<libc::pid_t>() else {
            continue;
        };
        if read_proc_pgrp(pid) == Some(target_pgid)
            && let Some(comm) = read_proc_comm(pid)
        {
            return Some(comm);
        }
    }
    None
}

#[cfg(target_os = "macos")]
fn find_child_comm_in_pgrp(parent_pid: libc::pid_t, target_pgid: libc::pid_t) -> Option<String> {
    unsafe extern "C" {
        fn proc_listchildpids(
            ppid: libc::pid_t,
            buffer: *mut libc::c_void,
            buffersize: libc::c_int,
        ) -> libc::c_int;
    }
    let mut pids = [0 as libc::pid_t; 128];
    let bytes = unsafe {
        proc_listchildpids(
            parent_pid,
            pids.as_mut_ptr().cast(),
            std::mem::size_of_val(&pids) as libc::c_int,
        )
    };
    if bytes <= 0 {
        return None;
    }
    let count = (bytes as usize / std::mem::size_of::<libc::pid_t>()).min(pids.len());
    for &pid in &pids[..count] {
        if pid > 0 && unsafe { libc::getpgid(pid) } == target_pgid
            && let Some(comm) = read_proc_comm(pid)
        {
            return Some(comm);
        }
    }
    None
}

/// Allocates a POSIX PTY pair (`master`, `slave`) with `O_CLOEXEC` and initial window size.
fn open_pty(cols: u16, rows: u16, xpixel: u16, ypixel: u16) -> io::Result<(OwnedFd, OwnedFd)> {
    let master_raw = unsafe { libc::posix_openpt(libc::O_RDWR | libc::O_NOCTTY | libc::O_CLOEXEC) };
    if master_raw < 0 {
        return Err(io::Error::last_os_error());
    }
    let master = unsafe { OwnedFd::from_raw_fd(master_raw) };

    if unsafe { libc::grantpt(master.as_raw_fd()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    if unsafe { libc::unlockpt(master.as_raw_fd()) } != 0 {
        return Err(io::Error::last_os_error());
    }

    #[cfg(target_os = "linux")]
    let slave_raw = {
        let mut name_buf = [0 as libc::c_char; 256];
        let rc = unsafe { libc::ptsname_r(master.as_raw_fd(), name_buf.as_mut_ptr(), name_buf.len()) };
        if rc != 0 {
            return Err(io::Error::from_raw_os_error(rc));
        }
        unsafe {
            let cstr = CStr::from_ptr(name_buf.as_ptr());
            libc::open(cstr.as_ptr(), libc::O_RDWR | libc::O_NOCTTY | libc::O_CLOEXEC)
        }
    };
    #[cfg(not(target_os = "linux"))]
    let slave_raw = {
        static PTSNAME_LOCK: Mutex<()> = Mutex::new(());
        let _guard = PTSNAME_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let ptr = unsafe { libc::ptsname(master.as_raw_fd()) };
        if ptr.is_null() {
            return Err(io::Error::last_os_error());
        }
        let path = unsafe { CStr::from_ptr(ptr) }.to_owned();
        drop(_guard);
        unsafe { libc::open(path.as_ptr(), libc::O_RDWR | libc::O_NOCTTY | libc::O_CLOEXEC) }
    };
    if slave_raw < 0 {
        return Err(io::Error::last_os_error());
    }
    let slave = unsafe { OwnedFd::from_raw_fd(slave_raw) };

    let ws = libc::winsize {
        ws_row: rows,
        ws_col: cols,
        ws_xpixel: xpixel,
        ws_ypixel: ypixel,
    };
    unsafe {
        libc::ioctl(master.as_raw_fd(), libc::TIOCSWINSZ, &ws);
    }

    Ok((master, slave))
}

const SGR_FLAGS_MASK: Flags = Flags::BOLD
    .union(Flags::DIM)
    .union(Flags::ITALIC)
    .union(Flags::ALL_UNDERLINES)
    .union(Flags::INVERSE)
    .union(Flags::HIDDEN)
    .union(Flags::STRIKEOUT);

fn named_color_ansi_idx(nc: NamedColor) -> Option<u8> {
    match nc {
        NamedColor::Black => Some(0),
        NamedColor::Red => Some(1),
        NamedColor::Green => Some(2),
        NamedColor::Yellow => Some(3),
        NamedColor::Blue => Some(4),
        NamedColor::Magenta => Some(5),
        NamedColor::Cyan => Some(6),
        NamedColor::White => Some(7),
        NamedColor::BrightBlack => Some(8),
        NamedColor::BrightRed => Some(9),
        NamedColor::BrightGreen => Some(10),
        NamedColor::BrightYellow => Some(11),
        NamedColor::BrightBlue => Some(12),
        NamedColor::BrightMagenta => Some(13),
        NamedColor::BrightCyan => Some(14),
        NamedColor::BrightWhite => Some(15),
        _ => None,
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct CellSgr {
    fg: Color,
    bg: Color,
    underline_color: Option<Color>,
    flags: Flags,
}

impl Default for CellSgr {
    fn default() -> Self {
        Self {
            fg: Color::Named(NamedColor::Foreground),
            bg: Color::Named(NamedColor::Background),
            underline_color: None,
            flags: Flags::empty(),
        }
    }
}

impl CellSgr {
    fn from_cell(cell: &Cell) -> Self {
        Self {
            fg: cell.fg,
            bg: cell.bg,
            underline_color: cell.underline_color(),
            flags: cell.flags & SGR_FLAGS_MASK,
        }
    }

    fn is_default(&self) -> bool {
        *self == Self::default()
    }

    fn write_sgr(&self, out: &mut String) {
        out.push_str("\x1b[0");
        if self.flags.contains(Flags::BOLD) {
            out.push_str(";1");
        }
        if self.flags.contains(Flags::DIM) {
            out.push_str(";2");
        }
        if self.flags.contains(Flags::ITALIC) {
            out.push_str(";3");
        }
        if self.flags.contains(Flags::DOUBLE_UNDERLINE) {
            out.push_str(";4:2");
        } else if self.flags.contains(Flags::UNDERCURL) {
            out.push_str(";4:3");
        } else if self.flags.contains(Flags::DOTTED_UNDERLINE) {
            out.push_str(";4:4");
        } else if self.flags.contains(Flags::DASHED_UNDERLINE) {
            out.push_str(";4:5");
        } else if self.flags.contains(Flags::UNDERLINE) {
            out.push_str(";4");
        }
        if self.flags.contains(Flags::INVERSE) {
            out.push_str(";7");
        }
        if self.flags.contains(Flags::HIDDEN) {
            out.push_str(";8");
        }
        if self.flags.contains(Flags::STRIKEOUT) {
            out.push_str(";9");
        }
        match self.fg {
            Color::Named(nc) => {
                if let Some(i) = named_color_ansi_idx(nc) {
                    if i < 8 {
                        let _ = write!(out, ";{}", 30 + i);
                    } else {
                        let _ = write!(out, ";{}", 90 + (i - 8));
                    }
                }
            }
            Color::Indexed(i) => {
                let _ = write!(out, ";38;5;{i}");
            }
            Color::Spec(Rgb { r, g, b }) => {
                let _ = write!(out, ";38;2;{r};{g};{b}");
            }
        }
        match self.bg {
            Color::Named(nc) => {
                if let Some(i) = named_color_ansi_idx(nc) {
                    if i < 8 {
                        let _ = write!(out, ";{}", 40 + i);
                    } else {
                        let _ = write!(out, ";{}", 100 + (i - 8));
                    }
                }
            }
            Color::Indexed(i) => {
                let _ = write!(out, ";48;5;{i}");
            }
            Color::Spec(Rgb { r, g, b }) => {
                let _ = write!(out, ";48;2;{r};{g};{b}");
            }
        }
        if let Some(ul) = self.underline_color {
            match ul {
                Color::Named(nc) => {
                    if let Some(i) = named_color_ansi_idx(nc) {
                        let _ = write!(out, ";58;5;{i}");
                    }
                }
                Color::Indexed(i) => {
                    let _ = write!(out, ";58;5;{i}");
                }
                Color::Spec(Rgb { r, g, b }) => {
                    let _ = write!(out, ";58;2;{r};{g};{b}");
                }
            }
        }
        out.push('m');
    }
}

fn cell_display_char(c: char) -> char {
    if c == '\t' || c == '\0' { ' ' } else { c }
}

fn write_hyperlink_open(out: &mut String, link: &Hyperlink) {
    let id = link.id();
    let uri = link.uri();
    if id.is_empty() {
        let _ = write!(out, "\x1b]8;;{uri}\x1b\\");
    } else {
        let _ = write!(out, "\x1b]8;id={id};{uri}\x1b\\");
    }
}

fn write_hyperlink_close(out: &mut String) {
    out.push_str("\x1b]8;;\x1b\\");
}

fn row_has_visible_content(row: &Row<Cell>, cols: usize) -> bool {
    let limit = cols.min(row.len());
    for col in 0..limit {
        let cell = &row[Column(col)];
        if cell
            .flags
            .intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER)
        {
            continue;
        }
        let ch = cell_display_char(cell.c);
        let has_zw = cell.zerowidth().is_some_and(|zw| !zw.is_empty());
        if ch != ' '
            || has_zw
            || !CellSgr::from_cell(cell).is_default()
            || cell.hyperlink().is_some()
        {
            return true;
        }
    }
    false
}

fn row_wraps_into_next(row: &Row<Cell>, next_row: &Row<Cell>, cols: usize) -> bool {
    if cols == 0 || row.len() < cols || next_row.len() == 0 {
        return false;
    }
    let last_flags = row[Column(cols - 1)].flags;
    if !last_flags.contains(Flags::WRAPLINE) {
        return false;
    }
    if last_flags.contains(Flags::LEADING_WIDE_CHAR_SPACER) {
        return next_row[Column(0)].flags.contains(Flags::WIDE_CHAR);
    }
    true
}

/// Emits a single `Grid<Cell>` row using pure sequential SGR/OSC 8 codes + text with ZERO cursor
/// positioning (`CUP`/`CHA`/`CUF`). When `flush_trailing_spaces` is true (for `Flags::WRAPLINE`
/// rows), trailing default spaces are emitted so the cursor reaches the right margin and wraps
/// naturally onto the continuation row.
fn write_grid_row_sgr(
    out: &mut String,
    row: &Row<Cell>,
    cols: usize,
    flush_trailing_spaces: bool,
) {
    let limit = cols.min(row.len());
    let mut cur = CellSgr::default();
    let mut cur_link: Option<Hyperlink> = None;
    let mut pending_spaces = 0usize;

    for col in 0..limit {
        let cell = &row[Column(col)];
        if cell
            .flags
            .intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER)
        {
            continue;
        }
        let ch = cell_display_char(cell.c);
        let has_zw = cell.zerowidth().is_some_and(|zw| !zw.is_empty());
        let sgr = CellSgr::from_cell(cell);
        let link = cell.hyperlink();
        if ch == ' ' && !has_zw && sgr.is_default() && link.is_none() {
            pending_spaces += 1;
            continue;
        }
        if pending_spaces > 0 {
            if cur_link.is_some() {
                write_hyperlink_close(out);
                cur_link = None;
            }
            if !cur.is_default() {
                out.push_str("\x1b[0m");
                cur = CellSgr::default();
            }
            for _ in 0..pending_spaces {
                out.push(' ');
            }
            pending_spaces = 0;
        }
        if link != cur_link {
            if cur_link.is_some() {
                write_hyperlink_close(out);
            }
            if let Some(ref next_link) = link {
                write_hyperlink_open(out, next_link);
            }
            cur_link = link;
        }
        if sgr != cur {
            sgr.write_sgr(out);
            cur = sgr;
        }
        out.push(ch);
        if let Some(zw) = cell.zerowidth() {
            for &c in zw {
                out.push(c);
            }
        }
    }

    if flush_trailing_spaces && pending_spaces > 0 {
        if cur_link.is_some() {
            write_hyperlink_close(out);
            cur_link = None;
        }
        if !cur.is_default() {
            out.push_str("\x1b[0m");
            cur = CellSgr::default();
        }
        for _ in 0..pending_spaces {
            out.push(' ');
        }
    }

    if cur_link.is_some() {
        write_hyperlink_close(out);
    }
    if !cur.is_default() {
        out.push_str("\x1b[0m");
    }
}

fn write_viewport_replay(out: &mut String, grid: &Grid<Cell>) {
    let rows = grid.screen_lines();
    let cols = grid.columns();
    let mut prev_wrapped = false;
    for r in 0..rows {
        let row = &grid[Line(r as i32)];
        let has_content = row_has_visible_content(row, cols);
        let wraps_next =
            r + 1 < rows && row_wraps_into_next(row, &grid[Line((r + 1) as i32)], cols);
        if prev_wrapped {
            if has_content || wraps_next {
                write_grid_row_sgr(out, row, cols, wraps_next);
            } else {
                out.push(' ');
            }
        } else if has_content || wraps_next {
            let _ = write!(out, "\x1b[{};1H", r + 1);
            write_grid_row_sgr(out, row, cols, wraps_next);
        }
        prev_wrapped = wraps_next;
    }
}

fn write_grid_with_scrollback_replay(out: &mut String, grid: &Grid<Cell>) {
    let rows = grid.screen_lines();
    let cols = grid.columns();
    if rows == 0 {
        return;
    }
    let sb = grid.history_size().min(REPLAY_MAX_SCROLLBACK);

    if sb > 0 {
        // Stream scrollback + viewport rows continuously so every `Flags::WRAPLINE` boundary
        // (inside scrollback, across scrollback -> viewport, and inside viewport) wraps naturally.
        let first_line = -(sb as i32);
        let last_line = (rows as i32) - 1;
        let mut prev_wrapped = false;
        for line_idx in first_line..=last_line {
            let row = &grid[Line(line_idx)];
            let wraps_next = line_idx < last_line
                && row_wraps_into_next(row, &grid[Line(line_idx + 1)], cols);
            if prev_wrapped && !wraps_next && !row_has_visible_content(row, cols) {
                out.push(' ');
            } else {
                write_grid_row_sgr(out, row, cols, wraps_next);
            }
            if line_idx < last_line && !wraps_next {
                out.push_str("\r\n");
            }
            prev_wrapped = wraps_next;
        }
        out.push_str("\x1b[0m");
    } else {
        write_viewport_replay(out, grid);
    }
}

/// Builds a self-contained ANSI byte stream that reconstructs scrollback + visible screen +
/// cursor + terminal input modes (alt-screen, mouse, bracketed paste, focus, keypad, wrap, IRM)
/// on a fresh client. When the alternate screen is active, swaps to the inactive primary grid via
/// `Term::swap_alt()` to replay main screen + scrollback BEFORE `\x1b[?1049h` so exiting the
/// alt-screen app restores the main screen cleanly.
fn build_attach_replay<T>(term: &mut Term<T>) -> Vec<u8> {
    let mut out = String::with_capacity(8192);
    let in_alt = term.mode().contains(TermMode::ALT_SCREEN);

    if in_alt {
        // Save the alt grid before swapping because the return `swap_alt()` resets the alt buffer.
        let saved_alt_grid = term.grid().clone();
        term.swap_alt();
        write_grid_with_scrollback_replay(&mut out, term.grid());
        let main_cursor = term.grid().cursor.point;
        let _ = write!(
            out,
            "\x1b[{};{}H",
            main_cursor.line.0 + 1,
            main_cursor.column.0 + 1
        );
        term.swap_alt();
        *term.grid_mut() = saved_alt_grid;

        out.push_str("\x1b[?1049h\x1b[H\x1b[2J");
        write_viewport_replay(&mut out, term.grid());
    } else {
        write_grid_with_scrollback_replay(&mut out, term.grid());
    }

    // Restore active cursor template SGR & hyperlink if non-default.
    let template_sgr = CellSgr::from_cell(&term.grid().cursor.template);
    if !template_sgr.is_default() {
        template_sgr.write_sgr(&mut out);
    }
    if let Some(link) = term.grid().cursor.template.hyperlink() {
        write_hyperlink_open(&mut out, &link);
    }

    // Restore active cursor position (1-based).
    let cursor = term.grid().cursor.point;
    let _ = write!(out, "\x1b[{};{}H", cursor.line.0 + 1, cursor.column.0 + 1);

    // Restore cursor shape/blink (DECSCUSR) when non-default.
    let style = term.cursor_style();
    let decscusr = match (style.shape, style.blinking) {
        (CursorShape::Block, true) => 1,
        (CursorShape::Block, false) => 2,
        (CursorShape::Underline, true) => 3,
        (CursorShape::Underline, false) => 4,
        (CursorShape::Beam, true) => 5,
        (CursorShape::Beam, false) => 6,
        _ => 0,
    };
    if decscusr != 0 && decscusr != 2 {
        let _ = write!(out, "\x1b[{decscusr} q");
    }

    // Restore terminal modes last so insert/no-wrap modes do not affect replay writes.
    let mode = *term.mode();
    if !mode.contains(TermMode::SHOW_CURSOR) {
        out.push_str("\x1b[?25l");
    }
    if mode.contains(TermMode::APP_CURSOR) {
        out.push_str("\x1b[?1h");
    }
    if mode.contains(TermMode::APP_KEYPAD) {
        out.push_str("\x1b=");
    }
    if mode.contains(TermMode::BRACKETED_PASTE) {
        out.push_str("\x1b[?2004h");
    }
    if mode.contains(TermMode::FOCUS_IN_OUT) {
        out.push_str("\x1b[?1004h");
    }
    if !mode.contains(TermMode::LINE_WRAP) {
        out.push_str("\x1b[?7l");
    }
    if mode.contains(TermMode::INSERT) {
        out.push_str("\x1b[4h");
    }
    if mode.contains(TermMode::LINE_FEED_NEW_LINE) {
        out.push_str("\x1b[20h");
    }
    if mode.contains(TermMode::MOUSE_REPORT_CLICK) {
        out.push_str("\x1b[?1000h");
    } else if mode.contains(TermMode::MOUSE_DRAG) {
        out.push_str("\x1b[?1002h");
    } else if mode.contains(TermMode::MOUSE_MOTION) {
        out.push_str("\x1b[?1003h");
    }
    if mode.contains(TermMode::SGR_MOUSE) {
        out.push_str("\x1b[?1006h");
    } else if mode.contains(TermMode::UTF8_MOUSE) {
        out.push_str("\x1b[?1005h");
    }
    let mut kitty_flags: u8 = 0;
    if mode.contains(TermMode::DISAMBIGUATE_ESC_CODES) {
        kitty_flags |= 1;
    }
    if mode.contains(TermMode::REPORT_EVENT_TYPES) {
        kitty_flags |= 2;
    }
    if mode.contains(TermMode::REPORT_ALTERNATE_KEYS) {
        kitty_flags |= 4;
    }
    if mode.contains(TermMode::REPORT_ALL_KEYS_AS_ESC) {
        kitty_flags |= 8;
    }
    if mode.contains(TermMode::REPORT_ASSOCIATED_TEXT) {
        kitty_flags |= 16;
    }
    if kitty_flags != 0 {
        let _ = write!(out, "\x1b[>{kitty_flags}u");
    }

    out.into_bytes()
}

fn row_to_plain(row: &Row<Cell>, cols: usize) -> String {
    let limit = cols.min(row.len());
    let mut s = String::new();
    for col in 0..limit {
        let cell = &row[Column(col)];
        if cell
            .flags
            .intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER)
        {
            continue;
        }
        s.push(cell_display_char(cell.c));
        if let Some(zw) = cell.zerowidth() {
            for &c in zw {
                s.push(c);
            }
        }
    }
    let trimmed_len = s.trim_end_matches(' ').len();
    s.truncate(trimmed_len);
    s
}

/// Appends a row's text to `out` (trailing spaces trimmed when `trim`) and records distinct
/// OSC 8 hyperlink targets in `links`.
fn append_row_text(out: &mut String, links: &mut Vec<String>, row: &Row<Cell>, cols: usize, trim: bool) {
    let start = out.len();
    for col in 0..cols.min(row.len()) {
        let cell = &row[Column(col)];
        if cell
            .flags
            .intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER)
        {
            continue;
        }
        out.push(cell_display_char(cell.c));
        if let Some(zw) = cell.zerowidth() {
            out.extend(zw.iter());
        }
        if let Some(link) = cell.hyperlink()
            && !links.iter().any(|l| l == link.uri())
        {
            links.push(link.uri().to_owned());
        }
    }
    if trim {
        let keep = out[start..].trim_end_matches(' ').len();
        out.truncate(start + keep);
    }
}

/// Logical lines from row `-back` (moved up to the start of a wrapped line) to the bottom of
/// the screen, keeping those `keep` accepts. `history` bounds how far up rows exist.
fn grid_logical_lines(
    grid: &Grid<Cell>,
    history: usize,
    back: usize,
    keep: fn(&str) -> bool,
) -> Vec<String> {
    let rows = grid.screen_lines() as i32;
    let cols = grid.columns();
    if rows == 0 || cols == 0 {
        return Vec::new();
    }
    let top = -(history.min(i32::MAX as usize) as i32);
    let mut start = -(back.min(history) as i32);
    let mut walked = 0;
    while start > top
        && walked < MEDIA_MAX_WRAP_BACKTRACK
        && row_wraps_into_next(&grid[Line(start - 1)], &grid[Line(start)], cols)
    {
        start -= 1;
        walked += 1;
    }
    let mut out = Vec::new();
    let mut text = String::new();
    let mut links: Vec<String> = Vec::new();
    for idx in start..rows {
        let row = &grid[Line(idx)];
        let wraps = idx + 1 < rows && row_wraps_into_next(row, &grid[Line(idx + 1)], cols);
        append_row_text(&mut text, &mut links, row, cols, !wraps);
        if wraps {
            continue;
        }
        for link in links.drain(..) {
            text.push(' ');
            text.push_str(&link);
        }
        if keep(&text) {
            out.push(std::mem::take(&mut text));
        } else {
            text.clear();
        }
    }
    out
}

fn grid_visible_plain(grid: &Grid<Cell>) -> String {
    let rows = grid.screen_lines();
    let cols = grid.columns();
    let mut lines: Vec<String> = Vec::with_capacity(rows);
    for r in 0..rows {
        lines.push(row_to_plain(&grid[Line(r as i32)], cols));
    }
    while lines.last().is_some_and(|l| l.is_empty()) {
        lines.pop();
    }
    lines.join("\n")
}

/// Captures up to `lines` most recent lines (visible + scrollback) as plain text or ANSI.
/// Trims trailing empty viewport rows BEFORE slicing the last `lines` lines so `read_pane`
/// never returns blank viewport padding.
fn capture_screen_lines<T>(term: &Term<T>, lines: usize, ansi: bool) -> String {
    let grid = term.grid();
    let rows = grid.screen_lines();
    let cols = grid.columns();
    if rows == 0 || cols == 0 || lines == 0 {
        return String::new();
    }

    let history = if term.mode().contains(TermMode::ALT_SCREEN) {
        0
    } else {
        grid.history_size()
    };
    let start_line = -(history as i32);
    let end_line = (rows as i32) - 1;

    let mut last_non_empty: Option<i32> = None;
    for line_idx in (start_line..=end_line).rev() {
        let row = &grid[Line(line_idx)];
        let has_content = if ansi {
            row_has_visible_content(row, cols)
        } else {
            !row_to_plain(row, cols).trim().is_empty()
        };
        if has_content {
            last_non_empty = Some(line_idx);
            break;
        }
    }

    let Some(last_line) = last_non_empty else {
        return String::new();
    };
    let take_i32 = i32::try_from(lines).unwrap_or(i32::MAX);
    let first_line = last_line.saturating_sub(take_i32.saturating_sub(1)).max(start_line);

    let count = (last_line - first_line + 1) as usize;
    let mut out_lines: Vec<String> = Vec::with_capacity(count);
    for line_idx in first_line..=last_line {
        let row = &grid[Line(line_idx)];
        if ansi {
            let mut buf = String::new();
            write_grid_row_sgr(&mut buf, row, cols, false);
            out_lines.push(buf);
        } else {
            out_lines.push(row_to_plain(row, cols));
        }
    }
    out_lines.join("\n")
}

/// Encodes tmux-compatible key names (`C-c`, `Enter`, `Up`, `Escape`, `M-x`, or literal text)
/// into raw terminal byte sequences.
pub fn encode_named_key(out: &mut Vec<u8>, key: &str, app_cursor: bool) {
    match key {
        "Enter" | "Return" | "CR" | "C-m" => out.push(b'\r'),
        "Escape" | "Esc" | "C-[" => out.push(0x1b),
        "Tab" | "C-i" => out.push(b'\t'),
        "BTab" | "S-Tab" => out.extend_from_slice(b"\x1b[Z"),
        "BSpace" | "Backspace" => out.push(0x7f),
        "Space" => out.push(b' '),
        "Up" => out.extend_from_slice(if app_cursor { b"\x1bOA" } else { b"\x1b[A" }),
        "Down" => out.extend_from_slice(if app_cursor { b"\x1bOB" } else { b"\x1b[B" }),
        "Right" => out.extend_from_slice(if app_cursor { b"\x1bOC" } else { b"\x1b[C" }),
        "Left" => out.extend_from_slice(if app_cursor { b"\x1bOD" } else { b"\x1b[D" }),
        "Home" => out.extend_from_slice(if app_cursor { b"\x1bOH" } else { b"\x1b[H" }),
        "End" => out.extend_from_slice(if app_cursor { b"\x1bOF" } else { b"\x1b[F" }),
        "IC" | "Insert" => out.extend_from_slice(b"\x1b[2~"),
        "DC" | "Delete" => out.extend_from_slice(b"\x1b[3~"),
        "PPage" | "PageUp" => out.extend_from_slice(b"\x1b[5~"),
        "NPage" | "PageDown" => out.extend_from_slice(b"\x1b[6~"),
        "F1" => out.extend_from_slice(b"\x1bOP"),
        "F2" => out.extend_from_slice(b"\x1bOQ"),
        "F3" => out.extend_from_slice(b"\x1bOR"),
        "F4" => out.extend_from_slice(b"\x1bOS"),
        "F5" => out.extend_from_slice(b"\x1b[15~"),
        "F6" => out.extend_from_slice(b"\x1b[17~"),
        "F7" => out.extend_from_slice(b"\x1b[18~"),
        "F8" => out.extend_from_slice(b"\x1b[19~"),
        "F9" => out.extend_from_slice(b"\x1b[20~"),
        "F10" => out.extend_from_slice(b"\x1b[21~"),
        "F11" => out.extend_from_slice(b"\x1b[23~"),
        "F12" => out.extend_from_slice(b"\x1b[24~"),
        "C-Space" | "C-@" => out.push(0x00),
        "C-\\" => out.push(0x1c),
        "C-]" => out.push(0x1d),
        "C-^" => out.push(0x1e),
        "C-_" => out.push(0x1f),
        _ => {
            if let Some(rest) = key.strip_prefix("C-").or_else(|| key.strip_prefix('^'))
                && rest.len() == 1
            {
                let b = rest.as_bytes()[0].to_ascii_lowercase();
                if b.is_ascii_lowercase() {
                    out.push(b - b'a' + 1);
                    return;
                }
            }
            if let Some(rest) = key.strip_prefix("M-")
                && !rest.is_empty()
            {
                out.push(0x1b);
                out.extend_from_slice(rest.as_bytes());
                return;
            }
            out.extend_from_slice(key.as_bytes());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alacritty_terminal::event::VoidListener;

    fn make_void_term(cols: usize, rows: usize, history: usize) -> Term<VoidListener> {
        let dims = TermDimensions { cols, rows };
        Term::new(daemon_term_config(history), &dims, VoidListener)
    }

    #[test]
    fn attach_replay_reconstructs_scrollback_and_visible_screen() {
        let mut src = make_void_term(40, 5, 100);
        let mut src_proc: Processor<StdSyncHandler> = Processor::new();
        for i in 1..=12 {
            src_proc.advance(&mut src, format!("line-{i:02}\r\n").as_bytes());
        }
        src_proc.advance(&mut src, b"prompt> ");

        let replay = build_attach_replay(&mut src);

        let mut dst = make_void_term(40, 5, 100);
        let mut dst_proc: Processor<StdSyncHandler> = Processor::new();
        dst_proc.advance(&mut dst, &replay);

        assert_eq!(grid_visible_plain(dst.grid()), grid_visible_plain(src.grid()));
        assert_eq!(dst.grid().history_size(), src.grid().history_size());
        assert_eq!(dst.grid().cursor.point, src.grid().cursor.point);

        let sb = src.grid().history_size();
        for line_idx in -(sb as i32)..0 {
            assert_eq!(
                row_to_plain(&dst.grid()[Line(line_idx)], 40),
                row_to_plain(&src.grid()[Line(line_idx)], 40),
                "scrollback mismatch at line {line_idx}"
            );
        }
    }

    fn make_test_inner(cols: u16, rows: u16) -> PtyInner {
        let vt_replies = Arc::new(Mutex::new(Vec::new()));
        let headless_replies = Arc::new(Mutex::new(Vec::new()));
        let xpixel = cols * 8;
        let ypixel = rows * 16;
        let window_size = Arc::new(Mutex::new(compute_window_size(cols, rows, xpixel, ypixel)));
        let dims = TermDimensions {
            cols: cols as usize,
            rows: rows as usize,
        };
        let term = Term::new(
            daemon_term_config(100),
            &dims,
            DaemonListener {
                replies: Arc::clone(&vt_replies),
                headless_replies: Arc::clone(&headless_replies),
                window_size: Arc::clone(&window_size),
            },
        );
        PtyInner {
            term,
            processor: Processor::new(),
            vt_shim: VtStreamShim::new(),
            sync_active: false,
            in_band_resize: false,
            vt_replies,
            headless_replies,
            window_size,
            cols,
            rows,
            xpixel,
            ypixel,
            output_seq: 0,
            media_rows_hint: 0,
            exited: false,
            exit_code: None,
            clients: Vec::new(),
        }
    }

    #[test]
    fn attach_replay_preserves_alt_screen_main_screen_and_modes() {
        let mut inner = make_test_inner(40, 6);

        for i in 1..=9 {
            inner.feed_pty_bytes(
                format!("\x1b[38:2::200:100:50mmain-{i:02}\x1b[0m\r\n").as_bytes(),
            );
        }
        inner.feed_pty_bytes(b"main-prompt$ ");
        let expected_main_cursor = inner.term.grid().cursor.point;
        inner.feed_pty_bytes(
            b"\x1b[?1049h\x1b[?2004h\x1b[?1004h\x1b[?25l\x1b[5 q\x1b[2;3Halt-header",
        );
        assert!(inner.term.mode().contains(TermMode::ALT_SCREEN));
        assert!(inner.term.mode().contains(TermMode::BRACKETED_PASTE));
        assert!(inner.term.mode().contains(TermMode::FOCUS_IN_OUT));
        assert!(!inner.term.mode().contains(TermMode::SHOW_CURSOR));
        let alt_plain_before = grid_visible_plain(inner.term.grid());
        let alt_cursor_before = inner.term.grid().cursor.point;

        let replay = build_attach_replay(&mut inner.term);
        // Verify `build_attach_replay` did not clobber `inner.term`'s alt screen or cursor.
        assert!(inner.term.mode().contains(TermMode::ALT_SCREEN));
        assert_eq!(grid_visible_plain(inner.term.grid()), alt_plain_before);
        assert_eq!(inner.term.grid().cursor.point, alt_cursor_before);

        let mut dst = make_void_term(40, 6, 100);
        let mut dst_proc: Processor<StdSyncHandler> = Processor::new();
        // Simulate chunked streaming of replay (<= 64 KiB frames).
        for chunk in replay.chunks(64) {
            dst_proc.advance(&mut dst, chunk);
        }

        assert!(dst.mode().contains(TermMode::ALT_SCREEN));
        assert!(dst.mode().contains(TermMode::BRACKETED_PASTE));
        assert!(dst.mode().contains(TermMode::FOCUS_IN_OUT));
        assert!(!dst.mode().contains(TermMode::SHOW_CURSOR));
        assert_eq!(dst.cursor_style().shape, CursorShape::Beam);
        assert!(dst.cursor_style().blinking);
        assert_eq!(dst.grid().cursor.point, alt_cursor_before);
        assert_eq!(grid_visible_plain(dst.grid()), alt_plain_before);

        // Exiting alt screen on both src and dst must restore the main screen + scrollback + cursor!
        inner.feed_pty_bytes(b"\x1b[?1049l");
        dst_proc.advance(&mut dst, b"\x1b[?1049l");
        assert!(!dst.mode().contains(TermMode::ALT_SCREEN));
        assert_eq!(
            grid_visible_plain(dst.grid()),
            grid_visible_plain(inner.term.grid())
        );
        assert_eq!(dst.grid().history_size(), inner.term.grid().history_size());
        assert_eq!(dst.grid().cursor.point, expected_main_cursor);
        assert_eq!(dst.grid().cursor.point, inner.term.grid().cursor.point);
    }

    #[test]
    fn attach_replay_chunked_large_truecolor_scrollback() {
        let mut src = make_void_term(80, 10, 300);
        let mut src_proc: Processor<StdSyncHandler> = Processor::new();
        for i in 0..250 {
            let line = format!(
                "\x1b[38;2;{};{};{}m{:03} {}\x1b[0m\r\n",
                (i * 7) % 256,
                (i * 13) % 256,
                (i * 29) % 256,
                i,
                "X".repeat(60)
            );
            src_proc.advance(&mut src, line.as_bytes());
        }
        let replay = build_attach_replay(&mut src);
        // Verify chunking stays <= PTY_REPLAY_CHUNK_SIZE per frame and reconstructs accurately.
        let mut dst = make_void_term(80, 10, 300);
        let mut dst_proc: Processor<StdSyncHandler> = Processor::new();
        for chunk in replay.chunks(PTY_REPLAY_CHUNK_SIZE) {
            assert!(chunk.len() <= PTY_REPLAY_CHUNK_SIZE);
            dst_proc.advance(&mut dst, chunk);
        }
        assert_eq!(grid_visible_plain(dst.grid()), grid_visible_plain(src.grid()));
        assert_eq!(dst.grid().history_size(), src.grid().history_size());
    }

    #[test]
    fn named_key_encoding_covers_ctrl_arrows_and_literals() {
        let mut out = Vec::new();
        encode_named_key(&mut out, "C-c", false);
        encode_named_key(&mut out, "Enter", false);
        encode_named_key(&mut out, "Up", false);
        encode_named_key(&mut out, "Up", true);
        encode_named_key(&mut out, "M-x", false);
        encode_named_key(&mut out, "hello", false);
        assert_eq!(out, b"\x03\r\x1b[A\x1bOA\x1bxhello");
    }

    #[tokio::test]
    async fn pty_manager_spawns_captures_and_exits_cleanly() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mgr = PtyManager::new(tx);
        let sess = mgr
            .spawn("s1", "/tmp", "printf 'hello-velterm\\n'; sleep 0.15", &[])
            .unwrap();

        let mut captured = String::new();
        let cap_deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while tokio::time::Instant::now() < cap_deadline {
            if let Ok(text) = mgr.capture_pane("s1", 20, false)
                && text.contains("hello-velterm")
            {
                captured = text;
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(
            captured.contains("hello-velterm"),
            "expected live capture_pane to contain hello-velterm, got: {captured:?}"
        );

        let mut exit_plain = None;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        while tokio::time::Instant::now() < deadline {
            match tokio::time::timeout(Duration::from_millis(500), rx.recv()).await {
                Ok(Some(ev)) if ev.session_id == "s1" => {
                    exit_plain = Some(ev.final_plain);
                    break;
                }
                Ok(Some(_)) => continue,
                _ => break,
            }
        }
        let final_plain = exit_plain.expect("expected Exited event from short-lived PTY");
        assert!(final_plain.contains("hello-velterm"));
        assert!(sess.capture_pane(20, false).contains("hello-velterm"));
        assert!(!mgr.is_live("s1"));
    }

    #[test]
    fn media_lines_join_wraps_include_scrolled_rows_and_links_once() {
        let keep = crate::media::paths::line_may_reference_image;
        let mut inner = make_test_inner(20, 4);
        // A 33-char path soft-wraps over two 20-column rows.
        inner.feed_pty_bytes(b"saved /tmp/abcdefghij/klmnopq/shot.png\r\n");
        // Scroll it off the 4-row screen into scrollback.
        for i in 0..6 {
            inner.feed_pty_bytes(format!("line {i}\r\n").as_bytes());
        }
        let lines = inner.take_media_lines(keep);
        assert_eq!(lines, ["saved /tmp/abcdefghij/klmnopq/shot.png"]);

        // Nothing new printed: scrolled-off rows aren't looked at again.
        assert!(inner.take_media_lines(keep).is_empty());

        // On-screen text is offered every time (the media layer dedupes by file stamp).
        inner.feed_pty_bytes(b"see ./a.PNG\r\n");
        assert_eq!(inner.take_media_lines(keep), ["see ./a.PNG"]);
        assert_eq!(inner.take_media_lines(keep), ["see ./a.PNG"]);

        // OSC 8 hyperlink targets are appended to their line.
        inner.feed_pty_bytes(b"\x1b]8;;file:///tmp/l.png\x1b\\chart\x1b]8;;\x1b\\\r\n");
        let lines = inner.take_media_lines(keep);
        assert!(lines.contains(&"chart file:///tmp/l.png".to_owned()), "{lines:?}");

        // Text without image paths is never returned.
        let mut plain = make_test_inner(20, 4);
        plain.feed_pty_bytes(b"cargo build\r\nok.\r\n");
        assert!(plain.take_media_lines(keep).is_empty());
    }

    #[test]
    fn aborted_osc_followed_by_sync_csi_renders_subsequent_text_on_alacritty() {
        let mut inner = make_test_inner(40, 6);
        inner.feed_pty_bytes(b"\x1b]0;title \x1b[?2026h end\x07ok");
        assert!(inner.sync_active);
        let screen = grid_visible_plain(inner.term.grid());
        assert!(
            screen.contains("ok"),
            "alacritty parser stayed stuck in OSC string mode; screen={screen:?}"
        );
    }

    #[test]
    fn authoritative_decrqm_answers_tracked_and_unknown_modes() {
        let mut inner = make_test_inner(80, 24);
        inner.feed_pty_bytes(
            b"\x1b[?2026$p\x1b[?2048$p\x1b[?2027$p\x1b[?7$p\x1b[?25$p\x1b[?1004$p\x1b[4$p",
        );
        let mut out = Vec::new();
        inner.drain_replies(&mut out);
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "\x1b[?2026;2$y\x1b[?2048;2$y\x1b[?2027;0$y\x1b[?7;1$y\x1b[?25;1$y\x1b[?1004;2$y\x1b[4;2$y"
        );

        // Enable modes and re-query.
        inner.feed_pty_bytes(
            b"\x1b[?1h\x1b[?25l\x1b[?1049h\x1b[?1002h\x1b[?1006h\x1b[?1004h\x1b[?2004h\x1b[?2026h\x1b[?2048h\x1b[4h",
        );
        let mut ignored = Vec::new();
        inner.drain_replies(&mut ignored);
        assert_eq!(
            String::from_utf8(ignored).unwrap(),
            "\x1b[48;24;80;384;640t"
        );

        inner.feed_pty_bytes(
            b"\x1b[?1$p\x1b[?25$p\x1b[?1049$p\x1b[?1000$p\x1b[?1002$p\x1b[?1003$p\x1b[?1004$p\x1b[?1006$p\x1b[?2004$p\x1b[?2026$p\x1b[?2048$p\x1b[4$p",
        );
        let mut out2 = Vec::new();
        inner.drain_replies(&mut out2);
        assert_eq!(
            String::from_utf8(out2).unwrap(),
            "\x1b[?1;1$y\x1b[?25;2$y\x1b[?1049;1$y\x1b[?1000;2$y\x1b[?1002;1$y\x1b[?1003;2$y\x1b[?1004;1$y\x1b[?1006;1$y\x1b[?2004;1$y\x1b[?2026;1$y\x1b[?2048;1$y\x1b[4;1$y"
        );
    }

    #[test]
    fn xtgettcap_answers_known_capabilities_and_rejects_unknown() {
        let mut inner = make_test_inner(80, 24);
        // RGB (524742), Tc (5463), TN (544e), Co (436f), colors (636f6c6f7273), Sync (53796e63), nope (6e6f7065)
        inner.feed_pty_bytes(
            b"\x1bP+q524742;5463;544e;436f;636f6c6f7273;53796e63;6e6f7065\x1b\\",
        );
        let mut out = Vec::new();
        inner.drain_replies(&mut out);
        assert_eq!(
            String::from_utf8(out).unwrap(),
            concat!(
                "\x1bP1+r524742=31\x1b\\",
                "\x1bP1+r5463=31\x1b\\",
                "\x1bP1+r544e=787465726d2d323536636f6c6f72\x1b\\",
                "\x1bP1+r436f=323536\x1b\\",
                "\x1bP1+r636f6c6f7273=323536\x1b\\",
                "\x1bP1+r53796e63=31\x1b\\",
                "\x1bP0+r\x1b\\",
            )
        );
    }

    #[test]
    fn in_band_resize_notifies_on_enable_and_size_change_only() {
        let mut inner = make_test_inner(80, 24);
        assert!(inner.resize_inner(100, 30, 800, 480).is_none());

        inner.feed_pty_bytes(b"\x1b[?2048h");
        let mut out = Vec::new();
        inner.drain_replies(&mut out);
        assert_eq!(String::from_utf8(out).unwrap(), "\x1b[48;30;100;480;800t");

        // Same size -> no duplicate notification.
        assert!(inner.resize_inner(100, 30, 800, 480).is_none());
        // Changed size -> emits CSI 48 notification.
        assert_eq!(
            inner.resize_inner(120, 40, 960, 640).as_deref(),
            Some(b"\x1b[48;40;120;640;960t".as_slice())
        );

        // Disable ?2048l -> no further notifications.
        inner.feed_pty_bytes(b"\x1b[?2048l");
        assert!(inner.resize_inner(90, 25, 720, 400).is_none());
    }

    #[test]
    fn single_responder_always_answers_da1_dsr_xtversion_and_gates_osc11_to_headless() {
        let mut inner = make_test_inner(80, 24);
        // Simulate an attached UI client.
        inner.clients.push((1, ClientChannel::new(false)));
        inner.feed_pty_bytes(
            b"\x1b[c\x1b[>c\x1b[5n\x1b[6n\x1b[>q\x1b[>0q\x1b[18t\x1b[14t\x1b]11;?\x07",
        );

        let mut attached_out = Vec::new();
        inner.drain_replies(&mut attached_out);
        let attached_str = String::from_utf8(attached_out).unwrap();
        assert!(attached_str.contains("\x1b[?6c"), "DA1 missing: {attached_str:?}");
        assert!(attached_str.contains("\x1b[>0;"), "DA2 missing: {attached_str:?}");
        assert!(attached_str.contains("\x1b[0n"), "DSR 5n missing: {attached_str:?}");
        assert!(attached_str.contains("\x1b[1;1R"), "DSR 6n missing: {attached_str:?}");
        assert_eq!(
            attached_str.matches("\x1bP>|velterm 0.1.0\x1b\\").count(),
            2,
            "both CSI > q and CSI > 0 q must answer XTVERSION"
        );
        assert!(attached_str.contains("\x1b[8;24;80t"), "CSI 18 t missing: {attached_str:?}");
        assert!(
            !attached_str.contains("\x1b]11;"),
            "OSC 11 fallback must be suppressed while UI client is attached"
        );
        assert!(
            !attached_str.contains("\x1b[4;"),
            "CSI 14 t fallback must be suppressed while UI client is attached"
        );

        // Detach all clients -> OSC 10/11 and CSI 14 t headless fallbacks resume.
        inner.clients.clear();
        inner.feed_pty_bytes(b"\x1b]10;?\x07\x1b]11;?\x07\x1b[14t");
        let mut headless_out = Vec::new();
        inner.drain_replies(&mut headless_out);
        let headless_str = String::from_utf8(headless_out).unwrap();
        assert!(headless_str.contains("\x1b]10;rgb:e6e6/eded/f3f3"));
        assert!(headless_str.contains("\x1b]11;rgb:0d0d/1111/1717"));
        assert!(headless_str.contains("\x1b[4;384;640t"));
    }

    #[test]
    fn headless_fallbacks_ignore_mirror_clients() {
        let query = b"\x1b]10;?\x07\x1b]11;?\x07\x1b[14t\x1b[16t\x1b[c";
        let mut inner = make_test_inner(80, 24);

        // Only a mirror client attached: the daemon answers as if headless.
        inner.clients.push((1, ClientChannel::new(true)));
        inner.feed_pty_bytes(query);
        let mut out = Vec::new();
        inner.drain_replies(&mut out);
        let mirror_only = String::from_utf8(out).unwrap();
        assert!(mirror_only.contains("\x1b]10;rgb:e6e6/eded/f3f3"), "{mirror_only:?}");
        assert!(mirror_only.contains("\x1b]11;rgb:0d0d/1111/1717"), "{mirror_only:?}");
        assert!(mirror_only.contains("\x1b[4;384;640t"), "{mirror_only:?}");
        assert!(mirror_only.contains("\x1b[6;16;8t"), "{mirror_only:?}");
        assert!(mirror_only.contains("\x1b[?6c"), "{mirror_only:?}");

        // A normal client attached too: it answers, so the fallbacks stay silent.
        inner.clients.push((2, ClientChannel::new(false)));
        inner.feed_pty_bytes(query);
        let mut out = Vec::new();
        inner.drain_replies(&mut out);
        let with_ui = String::from_utf8(out).unwrap();
        assert!(!with_ui.contains("\x1b]1"), "{with_ui:?}");
        assert!(!with_ui.contains("\x1b[4;"), "{with_ui:?}");
        assert!(!with_ui.contains("\x1b[6;"), "{with_ui:?}");
        // Always-on replies are unaffected.
        assert!(with_ui.contains("\x1b[?6c"), "{with_ui:?}");
    }

    #[test]
    fn irm_insert_mode_shifts_existing_cells_right() {
        let mut inner = make_test_inner(20, 4);
        inner.feed_pty_bytes(b"abcd\x1b[2G\x1b[4hXY\x1b[4lZ");
        assert_eq!(row_to_plain(&inner.term.grid()[Line(0)], 20), "aXYZcd");
    }

    #[test]
    fn cht_and_cbt_tab_positioning() {
        let mut inner = make_test_inner(40, 4);
        // 'A' at col 0 (cursor -> 1), CHT 2 -> col 16, 'B' at col 16 (cursor -> 17),
        // CBT 2 (col 17 -> 16 -> 8) -> col 8, 'C' at col 8.
        inner.feed_pty_bytes(b"A\x1b[2IB\x1b[2ZC");
        let row = &inner.term.grid()[Line(0)];
        assert_eq!(row[Column(0)].c, 'A');
        assert_eq!(row[Column(8)].c, 'C');
        assert_eq!(row[Column(16)].c, 'B');
    }

    #[test]
    fn hpr_vpr_ind_nel_cursor_movement() {
        let mut inner = make_test_inner(40, 8);
        // 'A' at (0,0) -> cursor (0,1); HPR 3 -> (0,4) 'B' -> (0,5);
        // VPR 2 -> (2,5) 'C' -> (2,6); IND -> (3,6) 'D' -> (3,7); NEL -> (4,0) 'E'.
        inner.feed_pty_bytes(b"A\x1b[3aB\x1b[2eC\x1bDD\x1bEE");
        let g = inner.term.grid();
        assert_eq!(g[Line(0)][Column(0)].c, 'A');
        assert_eq!(g[Line(0)][Column(4)].c, 'B');
        assert_eq!(g[Line(2)][Column(5)].c, 'C');
        assert_eq!(g[Line(3)][Column(6)].c, 'D');
        assert_eq!(g[Line(4)][Column(0)].c, 'E');
    }

    #[test]
    fn decawm_disable_and_enable_auto_wrap() {
        let mut inner = make_test_inner(5, 4);
        inner.feed_pty_bytes(b"\x1b[?7l\x1b[?7$pabcdefg");
        let mut rep1 = Vec::new();
        inner.drain_replies(&mut rep1);
        assert_eq!(String::from_utf8(rep1).unwrap(), "\x1b[?7;2$y");
        assert_eq!(row_to_plain(&inner.term.grid()[Line(0)], 5), "abcdg");
        assert_eq!(row_to_plain(&inner.term.grid()[Line(1)], 5), "");

        inner.feed_pty_bytes(b"\x1b[?7h\x1b[?7$p\x1b[3;1H1234567");
        let mut rep2 = Vec::new();
        inner.drain_replies(&mut rep2);
        assert_eq!(String::from_utf8(rep2).unwrap(), "\x1b[?7;1$y");
        assert_eq!(row_to_plain(&inner.term.grid()[Line(2)], 5), "12345");
        assert_eq!(row_to_plain(&inner.term.grid()[Line(3)], 5), "67");
    }

    #[test]
    fn capture_screen_lines_trims_trailing_empty_viewport_rows_before_slicing() {
        let mut inner = make_test_inner(40, 20);
        inner.feed_pty_bytes(b"first\r\nsecond\r\nthird");
        assert_eq!(capture_screen_lines(&inner.term, 2, false), "second\nthird");
        assert_eq!(
            capture_screen_lines(&inner.term, 10, false),
            "first\nsecond\nthird"
        );
    }

    #[tokio::test]
    async fn kill_and_wait_reaps_stubborn_child() {
        let (tx, _rx) = mpsc::unbounded_channel();
        let mgr = PtyManager::new(tx);
        let _sess = mgr
            .spawn("s-kill", "/tmp", "trap '' TERM HUP; sleep 30", &[])
            .unwrap();
        tokio::time::sleep(Duration::from_millis(80)).await;
        mgr.kill_and_wait("s-kill").await;
        assert!(!mgr.is_live("s-kill"));
    }

    #[test]
    fn client_channel_overflow_flags_resync_without_closing() {
        let ch = ClientChannel::new(false);
        for _ in 0..(CLIENT_MAX_CHUNKS + 10) {
            assert!(ch.push_chunk(b"hello"));
        }
        let st = ch.state.lock().unwrap();
        assert!(!st.closed);
        assert!(st.needs_resync);
        assert!(st.chunks.is_empty());
        assert_eq!(st.queued_bytes, 0);
    }

    #[test]
    fn resize_queues_size_marker_in_order_for_mirror_clients_only() {
        let mut inner = make_test_inner(80, 24);
        let mirror = ClientChannel::new(true);
        let normal = ClientChannel::new(false);
        inner.clients.push((1, Arc::clone(&mirror)));
        inner.clients.push((2, Arc::clone(&normal)));
        for ch in [&mirror, &normal] {
            assert!(ch.push_chunk(b"before"));
        }
        let _ = inner.resize_inner(100, 30, 800, 480);
        // Pixel-only and same-size resizes don't notify.
        let _ = inner.resize_inner(100, 30, 1000, 600);
        let _ = inner.resize_inner(100, 30, 1000, 600);
        for ch in [&mirror, &normal] {
            assert!(ch.push_chunk(b"after"));
        }

        let describe = |ch: &ClientChannel| -> Vec<String> {
            let st = ch.state.lock().unwrap();
            st.chunks
                .iter()
                .map(|item| match item {
                    QueueItem::Bytes(b) => String::from_utf8_lossy(b).into_owned(),
                    QueueItem::Size(s) => {
                        format!("size {}x{} {}x{}", s.cols, s.rows, s.xpixel, s.ypixel)
                    }
                })
                .collect()
        };
        assert_eq!(describe(&mirror), ["before", "size 100x30 800x480", "after"]);
        assert_eq!(describe(&normal), ["before", "after"]);
        assert_eq!(mirror.state.lock().unwrap().queued_bytes, 11);
    }

    #[test]
    fn kitty_keyboard_protocol_negotiation_and_attach_replay() {
        let mut inner = make_test_inner(80, 24);
        // Kitty keyboard queries are authoritative daemon replies even when a UI client is attached.
        inner.clients.push((1, ClientChannel::new(false)));

        inner.feed_pty_bytes(b"\x1b[?u");
        let mut out = Vec::new();
        inner.drain_replies(&mut out);
        assert_eq!(String::from_utf8(out).unwrap(), "\x1b[?0u");

        // Push flags = 1 (DISAMBIGUATE_ESC_CODES) and query.
        inner.feed_pty_bytes(b"\x1b[>1u\x1b[?u");
        let mut out1 = Vec::new();
        inner.drain_replies(&mut out1);
        assert_eq!(String::from_utf8(out1).unwrap(), "\x1b[?1u");
        assert!(inner.term.mode().contains(TermMode::DISAMBIGUATE_ESC_CODES));

        // Push flags = 5 (DISAMBIGUATE_ESC_CODES | REPORT_ALTERNATE_KEYS) and verify attach replay.
        inner.feed_pty_bytes(b"\x1b[>5u\x1b[?u");
        let mut out5 = Vec::new();
        inner.drain_replies(&mut out5);
        assert_eq!(String::from_utf8(out5).unwrap(), "\x1b[?5u");

        let replay = build_attach_replay(&mut inner.term);
        assert!(
            String::from_utf8_lossy(&replay).contains("\x1b[>5u"),
            "attach replay must restore active kitty keyboard flags"
        );
        let mut dst = make_test_inner(80, 24);
        dst.feed_pty_bytes(&replay);
        assert!(dst.term.mode().contains(TermMode::DISAMBIGUATE_ESC_CODES));
        assert!(dst.term.mode().contains(TermMode::REPORT_ALTERNATE_KEYS));
        assert!(!dst.term.mode().contains(TermMode::REPORT_EVENT_TYPES));
        assert!(!dst.term.mode().contains(TermMode::REPORT_ALL_KEYS_AS_ESC));
        assert!(!dst.term.mode().contains(TermMode::REPORT_ASSOCIATED_TEXT));
        dst.feed_pty_bytes(b"\x1b[?u");
        let mut dst_rep = Vec::new();
        dst.drain_replies(&mut dst_rep);
        assert_eq!(String::from_utf8(dst_rep).unwrap(), "\x1b[?5u");

        // All 5 flags (1 | 2 | 4 | 8 | 16 = 31) round-trip through attach replay.
        inner.feed_pty_bytes(b"\x1b[>31u");
        let replay31 = build_attach_replay(&mut inner.term);
        let mut dst31 = make_void_term(80, 24, 100);
        let mut dst31_proc: Processor<StdSyncHandler> = Processor::new();
        dst31_proc.advance(&mut dst31, &replay31);
        assert_eq!(
            *dst31.mode() & TermMode::KITTY_KEYBOARD_PROTOCOL,
            TermMode::KITTY_KEYBOARD_PROTOCOL
        );

        // Pop 3 entries (31 -> 5 -> 1 -> 0) and verify query + replay restore cleanly.
        inner.feed_pty_bytes(b"\x1b[<u\x1b[?u");
        let mut pop1 = Vec::new();
        inner.drain_replies(&mut pop1);
        assert_eq!(String::from_utf8(pop1).unwrap(), "\x1b[?5u");

        inner.feed_pty_bytes(b"\x1b[<2u\x1b[?u");
        let mut pop2 = Vec::new();
        inner.drain_replies(&mut pop2);
        assert_eq!(String::from_utf8(pop2).unwrap(), "\x1b[?0u");
        assert!(!inner.term.mode().intersects(TermMode::KITTY_KEYBOARD_PROTOCOL));

        let replay0 = build_attach_replay(&mut inner.term);
        assert!(!String::from_utf8_lossy(&replay0).contains("\x1b[>"));
    }

    #[test]
    fn attach_replay_preserves_osc8_hyperlinks() {
        let mut src = make_void_term(50, 4, 100);
        let mut src_proc: Processor<StdSyncHandler> = Processor::new();

        // Push a hyperlinked line into scrollback.
        src_proc.advance(
            &mut src,
            b"\x1b]8;id=sb1;https://example.com/scroll\x1b\\scroll-link\x1b]8;;\x1b\\\r\n",
        );
        for i in 0..4 {
            src_proc.advance(&mut src, format!("filler-{i}\r\n").as_bytes());
        }
        // Viewport line with explicit-id link (including space), unlinked gap, and implicit-id link.
        src_proc.advance(
            &mut src,
            b"\x1b]8;id=doc1;https://example.com/docs\x1b\\click me\x1b]8;;\x1b\\   \x1b]8;;https://rust-lang.org\x1b\\Rust\x1b]8;;\x1b\\ end",
        );

        let replay = build_attach_replay(&mut src);
        let mut dst = make_void_term(50, 4, 100);
        let mut dst_proc: Processor<StdSyncHandler> = Processor::new();
        dst_proc.advance(&mut dst, &replay);

        assert_eq!(grid_visible_plain(dst.grid()), grid_visible_plain(src.grid()));
        assert_eq!(dst.grid().history_size(), src.grid().history_size());

        // Scrollback hyperlink preserved.
        let sb_row = &dst.grid()[Line(-(dst.grid().history_size() as i32))];
        let sb_link = sb_row[Column(0)]
            .hyperlink()
            .expect("scrollback link missing");
        assert_eq!(sb_link.id(), "sb1");
        assert_eq!(sb_link.uri(), "https://example.com/scroll");
        assert!(sb_row[Column(11)].hyperlink().is_none());

        // Viewport hyperlinks preserved on exact columns (including linked space at col 5).
        let vp_row = &dst.grid()[Line(3)];
        for col in 0..8 {
            let link = vp_row[Column(col)]
                .hyperlink()
                .expect("expected doc1 hyperlink");
            assert_eq!(link.id(), "doc1");
            assert_eq!(link.uri(), "https://example.com/docs");
        }
        // Unlinked gap spaces at cols 8..11.
        for col in 8..11 {
            assert!(
                vp_row[Column(col)].hyperlink().is_none(),
                "gap col {col} should not be linked"
            );
        }
        // Implicit-id link ("Rust") at cols 11..15.
        for col in 11..15 {
            let link = vp_row[Column(col)]
                .hyperlink()
                .expect("expected rust-lang hyperlink");
            assert_eq!(link.uri(), "https://rust-lang.org");
        }
        // Trailing unlinked text (" end") at cols 15..19.
        for col in 15..19 {
            assert!(
                vp_row[Column(col)].hyperlink().is_none(),
                "trailing col {col} should not be linked"
            );
        }
    }

    #[test]
    fn attach_replay_preserves_wrapline_and_reflows_on_resize() {
        // 1) Viewport wrapped line (25 chars on 20-col terminal -> 2 rows with WRAPLINE).
        let long_line = "abcdefghijklmnopqrstuvwxy"; // 25 chars
        assert_eq!(long_line.len(), 25);
        let mut src = make_void_term(20, 6, 100);
        let mut src_proc: Processor<StdSyncHandler> = Processor::new();
        src_proc.advance(&mut src, long_line.as_bytes());
        assert!(src.grid()[Line(0)][Column(19)].flags.contains(Flags::WRAPLINE));
        assert!(!src.grid()[Line(1)][Column(19)].flags.contains(Flags::WRAPLINE));

        let replay = build_attach_replay(&mut src);
        let mut dst = make_void_term(20, 6, 100);
        let mut dst_proc: Processor<StdSyncHandler> = Processor::new();
        dst_proc.advance(&mut dst, &replay);

        assert!(
            dst.grid()[Line(0)][Column(19)].flags.contains(Flags::WRAPLINE),
            "viewport WRAPLINE must survive attach replay"
        );
        assert_eq!(grid_visible_plain(dst.grid()), grid_visible_plain(src.grid()));
        assert_eq!(dst.grid().cursor.point, src.grid().cursor.point);

        // Resizing replayed terminal to 30 cols must reflow back into 1 single 25-char line.
        dst.resize(TermDimensions { cols: 30, rows: 6 });
        assert_eq!(row_to_plain(&dst.grid()[Line(0)], 30), long_line);
        assert_eq!(row_to_plain(&dst.grid()[Line(1)], 30), "");

        // 2) Scrollback wrapped line + wrap crossing scrollback -> viewport boundary.
        let mut sb_src = make_void_term(20, 4, 100);
        let mut sb_proc: Processor<StdSyncHandler> = Processor::new();
        // Line A (25 chars -> 2 rows) + Line B (25 chars -> 2 rows) + Line C (25 chars -> 2 rows)
        // Total 6 rows on 4-row screen => 2 rows in scrollback (`-2`, `-1`), 4 rows in viewport (`0..4`).
        // With 1 extra hard line first, Line B crosses the `-1 -> 0` scrollback/viewport boundary!
        sb_proc.advance(&mut sb_src, b"hdr\r\n");
        sb_proc.advance(&mut sb_src, b"AAAAAAAAAAAAAAAAAAAAAAAAA\r\n");
        sb_proc.advance(&mut sb_src, b"BBBBBBBBBBBBBBBBBBBBBBBBB\r\n");
        sb_proc.advance(&mut sb_src, b"CCCCCCCCCCCCCCCCCCCCCCCCC");
        assert!(sb_src.grid().history_size() >= 3);

        let sb_replay = build_attach_replay(&mut sb_src);
        let mut sb_dst = make_void_term(20, 4, 100);
        let mut sb_dst_proc: Processor<StdSyncHandler> = Processor::new();
        sb_dst_proc.advance(&mut sb_dst, &sb_replay);

        assert_eq!(sb_dst.grid().history_size(), sb_src.grid().history_size());
        let sb_len = sb_src.grid().history_size() as i32;
        for line_idx in -sb_len..4 {
            assert_eq!(
                sb_dst.grid()[Line(line_idx)][Column(19)]
                    .flags
                    .contains(Flags::WRAPLINE),
                sb_src.grid()[Line(line_idx)][Column(19)]
                    .flags
                    .contains(Flags::WRAPLINE),
                "WRAPLINE mismatch at line {line_idx}"
            );
            assert_eq!(
                row_to_plain(&sb_dst.grid()[Line(line_idx)], 20),
                row_to_plain(&sb_src.grid()[Line(line_idx)], 20),
                "text mismatch at line {line_idx}"
            );
        }

        // Resize both to 30 cols and verify reflow produces identical unwrapped lines.
        sb_src.resize(TermDimensions { cols: 30, rows: 4 });
        sb_dst.resize(TermDimensions { cols: 30, rows: 4 });
        assert_eq!(
            capture_screen_lines(&sb_dst, 20, false),
            capture_screen_lines(&sb_src, 20, false)
        );
        assert!(
            capture_screen_lines(&sb_dst, 20, false).contains("BBBBBBBBBBBBBBBBBBBBBBBBB"),
            "boundary-wrapped line must reflow into one unbroken 25-char line"
        );

        // 3) Wide character at last column (LEADING_WIDE_CHAR_SPACER + WRAPLINE).
        let mut w_src = make_void_term(20, 4, 100);
        let mut w_proc: Processor<StdSyncHandler> = Processor::new();
        w_proc.advance(&mut w_src, "1234567890123456789中X".as_bytes());
        assert!(
            w_src.grid()[Line(0)][Column(19)]
                .flags
                .contains(Flags::LEADING_WIDE_CHAR_SPACER | Flags::WRAPLINE)
        );
        assert!(w_src.grid()[Line(1)][Column(0)].flags.contains(Flags::WIDE_CHAR));

        let w_replay = build_attach_replay(&mut w_src);
        let mut w_dst = make_void_term(20, 4, 100);
        let mut w_dst_proc: Processor<StdSyncHandler> = Processor::new();
        w_dst_proc.advance(&mut w_dst, &w_replay);
        assert!(
            w_dst.grid()[Line(0)][Column(19)]
                .flags
                .contains(Flags::LEADING_WIDE_CHAR_SPACER | Flags::WRAPLINE)
        );
        assert_eq!(w_dst.grid()[Line(1)][Column(0)].c, '中');
        w_dst.resize(TermDimensions { cols: 30, rows: 4 });
        assert_eq!(row_to_plain(&w_dst.grid()[Line(0)], 30), "1234567890123456789中X");
    }

    #[test]
    fn csi_16_t_cell_size_query_is_gated_to_headless() {
        let mut inner = make_test_inner(80, 24);
        // Attached client -> CSI 16 t headless fallback must be suppressed.
        inner.clients.push((1, ClientChannel::new(false)));
        inner.feed_pty_bytes(b"\x1b[16t");
        let mut attached_out = Vec::new();
        inner.drain_replies(&mut attached_out);
        assert!(
            attached_out.is_empty(),
            "CSI 16 t must be suppressed while a UI client is attached, got: {attached_out:?}"
        );

        // Detached (headless) -> CSI 16 t answered with cell_height x cell_width (16x8 default).
        inner.clients.clear();
        inner.feed_pty_bytes(b"\x1b[16t");
        let mut headless_out = Vec::new();
        inner.drain_replies(&mut headless_out);
        assert_eq!(String::from_utf8(headless_out).unwrap(), "\x1b[6;16;8t");

        // After resize with custom pixel dimensions (720x480 for 80x24 -> 9x20 cells).
        let _ = inner.resize_inner(80, 24, 720, 480);
        inner.feed_pty_bytes(b"\x1b[16t");
        let mut resized_out = Vec::new();
        inner.drain_replies(&mut resized_out);
        assert_eq!(String::from_utf8(resized_out).unwrap(), "\x1b[6;20;9t");
    }
}
