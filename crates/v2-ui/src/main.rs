//! `velterm-v2` — Bare Metal / Vulkan 1.3 single-draw-call native SDK coding workspace
//! built on `vellum`, achieving 0.0 idle wakeups/sec via `Reactor` + `WakerSender`.

mod app;
mod icons;
mod pty;
mod runtime;

use app::App;
use runtime::SdkRuntime;
use std::path::PathBuf;
use std::time::{Duration, Instant};
use vellum::gpu::{GLYPH_STAGING_ROWS, MAX_PRIMS, Renderer};
use vellum::prim::DrawList;
use vellum::reactor::{INTEREST_READ, Reactor, ReactorEvent};
use vellum::text::TextEngine;
use vellum::theme::to_rgb3;
use vellum::waker::Waker;
use vellum::window::Window;

#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

const TOK_TIMER: u64 = 1;
const TOK_WAKER: u64 = 2;

const COALESCE_LOWER: Duration = Duration::from_micros(500);
const COALESCE_UPPER: Duration = Duration::from_micros(8333);

#[derive(Default)]
struct FrameCoalescer {
    lower: Option<Instant>,
    upper: Option<Instant>,
}

impl FrameCoalescer {
    fn note_delta(&mut self, now: Instant) {
        self.lower = Some(now + COALESCE_LOWER);
        self.upper.get_or_insert(now + COALESCE_UPPER);
    }

    fn clear(&mut self) {
        self.lower = None;
        self.upper = None;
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

fn main() -> Result<(), Box<dyn std::error::Error>> {
    vellum::disable_thp();

    let initial_cwd = std::env::args()
        .nth(1)
        .map(PathBuf::from)
        .filter(|p| p.is_dir())
        .or_else(|| std::env::current_dir().ok())
        .unwrap_or_else(|| PathBuf::from("."));

    let mut window = Window::connect_sized("Velterm v2 — SDK Workspace", "velterm-v2", 1360, 860)
        .map_err(|e| format!("window init failed: {e}"))?;
    let mut gpu = Renderer::new(c"velterm-v2", &window, false, false)
        .map_err(|e| format!("gpu init failed: {e}"))?;

    let waker = Waker::new()?;
    let rt = SdkRuntime::spawn(waker.sender());

    let mut reactor = Reactor::new()?;
    reactor.add_fd(waker.raw_fd(), INTEREST_READ, TOK_WAKER);

    let (pw, ph) = window.phys_size();
    let mut app = App::new(pw as f32, ph as f32, window.scale(), initial_cwd, waker.sender());
    let mut text = TextEngine::new();
    let mut dl = DrawList::new(MAX_PRIMS);
    let mut coalescer = FrameCoalescer::default();
    let mut events = [ReactorEvent::default(); 32];

    while !app.quit {
        let now = Instant::now();
        app.tick_timers(now);

        if coalescer.is_due(now) {
            coalescer.clear();
            app.dirty = true;
        }

        if app.dirty {
            app.dirty = false;
            let (pw, ph) = window.phys_size();
            if gpu.extent() != (pw, ph) {
                let _ = gpu.resize(pw, ph);
            }
            app.width = pw as f32;
            app.height = ph as f32;
            app.scale = window.scale();

            text.maybe_reset_atlas();
            app.draw(&mut dl, &mut text);

            let upload = text.peek_atlas_upload(GLYPH_STAGING_ROWS);
            let clear_rgb = to_rgb3(app.theme.palette().bg);
            match gpu.render(clear_rgb, &dl.prims, upload) {
                Ok(rendered) => {
                    if rendered && let Some(u) = upload {
                        text.commit_atlas_upload(u.y1, u.clear);
                    }
                }
                Err(e) => {
                    eprintln!("velterm-v2 render error: {e}");
                }
            }
        }

        // Arm single minimum upcoming deadline (0 => disarmed => 0.0 idle wakeups/sec!)
        let next_deadline = match (app.next_timer_deadline(), coalescer.next_deadline()) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
        let timeout_us = next_deadline
            .map(|d| d.saturating_duration_since(Instant::now()).as_micros().max(1) as u64)
            .unwrap_or(0);
        reactor.set_timer_oneshot_us(TOK_TIMER, timeout_us);

        let wait = reactor.wait_window(&mut window, &mut events, -1);
        for ev in events.iter().take(wait.count) {
            match ev.token {
                TOK_WAKER => {
                    waker.drain();
                    let batch = rt.drain_events();
                    if !batch.is_empty() {
                        for re in batch {
                            app.handle_runtime_event(re, &rt);
                        }
                        coalescer.note_delta(Instant::now());
                    }
                }
                TOK_TIMER => {
                    reactor.drain_timer(TOK_TIMER);
                }
                _ => {}
            }
        }

        if let Ok(win_events) = window.poll_events() {
            for wev in win_events {
                app.handle_event(wev, &mut text, &rt);
            }
            window.set_cursor_shape(app.cursor_shape());
        }
    }

    Ok(())
}
