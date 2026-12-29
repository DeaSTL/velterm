//! `veltermui` — Bare Vulkan 1.3 (`ash`), direct Wayland (`wayland-client`),
//! raw Linux `epoll`, bundled-first `swash` text, and 1-draw-call embedded terminal
//! agent manager.
//!
//! Powered by `vellum`, connected to `veltermd`.

mod app;
mod client;
mod commands;
#[allow(clippy::too_many_arguments)]
mod icons;
mod media;
mod term;

use app::{AppState, FocusMode, Overlay, UiAction};
use client::DaemonClient;
use media::{MediaWorker, StageComposer, StageStep, WorkerEvent};
use std::os::fd::RawFd;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};
use term::{EmbeddedTerm, compute_grid_size};
use vellum::atlas::ThumbAtlas;
use vellum::clipboard::write_clipboard;
use vellum::event::{
    KEY_J, KEY_K, KEY_LEFTALT, KEY_LEFTCTRL, KEY_LEFTSHIFT, KEY_RIGHTALT, KEY_RIGHTCTRL,
    KEY_RIGHTSHIFT, Modifiers, WindowEvent,
};
use vellum::gpu::{GLYPH_STAGING_ROWS, MAX_PRIMS, Renderer};
use vellum::opacity::save_opacity;
use velterm_core::config::{load_config, save_sort_mode};
use vellum::prim::DrawList;
use vellum::reactor::{INTEREST_READ, INTEREST_WRITE, Reactor, ReactorEvent};
use vellum::stage::{StageEvent, StageLoader};
use vellum::text::TextEngine;
use vellum::theme::{ThemeKind, load_saved_theme, save_theme};
use vellum::window::Window;

const APP_NAME: &str = "velterm";
// Foot's two-timer delayed render: 0.5ms sliding lower bound for snappy single-char echo,
// 8.33ms hard upper cap so continuous output floods paint smoothly at 60-120fps.
const PTY_COALESCE_LOWER: Duration = Duration::from_micros(500);
const PTY_COALESCE_UPPER: Duration = Duration::from_micros(8333);

#[derive(Default, Clone, Copy)]
struct PtyCoalesce {
    lower: Option<Instant>,
    upper: Option<Instant>,
}

impl PtyCoalesce {
    fn clear(&mut self) {
        self.lower = None;
        self.upper = None;
    }

    fn note_chunk(&mut self, now: Instant) {
        self.lower = Some(now + PTY_COALESCE_LOWER);
        self.upper.get_or_insert(now + PTY_COALESCE_UPPER);
    }

    fn next_deadline(&self) -> Option<Instant> {
        match (self.lower, self.upper) {
            (Some(l), Some(u)) => Some(l.min(u)),
            (l, u) => l.or(u),
        }
    }

    fn is_due(&self, now: Instant) -> bool {
        self.lower.is_some_and(|l| now >= l) || self.upper.is_some_and(|u| now >= u)
    }
}

// Additional evdev modifier/lock keys that must never trigger key-repeat.
const KEY_CAPSLOCK: u32 = 58;
const KEY_NUMLOCK: u32 = 69;
const KEY_SCROLLLOCK: u32 = 70;
const KEY_LEFTMETA: u32 = 125;
const KEY_RIGHTMETA: u32 = 126;

#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

unsafe extern "C" {
    fn mi_collect(force: bool);
    fn mi_option_set(option: libc::c_int, value: libc::c_long);
}

fn trim_allocator() {
    unsafe {
        mi_collect(true);
    }
}

const TOK_TIMER: u64 = 2;
const TOK_WATCH: u64 = 3;
const TOK_RPC: u64 = 4;
const TOK_PTY: u64 = 5;
const TOK_THUMB: u64 = 6;
const TOK_STAGE: u64 = 7;
const TOK_MEDIA: u64 = 8;

/// Images view machinery: version-strip thumbnails, the full-size stage decoder, the
/// fetch/compose worker, and the stage request sequencer.
struct MediaRig {
    thumbs: ThumbAtlas,
    stage: StageLoader,
    worker: MediaWorker,
    composer: StageComposer,
}

impl MediaRig {
    fn new() -> Result<Self, String> {
        Ok(Self {
            thumbs: ThumbAtlas::new("veltermui-thumb", Some(trim_allocator))
                .map_err(|e| format!("thumb atlas init: {e}"))?,
            stage: StageLoader::new(Some(trim_allocator))
                .map_err(|e| format!("stage loader init: {e}"))?,
            worker: MediaWorker::new().map_err(|e| format!("media worker init: {e}"))?,
            composer: StageComposer::default(),
        })
    }

    /// Carries out one composer step; returns true when something new will show.
    fn apply_step(&mut self, step: StageStep, app: &mut AppState, vk: &mut Renderer) -> bool {
        match step {
            StageStep::Idle => false,
            StageStep::Load { generation, path } => {
                self.stage.load_image(generation, path);
                false
            }
            StageStep::Upload(up) => {
                if !app.gallery_wants_stage(up.token) {
                    return false;
                }
                vk.queue_stage_upload(up.width, up.height, up.rgba);
                app.on_gallery_stage_ready(up.token, up.uvs);
                true
            }
            StageStep::Compose { token, frames } => {
                self.worker.compose(token, frames);
                false
            }
        }
    }
}

/// Opens `path` in the desktop's default viewer without blocking the UI.
fn open_path_detached(path: PathBuf) {
    let _ = std::thread::Builder::new()
        .name("open-file".into())
        .spawn(move || {
            #[cfg(target_os = "macos")]
            let opener = "open";
            #[cfg(not(target_os = "macos"))]
            let opener = "xdg-open";
            if let Ok(mut child) = Command::new(opener)
                .arg(&path)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
            {
                let _ = child.wait();
            }
        });
}

struct CliArgs {
    bench_frames: Option<u64>,
    theme_override: Option<ThemeKind>,
    initial_session: Option<String>,
}

fn parse_args() -> CliArgs {
    let mut bench_frames = None;
    let mut theme_override = None;
    let mut initial_session = None;
    let mut it = std::env::args().skip(1);
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--bench" => bench_frames = it.next().and_then(|s| s.parse().ok()),
            "--theme" => theme_override = it.next().and_then(|s| ThemeKind::from_name(&s)),
            "--session" => initial_session = it.next().filter(|s| !s.trim().is_empty()),
            _ => {
                if let Some(val) = arg.strip_prefix("--theme=") {
                    theme_override = ThemeKind::from_name(val);
                } else if let Some(val) = arg.strip_prefix("--bench=") {
                    bench_frames = val.parse().ok();
                } else if let Some(val) = arg.strip_prefix("--session=")
                    && !val.trim().is_empty()
                {
                    initial_session = Some(val.to_owned());
                }
            }
        }
    }
    CliArgs {
        bench_frames,
        theme_override,
        initial_session,
    }
}

#[derive(Default)]
struct FdReactor {
    watch_fd: Option<RawFd>,
    rpc_fd: Option<RawFd>,
    rpc_wants_write: bool,
    conn_gen: u64,
    pty_id: Option<u64>,
    pty_fd: Option<RawFd>,
    pty_wants_write: bool,
}

impl FdReactor {
    /// Removes the currently registered PTY fd *before* dropping `EmbeddedTerm` so kernel
    /// FD-number reuse never skips registration on a newly attached session.
    fn detach_pty(&mut self, reactor: &mut Reactor) {
        if let Some(old_fd) = self.pty_fd.take() {
            reactor.remove_fd(old_fd);
        }
        self.pty_id = None;
        self.pty_wants_write = false;
    }

    fn sync(&mut self, reactor: &mut Reactor, client: &DaemonClient, term: Option<&EmbeddedTerm>) {
        let conn_gen = client.conn_gen();
        let gen_changed = conn_gen != self.conn_gen;
        self.conn_gen = conn_gen;

        let cur_watch = client.watch_fd();
        if gen_changed || cur_watch != self.watch_fd {
            if let Some(old) = self.watch_fd {
                reactor.remove_fd(old);
            }
            self.watch_fd = cur_watch;
            if let Some(fd) = cur_watch {
                reactor.add_fd(fd, INTEREST_READ, TOK_WATCH);
            }
        }

        let cur_rpc = client.rpc_fd();
        let wants_write = client.rpc_wants_write();
        let rpc_events = INTEREST_READ | if wants_write { INTEREST_WRITE } else { 0 };
        if gen_changed || cur_rpc != self.rpc_fd {
            if let Some(old) = self.rpc_fd {
                reactor.remove_fd(old);
            }
            self.rpc_fd = cur_rpc;
            self.rpc_wants_write = wants_write;
            if let Some(fd) = cur_rpc {
                reactor.add_fd(fd, rpc_events, TOK_RPC);
            }
        } else if let Some(fd) = cur_rpc
            && self.rpc_wants_write != wants_write
        {
            self.rpc_wants_write = wants_write;
            reactor.modify_fd(fd, rpc_events, TOK_RPC);
        }

        let cur_pty_id = term.map(|t| t.id);
        let cur_pty_fd = term.and_then(EmbeddedTerm::raw_fd);
        let pty_w = term.is_some_and(EmbeddedTerm::wants_write);
        let pty_events = INTEREST_READ | if pty_w { INTEREST_WRITE } else { 0 };
        if cur_pty_id != self.pty_id || cur_pty_fd != self.pty_fd {
            if let Some(old) = self.pty_fd {
                reactor.remove_fd(old);
            }
            self.pty_id = cur_pty_id;
            self.pty_fd = cur_pty_fd;
            self.pty_wants_write = pty_w;
            if let Some(fd) = cur_pty_fd {
                reactor.add_fd(fd, pty_events, TOK_PTY);
            }
        } else if let Some(fd) = cur_pty_fd
            && self.pty_wants_write != pty_w
        {
            self.pty_wants_write = pty_w;
            reactor.modify_fd(fd, pty_events, TOK_PTY);
        }
    }
}

struct HeldKey {
    keycode: u32,
    modifiers: Modifiers,
    text: Option<char>,
    pressed_at: Instant,
    last_fired: Instant,
}

fn is_non_repeating_key(keycode: u32, mods: Modifiers) -> bool {
    if matches!(
        keycode,
        KEY_LEFTSHIFT
            | KEY_RIGHTSHIFT
            | KEY_LEFTCTRL
            | KEY_RIGHTCTRL
            | KEY_LEFTALT
            | KEY_RIGHTALT
            | KEY_CAPSLOCK
            | KEY_NUMLOCK
            | KEY_SCROLLLOCK
            | KEY_LEFTMETA
            | KEY_RIGHTMETA
    ) {
        return true;
    }
    // Never auto-repeat Ctrl+Shift host chords (except J/K session stepping).
    mods.ctrl && mods.shift && !matches!(keycode, KEY_J | KEY_K)
}

#[allow(clippy::too_many_arguments)]
fn handle_pty_exit(
    err: Option<String>,
    app: &mut AppState,
    term: &mut Option<EmbeddedTerm>,
    reactor: &mut Reactor,
    fd_reactor: &mut FdReactor,
    held_key: &mut Option<HeldKey>,
    last_grid_input: &mut (u32, u32, u32),
    pending_term_resize: &mut bool,
    pty_coalesce: &mut PtyCoalesce,
) {
    fd_reactor.detach_pty(reactor);
    *term = None;
    *held_key = None;
    *last_grid_input = (0, 0, 0);
    *pending_term_resize = false;
    pty_coalesce.clear();
    app.term_mouse_reporting = false;
    app.term_mouse_button = None;
    app.term_hover_hyperlink = false;
    app.on_term_detached(err);
    trim_allocator();
}

#[allow(clippy::too_many_arguments)]
fn dispatch_actions(
    actions: Vec<UiAction>,
    client: &mut DaemonClient,
    app: &mut AppState,
    term: &mut Option<EmbeddedTerm>,
    text: &mut TextEngine,
    reactor: &mut Reactor,
    fd_reactor: &mut FdReactor,
    held_key: &mut Option<HeldKey>,
    last_grid_input: &mut (u32, u32, u32),
    pending_term_resize: &mut bool,
    pty_coalesce: &mut PtyCoalesce,
    rig: &mut MediaRig,
) {
    for action in actions {
        match action {
            UiAction::MediaFetch(job) => rig.worker.fetch(job),
            UiAction::MediaStage { token, paths } => {
                // A new request only ever starts with a load (or nothing to load).
                if let StageStep::Load { generation, path } = rig.composer.request(token, paths) {
                    rig.stage.load_image(generation, path);
                }
            }
            UiAction::MediaStop => {
                rig.composer.clear();
                rig.stage.stop();
                rig.worker.cancel_fetches();
            }
            UiAction::CopyText(contents) => write_clipboard(&contents),
            UiAction::OpenPath(path) => open_path_detached(path),
            UiAction::Rpc(req) => {
                if !client.send(&req) {
                    app.on_daemon_disconnected("Disconnected from veltermd");
                }
            }
            UiAction::RespawnDaemon => {
                if client.reconnect_or_spawn() {
                    app.set_connected(true);
                    app.notify("DAEMON", "reconnected to veltermd");
                } else {
                    app.on_daemon_disconnected("Failed to connect or spawn veltermd");
                }
            }
            UiAction::SaveTheme(kind) => {
                let _ = save_theme(APP_NAME, kind);
                if let Some(t) = term.as_ref() {
                    t.update_theme_colors(&kind.palette());
                }
            }
            UiAction::SaveOpacity(cfg) => {
                if let Err(e) = save_opacity(APP_NAME, &cfg) {
                    eprintln!("velterm: failed to save [opacity] config: {e}");
                    app.notify_error("OPACITY", format!("save failed: {e}"));
                }
            }
            UiAction::SaveSortMode(mode) => {
                if let Err(e) = save_sort_mode(mode) {
                    eprintln!("velterm: failed to save sort_mode config: {e}");
                }
            }
            UiAction::AttachTerm {
                host_id,
                session_id,
            } => {
                // Explicitly deregister old attach fd BEFORE closing it to defeat Linux FD reuse!
                fd_reactor.detach_pty(reactor);
                if term.take().is_some() {
                    trim_allocator();
                }
                *held_key = None;
                *last_grid_input = (0, 0, 0);
                *pending_term_resize = false;
                pty_coalesce.clear();
                app.term_mouse_reporting = false;
                app.term_mouse_button = None;
                app.term_hover_hyperlink = false;
                app.recompute_layout_metrics();
                let (cols, rows) = if app.term_rect[2] > 20.0 && app.term_rect[3] > 20.0 {
                    compute_grid_size(text, app.term_rect[2], app.term_rect[3], app.term_font_px)
                } else {
                    (100, 32)
                };
                let xpx = app.term_rect[2].round().clamp(0.0, u16::MAX as f32) as u16;
                let ypx = app.term_rect[3].round().clamp(0.0, u16::MAX as f32) as u16;
                let pal = app.theme.palette();
                match EmbeddedTerm::attach(host_id, &session_id, cols, rows, xpx, ypx, &pal) {
                    Ok(t) => {
                        app.attach_error = None;
                        *term = Some(t);
                        app.dirty = true;
                    }
                    Err(e) => {
                        app.on_term_detached(Some(format!("attach failed: {e}")));
                    }
                }
            }
            UiAction::DetachTerm => {
                fd_reactor.detach_pty(reactor);
                if term.take().is_some() {
                    trim_allocator();
                }
                *held_key = None;
                *last_grid_input = (0, 0, 0);
                *pending_term_resize = false;
                pty_coalesce.clear();
                app.term_mouse_reporting = false;
                app.term_mouse_button = None;
                app.term_hover_hyperlink = false;
            }
            UiAction::TermKey {
                keycode,
                modifiers,
                text: ch,
            } => {
                let mut exit_err = None;
                let mut exited = false;
                if let Some(t) = term.as_mut() {
                    if t.send_key(keycode, modifiers, ch) {
                        app.dirty = true;
                    }
                    if t.exited {
                        exited = true;
                        exit_err = t.exit_error.take();
                    }
                }
                if exited {
                    handle_pty_exit(
                        exit_err,
                        app,
                        term,
                        reactor,
                        fd_reactor,
                        held_key,
                        last_grid_input,
                        pending_term_resize,
                        pty_coalesce,
                    );
                }
            }
            UiAction::TermPaste(clip) => {
                let mut exit_err = None;
                let mut exited = false;
                if let Some(t) = term.as_mut() {
                    t.paste_text(&clip);
                    if t.exited {
                        exited = true;
                        exit_err = t.exit_error.take();
                    }
                }
                if exited {
                    handle_pty_exit(
                        exit_err,
                        app,
                        term,
                        reactor,
                        fd_reactor,
                        held_key,
                        last_grid_input,
                        pending_term_resize,
                        pty_coalesce,
                    );
                }
            }
            UiAction::TermCopy => {
                if let Some(t) = term.as_ref() {
                    let (contents, was_sel) = t.copy_selection_or_visible();
                    let chars = contents.chars().count();
                    write_clipboard(&contents);
                    app.notify(
                        "COPY",
                        if was_sel {
                            format!("copied selection ({chars} chars)")
                        } else {
                            format!("copied screen ({chars} chars)")
                        },
                    );
                }
            }
            UiAction::TermSelectStart { row, col } => {
                if let Some(t) = term.as_mut() {
                    t.start_selection(row, col);
                }
            }
            UiAction::TermSelectUpdate { row, col } => {
                if let Some(t) = term.as_mut()
                    && t.update_selection(row, col)
                {
                    app.dirty = true;
                }
            }
            UiAction::TermSelectFinish => {
                if let Some(t) = term.as_mut()
                    && let Some(sel) = t.finish_selection()
                {
                    let chars = sel.chars().count();
                    write_clipboard(&sel);
                    app.notify("COPY", format!("copied {chars} chars"));
                }
            }
            UiAction::TermMouseButton {
                button_code,
                pressed,
                col,
                row,
                modifiers,
            } => {
                if let Some(t) = term.as_mut()
                    && t.mouse_reporting_active()
                {
                    t.handle_mouse_button(button_code, pressed, col, row, modifiers);
                }
            }
            UiAction::TermMouseMotion {
                col,
                row,
                held_button,
                modifiers,
            } => {
                if let Some(t) = term.as_mut() {
                    t.handle_mouse_motion(col, row, held_button, modifiers);
                }
            }
            UiAction::TermHoverUpdate { cell, ctrl } => {
                if let Some(t) = term.as_mut() {
                    let link = if ctrl {
                        cell.and_then(|(row, col)| t.hyperlink_at(row, col))
                    } else {
                        None
                    };
                    let has_link = link.is_some();
                    if t.set_hovered_hyperlink(link) {
                        app.dirty = true;
                    }
                    app.term_hover_hyperlink = has_link;
                } else {
                    app.term_hover_hyperlink = false;
                }
            }
            UiAction::TermOpenHyperlink { row, col } => {
                if let Some(t) = term.as_mut() {
                    if let Some(uri) = t.hyperlink_at(row, col) {
                        if EmbeddedTerm::open_hyperlink(&uri) {
                            app.notify("LINK", uri);
                        } else {
                            app.notify_error("LINK", "blocked unsupported hyperlink URI");
                        }
                    } else if t.mouse_reporting_active() {
                        t.handle_mouse_button(0, true, col, row, app.modifiers);
                        app.term_mouse_button = Some(0);
                    }
                }
            }
            UiAction::TermPointerLeave => {
                if let Some(t) = term.as_mut() {
                    t.reset_mouse_motion();
                    if t.set_hovered_hyperlink(None) {
                        app.dirty = true;
                    }
                }
                app.term_hover_hyperlink = false;
            }
            UiAction::TermWheel {
                dy,
                col,
                row,
                modifiers,
            } => {
                if let Some(t) = term.as_mut() {
                    t.handle_wheel(dy, col, row, modifiers);
                }
            }
            UiAction::TermScroll(lines) => {
                if let Some(t) = term.as_mut() {
                    t.scroll_lines(lines);
                }
            }
        }
    }
}

fn main() -> Result<(), String> {
    vellum::disable_thp();
    unsafe {
        mi_option_set(15, 10); // mi_option_purge_delay = 10ms
        mi_option_set(43, 0); // mi_option_allow_thp = 0
    }

    let t0 = Instant::now();
    let cli = parse_args();
    let theme = cli
        .theme_override
        .unwrap_or_else(|| load_saved_theme(APP_NAME));

    let mut window = Window::connect("velterm", "velterm")?;
    let (pw, ph) = window.phys_size();
    let bench_mode = cli.bench_frames.is_some();

    let mut text = TextEngine::new();
    let mut dl = DrawList::new(MAX_PRIMS);
    let mut app = AppState::new(theme, pw, ph, window.scale(), cli.initial_session);
    app.sort_mode = load_config().sort_mode;

    // On macOS, keep NSWindow + CAMetalLayer opaque when solid so WindowServer uses its
    // fast-path compositor & static shadow, and toggle transparency dynamically on demand.
    // On Linux/Wayland, keep a PRE_MULTIPLIED swapchain so live `:opacity` works without recreation.
    let initial_transparent = if cfg!(target_os = "macos") {
        app.needs_transparency()
    } else {
        true
    };
    let mut vk = Renderer::new(c"veltermui", &window, bench_mode, initial_transparent)?;
    let gpu_name = vk.gpu_name().to_owned();

    if let Some(n) = cli.bench_frames {
        app.populate_bench_data();
        let f0 = Instant::now();
        app.build_draw_list(&mut text, &mut dl, None);
        let atlas = text.peek_atlas_upload(GLYPH_STAGING_ROWS);
        if vk.render_rgba(app.clear_rgba(vk.is_transparent()), &dl.prims, atlas)?
            && let Some(up) = atlas
        {
            text.commit_atlas_upload(up.y1, up.clear);
        }
        window.flush();
        app.last_cpu_us = f0.elapsed().as_micros() as u64;
        app.last_prims = dl.prims.len();
        app.frame = 1;
        eprintln!(
            "veltermui ready in {:.1} ms | GPU: {} | first frame: {} us ({} prims, 1 draw call)",
            t0.elapsed().as_secs_f64() * 1000.0,
            gpu_name,
            app.last_cpu_us,
            app.last_prims,
        );

        let mut total_us = 0u64;
        let mut rendered = 0u64;
        for _ in 0..n {
            for ev in window.poll_events()? {
                if matches!(ev, WindowEvent::Close) {
                    app.quit = true;
                }
            }
            if app.quit {
                break;
            }
            let tf = Instant::now();
            app.anim_tick = app.anim_tick.wrapping_add(1);
            text.maybe_reset_atlas();
            app.build_draw_list(&mut text, &mut dl, None);
            let atlas = text.peek_atlas_upload(GLYPH_STAGING_ROWS);
            if vk.render_rgba(app.clear_rgba(vk.is_transparent()), &dl.prims, atlas)?
                && let Some(up) = atlas
            {
                text.commit_atlas_upload(up.y1, up.clear);
            }
            window.flush();
            let us = tf.elapsed().as_micros() as u64;
            total_us += us;
            app.last_cpu_us = us;
            app.last_prims = dl.prims.len();
            app.frame += 1;
            rendered += 1;
        }
        let avg_us = total_us as f64 / rendered.max(1) as f64;
        eprintln!(
            "bench: {rendered} frames | avg {:.2} ms/frame ({:.1} us) | prims: {}",
            avg_us / 1000.0,
            avg_us,
            app.last_prims,
        );
        return Ok(());
    }

    let mut client = DaemonClient::connect_or_spawn();
    let mut term: Option<EmbeddedTerm> = None;
    if client.is_connected() {
        app.set_connected(true);
    }

    // Immediate first frame so the window maps with minimal startup latency.
    let f0 = Instant::now();
    app.build_draw_list(&mut text, &mut dl, term.as_ref());
    window.set_cursor_shape(app.cursor_shape());
    let mut frame_cb_in_flight = window.arm_frame_callback();
    let mut pending_frame_redraw = false;
    let atlas = text.peek_atlas_upload(GLYPH_STAGING_ROWS);
    if vk.render_rgba(app.clear_rgba(vk.is_transparent()), &dl.prims, atlas)?
        && let Some(up) = atlas
    {
        text.commit_atlas_upload(up.y1, up.clear);
    }
    app.last_cpu_us = f0.elapsed().as_micros() as u64;
    app.last_prims = dl.prims.len();
    app.frame = 1;
    app.dirty = false;
    if text.has_pending_upload() {
        if frame_cb_in_flight {
            pending_frame_redraw = true;
        } else {
            app.dirty = true;
        }
    }
    eprintln!(
        "veltermui ready in {:.1} ms | GPU: {} | first frame: {} us ({} prims, 1 draw call)",
        t0.elapsed().as_secs_f64() * 1000.0,
        gpu_name,
        app.last_cpu_us,
        app.last_prims,
    );

    let mut reactor = Reactor::new().map_err(|e| format!("reactor init: {e}"))?;
    let mut rig = MediaRig::new()?;
    reactor.add_fd(rig.thumbs.event_fd(), INTEREST_READ, TOK_THUMB);
    reactor.add_fd(rig.stage.event_fd(), INTEREST_READ, TOK_STAGE);
    reactor.add_fd(rig.worker.event_fd(), INTEREST_READ, TOK_MEDIA);

    let mut fd_reactor = FdReactor::default();
    let mut last_reconnect = Instant::now();
    let mut needs_resize = false;
    let mut last_title = String::from("velterm");
    let mut last_grid_input: (u32, u32, u32) = (0, 0, 0);
    let mut last_term_resize = Instant::now() - Duration::from_secs(1);
    let mut pending_term_resize = false;
    let mut pty_coalesce = PtyCoalesce::default();
    let mut last_term_focused = window.keyboard_focused()
        && app.focus == FocusMode::Term
        && matches!(app.overlay, Overlay::None);
    let mut next_anim_at: Option<Instant> = None;
    let mut held_key: Option<HeldKey> = None;
    let mut events = [ReactorEvent::default(); 16];

    while !app.quit {
        let pending = app.take_actions();
        if !pending.is_empty() {
            dispatch_actions(
                pending,
                &mut client,
                &mut app,
                &mut term,
                &mut text,
                &mut reactor,
                &mut fd_reactor,
                &mut held_key,
                &mut last_grid_input,
                &mut pending_term_resize,
                &mut pty_coalesce,
                &mut rig,
            );
        }
        app.term_mouse_reporting = term.as_ref().is_some_and(EmbeddedTerm::mouse_reporting_active);

        app.set_window_focused(window.keyboard_focused());
        let now_term_focused = window.keyboard_focused()
            && app.focus == FocusMode::Term
            && matches!(app.overlay, Overlay::None);
        if now_term_focused != last_term_focused {
            last_term_focused = now_term_focused;
            let mut exited = false;
            let mut exit_err = None;
            if let Some(t) = term.as_mut() {
                t.send_focus(now_term_focused);
                if t.exited {
                    exited = true;
                    exit_err = t.exit_error.take();
                }
            }
            if exited {
                handle_pty_exit(
                    exit_err,
                    &mut app,
                    &mut term,
                    &mut reactor,
                    &mut fd_reactor,
                    &mut held_key,
                    &mut last_grid_input,
                    &mut pending_term_resize,
                    &mut pty_coalesce,
                );
            }
        }

        if pty_coalesce.is_due(Instant::now()) {
            pty_coalesce.clear();
            if frame_cb_in_flight {
                pending_frame_redraw = true;
            } else {
                app.dirty = true;
            }
        }

        if app.title_dirty {
            let title = app.window_title();
            if title != last_title {
                window.set_title(&title);
                last_title = title;
            }
            app.title_dirty = false;
        }

        if needs_resize {
            let (w, h) = window.phys_size();
            if (w, h) != vk.extent() {
                vk.resize(w, h)?;
            }
            app.width = w;
            app.height = h;
            app.scale = window.scale();
            app.recompute_layout_metrics();
            needs_resize = false;
            app.dirty = true;
        }

        if app.dirty {
            // Sync PTY dimensions BEFORE building the draw list (eliminates 1-frame resize lag).
            // While dragging the rail divider, throttle PTY SIGWINCH to ~30ms and flush immediately on release.
            app.recompute_layout_metrics();
            if let Some(t) = term.as_mut()
                && app.term_rect[2] > 20.0
                && app.term_rect[3] > 20.0
            {
                let key = (
                    app.term_rect[2].to_bits(),
                    app.term_rect[3].to_bits(),
                    app.term_font_px.to_bits(),
                );
                if key != last_grid_input {
                    if !app.dragging_divider
                        || last_term_resize.elapsed() >= Duration::from_millis(30)
                    {
                        last_grid_input = key;
                        last_term_resize = Instant::now();
                        pending_term_resize = false;
                        let (cols, rows) = compute_grid_size(
                            &mut text,
                            app.term_rect[2],
                            app.term_rect[3],
                            app.term_font_px,
                        );
                        let xpx = app.term_rect[2].round().clamp(0.0, u16::MAX as f32) as u16;
                        let ypx = app.term_rect[3].round().clamp(0.0, u16::MAX as f32) as u16;
                        t.resize(cols, rows, xpx, ypx);
                    } else {
                        pending_term_resize = true;
                    }
                } else {
                    pending_term_resize = false;
                }
            }

            let tf = Instant::now();
            vk.set_transparent(&window, app.needs_transparency());
            pty_coalesce.clear();
            text.maybe_reset_atlas();
            app.prepare_media_tiles(&mut rig.thumbs);
            app.build_draw_list(&mut text, &mut dl, term.as_ref());
            window.set_cursor_shape(app.cursor_shape());

            // Attach wl_surface.frame atomically to vkQueuePresentKHR's commit (no extra surface.commit).
            if window.arm_frame_callback() {
                frame_cb_in_flight = true;
            }
            pending_frame_redraw = false;

            let atlas = text.peek_atlas_upload(GLYPH_STAGING_ROWS);
            match vk.render_rgba(app.clear_rgba(vk.is_transparent()), &dl.prims, atlas)? {
                true => {
                    if let Some(up) = atlas {
                        text.commit_atlas_upload(up.y1, up.clear);
                    }
                    app.last_cpu_us = tf.elapsed().as_micros() as u64;
                    app.last_prims = dl.prims.len();
                    app.frame += 1;
                    app.dirty = false;
                    if text.has_pending_upload()
                        || vk.has_pending_tile_uploads()
                        || vk.has_pending_stage_upload()
                    {
                        if frame_cb_in_flight {
                            pending_frame_redraw = true;
                        } else {
                            window.request_frame();
                            frame_cb_in_flight = true;
                            pending_frame_redraw = true;
                        }
                    }
                }
                false => {
                    needs_resize = true;
                }
            }

            // Dispatch any post-render actions AFTER resetting `app.dirty` so newly set dirty flags stick.
            let post_actions = app.take_actions();
            if !post_actions.is_empty() {
                dispatch_actions(
                    post_actions,
                    &mut client,
                    &mut app,
                    &mut term,
                    &mut text,
                    &mut reactor,
                    &mut fd_reactor,
                    &mut held_key,
                    &mut last_grid_input,
                    &mut pending_term_resize,
                    &mut pty_coalesce,
                    &mut rig,
                );
            }
            app.term_mouse_reporting =
                term.as_ref().is_some_and(EmbeddedTerm::mouse_reporting_active);
            // If post_actions queued immediate work (e.g. AttachTerm set app.dirty = true),
            // loop immediately instead of blocking in reactor.wait_window(-1).
            if app.dirty {
                fd_reactor.sync(&mut reactor, &client, term.as_ref());
                continue;
            }
        }

        fd_reactor.sync(&mut reactor, &client, term.as_ref());

        // Zero-idle-wakeup microsecond timer discipline: exact deadlines when active, 0us (disarmed) when idle.
        let now = Instant::now();
        let mut desired_timer_us: Option<u64> = None;
        let mut consider_timer_us = |us: u64| {
            if us > 0 {
                desired_timer_us = Some(desired_timer_us.map_or(us, |cur| cur.min(us)));
            }
        };
        let dur_to_us = |d: Duration| -> u64 { d.as_micros().clamp(1, u64::MAX as u128) as u64 };
        if app.has_active_throbber() {
            let due = *next_anim_at.get_or_insert_with(|| now + Duration::from_millis(100));
            consider_timer_us(dur_to_us(due.saturating_duration_since(now)));
        } else {
            next_anim_at = None;
        }
        if let Some(toast_dl) = app.toast_deadline() {
            consider_timer_us(dur_to_us(toast_dl.saturating_duration_since(now)));
        }
        let (repeat_rate, repeat_delay) = window.repeat_info();
        if repeat_rate <= 0 {
            held_key = None;
        }
        let repeat_delay_ms = repeat_delay.max(50) as u64;
        let repeat_interval_ms = if repeat_rate > 0 {
            (1000 / repeat_rate as u64).max(10)
        } else {
            0
        };

        if let Some(hk) = held_key.as_ref()
            && repeat_rate > 0
        {
            let elapsed = now.saturating_duration_since(hk.pressed_at);
            let delay_dur = Duration::from_millis(repeat_delay_ms);
            let rem = if elapsed < delay_dur {
                delay_dur.saturating_sub(elapsed)
            } else {
                let since_fire = now.saturating_duration_since(hk.last_fired);
                Duration::from_millis(repeat_interval_ms).saturating_sub(since_fire)
            };
            consider_timer_us(dur_to_us(rem));
        }
        if let Some(deadline) = pty_coalesce.next_deadline() {
            consider_timer_us(dur_to_us(deadline.saturating_duration_since(now)));
        }
        if let Some(deadline) = term.as_ref().and_then(EmbeddedTerm::sync_deadline) {
            consider_timer_us(dur_to_us(deadline.saturating_duration_since(now)));
        }
        if pending_term_resize {
            let rem = Duration::from_millis(30).saturating_sub(last_term_resize.elapsed());
            consider_timer_us(dur_to_us(rem));
        }
        if !client.is_connected() {
            consider_timer_us(2_000_000);
        }
        reactor.set_timer_oneshot_us(TOK_TIMER, desired_timer_us.unwrap_or(0));

        let wait = reactor.wait_window(&mut window, &mut events, -1);
        if wait.count > 0 {
            let mut timer_ready = false;
            let mut watch_ready = false;
            let mut rpc_ready = false;
            let mut pty_ready = false;
            let mut thumb_ready = false;
            let mut stage_ready = false;
            let mut media_ready = false;

            for ev in &events[..wait.count] {
                match ev.token {
                    TOK_TIMER => timer_ready = true,
                    TOK_WATCH => watch_ready = true,
                    TOK_RPC => rpc_ready = true,
                    TOK_PTY => pty_ready = true,
                    TOK_THUMB => thumb_ready = true,
                    TOK_STAGE => stage_ready = true,
                    TOK_MEDIA => media_ready = true,
                    _ => {}
                }
            }

            let mut media_redraw = false;
            if thumb_ready {
                rig.thumbs.drain_eventfd();
                for (x, y, w, h, rgba) in rig.thumbs.poll_decoded(app.frame) {
                    vk.queue_tile_upload(x, y, w, h, rgba);
                    media_redraw = true;
                }
            }
            if stage_ready {
                rig.stage.drain_eventfd();
                for ev in rig.stage.poll_events() {
                    match ev {
                        StageEvent::Frame(frame) => {
                            let step = rig.composer.on_frame(
                                frame.generation,
                                frame.width,
                                frame.height,
                                frame.rgba,
                            );
                            media_redraw |= rig.apply_step(step, &mut app, &mut vk);
                        }
                        StageEvent::Failed {
                            generation,
                            message,
                        } => {
                            if let Some(token) = rig.composer.on_failed(generation) {
                                app.on_gallery_stage_failed(token, message);
                            }
                        }
                        StageEvent::Ended { .. } => {}
                    }
                }
            }
            if media_ready {
                for ev in rig.worker.drain() {
                    match ev {
                        WorkerEvent::Fetched { id, path } => app.on_media_fetched(id, path),
                        WorkerEvent::FetchFailed { id, message } => {
                            app.on_media_fetch_failed(id, message);
                        }
                        WorkerEvent::Evicted(ids) => app.on_media_evicted(ids),
                        WorkerEvent::Composed(up) => {
                            if rig.composer.is_current(up.token)
                                && app.gallery_wants_stage(up.token)
                            {
                                vk.queue_stage_upload(up.width, up.height, up.rgba);
                                app.on_gallery_stage_ready(up.token, up.uvs);
                                media_redraw = true;
                            }
                        }
                    }
                }
            }
            if media_redraw {
                if frame_cb_in_flight {
                    pending_frame_redraw = true;
                } else {
                    app.dirty = true;
                }
            }

            if pty_ready {
                let mut exited = false;
                let mut exit_err = None;
                if let Some(t) = term.as_mut() {
                    t.flush_writes();
                    let outcome = t.poll_read();
                    if outcome.changed && !t.exited {
                        if frame_cb_in_flight {
                            pending_frame_redraw = true;
                            pty_coalesce.clear();
                        } else if outcome.sync_completed {
                            pty_coalesce.clear();
                            app.dirty = true;
                        } else {
                            let now = Instant::now();
                            pty_coalesce.note_chunk(now);
                            if pty_coalesce.is_due(now) {
                                pty_coalesce.clear();
                                app.dirty = true;
                            }
                        }
                    }
                    if t.exited {
                        exited = true;
                        exit_err = t.exit_error.take();
                    }
                }
                if exited {
                    handle_pty_exit(
                        exit_err,
                        &mut app,
                        &mut term,
                        &mut reactor,
                        &mut fd_reactor,
                        &mut held_key,
                        &mut last_grid_input,
                        &mut pending_term_resize,
                        &mut pty_coalesce,
                    );
                }
                app.term_mouse_reporting =
                    term.as_ref().is_some_and(EmbeddedTerm::mouse_reporting_active);
            }

            if watch_ready {
                for resp in client.poll_watch() {
                    app.handle_response(resp);
                }
                if !client.is_connected() {
                    app.set_connected(false);
                }
            }

            if rpc_ready {
                for resp in client.flush_and_poll_rpc() {
                    app.handle_response(resp);
                }
                if !client.is_connected() {
                    app.set_connected(false);
                }
            }

            if timer_ready {
                reactor.drain_timer(TOK_TIMER);
                let now = Instant::now();
                if pty_coalesce.is_due(now) {
                    pty_coalesce.clear();
                    if frame_cb_in_flight {
                        pending_frame_redraw = true;
                    } else {
                        app.dirty = true;
                    }
                }
                if let Some(t) = term.as_mut()
                    && t.expire_sync_if_due(now)
                {
                    pty_coalesce.clear();
                    if frame_cb_in_flight {
                        pending_frame_redraw = true;
                    } else {
                        app.dirty = true;
                    }
                }
                if pending_term_resize
                    && last_term_resize.elapsed() >= Duration::from_millis(30)
                {
                    app.dirty = true;
                }
                if !client.is_connected() && last_reconnect.elapsed() >= Duration::from_secs(2)
                {
                    last_reconnect = now;
                    if client.try_reconnect() {
                        app.set_connected(true);
                        app.notify("DAEMON", "reconnected to veltermd");
                    }
                }
                if let Some(hk) = held_key.as_mut()
                    && repeat_rate > 0
                    && now.duration_since(hk.pressed_at)
                        >= Duration::from_millis(repeat_delay_ms)
                    && now.duration_since(hk.last_fired)
                        >= Duration::from_millis(repeat_interval_ms)
                {
                    hk.last_fired = now;
                    let prev_focus = app.focus;
                    let prev_overlay = std::mem::discriminant(&app.overlay);
                    let prev_modal = app.is_text_input_active();
                    app.handle_key(hk.keycode, hk.modifiers, hk.text);
                    if app.focus != prev_focus
                        || std::mem::discriminant(&app.overlay) != prev_overlay
                        || app.is_text_input_active() != prev_modal
                    {
                        held_key = None;
                    }
                }
                let throbber_due = app.has_active_throbber()
                    && next_anim_at.is_some_and(|due| now >= due);
                if throbber_due {
                    next_anim_at = Some(now + Duration::from_millis(100));
                }
                let toast_due = app.toast_deadline().is_some_and(|dl| now >= dl);
                if (throbber_due || toast_due) && app.tick_anim(now, throbber_due) {
                    if frame_cb_in_flight {
                        pending_frame_redraw = true;
                    } else {
                        app.dirty = true;
                    }
                }
            }
        }

        let mut cursor_dirty = false;
        for ev in window.dispatch_pending()? {
            match ev {
                WindowEvent::Frame => {
                    frame_cb_in_flight = false;
                    if pending_frame_redraw || app.dirty || text.has_pending_upload() {
                        app.dirty = true;
                        pending_frame_redraw = false;
                    }
                    // Do NOT forward WindowEvent::Frame to app.handle_event (which unconditionally
                    // sets app.dirty = true and would trigger an idle render loop).
                    continue;
                }
                WindowEvent::Resize { .. } => {
                    needs_resize = true;
                    last_grid_input = (0, 0, 0);
                    pending_term_resize = false;
                }
                WindowEvent::PointerMove { .. }
                | WindowEvent::PointerScroll { .. }
                | WindowEvent::PointerLeave => cursor_dirty = true,
                WindowEvent::PointerButton { .. } => {
                    cursor_dirty = true;
                    held_key = None;
                }
                WindowEvent::KeyboardLeave => {
                    held_key = None;
                }
                WindowEvent::Key {
                    keycode,
                    pressed,
                    modifiers,
                    text: ch,
                } => {
                    let prev_focus = app.focus;
                    let prev_overlay = std::mem::discriminant(&app.overlay);
                    let prev_modal = app.is_text_input_active();
                    app.handle_event(ev);
                    let mode_changed = app.focus != prev_focus
                        || std::mem::discriminant(&app.overlay) != prev_overlay
                        || app.is_text_input_active() != prev_modal;

                    if !pressed {
                        if held_key.as_ref().is_some_and(|hk| hk.keycode == keycode)
                            || is_non_repeating_key(keycode, modifiers)
                        {
                            held_key = None;
                        }
                    } else if mode_changed
                        || repeat_rate <= 0
                        || is_non_repeating_key(keycode, modifiers)
                    {
                        held_key = None;
                    } else if app.is_key_repeatable(keycode, modifiers, ch) {
                        let now = Instant::now();
                        held_key = Some(HeldKey {
                            keycode,
                            modifiers,
                            text: ch,
                            pressed_at: now,
                            last_fired: now,
                        });
                    } else {
                        held_key = None;
                    }
                    continue;
                }
                _ => {}
            }
            app.handle_event(ev);
        }
        if cursor_dirty {
            window.set_cursor_shape(app.cursor_shape());
        }
    }

    // Drain and synchronously flush any pending RPC requests (e.g. `:qa` -> `Request::Quit`)
    // before exiting so `veltermd` reliably receives shutdown commands.
    for action in app.take_actions() {
        if let UiAction::Rpc(req) = action {
            let _ = client.send(&req);
        }
    }
    client.flush_blocking(Duration::from_millis(150));

    Ok(())
}
