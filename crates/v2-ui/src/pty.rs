//! Real interactive VT100/xterm-256color embedded PTY drawer built on `alacritty_terminal`,
//! rendered directly inside Vellum's single draw call with 0.0 idle wakeups via `WakerSender`.

use alacritty_terminal::Term;
use alacritty_terminal::event::VoidListener;
use alacritty_terminal::grid::Dimensions;
use alacritty_terminal::index::{Column, Line};
use alacritty_terminal::term::Config;
use alacritty_terminal::term::cell::Flags;
use alacritty_terminal::vte::ansi::{Color, NamedColor, Processor, StdSyncHandler};
use std::ffi::CString;
use std::os::fd::RawFd;
use std::path::Path;
use std::sync::{Arc, Mutex};
use vellum::color::Color as VColor;
use vellum::event::{
    KEY_BACKSPACE, KEY_DELETE, KEY_DOWN, KEY_END, KEY_ENTER, KEY_HOME, KEY_KPENTER, KEY_LEFT,
    KEY_PAGEDOWN, KEY_PAGEUP, KEY_RIGHT, KEY_TAB, KEY_UP, Modifiers, evdev_to_ascii,
};
use vellum::geom::Rect;
use vellum::prim::DrawList;
use vellum::style::{FONT_META, R_NONE};
use vellum::text::{FontFace, TextEngine};
use vellum::theme::Palette;
use vellum::waker::WakerSender;

const SCROLLBACK_LINES: usize = 1000;

struct PtyDims {
    cols: usize,
    rows: usize,
}

impl Dimensions for PtyDims {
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

struct SharedTerm {
    term: Term<VoidListener>,
    proc: Processor<StdSyncHandler>,
    cols: u16,
    rows: u16,
    exited: bool,
}

type RemoteInputFn = Box<dyn Fn(&[u8])>;
type RemoteResizeFn = Box<dyn Fn(u16, u16)>;

enum PtyBackend {
    Local {
        master_fd: RawFd,
        child_pid: libc::pid_t,
    },
    Remote {
        on_input: RemoteInputFn,
        on_resize: RemoteResizeFn,
    },
}

pub struct EmbeddedPty {
    backend: PtyBackend,
    shared: Arc<Mutex<SharedTerm>>,
}

impl EmbeddedPty {
    /// Spawns a live interactive login shell PTY (`$SHELL`) in `cwd` bridged to Vellum via `waker`.
    pub fn spawn(cwd: &Path, cols: u16, rows: u16, waker: WakerSender) -> anyhow::Result<Self> {
        let cols = cols.max(20);
        let rows = rows.max(4);

        let mut master: libc::c_int = -1;
        let mut slave: libc::c_int = -1;
        let mut ws = libc::winsize {
            ws_row: rows,
            ws_col: cols,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };

        let rc = unsafe {
            libc::openpty(
                &mut master,
                &mut slave,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                &mut ws,
            )
        };
        if rc != 0 {
            anyhow::bail!("openpty failed: {}", std::io::Error::last_os_error());
        }

        let shell_str = std::env::var("SHELL").unwrap_or_else(|_| "/bin/zsh".to_owned());
        let shell_c = CString::new(shell_str.as_str())
            .unwrap_or_else(|_| CString::new("/bin/sh").unwrap_or_default());
        let cwd_c = CString::new(cwd.to_string_lossy().as_bytes()).ok();

        let pid = unsafe { libc::fork() };
        if pid < 0 {
            unsafe {
                libc::close(master);
                libc::close(slave);
            }
            anyhow::bail!("fork failed: {}", std::io::Error::last_os_error());
        }

        if pid == 0 {
            // Child process: attach controlling terminal & exec interactive login shell
            unsafe {
                libc::close(master);
                libc::setsid();
                #[cfg(target_os = "macos")]
                libc::ioctl(slave, libc::TIOCSCTTY as libc::c_ulong, 0);
                #[cfg(not(target_os = "macos"))]
                libc::ioctl(slave, libc::TIOCSCTTY, 0);
                libc::dup2(slave, 0);
                libc::dup2(slave, 1);
                libc::dup2(slave, 2);
                if slave > 2 {
                    libc::close(slave);
                }
                if let Some(ref dir) = cwd_c {
                    libc::chdir(dir.as_ptr());
                }
                libc::setenv(c"TERM".as_ptr(), c"xterm-256color".as_ptr(), 1);
                libc::setenv(c"COLORTERM".as_ptr(), c"truecolor".as_ptr(), 1);

                let arg0 = CString::new(format!(
                    "-{}",
                    Path::new(&shell_str)
                        .file_name()
                        .and_then(|s| s.to_str())
                        .unwrap_or("sh")
                ))
                .unwrap_or_else(|_| shell_c.clone());
                let argv = [arg0.as_ptr(), std::ptr::null()];
                libc::execv(shell_c.as_ptr(), argv.as_ptr());
                libc::_exit(127);
            }
        }

        unsafe {
            libc::close(slave);
        }

        let cfg = Config {
            scrolling_history: SCROLLBACK_LINES,
            ..Config::default()
        };
        let dims = PtyDims {
            cols: cols as usize,
            rows: rows as usize,
        };
        let term = Term::new(cfg, &dims, VoidListener);
        let shared = Arc::new(Mutex::new(SharedTerm {
            term,
            proc: Processor::new(),
            cols,
            rows,
            exited: false,
        }));

        let shared_bg = Arc::clone(&shared);
        let _ = std::thread::Builder::new()
            .name("velterm-v2-pty".to_owned())
            .spawn(move || {
                let mut buf = [0u8; 16 * 1024];
                loop {
                    let n = unsafe {
                        libc::read(master, buf.as_mut_ptr().cast::<libc::c_void>(), buf.len())
                    };
                    if n <= 0 {
                        if let Ok(mut g) = shared_bg.lock() {
                            g.exited = true;
                        }
                        waker.wake();
                        break;
                    }
                    if let Ok(mut g) = shared_bg.lock() {
                        let SharedTerm { term, proc, .. } = &mut *g;
                        proc.advance(term, &buf[..n as usize]);
                    }
                    waker.wake();
                }
            });

        Ok(Self {
            backend: PtyBackend::Local {
                master_fd: master,
                child_pid: pid,
            },
            shared,
        })
    }

    /// Creates a remote VT100 terminal backed by a `velterm-hostd` mTLS PTY stream.
    pub fn new_remote<FI, FR>(cols: u16, rows: u16, on_input: FI, on_resize: FR) -> Self
    where
        FI: Fn(&[u8]) + 'static,
        FR: Fn(u16, u16) + 'static,
    {
        let cols = cols.max(20);
        let rows = rows.max(4);
        let cfg = Config {
            scrolling_history: SCROLLBACK_LINES,
            ..Config::default()
        };
        let dims = PtyDims {
            cols: cols as usize,
            rows: rows as usize,
        };
        let term = Term::new(cfg, &dims, VoidListener);
        Self {
            backend: PtyBackend::Remote {
                on_input: Box::new(on_input),
                on_resize: Box::new(on_resize),
            },
            shared: Arc::new(Mutex::new(SharedTerm {
                term,
                proc: Processor::new(),
                cols,
                rows,
                exited: false,
            })),
        }
    }

    /// Feeds raw VT100 output bytes received from a remote `velterm-hostd` PTY.
    pub fn feed_remote_bytes(&self, bytes: &[u8]) {
        if let Ok(mut g) = self.shared.lock() {
            let SharedTerm { term, proc, .. } = &mut *g;
            proc.advance(term, bytes);
        }
    }

    pub fn mark_remote_exited(&self) {
        if let Ok(mut g) = self.shared.lock() {
            g.exited = true;
        }
    }

    pub fn write_bytes(&self, data: &[u8]) {
        if data.is_empty() {
            return;
        }
        match &self.backend {
            PtyBackend::Local { master_fd, .. } => unsafe {
                let _ = libc::write(
                    *master_fd,
                    data.as_ptr().cast::<libc::c_void>(),
                    data.len(),
                );
            },
            PtyBackend::Remote { on_input, .. } => on_input(data),
        }
    }

    pub fn send_key(&self, kc: u32, mods: Modifiers, text: Option<char>) {
        if mods.ctrl
            && let Some(ascii) = evdev_to_ascii(kc, false)
        {
            let lower = ascii.to_ascii_lowercase();
            if lower.is_ascii_lowercase() {
                let ctrl_byte = (lower as u8) - b'a' + 1;
                self.write_bytes(&[ctrl_byte]);
                return;
            }
        }
        match kc {
            KEY_ENTER | KEY_KPENTER => self.write_bytes(b"\r"),
            KEY_BACKSPACE => self.write_bytes(b"\x7f"),
            KEY_TAB => self.write_bytes(b"\t"),
            KEY_UP => self.write_bytes(b"\x1b[A"),
            KEY_DOWN => self.write_bytes(b"\x1b[B"),
            KEY_RIGHT => self.write_bytes(b"\x1b[C"),
            KEY_LEFT => self.write_bytes(b"\x1b[D"),
            KEY_HOME => self.write_bytes(b"\x1b[H"),
            KEY_END => self.write_bytes(b"\x1b[F"),
            KEY_DELETE => self.write_bytes(b"\x1b[3~"),
            KEY_PAGEUP => self.write_bytes(b"\x1b[5~"),
            KEY_PAGEDOWN => self.write_bytes(b"\x1b[6~"),
            _ => {
                if let Some(ch) = text
                    && !ch.is_control()
                {
                    let mut buf = [0u8; 4];
                    let s = ch.encode_utf8(&mut buf);
                    self.write_bytes(s.as_bytes());
                }
            }
        }
    }

    pub fn resize(&self, cols: u16, rows: u16) {
        let cols = cols.max(20);
        let rows = rows.max(4);
        if let Ok(mut g) = self.shared.lock() {
            if g.cols == cols && g.rows == rows {
                return;
            }
            g.cols = cols;
            g.rows = rows;
            g.term.resize(PtyDims {
                cols: cols as usize,
                rows: rows as usize,
            });
        }
        match &self.backend {
            PtyBackend::Local { master_fd, .. } => {
                let ws = libc::winsize {
                    ws_row: rows,
                    ws_col: cols,
                    ws_xpixel: 0,
                    ws_ypixel: 0,
                };
                unsafe {
                    #[cfg(target_os = "macos")]
                    libc::ioctl(*master_fd, libc::TIOCSWINSZ as libc::c_ulong, &ws);
                    #[cfg(not(target_os = "macos"))]
                    libc::ioctl(*master_fd, libc::TIOCSWINSZ, &ws);
                }
            }
            PtyBackend::Remote { on_resize, .. } => on_resize(cols, rows),
        }
    }

    pub fn draw(
        &self,
        dl: &mut DrawList,
        text: &mut TextEngine,
        pal: &Palette,
        rect: impl Into<Rect>,
        s: f32,
        focused: bool,
    ) {
        let area = rect.into();
        let fs = FONT_META * s;
        let cell_w = text.measure(FontFace::Mono, fs, "M").max(6.0 * s);
        let cell_h = (16.0 * s).max(12.0);
        let pad_x = 10.0 * s;
        let pad_y = 6.0 * s;

        let cols = (((area.w - pad_x * 2.0) / cell_w).floor() as u16).max(20);
        let rows = (((area.h - pad_y * 2.0) / cell_h).floor() as u16).max(4);
        self.resize(cols, rows);

        let Ok(g) = self.shared.lock() else {
            return;
        };

        dl.with_clip(area, |dl| {
            let grid = g.term.grid();
            let default_fg = pal.fg;
            let default_bg = pal.bg;
            let cursor = grid.cursor.point;

            let vis_rows = (g.rows as usize).min(rows as usize);
            let vis_cols = (g.cols as usize).min(cols as usize);

            for r in 0..vis_rows {
                let line = Line(r as i32);
                let y0 = area.y + pad_y + (r as f32) * cell_h;
                let baseline = y0 + cell_h * 0.78;
                for c in 0..vis_cols {
                    let cell = &grid[line][Column(c)];
                    if cell.flags.contains(Flags::WIDE_CHAR_SPACER) {
                        continue;
                    }
                    let x0 = area.x + pad_x + (c as f32) * cell_w;
                    let mut fg = resolve_color(cell.fg, pal, true);
                    let mut bg = resolve_color(cell.bg, pal, false);
                    if cell.flags.contains(Flags::INVERSE) {
                        std::mem::swap(&mut fg, &mut bg);
                    }
                    if bg != default_bg {
                        dl.rect(x0, y0, cell_w + 0.5, cell_h + 0.5, R_NONE, bg);
                    }
                    let is_cursor = focused && cursor.line == line && cursor.column == Column(c);
                    if is_cursor {
                        dl.rect(x0, y0, cell_w, cell_h, 1.5 * s, pal.acc);
                        fg = pal.acc_fg;
                    }
                    let ch = cell.c;
                    if ch != ' ' && ch != '\0' {
                        let face = if cell.flags.contains(Flags::BOLD) {
                            FontFace::MonoBold
                        } else {
                            FontFace::Mono
                        };
                        let mut buf = [0u8; 4];
                        let s_ch = ch.encode_utf8(&mut buf);
                        let fg_final = if fg == default_fg && cell.flags.contains(Flags::DIM) {
                            pal.mut_fg
                        } else {
                            fg
                        };
                        text.draw_line(dl, face, fs, x0, baseline, cell_w * 2.0, fg_final, s_ch);
                    }
                }
            }

            if g.exited {
                text.draw_line(
                    dl,
                    FontFace::UiRegular,
                    FONT_META * s,
                    area.x + pad_x,
                    area.bottom() - 8.0 * s,
                    area.w - pad_x * 2.0,
                    pal.mut_fg,
                    "[shell exited]",
                );
            }
        });
    }
}

impl Drop for EmbeddedPty {
    fn drop(&mut self) {
        if let PtyBackend::Local {
            master_fd,
            child_pid,
        } = self.backend
        {
            unsafe {
                if child_pid > 0 {
                    libc::kill(child_pid, libc::SIGHUP);
                }
                if master_fd >= 0 {
                    libc::close(master_fd);
                }
            }
        }
    }
}

fn resolve_color(color: Color, pal: &Palette, is_fg: bool) -> VColor {
    match color {
        Color::Spec(rgb) => VColor::rgb(rgb.r, rgb.g, rgb.b),
        Color::Named(named) => match named {
            NamedColor::Foreground | NamedColor::BrightForeground => pal.fg,
            NamedColor::Background => pal.bg,
            NamedColor::DimForeground => pal.mut_fg,
            NamedColor::Black => VColor::rgb(24, 24, 28),
            NamedColor::Red => pal.err,
            NamedColor::Green => pal.ok,
            NamedColor::Yellow => pal.warn,
            NamedColor::Blue => pal.info,
            NamedColor::Magenta => VColor::rgb(184, 148, 255),
            NamedColor::Cyan => VColor::rgb(94, 212, 200),
            NamedColor::White => VColor::rgb(226, 224, 218),
            NamedColor::BrightBlack => VColor::rgb(112, 112, 120),
            NamedColor::BrightRed => VColor::rgb(248, 128, 116),
            NamedColor::BrightGreen => VColor::rgb(110, 236, 158),
            NamedColor::BrightYellow => VColor::rgb(248, 204, 118),
            NamedColor::BrightBlue => VColor::rgb(142, 198, 255),
            NamedColor::BrightMagenta => VColor::rgb(208, 178, 255),
            NamedColor::BrightCyan => VColor::rgb(132, 230, 220),
            NamedColor::BrightWhite => VColor::rgb(250, 249, 245),
            _ => {
                if is_fg {
                    pal.fg
                } else {
                    pal.bg
                }
            }
        },
        Color::Indexed(idx) => indexed_color(idx, pal, is_fg),
    }
}

fn indexed_color(idx: u8, pal: &Palette, is_fg: bool) -> VColor {
    match idx {
        0..=15 => {
            let named = match idx {
                0 => NamedColor::Black,
                1 => NamedColor::Red,
                2 => NamedColor::Green,
                3 => NamedColor::Yellow,
                4 => NamedColor::Blue,
                5 => NamedColor::Magenta,
                6 => NamedColor::Cyan,
                7 => NamedColor::White,
                8 => NamedColor::BrightBlack,
                9 => NamedColor::BrightRed,
                10 => NamedColor::BrightGreen,
                11 => NamedColor::BrightYellow,
                12 => NamedColor::BrightBlue,
                13 => NamedColor::BrightMagenta,
                14 => NamedColor::BrightCyan,
                _ => NamedColor::BrightWhite,
            };
            resolve_color(Color::Named(named), pal, is_fg)
        }
        16..=231 => {
            let v = idx - 16;
            let r = v / 36;
            let g = (v % 36) / 6;
            let b = v % 6;
            let comp = |c: u8| if c == 0 { 0 } else { 55 + c * 40 };
            VColor::rgb(comp(r), comp(g), comp(b))
        }
        232..=255 => {
            let gray = 8 + (idx - 232) * 10;
            VColor::rgb(gray, gray, gray)
        }
    }
}
