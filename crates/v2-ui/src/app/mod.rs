//! `velterm-v2` — Native SDK-first Universal UI state, hit-testing, Vim CommandBar,
//! SDF vector icons, clickable inline diff review comments, multi-host 1:N P2P status,
//! and single-draw-call Vellum GPU renderer (matching the visually verified `v3` mock).

mod composer;
mod diff;
mod events;
mod popovers;
mod rail;
mod timeline;

use events::command_suggestions;
use timeline::{code_span_color, word_bounds_x};

use crate::icons::{
    draw_chevron_icon, draw_close_icon, draw_comment_icon, draw_diff_icon, draw_expand_icon,
    draw_plus_icon, draw_rewind_icon, draw_send_icon, draw_sidebar_icon, draw_terminal_icon,
};
use crate::pty::EmbeddedPty;
use crate::runtime::{HostStatus, HydratedThread, RuntimeCmd, RuntimeEvent, SdkRuntime};
use std::collections::HashMap;
use std::path::PathBuf;
use std::time::{Duration, Instant};
use vellum::clipboard::{read_clipboard, read_clipboard_image, write_clipboard};
use vellum::cmdbar::{CommandBar, CommandBarEvent, Suggestion};
use vellum::color::Color;
use vellum::event::{
    BTN_LEFT, CursorShape, KEY_A, KEY_B, KEY_BACKSPACE, KEY_C, KEY_D, KEY_DELETE, KEY_DOWN,
    KEY_END, KEY_ENTER, KEY_ESC, KEY_HOME, KEY_J, KEY_K, KEY_KPENTER, KEY_LEFT, KEY_N, KEY_RIGHT,
    KEY_SEMICOLON, KEY_T, KEY_TAB, KEY_UP, KEY_V, KEY_W, KEY_Y, KEY_Z, Modifiers, WindowEvent,
};
use vellum::geom::{Rect, Sides, anchor_popover};
use vellum::prim::DrawList;
use vellum::style::{
    ACCENT_BAR_W, BAR_H, FONT_BODY, FONT_META, FONT_MICRO, FONT_TITLE, R_MD, R_NONE, R_SM,
    baseline_center, draw_modal_card, draw_modal_scrim,
};
use vellum::text::{FontFace, TextEngine};
use vellum::theme::{Palette, ThemeKind};
use vellum::waker::WakerSender;
use vellum::widgets::{HitList, ScrollbarGeom};
use velterm_core::model::{DiffFile, DiffLineKind};
use velterm_harness::checkpoints::CheckpointRecord;
use velterm_harness::store::QueuedPrompt;
use velterm_harness::suggestions::{
    NextPromptContext, SlashItem, SlashKind, discover_slash_commands, discover_workspace_files,
    filter_slash_commands, filter_workspace_files, suggest_next_prompts,
};
use velterm_harness::worktrees::{BranchStatus, inspect_branch_status};
use velterm_harness::{
    AccountDescriptor, ApprovalKind, AuthState, DriverKind, NormalizedEvent, PermissionMode,
    RuntimeReply, ToolStatus, TurnOutcome,
};
use velterm_layout::composer::MultilineComposer;
use velterm_layout::markdown::{
    MdBlock, SpanStyle, StyledSpan, highlight_code_line_for_lang, lang_from_path, parse_markdown,
    wrap_styled_spans, wrap_text,
};

const RAIL_W: f32 = 258.0;
const HEADER_H: f32 = 38.0;
const MAX_TIMELINE_W: f32 = 740.0;
const COMPOSER_H: f32 = 104.0;
const PTY_DRAWER_H: f32 = 228.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UiMode {
    Nav,
    Compose,
    Term,
    Cmd,
    DiffComment,
    ModelSearch,
}

impl UiMode {
    const fn label(self) -> &'static str {
        match self {
            Self::Nav => "NAV",
            Self::Compose => "COMPOSE",
            Self::Term => "TERM",
            Self::Cmd => "CMD",
            Self::DiffComment => "REVIEW",
            Self::ModelSearch => "MODELS",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ThreadStatus {
    Idle,
    Working,
    Waiting,
    Finished,
    Errored,
}

#[derive(Debug, Clone)]
pub struct ToolStep {
    pub item_id: String,
    pub name: String,
    pub target: String,
    pub status: ToolStatus,
    pub output: String,
    pub expanded: bool,
}

#[derive(Debug, Clone)]
pub struct ApprovalItem {
    pub req_id: String,
    pub kind: ApprovalKind,
    pub summary: String,
    pub detail: String,
    pub resolved: Option<bool>,
}

#[derive(Debug, Clone)]
pub struct TurnView {
    pub is_user: bool,
    #[allow(dead_code)]
    pub turn_id: String,
    pub account_id: String,
    pub model: Option<String>,
    pub thinking: String,
    pub thinking_expanded: bool,
    pub text: String,
    pub tools: Vec<ToolStep>,
    pub tools_expanded: bool,
    pub approval: Option<ApprovalItem>,
    pub checkpoint: Option<CheckpointRecord>,
}

#[derive(Debug, Clone)]
struct SelectableLine {
    content_y_top: f32,
    content_y_bot: f32,
    x_left: f32,
    x_right: f32,
    text: String,
}

#[derive(Debug, Clone)]
struct TimelineSelection {
    thread_id: String,
    anchor_x: f32,
    anchor_y: f32,
    focus_x: f32,
    focus_y: f32,
    dragging: bool,
}

#[derive(Debug, Clone)]
pub struct DiffReviewComment {
    pub file_path: String,
    pub line_idx: usize,
    pub line_text: String,
    pub note: String,
}

#[derive(Debug, Clone)]
pub struct DiffDraft {
    pub file_path: String,
    pub line_idx: usize,
    pub line_text: String,
    pub input: String,
}

#[derive(Debug, Clone)]
pub struct ThreadView {
    pub id: String,
    pub host_id: String,
    pub account_id: String,
    pub model: Option<String>,
    pub title: String,
    pub cwd: PathBuf,
    pub branch: String,
    pub native_session_id: Option<String>,
    pub status: ThreadStatus,
    pub turns: Vec<TurnView>,
    pub checkpoints: Vec<CheckpointRecord>,
    pub diff_files: Vec<DiffFile>,
    pub diff_comments: Vec<DiffReviewComment>,
    pub scroll_y: f32,
    pub sticky_bottom: bool,
    pub active_turn_id: Option<String>,
    pub queued_prompts: Vec<QueuedPrompt>,
    pub branch_status: Option<BranchStatus>,
    pub pending_handoff: Option<String>,
    pub next_suggestions: Vec<String>,
    pub input_tokens: u64,
    pub output_tokens: u64,
}

impl ThreadView {
    fn pending_question(&self) -> Option<(String, String)> {
        self.turns.iter().rev().find_map(|tu| {
            tu.approval.as_ref().and_then(|ap| {
                if ap.resolved.is_none() && ap.kind == ApprovalKind::UserQuestion {
                    Some((ap.req_id.clone(), ap.detail.clone()))
                } else {
                    None
                }
            })
        })
    }

    fn additions(&self) -> usize {
        self.checkpoints
            .last()
            .map(|c| c.additions)
            .unwrap_or_else(|| self.diff_files.iter().map(|f| f.additions).sum())
    }

    fn deletions(&self) -> usize {
        self.checkpoints
            .last()
            .map(|c| c.deletions)
            .unwrap_or_else(|| self.diff_files.iter().map(|f| f.deletions).sum())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum HitTarget {
    HostFilter(String),
    Thread(String),
    DeleteThread(String),
    NewThread,
    NewWorktree,
    ForkThread(Option<u32>),
    ToggleRail,
    ToggleDiff,
    TogglePty,
    ToggleDiffModal,
    FocusComposer,
    SendPrompt,
    ToggleAcctPopover,
    PickAccount(String),
    ToggleModelPopover,
    PickModel(Option<String>),
    ToggleHostsPopover,
    ReconnectHost(String),
    CopyLocalNodeId,
    OpenPairCmd,
    SyncVaultNow,
    PickSlash(usize),
    PickFile(usize),
    LoginAccount(String, String),
    LogoutAccount(String, String),
    RemoveAccount(String, String),
    RefreshAccounts,
    OpenAddAccountCmd,
    CyclePermMode,
    ApproveOnce(String, String),
    ApproveSession(String, String),
    DenyApproval(String, String),
    ToggleThinking(usize),
    ToggleTools(usize),
    ToggleToolOutput(usize, usize),
    CopyCode(String),
    CopyTurn(usize),
    DiffFile(usize),
    DiffLine(usize),
    SendDiffComments,
    ClearDiffComments,
    RewindLatest,
    OpenCmdBar,
    SteerNow,
    DropNextQueued,
    CancelQueue,
    CloseDiff,
    FocusPtyInput,
}

pub struct App {
    pub theme: ThemeKind,
    pub quit: bool,
    pub dirty: bool,
    pub width: f32,
    pub height: f32,
    pub scale: f32,
    pub mode: UiMode,
    pub rail_open: bool,
    pub diff_open: bool,
    pub diff_modal: bool,
    pub pty_open: bool,
    pub acct_popover_open: bool,
    pub model_popover_open: bool,
    pub hosts_popover_open: bool,
    pub model_scroll_y: f32,
    pub model_search: String,
    pub model_sel_idx: usize,
    pub local_node_id: String,
    pub local_cluster_room: String,
    pub host_filter: String,
    pub perm_mode: PermissionMode,
    pub hosts: Vec<HostStatus>,
    pub accounts: Vec<AccountDescriptor>,
    pub threads: Vec<ThreadView>,
    pub active_thread_idx: usize,
    pub diff_file_idx: usize,
    pub diff_scroll_y: f32,
    pub diff_draft: Option<DiffDraft>,
    pub composer: MultilineComposer,
    pub slash_catalog: Vec<SlashItem>,
    pub slash_sel_idx: usize,
    pub slash_dismissed: bool,
    pub workspace_files: Vec<String>,
    pub workspace_files_cwd: PathBuf,
    pub file_sel_idx: usize,
    pub file_dismissed: bool,
    pub suggestion_idx: usize,
    pub cmdbar: CommandBar,
    timeline_rect: [f32; 4],
    selectable_lines: Vec<SelectableLine>,
    timeline_sel: Option<TimelineSelection>,
    ptys: HashMap<String, EmbeddedPty>,
    waker: WakerSender,
    hits: HitList<HitTarget>,
    hovered: Option<HitTarget>,
    pub pointer: (f32, f32),
    pub window_focused: bool,
    pub toast: Option<(String, bool, Instant)>,
    pub last_prim_count: usize,
    pub last_frame_ms: f32,
}

impl App {
    pub fn new(
        width: f32,
        height: f32,
        scale: f32,
        initial_cwd: PathBuf,
        waker: WakerSender,
    ) -> Self {
        let branch = SdkRuntime::detect_branch(&initial_cwd);
        let fallback_accounts = vec![AccountDescriptor {
            account_id: "claude-personal".to_owned(),
            host_id: "local".to_owned(),
            driver: DriverKind::Claude,
            binary: "claude".to_owned(),
            display_name: "Claude · Primary".to_owned(),
            accent_rgba: 0xe87a_35ff,
            continuation_key: "claude:personal".to_owned(),
            isolation_label: "CLAUDE_CONFIG_DIR".to_owned(),
            auth_state: AuthState::Checking,
            identity_detail: Some("Probing local CLI auth...".to_owned()),
            config_dir_display: Some("~/.claude".to_owned()),
            default_model: None,
            models: Vec::new(),
            quotas: Vec::new(),
        }];

        let title = initial_cwd
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("workspace")
            .to_owned();

        let slash_catalog = discover_slash_commands(&initial_cwd);
        let workspace_files = discover_workspace_files(&initial_cwd, 1500);
        let workspace_files_cwd = initial_cwd.clone();
        let initial_branch_status = inspect_branch_status(&initial_cwd);
        let initial_suggestions = suggest_next_prompts(&NextPromptContext {
            is_empty_thread: true,
            ..Default::default()
        });
        let initial_thread = ThreadView {
            id: velterm_harness::next_id("thr"),
            host_id: "local".to_owned(),
            account_id: "claude-personal".to_owned(),
            model: None,
            title: format!("{title} — SDK workspace"),
            cwd: initial_cwd,
            branch,
            native_session_id: None,
            status: ThreadStatus::Idle,
            turns: vec![TurnView {
                is_user: false,
                turn_id: "welcome".to_owned(),
                account_id: "claude-personal".to_owned(),
                model: None,
                thinking: String::new(),
            thinking_expanded: false,
                text: "Native SDK-first workspace ready on Vellum GPU (1 draw call, 0.0 idle wakeups).\n\n- Type below to send a real turn over **Claude Code**, **ACP (`agy`)**, **Codex (`app-server`)**, or **OpenCode**.\n- Type `/` in the composer for live slash & skill autocompletion, or press `Tab` to accept a next-prompt suggestion.\n- Press `:` for Vim commands (`:theme atelier`, `:diff`, `:pty`, `:ship`, `:pair`, `:vault-sync`)."
                    .to_owned(),
                tools: Vec::new(),
                tools_expanded: false,
                approval: None,
                checkpoint: None,
            }],
            checkpoints: Vec::new(),
            diff_files: Vec::new(),
            diff_comments: Vec::new(),
            scroll_y: 0.0,
            sticky_bottom: true,
            active_turn_id: None,
            queued_prompts: Vec::new(),
            branch_status: initial_branch_status,
            pending_handoff: None,
            next_suggestions: initial_suggestions,
            input_tokens: 0,
            output_tokens: 0,
        };

        let mut cmdbar = CommandBar::new(
            ':',
            "CMD",
            "theme | diff | pty | ship | add-host | vault-sync | oauth | rewind | q",
        );
        cmdbar.set_suggestions(command_suggestions(""));

        let local_host = HostStatus {
            host_id: "local".to_owned(),
            label: "local".to_owned(),
            node_id: String::new(),
            route_label: "Local".to_owned(),
            endpoint: Some("in-process".to_owned()),
            rtt_ms: 0.0,
            online: true,
            reconnecting: false,
            reconnects: 0,
            accent_rgba: 0x4ade_80ff,
        };

        Self {
            theme: ThemeKind::Monolith,
            quit: false,
            dirty: true,
            width,
            height,
            scale: scale.max(1.0),
            mode: UiMode::Compose,
            rail_open: true,
            diff_open: false,
            diff_modal: false,
            pty_open: false,
            acct_popover_open: false,
            model_popover_open: false,
            hosts_popover_open: false,
            model_scroll_y: 0.0,
            model_search: String::new(),
            model_sel_idx: 0,
            local_node_id: String::new(),
            local_cluster_room: String::new(),
            host_filter: "all".to_owned(),
            perm_mode: PermissionMode::Ask,
            hosts: vec![local_host],
            accounts: fallback_accounts,
            threads: vec![initial_thread],
            active_thread_idx: 0,
            diff_file_idx: 0,
            diff_scroll_y: 0.0,
            diff_draft: None,
            composer: MultilineComposer::new(),
            slash_catalog,
            slash_sel_idx: 0,
            slash_dismissed: false,
            workspace_files,
            workspace_files_cwd,
            file_sel_idx: 0,
            file_dismissed: false,
            suggestion_idx: 0,
            cmdbar,
            timeline_rect: [0.0; 4],
            selectable_lines: Vec::new(),
            timeline_sel: None,
            ptys: HashMap::new(),
            waker,
            hits: HitList::new(),
            hovered: None,
            pointer: (0.0, 0.0),
            window_focused: true,
            toast: None,
            last_prim_count: 0,
            last_frame_ms: 0.0,
        }
    }

    pub fn cursor_shape(&self) -> CursorShape {
        let (x, y) = self.pointer;
        let hit_cur = self.hits.cursor_at(x, y);
        if hit_cur != CursorShape::Default {
            return hit_cur;
        }
        if Rect::from(self.timeline_rect).contains(x, y) {
            return CursorShape::Text;
        }
        CursorShape::Default
    }

    pub fn active_thread(&self) -> &ThreadView {
        &self.threads[self.active_thread_idx.min(self.threads.len().saturating_sub(1))]
    }

    pub fn active_thread_mut(&mut self) -> &mut ThreadView {
        let idx = self.active_thread_idx.min(self.threads.len().saturating_sub(1));
        &mut self.threads[idx]
    }

    fn account_by_id(&self, id: &str) -> Option<&AccountDescriptor> {
        self.accounts.iter().find(|a| a.account_id == id)
    }

    fn host_by_id(&self, id: &str) -> Option<&HostStatus> {
        self.hosts.iter().find(|h| h.host_id == id)
    }

    fn is_hovered(&self, tgt: &HitTarget) -> bool {
        self.hovered.as_ref() == Some(tgt)
    }

    pub fn set_toast(&mut self, msg: impl Into<String>, is_err: bool) {
        self.toast = Some((msg.into(), is_err, Instant::now() + Duration::from_millis(3200)));
        self.dirty = true;
    }

    pub fn next_timer_deadline(&self) -> Option<Instant> {
        self.toast.as_ref().map(|(_, _, exp)| *exp)
    }

    pub fn tick_timers(&mut self, now: Instant) {
        if let Some((_, _, exp)) = &self.toast
            && now >= *exp
        {
            self.toast = None;
            self.dirty = true;
        }
    }

    // ==================== SINGLE-DRAW-CALL VELLUM RENDERER ====================
    pub fn draw(&mut self, dl: &mut DrawList, text: &mut TextEngine) {
        let t0 = Instant::now();
        let pal = self.theme.palette();
        let s = self.scale;
        let w = self.width;
        let h = self.height;
        let bdr = (1.0 * s).max(1.0);

        dl.begin(w, h);
        self.hits.clear();

        // Full-window base canvas
        let root = Rect::from_size(w, h);
        dl.fill_rect(root, R_NONE, pal.bg);

        let mut body = root;
        let dock = body.cut_bottom(BAR_H * s);
        let body_h = body.h;

        if self.rail_open {
            let rail = body.cut_left((RAIL_W * s).min(w * 0.34));
            self.draw_rail(dl, text, &pal, rail.to_array(), s, bdr);
        }

        let hdr = body.cut_top(HEADER_H * s);
        self.draw_header(dl, text, &pal, hdr.to_array(), s, bdr);

        let diff_rect = if self.diff_open && !self.diff_modal {
            let diff_w = (body.w * 0.42).clamp(280.0 * s, 440.0 * s);
            Some(body.cut_right(diff_w))
        } else {
            None
        };

        let pty_rect = if self.pty_open {
            let pty_h = (PTY_DRAWER_H * s).min(body.h * 0.4);
            Some(body.cut_bottom(pty_h))
        } else {
            None
        };
        let comp = body.cut_bottom((COMPOSER_H * s).min(body.h * 0.45));
        let tl = body;

        self.draw_timeline(dl, text, &pal, tl.to_array(), s, bdr);
        self.draw_composer(dl, text, &pal, comp.to_array(), s, bdr);
        if let Some(pty) = pty_rect {
            self.draw_pty_drawer(dl, text, &pal, pty.to_array(), s, bdr);
        }
        if let Some(diff) = diff_rect {
            self.draw_diff_pane(dl, text, &pal, diff.to_array(), s, bdr);
        }

        // Floating overlays
        if self.acct_popover_open {
            self.draw_account_popover(
                dl,
                text,
                &pal,
                tl.x + 16.0 * s,
                comp.y - 8.0 * s,
                s,
                bdr,
            );
        }
        if self.model_popover_open {
            self.draw_model_popover(
                dl,
                text,
                &pal,
                tl.x + 16.0 * s,
                comp.y - 8.0 * s,
                s,
                bdr,
            );
        }
        if self.hosts_popover_open {
            self.draw_hosts_popover(
                dl,
                text,
                &pal,
                hdr.x + 16.0 * s,
                hdr.bottom() + 6.0 * s,
                s,
                bdr,
            );
        }
        if !self.slash_matches().is_empty() {
            let col_w = (tl.w - 32.0 * s).min(MAX_TIMELINE_W * s).max(180.0 * s);
            let col_x = tl.x + (tl.w - col_w) * 0.5;
            self.draw_slash_popover(dl, text, &pal, col_x, comp.y - 4.0 * s, col_w, s, bdr);
        } else if !self.file_matches().is_empty() {
            let col_w = (tl.w - 32.0 * s).min(MAX_TIMELINE_W * s).max(180.0 * s);
            let col_x = tl.x + (tl.w - col_w) * 0.5;
            self.draw_file_popover(dl, text, &pal, col_x, comp.y - 4.0 * s, col_w, s, bdr);
        }

        if self.diff_open && self.diff_modal {
            draw_modal_scrim(dl, w, body_h, &pal, 1.0);
            let inset = Rect::from_size(w, body_h).inset_xy(36.0 * s, 24.0 * s);
            let modal = Rect::new(
                inset.x,
                inset.y,
                inset.w.max(240.0 * s),
                inset.h.max(180.0 * s),
            );
            draw_modal_card(dl, modal.x, modal.y, modal.w, modal.h, s, &pal, 1.0);
            self.draw_diff_pane(dl, text, &pal, modal.to_array(), s, bdr);
        }

        // Toast
        if let Some((msg, is_err, _)) = &self.toast {
            let tw =
                (text.measure(FontFace::UiRegular, FONT_META * s, msg) + 24.0 * s).min(w * 0.65);
            let toast = Rect::new(w - tw - 16.0 * s, hdr.bottom() + 10.0 * s, tw, 28.0 * s);
            dl.rect_bordered(
                toast.x,
                toast.y,
                toast.w,
                toast.h,
                R_SM * s,
                pal.sec,
                bdr,
                if *is_err { pal.err } else { pal.acc },
            );
            text.draw_elided(
                dl,
                FontFace::UiRegular,
                FONT_META * s,
                toast.x + 10.0 * s,
                baseline_center(toast.y, toast.h, FONT_META * s),
                toast.w - 20.0 * s,
                pal.fg,
                msg,
            );
        }

        // 26px Unified Vim Bottom Dock
        self.draw_dock(dl, text, &pal, dock.to_array(), s, bdr);

        self.last_prim_count = dl.prims.len();
        self.last_frame_ms = t0.elapsed().as_secs_f32() * 1000.0;
    }

}
