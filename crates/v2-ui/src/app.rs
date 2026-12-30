//! `velterm-v2` — Native SDK-first Universal UI state, hit-testing, Vim CommandBar,
//! SDF vector icons, clickable inline diff review comments, multi-host 1:N P2P status,
//! and single-draw-call Vellum GPU renderer (matching the visually verified `v3` mock).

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
use vellum::event::{
    BTN_LEFT, CursorShape, KEY_A, KEY_B, KEY_BACKSPACE, KEY_C, KEY_D, KEY_DELETE, KEY_DOWN,
    KEY_END, KEY_ENTER, KEY_ESC, KEY_HOME, KEY_J, KEY_K, KEY_KPENTER, KEY_LEFT, KEY_N, KEY_RIGHT,
    KEY_SEMICOLON, KEY_T, KEY_TAB, KEY_UP, KEY_V, KEY_W, KEY_Y, KEY_Z, Modifiers, WindowEvent,
};
use vellum::prim::{DrawList, rgba};
use vellum::style::{
    ACCENT_BAR_W, BAR_H, FONT_BODY, FONT_META, FONT_MICRO, FONT_TITLE, R_MD, R_NONE, R_SM,
    baseline_center, draw_modal_card, draw_modal_scrim,
};
use vellum::text::{FontFace, TextEngine};
use vellum::theme::{Palette, ThemeKind, to_u32};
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
        let [tx, ty, tw, th] = self.timeline_rect;
        if x >= tx && x <= tx + tw && y >= ty && y <= ty + th {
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

    pub fn handle_runtime_event(&mut self, ev: RuntimeEvent, rt: &SdkRuntime) {
        self.dirty = true;
        match ev {
            RuntimeEvent::LocalIdentity {
                node_id,
                cluster_room,
            } => {
                self.local_node_id = node_id.clone();
                self.local_cluster_room = cluster_room;
                if let Some(lh) = self.hosts.iter_mut().find(|h| h.host_id == "local") {
                    lh.node_id = node_id;
                }
            }
            RuntimeEvent::AccountsReady(list) => {
                if !list.is_empty() {
                    let first_id = list[0].account_id.clone();
                    // Keep remote host accounts while replacing local ones
                    let remote: Vec<AccountDescriptor> = self
                        .accounts
                        .iter()
                        .filter(|a| a.host_id != "local")
                        .cloned()
                        .collect();
                    self.accounts = list;
                    self.accounts.extend(remote);
                    if self.account_by_id(&self.active_thread().account_id).is_none() {
                        self.active_thread_mut().account_id = first_id;
                    }
                    let count = self.accounts.len();
                    self.set_toast(format!("Discovered {count} SDK account(s)"), false);
                }
            }
            RuntimeEvent::AccountAuthUpdated {
                account_id,
                auth_state,
                identity_detail,
            } => {
                if let Some(acct) = self
                    .accounts
                    .iter_mut()
                    .find(|a| a.account_id == account_id)
                {
                    acct.auth_state = auth_state;
                    acct.identity_detail = identity_detail;
                }
            }
            RuntimeEvent::RemoteAccountsReady { host_id, accounts } => {
                let n = accounts.len();
                self.accounts.retain(|a| a.host_id != host_id);
                self.accounts.extend(accounts);
                if n > 0 {
                    self.set_toast(format!("Loaded {n} remote account(s) from `{host_id}`"), false);
                }
            }
            RuntimeEvent::RemoteThreadsReady { host_id, threads } => {
                let mut added = 0usize;
                for st in threads {
                    if self.threads.iter().any(|t| t.id == st.thread_id) {
                        continue;
                    }
                    self.threads.push(rebuild_thread_from_hydrated(HydratedThread {
                        thread: st,
                        events: Vec::new(),
                        checkpoints: Vec::new(),
                        queued_prompts: Vec::new(),
                        branch_status: None,
                    }));
                    added += 1;
                }
                if added > 0 {
                    self.set_toast(format!("Synced {added} thread(s) from `{host_id}`"), false);
                }
            }
            RuntimeEvent::HydratedThreads(list) => {
                let mut added = 0usize;
                for h in list {
                    if self.threads.iter().any(|t| t.id == h.thread.thread_id) {
                        continue;
                    }
                    self.threads.push(rebuild_thread_from_hydrated(h));
                    added += 1;
                }
                if added > 0 {
                    self.set_toast(format!("Hydrated {added} persisted thread(s) from SQLite"), false);
                }
            }
            RuntimeEvent::QuotasUpdated { account_id, quotas } => {
                if let Some(acct) = self
                    .accounts
                    .iter_mut()
                    .find(|a| a.account_id == account_id)
                {
                    acct.quotas = quotas;
                }
            }
            RuntimeEvent::ModelsUpdated { account_id, models } => {
                if let Some(acct) = self
                    .accounts
                    .iter_mut()
                    .find(|a| a.account_id == account_id)
                {
                    acct.models = models;
                }
            }
            RuntimeEvent::HostRouteStatus(status) => {
                let prev_online = self
                    .hosts
                    .iter()
                    .find(|h| h.host_id == status.host_id)
                    .map(|h| h.online);
                let state_changed = prev_online != Some(status.online);
                let msg = if status.online {
                    format!(
                        "Host `{}` connected via {} ({:.1}ms)",
                        status.label, status.route_label, status.rtt_ms
                    )
                } else if status.reconnecting {
                    format!("Reconnecting host `{}`...", status.label)
                } else {
                    format!("Host `{}` offline — retrying in background", status.label)
                };
                let is_err = !status.online && !status.reconnecting;
                if let Some(existing) = self
                    .hosts
                    .iter_mut()
                    .find(|h| h.host_id == status.host_id)
                {
                    *existing = status;
                } else {
                    self.hosts.push(status);
                }
                if state_changed {
                    self.set_toast(msg, is_err);
                }
            }
            RuntimeEvent::HarnessEvent { thread_id, event } => {
                let Some(t) = self.threads.iter_mut().find(|t| t.id == thread_id) else {
                    return;
                };
                match event {
                    NormalizedEvent::SessionReady { native_session_id } => {
                        t.native_session_id = Some(native_session_id);
                    }
                    NormalizedEvent::UserPrompt { .. } => {}
                    NormalizedEvent::TurnStarted {
                        turn_id,
                        model,
                        account_id,
                    } => {
                        t.status = ThreadStatus::Working;
                        t.active_turn_id = Some(turn_id.clone());
                        t.turns.push(TurnView {
                            is_user: false,
                            turn_id,
                            account_id,
                            model,
                            thinking: String::new(),
            thinking_expanded: false,
                            text: String::new(),
                            tools: Vec::new(),
                            tools_expanded: false,
                            approval: None,
                            checkpoint: None,
                        });
                    }
                    NormalizedEvent::TextDelta { chunk, .. } => {
                        if let Some(last) = t.turns.last_mut().filter(|u| !u.is_user) {
                            last.text.push_str(&chunk);
                        }
                    }
                    NormalizedEvent::ThinkingDelta { chunk, .. } => {
                        if let Some(last) = t.turns.last_mut().filter(|u| !u.is_user) {
                            last.thinking.push_str(&chunk);
                        }
                    }
                    NormalizedEvent::ToolCall {
                        item_id,
                        name,
                        target,
                        status,
                        ..
                    } => {
                        if let Some(last) = t.turns.last_mut().filter(|u| !u.is_user) {
                            if !last.text.is_empty() && !last.text.ends_with('\n') {
                                last.text.push_str("\n\n");
                            }
                            if let Some(existing) =
                                last.tools.iter_mut().find(|s| s.item_id == item_id)
                            {
                                existing.status = status;
                                existing.target = target;
                            } else {
                                last.tools.push(ToolStep {
                                    item_id,
                                    name,
                                    target,
                                    status,
                                    output: String::new(),
                                    expanded: false,
                                });
                            }
                        }
                    }
                    NormalizedEvent::CmdOutputDelta { item_id, chunk } => {
                        if let Some(last) = t.turns.last_mut().filter(|u| !u.is_user)
                            && let Some(step) = last.tools.iter_mut().find(|s| s.item_id == item_id)
                        {
                            step.output.push_str(&chunk);
                            if step.output.len() > 16_384 {
                                let drain = step.output.len() - 16_384;
                                step.output.drain(..drain);
                            }
                        }
                    }
                    NormalizedEvent::ApprovalRequested {
                        req_id,
                        kind,
                        summary,
                        command_or_detail,
                    } => {
                        t.status = ThreadStatus::Waiting;
                        if let Some(last) = t.turns.last_mut().filter(|u| !u.is_user) {
                            last.approval = Some(ApprovalItem {
                                req_id,
                                kind,
                                summary,
                                detail: command_or_detail,
                                resolved: None,
                            });
                        }
                    }
                    NormalizedEvent::UsageUpdated {
                        input_tokens,
                        output_tokens,
                        ..
                    } => {
                        t.input_tokens = input_tokens;
                        t.output_tokens = output_tokens;
                    }
                    NormalizedEvent::TurnCompleted { outcome, error, .. } => {
                        t.active_turn_id = None;
                        t.status = match outcome {
                            TurnOutcome::Completed => ThreadStatus::Finished,
                            TurnOutcome::Interrupted => ThreadStatus::Idle,
                            TurnOutcome::Failed => ThreadStatus::Errored,
                        };
                        if let Some(err) = error
                            && let Some(last) = t.turns.last_mut().filter(|u| !u.is_user)
                        {
                            if !last.text.is_empty() {
                                last.text.push_str("\n\n");
                            }
                            last.text.push_str(&format!("Error: {err}"));
                        }
                        let next_cp = (t.checkpoints.len() as u32) + 1;
                        let prev_ref = t.checkpoints.last().map(|c| c.ref_name.clone());
                        // Refresh context-aware next-prompt suggestions from completed turn
                        let (last_txt, tools) = t
                            .turns
                            .last()
                            .map(|u| {
                                (
                                    u.text.clone(),
                                    u.tools.iter().map(|s| s.name.clone()).collect(),
                                )
                            })
                            .unwrap_or_default();
                        t.next_suggestions = suggest_next_prompts(&NextPromptContext {
                            is_empty_thread: false,
                            last_assistant_text: last_txt,
                            tool_names: tools,
                            files_changed: 0,
                            additions: 0,
                            deletions: 0,
                            outcome: Some(outcome),
                        });
                        rt.send(RuntimeCmd::CaptureCheckpoint {
                            thread_id: t.id.clone(),
                            cwd: t.cwd.clone(),
                            turn_number: next_cp,
                            prev_ref,
                        });
                        if t.host_id == "local" {
                            rt.send(RuntimeCmd::RefreshBranchStatus {
                                thread_id: t.id.clone(),
                                cwd: t.cwd.clone(),
                            });
                        }
                        if !t.queued_prompts.is_empty() {
                            let next_q = t.queued_prompts.remove(0);
                            let tid = t.id.clone();
                            let aid = t.account_id.clone();
                            let cwd = t.cwd.clone();
                            let resume = t.native_session_id.clone();
                            let pmode = self.perm_mode;
                            if next_q.id > 0 {
                                rt.send(RuntimeCmd::RemoveQueuedPrompt {
                                    thread_id: tid.clone(),
                                    id: next_q.id,
                                });
                            }
                            let queued = next_q.prompt;
                            t.turns.push(TurnView {
                                is_user: true,
                                turn_id: velterm_harness::next_id("usr"),
                                account_id: aid.clone(),
                                model: None,
                                thinking: String::new(),
            thinking_expanded: false,
                                text: queued.clone(),
                                tools: Vec::new(),
                                tools_expanded: false,
                                approval: None,
                                checkpoint: None,
                            });
                            let title = t.title.clone();
                            let branch = t.branch.clone();
                            let host_id = t.host_id.clone();
                            let drv = self
                                .accounts
                                .iter()
                                .find(|a| a.account_id == aid)
                                .map(|a| a.driver)
                                .unwrap_or(DriverKind::Claude);
                            rt.send(RuntimeCmd::PersistThread(
                                velterm_harness::store::StoredThread {
                                    thread_id: tid.clone(),
                                    host_id: host_id.clone(),
                                    account_id: aid.clone(),
                                    driver: drv,
                                    title,
                                    cwd: cwd.to_string_lossy().into_owned(),
                                    branch,
                                    native_session_id: resume.clone(),
                                    updated_at: velterm_core::model::now_secs() as i64,
                                },
                            ));
                            let model = t.model.clone().or_else(|| {
                                self.accounts
                                    .iter()
                                    .find(|a| a.account_id == aid)
                                    .and_then(|a| a.default_model.clone())
                            });
                            rt.send(RuntimeCmd::SendPrompt {
                                host_id,
                                thread_id: tid,
                                account_id: aid,
                                cwd,
                                prompt: queued,
                                model,
                                permission_mode: pmode,
                                resume_native_id: resume,
                            });
                        }
                    }
                }
            }
            RuntimeEvent::CheckpointCaptured { thread_id, record } => {
                if let Some(t) = self.threads.iter_mut().find(|t| t.id == thread_id) {
                    if let Some(last) = t.turns.last_mut().filter(|u| !u.is_user) {
                        last.checkpoint = Some(record.clone());
                    }
                    let hid = t.host_id.clone();
                    let prev_ref = t.checkpoints.last().map(|c| c.ref_name.clone());
                    let to_ref = record.ref_name.clone();
                    let cwd = t.cwd.clone();
                    let (files_changed, additions, deletions) =
                        (record.files_changed, record.additions, record.deletions);
                    t.checkpoints.push(record);
                    if files_changed > 0 {
                        let (last_txt, tools) = t
                            .turns
                            .last()
                            .map(|u| {
                                (
                                    u.text.clone(),
                                    u.tools.iter().map(|s| s.name.clone()).collect(),
                                )
                            })
                            .unwrap_or_default();
                        t.next_suggestions = suggest_next_prompts(&NextPromptContext {
                            is_empty_thread: false,
                            last_assistant_text: last_txt,
                            tool_names: tools,
                            files_changed,
                            additions,
                            deletions,
                            outcome: Some(TurnOutcome::Completed),
                        });
                    }
                    rt.send(RuntimeCmd::LoadDiff {
                        host_id: hid,
                        thread_id,
                        cwd,
                        from_ref: prev_ref.or_else(|| Some("HEAD".to_owned())),
                        to_ref: Some(to_ref),
                    });
                }
            }
            RuntimeEvent::DiffLoaded { thread_id, files } => {
                if let Some(t) = self.threads.iter_mut().find(|t| t.id == thread_id) {
                    t.diff_files = files;
                }
            }
            RuntimeEvent::AccountSwitched {
                thread_id,
                to_account_id,
                in_place,
                handoff_prompt,
                note,
            } => {
                let acct_def_model = self
                    .account_by_id(&to_account_id)
                    .and_then(|a| a.default_model.clone());
                if let Some(t) = self.threads.iter_mut().find(|t| t.id == thread_id) {
                    t.account_id = to_account_id;
                    t.model = acct_def_model;
                    if !in_place {
                        t.native_session_id = None;
                        t.pending_handoff = handoff_prompt;
                    } else {
                        t.pending_handoff = None;
                    }
                }
                self.set_toast(note, false);
            }
            RuntimeEvent::RemotePtyData { thread_id, bytes } => {
                if let Some(pty) = self.ptys.get(&thread_id) {
                    pty.feed_remote_bytes(&bytes);
                }
            }
            RuntimeEvent::RemotePtyExited { thread_id } => {
                if let Some(pty) = self.ptys.get(&thread_id) {
                    pty.mark_remote_exited();
                }
            }
            RuntimeEvent::PromptQueueUpdated { thread_id, items } => {
                if let Some(t) = self.threads.iter_mut().find(|t| t.id == thread_id) {
                    t.queued_prompts = items;
                }
            }
            RuntimeEvent::WorktreeThreadCreated {
                thread,
                branch_status,
                copied_events,
                pending_handoff,
            } => {
                let stored_events = copied_events
                    .into_iter()
                    .enumerate()
                    .map(|(i, event)| velterm_harness::store::StoredEvent {
                        seq: (i + 1) as i64,
                        thread_id: thread.thread_id.clone(),
                        event,
                        created_at: thread.updated_at,
                    })
                    .collect();
                let mut tv = rebuild_thread_from_hydrated(HydratedThread {
                    thread,
                    events: stored_events,
                    checkpoints: Vec::new(),
                    queued_prompts: Vec::new(),
                    branch_status,
                });
                tv.pending_handoff = pending_handoff;
                self.threads.insert(0, tv);
                self.active_thread_idx = 0;
                self.mode = UiMode::Compose;
                self.refresh_workspace_files_if_needed();
                self.dirty = true;
            }
            RuntimeEvent::BranchStatusUpdated { thread_id, status } => {
                if let Some(t) = self.threads.iter_mut().find(|t| t.id == thread_id) {
                    t.branch = status.branch.clone();
                    t.branch_status = Some(status);
                }
            }
            RuntimeEvent::Notice { text, is_error } => {
                self.set_toast(text, is_error);
            }
        }
    }

    fn dispatch_prompt_text(&mut self, raw: String, rt: &SdkRuntime) {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return;
        }
        let prompt = trimmed.to_owned();
        // If agent is waiting on an interactive UserQuestion, deliver the text directly as the answer!
        if let Some((req_id, _)) = self.active_thread().pending_question() {
            let tid = self.active_thread().id.clone();
            self.resolve_approval(&tid, &req_id, RuntimeReply::Answer { text: prompt }, rt);
            return;
        }
        let perm = self.perm_mode;
        let t = self.active_thread_mut();
        if t.active_turn_id.is_some() {
            let tid = t.id.clone();
            t.queued_prompts.push(QueuedPrompt {
                id: 0,
                thread_id: tid.clone(),
                prompt: prompt.clone(),
                created_at: velterm_core::model::now_secs() as i64,
            });
            let count = t.queued_prompts.len();
            rt.send(RuntimeCmd::EnqueuePrompt {
                thread_id: tid,
                prompt,
            });
            self.set_toast(
                format!("Queued follow-up #{count} (click Steer to redirect immediately)"),
                false,
            );
            return;
        }
        let tid = t.id.clone();
        let aid = t.account_id.clone();
        let cwd = t.cwd.clone();
        let resume = t.native_session_id.clone();
        let handoff = t.pending_handoff.take();
        let wire_prompt = match handoff {
            Some(ctx) => format!("{ctx}\n---\nUser request:\n{prompt}"),
            None => prompt.clone(),
        };
        if t.turns.len() <= 1 {
            let short: String = prompt.chars().take(42).collect();
            t.title = short;
        }
        t.turns.push(TurnView {
            is_user: true,
            turn_id: velterm_harness::next_id("usr"),
            account_id: aid.clone(),
            model: None,
            thinking: String::new(),
            thinking_expanded: false,
            text: prompt,
            tools: Vec::new(),
            tools_expanded: false,
            approval: None,
            checkpoint: None,
        });
        t.sticky_bottom = true;
        let title = t.title.clone();
        let branch = t.branch.clone();
        let host_id = t.host_id.clone();
        let model = t.model.clone().or_else(|| {
            self.accounts
                .iter()
                .find(|a| a.account_id == aid)
                .and_then(|a| a.default_model.clone())
        });
        let drv = self
            .accounts
            .iter()
            .find(|a| a.account_id == aid)
            .map(|a| a.driver)
            .unwrap_or(DriverKind::Claude);
        rt.send(RuntimeCmd::PersistThread(
            velterm_harness::store::StoredThread {
                thread_id: tid.clone(),
                host_id: host_id.clone(),
                account_id: aid.clone(),
                driver: drv,
                title,
                cwd: cwd.to_string_lossy().into_owned(),
                branch,
                native_session_id: resume.clone(),
                updated_at: velterm_core::model::now_secs() as i64,
            },
        ));
        rt.send(RuntimeCmd::SendPrompt {
            host_id,
            thread_id: tid,
            account_id: aid,
            cwd,
            prompt: wire_prompt,
            model,
            permission_mode: perm,
            resume_native_id: resume,
        });
        self.dirty = true;
    }

    fn dispatch_prompt(&mut self, rt: &SdkRuntime) {
        let prompt = self.composer.take_text();
        self.slash_dismissed = false;
        self.slash_sel_idx = 0;
        let trimmed = prompt.trim();
        if let Some(rest) = trimmed.strip_prefix('/') {
            let cmd_word = rest.split_whitespace().next().unwrap_or("");
            if cmd_word == "clear" {
                return;
            }
            if is_workspace_slash_cmd(cmd_word) {
                self.run_ex_command(rest, rt);
                return;
            }
        }
        self.dispatch_prompt_text(prompt, rt);
    }

    fn slash_matches(&self) -> Vec<SlashItem> {
        if self.slash_dismissed || self.mode != UiMode::Compose || self.composer.lines.len() != 1 {
            return Vec::new();
        }
        let line = &self.composer.lines[0];
        if !line.starts_with('/') || line.contains(' ') {
            return Vec::new();
        }
        filter_slash_commands(&self.slash_catalog, line)
            .into_iter()
            .take(8)
            .cloned()
            .collect()
    }

    fn apply_slash_item(&mut self, item: SlashItem, execute_if_ready: bool, rt: &SdkRuntime) {
        let _ = self.composer.take_text();
        self.slash_sel_idx = 0;
        if execute_if_ready
            && item.kind == SlashKind::Workspace
            && !item.insert.ends_with(' ')
        {
            self.slash_dismissed = false;
            let cmd = item.name.trim_start_matches('/');
            if cmd != "clear" {
                self.run_ex_command(cmd, rt);
            }
            return;
        }
        self.composer.insert_str(&item.insert);
        self.slash_dismissed = true;
        self.mode = UiMode::Compose;
    }

    fn refresh_workspace_files_if_needed(&mut self) {
        let cwd = self.active_thread().cwd.clone();
        if cwd != self.workspace_files_cwd && self.active_thread().host_id == "local" {
            self.workspace_files = discover_workspace_files(&cwd, 1500);
            self.workspace_files_cwd = cwd;
            self.file_sel_idx = 0;
        }
    }

    /// Detects an active `@<query>` mention immediately preceding the composer cursor.
    /// Returns `(at_byte_idx, cursor_byte_idx, query)`.
    fn active_at_mention(&self) -> Option<(usize, usize, String)> {
        if self.file_dismissed || self.mode != UiMode::Compose {
            return None;
        }
        let line = self.composer.lines.get(self.composer.row)?;
        let col = self.composer.col.min(line.len());
        if !line.is_char_boundary(col) {
            return None;
        }
        let before = &line[..col];
        let at_idx = before.rfind('@')?;
        if at_idx > 0
            && !before[..at_idx]
                .chars()
                .next_back()
                .is_some_and(char::is_whitespace)
        {
            return None;
        }
        let query = &before[at_idx + 1..];
        if query.chars().any(char::is_whitespace) {
            return None;
        }
        Some((at_idx, col, query.to_owned()))
    }

    fn file_matches(&self) -> Vec<String> {
        let Some((_, _, query)) = self.active_at_mention() else {
            return Vec::new();
        };
        filter_workspace_files(&self.workspace_files, &query, 8)
            .into_iter()
            .map(str::to_owned)
            .collect()
    }

    fn apply_file_mention(&mut self, rel_path: &str) {
        let Some((at_idx, col, _)) = self.active_at_mention() else {
            return;
        };
        if let Some(line) = self.composer.lines.get_mut(self.composer.row) {
            let replacement = format!("@{rel_path} ");
            line.replace_range(at_idx..col, &replacement);
            self.composer.col = at_idx + replacement.len();
        }
        self.file_sel_idx = 0;
        self.file_dismissed = false;
        self.mode = UiMode::Compose;
    }

    fn normalized_timeline_selection(&self) -> Option<(f32, f32, f32, f32)> {
        let sel = self.timeline_sel.as_ref()?;
        if sel.thread_id != self.active_thread().id {
            return None;
        }
        let dy = (sel.focus_y - sel.anchor_y).abs();
        let dx = (sel.focus_x - sel.anchor_x).abs();
        if dy < 3.0 && dx < 4.0 {
            return None;
        }
        if sel.anchor_y < sel.focus_y
            || ((sel.anchor_y - sel.focus_y).abs() < 4.0 && sel.anchor_x <= sel.focus_x)
        {
            Some((sel.anchor_x, sel.anchor_y, sel.focus_x, sel.focus_y))
        } else {
            Some((sel.focus_x, sel.focus_y, sel.anchor_x, sel.anchor_y))
        }
    }

    fn extract_selected_timeline_text(&self) -> Option<String> {
        let (sx, sy, ex, ey) = self.normalized_timeline_selection()?;
        let mut out_lines: Vec<String> = Vec::new();
        for ln in &self.selectable_lines {
            if ln.content_y_bot < sy || ln.content_y_top > ey {
                continue;
            }
            let width = (ln.x_right - ln.x_left).max(1.0);
            let is_first = ln.content_y_top <= sy && sy <= ln.content_y_bot;
            let is_last = ln.content_y_top <= ey && ey <= ln.content_y_bot;
            let x0 = if is_first { sx } else { ln.x_left };
            let x1 = if is_last { ex } else { ln.x_right };
            let chars: Vec<char> = ln.text.chars().collect();
            if chars.is_empty() {
                continue;
            }
            let f0 = ((x0 - ln.x_left) / width).clamp(0.0, 1.0);
            let f1 = ((x1 - ln.x_left) / width).clamp(0.0, 1.0);
            let i0 = ((f0 * chars.len() as f32).floor() as usize).min(chars.len());
            let i1 = ((f1 * chars.len() as f32).ceil() as usize).min(chars.len());
            if i1 > i0 {
                let slice: String = chars[i0..i1].iter().collect();
                out_lines.push(slice);
            }
        }
        if out_lines.is_empty() {
            None
        } else {
            Some(out_lines.join("\n"))
        }
    }

    /// Returns the inline Tab-completion ghost text suffix for the current composer state
    /// (full suggestion when empty, or remaining suffix when typing a matching prefix).
    fn active_ghost_suffix(&self) -> Option<String> {
        if self.active_thread().active_turn_id.is_some() {
            return None;
        }
        let sugs = &self.active_thread().next_suggestions;
        if sugs.is_empty() {
            return None;
        }
        if self.composer.is_empty() {
            let idx = self.suggestion_idx % sugs.len();
            return Some(sugs[idx].clone());
        }
        if self.composer.lines.len() == 1 && self.composer.col == self.composer.lines[0].len() {
            let cur = &self.composer.lines[0];
            if cur.starts_with('/') {
                return None;
            }
            let cur_low = cur.to_ascii_lowercase();
            for s in sugs {
                if s.len() > cur.len()
                    && s.is_char_boundary(cur.len())
                    && s[..cur.len()].to_ascii_lowercase() == cur_low
                {
                    return Some(s[cur.len()..].to_owned());
                }
            }
        }
        None
    }

    pub fn handle_event(&mut self, ev: WindowEvent, rt: &SdkRuntime) {
        match ev {
            WindowEvent::Close => self.quit = true,
            WindowEvent::Resize {
                width,
                height,
                scale,
            } => {
                self.width = width as f32;
                self.height = height as f32;
                self.scale = scale.max(1.0);
                self.dirty = true;
            }
            WindowEvent::Frame | WindowEvent::KeyboardLeave => {}
            WindowEvent::FocusChanged(focused) => {
                self.window_focused = focused;
                self.dirty = true;
            }
            WindowEvent::FileDrop(paths) => {
                if !paths.is_empty() {
                    let cwd = self.active_thread().cwd.clone();
                    let mut attached = 0usize;
                    for p in paths {
                        let display = p
                            .strip_prefix(&cwd)
                            .map(|rel| format!("@{} ", rel.display()))
                            .unwrap_or_else(|_| format!("{} ", p.display()));
                        self.composer.insert_str(&display);
                        attached += 1;
                    }
                    self.mode = UiMode::Compose;
                    self.set_toast(format!("Attached {attached} dropped file(s) to prompt"), false);
                    self.dirty = true;
                }
            }
            WindowEvent::PointerLeave => {
                if self.hovered.take().is_some() {
                    self.dirty = true;
                }
            }
            WindowEvent::PointerMove { x, y } => {
                self.pointer = (x, y);
                let scroll = self.active_thread().scroll_y;
                if let Some(ref mut sel) = self.timeline_sel
                    && sel.dragging
                {
                    sel.focus_x = x;
                    sel.focus_y = y + scroll;
                    self.dirty = true;
                    return;
                }
                let next_hov = self.hits.hit_at(x, y).cloned();
                if next_hov != self.hovered {
                    self.hovered = next_hov;
                    self.dirty = true;
                }
            }
            WindowEvent::PointerScroll { dy, .. } => {
                let s = self.scale;
                let rail_px = if self.rail_open { RAIL_W * s } else { 0.0 };
                if self.model_popover_open {
                    self.model_scroll_y = (self.model_scroll_y + dy * 2.0 * s).max(0.0);
                } else if self.diff_open && (self.diff_modal || self.pointer.0 > self.width - 440.0 * s) {
                    self.diff_scroll_y = (self.diff_scroll_y + dy * 2.0 * s).max(0.0);
                } else if self.pointer.0 > rail_px {
                    let t = self.active_thread_mut();
                    t.scroll_y = (t.scroll_y + dy * 2.0 * s).max(0.0);
                    t.sticky_bottom = false;
                }
                self.dirty = true;
            }
            WindowEvent::PointerButton {
                button,
                pressed,
                x,
                y,
                clicks,
            } => {
                self.pointer = (x, y);
                if button == BTN_LEFT {
                    if pressed {
                        let [tx, ty, tw, th] = self.timeline_rect;
                        let in_timeline =
                            x >= tx && x <= tx + tw && y >= ty && y <= ty + th;
                        if in_timeline && self.hits.hit_at(x, y).is_none() {
                            let scroll = self.active_thread().scroll_y;
                            let tid = self.active_thread().id.clone();
                            let cy = y + scroll;
                            if clicks >= 2
                                && let Some(ln) = self
                                    .selectable_lines
                                    .iter()
                                    .find(|l| cy >= l.content_y_top && cy <= l.content_y_bot)
                                    .cloned()
                            {
                                let (sx, ex) = if clicks >= 3 {
                                    (ln.x_left, ln.x_right)
                                } else {
                                    word_bounds_x(&ln, x)
                                };
                                self.timeline_sel = Some(TimelineSelection {
                                    thread_id: tid,
                                    anchor_x: sx,
                                    anchor_y: ln.content_y_top + 1.0,
                                    focus_x: ex,
                                    focus_y: ln.content_y_bot - 1.0,
                                    dragging: false,
                                });
                            } else {
                                self.timeline_sel = Some(TimelineSelection {
                                    thread_id: tid,
                                    anchor_x: x,
                                    anchor_y: cy,
                                    focus_x: x,
                                    focus_y: cy,
                                    dragging: true,
                                });
                            }
                            self.dirty = true;
                        } else {
                            self.timeline_sel = None;
                            self.handle_click(x, y, rt);
                        }
                    } else if let Some(ref mut sel) = self.timeline_sel
                        && sel.dragging
                    {
                        sel.dragging = false;
                        if self.normalized_timeline_selection().is_none() {
                            self.timeline_sel = None;
                        }
                        self.dirty = true;
                    }
                }
            }
            WindowEvent::Key {
                keycode,
                pressed,
                modifiers,
                text,
            } => {
                if pressed {
                    self.handle_key(keycode, modifiers, text, rt);
                }
            }
        }
    }

    fn handle_click(&mut self, x: f32, y: f32, rt: &SdkRuntime) {
        let Some(hit) = self.hits.hit_at(x, y).cloned() else {
            if self.acct_popover_open || self.model_popover_open || self.hosts_popover_open {
                self.acct_popover_open = false;
                self.model_popover_open = false;
                self.hosts_popover_open = false;
                if self.mode == UiMode::ModelSearch {
                    self.mode = UiMode::Compose;
                }
                self.dirty = true;
            }
            return;
        };
        self.dirty = true;
        match hit {
            HitTarget::HostFilter(h) => self.host_filter = h,
            HitTarget::Thread(id) => {
                if let Some(i) = self.threads.iter().position(|t| t.id == id) {
                    self.active_thread_idx = i;
                    self.acct_popover_open = false;
                    self.diff_draft = None;
                    self.timeline_sel = None;
                    self.refresh_workspace_files_if_needed();
                }
            }
            HitTarget::DeleteThread(id) => {
                self.delete_thread_by_id(&id, rt);
            }
            HitTarget::NewThread => self.spawn_new_thread(),
            HitTarget::NewWorktree => self.spawn_worktree_thread(None, rt),
            HitTarget::ForkThread(up_to) => self.fork_active_thread(up_to, false, None, rt),
            HitTarget::ToggleRail => self.rail_open = !self.rail_open,
            HitTarget::ToggleDiff => {
                self.diff_open = !self.diff_open;
                if self.diff_open {
                    let t = self.active_thread();
                    rt.send(RuntimeCmd::LoadDiff {
                        host_id: t.host_id.clone(),
                        thread_id: t.id.clone(),
                        cwd: t.cwd.clone(),
                        from_ref: None,
                        to_ref: None,
                    });
                } else {
                    self.diff_draft = None;
                }
            }
            HitTarget::ToggleDiffModal => self.diff_modal = !self.diff_modal,
            HitTarget::CloseDiff => {
                self.diff_open = false;
                self.diff_draft = None;
                if self.mode == UiMode::DiffComment {
                    self.mode = UiMode::Nav;
                }
            }
            HitTarget::TogglePty => {
                self.pty_open = !self.pty_open;
                if self.pty_open {
                    self.ensure_active_pty(rt);
                    self.mode = UiMode::Term;
                } else {
                    self.mode = UiMode::Compose;
                }
            }
            HitTarget::FocusComposer => {
                self.mode = UiMode::Compose;
                self.acct_popover_open = false;
                self.model_popover_open = false;
                self.diff_draft = None;
            }
            HitTarget::FocusPtyInput => {
                self.mode = UiMode::Term;
            }
            HitTarget::SendPrompt => self.dispatch_prompt(rt),
            HitTarget::ToggleAcctPopover => {
                self.acct_popover_open = !self.acct_popover_open;
                self.model_popover_open = false;
                self.hosts_popover_open = false;
                if self.mode == UiMode::ModelSearch {
                    self.mode = UiMode::Compose;
                }
            }
            HitTarget::ToggleModelPopover => {
                self.model_popover_open = !self.model_popover_open;
                self.acct_popover_open = false;
                self.hosts_popover_open = false;
                self.model_scroll_y = 0.0;
                self.model_search.clear();
                self.model_sel_idx = 0;
                self.mode = if self.model_popover_open {
                    UiMode::ModelSearch
                } else {
                    UiMode::Compose
                };
            }
            HitTarget::ToggleHostsPopover => {
                self.hosts_popover_open = !self.hosts_popover_open;
                self.acct_popover_open = false;
                self.model_popover_open = false;
            }
            HitTarget::ReconnectHost(hid) => {
                rt.send(RuntimeCmd::ReconnectHost { host_id: hid });
            }
            HitTarget::CopyLocalNodeId => {
                if !self.local_node_id.is_empty() {
                    write_clipboard(&self.local_node_id);
                    self.set_toast("Copied local P-256 NodeId to clipboard", false);
                }
            }
            HitTarget::OpenPairCmd => {
                self.hosts_popover_open = false;
                self.mode = UiMode::Cmd;
                self.cmdbar.open(
                    ':',
                    "CMD",
                    "pair <code> <ws://relay-host:7680>",
                    "pair ",
                );
                self.cmdbar.set_suggestions(command_suggestions("pair"));
            }
            HitTarget::SyncVaultNow => {
                rt.send(RuntimeCmd::SyncVault);
            }
            HitTarget::PickModel(model_opt) => {
                self.apply_model_choice(model_opt, rt);
            }
            HitTarget::PickSlash(idx) => {
                let matches = self.slash_matches();
                if let Some(item) = matches.get(idx).cloned() {
                    self.apply_slash_item(item, true, rt);
                }
            }
            HitTarget::PickFile(idx) => {
                let matches = self.file_matches();
                if let Some(path) = matches.get(idx) {
                    self.apply_file_mention(path);
                }
            }
            HitTarget::PickAccount(to_id) => {
                self.acct_popover_open = false;
                let t = self.active_thread();
                let from_id = t.account_id.clone();
                if from_id != to_id {
                    let mut recent = String::new();
                    for tu in t.turns.iter().rev().take(4).rev() {
                        let role = if tu.is_user { "User" } else { "Assistant" };
                        let snippet: String = tu.text.chars().take(400).collect();
                        recent.push_str(&format!("- {role}: {snippet}\n"));
                    }
                    let summary = format!("Thread: {}\nRecent turns:\n{recent}", t.title);
                    rt.send(RuntimeCmd::SwitchAccount {
                        thread_id: t.id.clone(),
                        from_account_id: from_id,
                        to_account_id: to_id,
                        cwd: t.cwd.clone(),
                        branch: t.branch.clone(),
                        summary,
                    });
                }
            }
            HitTarget::LoginAccount(hid, aid) => {
                rt.send(RuntimeCmd::LoginAccount {
                    host_id: hid,
                    account_id: aid,
                });
            }
            HitTarget::LogoutAccount(hid, aid) => {
                rt.send(RuntimeCmd::LogoutAccount {
                    host_id: hid,
                    account_id: aid,
                });
            }
            HitTarget::RemoveAccount(hid, aid) => {
                rt.send(RuntimeCmd::RemoveAccount {
                    host_id: hid,
                    account_id: aid,
                });
            }
            HitTarget::RefreshAccounts => {
                rt.send(RuntimeCmd::RefreshAccounts);
            }
            HitTarget::OpenAddAccountCmd => {
                self.acct_popover_open = false;
                self.mode = UiMode::Cmd;
                self.cmdbar.open(
                    ':',
                    "CMD",
                    "add-account <claude|agy|codex|opencode> <Name> [path]",
                    "add-account ",
                );
                self.cmdbar
                    .set_suggestions(command_suggestions("add-account"));
            }
            HitTarget::CyclePermMode => self.perm_mode = self.perm_mode.next(),
            HitTarget::ApproveOnce(tid, rid) => {
                self.resolve_approval(&tid, &rid, RuntimeReply::ApproveOnce, rt);
            }
            HitTarget::ApproveSession(tid, rid) => {
                self.resolve_approval(&tid, &rid, RuntimeReply::ApproveSession, rt);
            }
            HitTarget::DenyApproval(tid, rid) => {
                self.resolve_approval(&tid, &rid, RuntimeReply::Deny { reason: None }, rt);
            }
            HitTarget::ToggleThinking(ti) => {
                if let Some(turn) = self.active_thread_mut().turns.get_mut(ti) {
                    turn.thinking_expanded = !turn.thinking_expanded;
                }
            }
            HitTarget::ToggleTools(ti) => {
                if let Some(turn) = self.active_thread_mut().turns.get_mut(ti) {
                    turn.tools_expanded = !turn.tools_expanded;
                }
            }
            HitTarget::ToggleToolOutput(ti, si) => {
                if let Some(turn) = self.active_thread_mut().turns.get_mut(ti)
                    && let Some(step) = turn.tools.get_mut(si)
                {
                    step.expanded = !step.expanded;
                }
            }
            HitTarget::CopyCode(raw) => {
                let line_cnt = raw.lines().count().max(1);
                write_clipboard(&raw);
                self.set_toast(format!("Copied {line_cnt} line(s) of code"), false);
            }
            HitTarget::CopyTurn(ti) => {
                if let Some(turn) = self.active_thread().turns.get(ti) {
                    write_clipboard(&turn.text);
                    self.set_toast("Copied response to clipboard", false);
                }
            }
            HitTarget::DiffFile(i) => {
                self.diff_file_idx = i;
                self.diff_scroll_y = 0.0;
                self.diff_draft = None;
            }
            HitTarget::DiffLine(line_idx) => {
                let files = &self.active_thread().diff_files;
                if let Some(f) = files.get(self.diff_file_idx)
                    && let Some(ln) = f.lines.get(line_idx)
                {
                    self.diff_draft = Some(DiffDraft {
                        file_path: f.path.clone(),
                        line_idx,
                        line_text: ln.text.clone(),
                        input: String::new(),
                    });
                    self.mode = UiMode::DiffComment;
                }
            }
            HitTarget::SendDiffComments => {
                let comments = std::mem::take(&mut self.active_thread_mut().diff_comments);
                if !comments.is_empty() {
                    let mut prompt =
                        String::from("Please address these inline diff review comments:\n\n");
                    for c in &comments {
                        prompt.push_str(&format!(
                            "- `{}` (line {}): `{}`\n  Review note: {}\n",
                            c.file_path,
                            c.line_idx + 1,
                            c.line_text.trim(),
                            c.note
                        ));
                    }
                    self.diff_draft = None;
                    self.mode = UiMode::Compose;
                    self.dispatch_prompt_text(prompt, rt);
                    self.set_toast(
                        format!("Sent {} review comment(s) to agent", comments.len()),
                        false,
                    );
                }
            }
            HitTarget::ClearDiffComments => {
                self.active_thread_mut().diff_comments.clear();
                self.diff_draft = None;
                self.set_toast("Cleared diff review notes", false);
            }
            HitTarget::RewindLatest => self.trigger_rewind(rt),
            HitTarget::OpenCmdBar => {
                self.mode = UiMode::Cmd;
                self.cmdbar.open(
                    ':',
                    "CMD",
                    "theme | diff | pty | ship | add-host | vault-sync | oauth | rewind | q",
                    "",
                );
                self.cmdbar.set_suggestions(command_suggestions(""));
            }
            HitTarget::SteerNow => {
                let t = self.active_thread_mut();
                if let Some(turn_id) = t.active_turn_id.clone()
                    && !t.queued_prompts.is_empty()
                {
                    let next_q = t.queued_prompts.remove(0);
                    let tid = t.id.clone();
                    let hid = t.host_id.clone();
                    if next_q.id > 0 {
                        rt.send(RuntimeCmd::RemoveQueuedPrompt {
                            thread_id: tid.clone(),
                            id: next_q.id,
                        });
                    }
                    rt.send(RuntimeCmd::SteerTurn {
                        host_id: hid,
                        thread_id: tid,
                        turn_id,
                        text: next_q.prompt,
                    });
                    self.set_toast("Sent native SDK steer", false);
                }
            }
            HitTarget::DropNextQueued => {
                let t = self.active_thread_mut();
                if !t.queued_prompts.is_empty() {
                    let dropped = t.queued_prompts.remove(0);
                    let tid = t.id.clone();
                    if dropped.id > 0 {
                        rt.send(RuntimeCmd::RemoveQueuedPrompt {
                            thread_id: tid,
                            id: dropped.id,
                        });
                    }
                    self.set_toast("Dropped next queued prompt", false);
                }
            }
            HitTarget::CancelQueue => {
                let tid = self.active_thread().id.clone();
                self.active_thread_mut().queued_prompts.clear();
                rt.send(RuntimeCmd::ClearPromptQueue { thread_id: tid });
                self.set_toast("Cleared prompt queue", false);
            }
        }
    }

    fn resolve_approval(
        &mut self,
        tid: &str,
        req_id: &str,
        reply: RuntimeReply,
        rt: &SdkRuntime,
    ) {
        let approved = !matches!(reply, RuntimeReply::Deny { .. });
        if let Some(t) = self.threads.iter_mut().find(|t| t.id == tid) {
            for turn in &mut t.turns {
                if let Some(ap) = &mut turn.approval
                    && ap.req_id == req_id
                {
                    ap.resolved = Some(approved);
                }
            }
            if t.status == ThreadStatus::Waiting {
                t.status = ThreadStatus::Working;
            }
        }
        let hid = self
            .threads
            .iter()
            .find(|t| t.id == tid)
            .map(|t| t.host_id.clone())
            .unwrap_or_else(|| "local".to_owned());
        let toast_msg = match &reply {
            RuntimeReply::Answer { .. } => "Sent answer to agent",
            RuntimeReply::Deny { .. } => "Denied SDK tool request",
            RuntimeReply::ApproveOnce | RuntimeReply::ApproveSession => "Sent SDK approval",
        };
        rt.send(RuntimeCmd::RespondApproval {
            host_id: hid,
            thread_id: tid.to_owned(),
            req_id: req_id.to_owned(),
            reply,
        });
        self.set_toast(toast_msg, !approved);
    }

    fn trigger_rewind(&mut self, rt: &SdkRuntime) {
        let active_id = self.active_thread().id.clone();
        let cwd = self.active_thread().cwd.clone();
        let Some(cp) = self.active_thread().checkpoints.last().cloned() else {
            self.set_toast("No turn checkpoint captured yet", true);
            return;
        };
        let other_worktrees: Vec<PathBuf> = self
            .threads
            .iter()
            .filter(|t| t.id != active_id)
            .map(|t| t.cwd.clone())
            .collect();
        let hid = self.active_thread().host_id.clone();
        rt.send(RuntimeCmd::RewindCheckpoint {
            host_id: hid,
            cwd,
            target_ref: cp.ref_name,
            other_worktrees,
        });
    }

    fn ensure_active_pty(&mut self, rt: &SdkRuntime) {
        let tid = self.active_thread().id.clone();
        if self.ptys.contains_key(&tid) {
            return;
        }
        let hid = self.active_thread().host_id.clone();
        let cwd = self.active_thread().cwd.clone();
        if hid != "local" {
            let tx_in = rt.sender();
            let tx_rsz = rt.sender();
            let hid_in = hid.clone();
            let tid_in = tid.clone();
            let hid_rsz = hid.clone();
            let tid_rsz = tid.clone();
            let pty = EmbeddedPty::new_remote(
                100,
                14,
                move |data| {
                    let _ = tx_in.send(RuntimeCmd::PtyInput {
                        host_id: hid_in.clone(),
                        thread_id: tid_in.clone(),
                        data: data.to_vec(),
                    });
                },
                move |cols, rows| {
                    let _ = tx_rsz.send(RuntimeCmd::PtyResize {
                        host_id: hid_rsz.clone(),
                        thread_id: tid_rsz.clone(),
                        cols,
                        rows,
                    });
                },
            );
            self.ptys.insert(tid.clone(), pty);
            rt.send(RuntimeCmd::PtyOpen {
                host_id: hid,
                thread_id: tid,
                cwd,
                cols: 100,
                rows: 14,
            });
            return;
        }
        match EmbeddedPty::spawn(&cwd, 100, 14, self.waker.clone()) {
            Ok(p) => {
                self.ptys.insert(tid, p);
            }
            Err(e) => {
                self.set_toast(format!("Failed to start PTY: {e}"), true);
            }
        }
    }

    fn delete_thread_by_id(&mut self, id: &str, rt: &SdkRuntime) {
        if self.threads.len() <= 1 {
            self.set_toast("Cannot delete the last remaining thread", true);
            return;
        }
        if let Some(pos) = self.threads.iter().position(|t| t.id == id) {
            let hid = self.threads[pos].host_id.clone();
            self.threads.remove(pos);
            if self.ptys.remove(id).is_some() && hid != "local" {
                rt.send(RuntimeCmd::PtyClose {
                    host_id: hid,
                    thread_id: id.to_owned(),
                });
            }
            if self.active_thread_idx >= self.threads.len() {
                self.active_thread_idx = self.threads.len().saturating_sub(1);
            }
            rt.send(RuntimeCmd::DeleteThread {
                thread_id: id.to_owned(),
            });
            self.set_toast("Deleted thread", false);
        }
    }

    fn spawn_new_thread(&mut self) {
        let target_host = if self.host_filter != "all" {
            self.host_filter.clone()
        } else {
            self.active_thread().host_id.clone()
        };
        let cwd = self.active_thread().cwd.clone();
        let acct = self
            .accounts
            .iter()
            .find(|a| a.host_id == target_host)
            .map(|a| a.account_id.clone())
            .unwrap_or_else(|| self.active_thread().account_id.clone());
        let branch = SdkRuntime::detect_branch(&cwd);
        let branch_status = inspect_branch_status(&cwd);
        let id = velterm_harness::next_id("thr");
        self.threads.insert(
            0,
            ThreadView {
                id,
                host_id: target_host,
                account_id: acct.clone(),
                model: self
                    .account_by_id(&acct)
                    .and_then(|a| a.default_model.clone()),
                title: "New SDK thread".to_owned(),
                cwd,
                branch,
                native_session_id: None,
                status: ThreadStatus::Idle,
                turns: vec![TurnView {
                    is_user: false,
                    turn_id: "init".to_owned(),
                    account_id: acct,
                    model: None,
                    thinking: String::new(),
            thinking_expanded: false,
                    text: "Ready. Send a prompt below to start a native SDK turn.".to_owned(),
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
                branch_status,
                pending_handoff: None,
                next_suggestions: suggest_next_prompts(&NextPromptContext {
                    is_empty_thread: true,
                    ..Default::default()
                }),
                input_tokens: 0,
                output_tokens: 0,
            },
        );
        self.active_thread_idx = 0;
        self.mode = UiMode::Compose;
        self.dirty = true;
    }

    fn spawn_worktree_thread(&mut self, branch_hint: Option<String>, rt: &SdkRuntime) {
        let base_cwd = self.active_thread().cwd.clone();
        let account_id = self.active_thread().account_id.clone();
        let driver = self
            .account_by_id(&account_id)
            .map(|a| a.driver)
            .unwrap_or(DriverKind::Claude);
        rt.send(RuntimeCmd::CreateWorktreeThread {
            base_cwd,
            account_id,
            driver,
            branch_hint,
            title_override: None,
            copied_events: Vec::new(),
            pending_handoff: None,
        });
        self.set_toast("Creating isolated git worktree...", false);
    }

    fn fork_active_thread(
        &mut self,
        up_to_turn: Option<u32>,
        isolate_worktree: bool,
        branch_hint: Option<String>,
        rt: &SdkRuntime,
    ) {
        let src = self.active_thread().clone();
        let mut copied_turns: Vec<TurnView> = Vec::new();
        let mut assistant_turns_seen = 0u32;
        for turn in &src.turns {
            let mut cloned = turn.clone();
            cloned.approval = None;
            copied_turns.push(cloned);
            if !turn.is_user && turn.turn_id != "welcome" && turn.turn_id != "init" {
                assistant_turns_seen += 1;
                if let Some(limit) = up_to_turn
                    && assistant_turns_seen >= limit
                {
                    break;
                }
            }
        }

        let mut summary = format!(
            "Forked from thread '{}' (branch `{}`). Prior conversation context:\n",
            src.title, src.branch
        );
        let mut copied_events: Vec<NormalizedEvent> = Vec::new();
        for turn in &copied_turns {
            if turn.turn_id == "welcome" || turn.turn_id == "init" {
                continue;
            }
            if turn.is_user {
                summary.push_str(&format!("\nUser: {}\n", turn.text.trim()));
                copied_events.push(NormalizedEvent::UserPrompt {
                    turn_id: turn.turn_id.clone(),
                    account_id: turn.account_id.clone(),
                    text: turn.text.clone(),
                });
            } else {
                let snippet: String = turn.text.chars().take(1200).collect();
                summary.push_str(&format!("\nAssistant: {}\n", snippet.trim()));
                copied_events.push(NormalizedEvent::TurnStarted {
                    turn_id: turn.turn_id.clone(),
                    model: turn.model.clone(),
                    account_id: turn.account_id.clone(),
                });
                if !turn.text.is_empty() {
                    copied_events.push(NormalizedEvent::TextDelta {
                        turn_id: turn.turn_id.clone(),
                        item_id: velterm_harness::next_id("msg"),
                        chunk: turn.text.clone(),
                    });
                }
                copied_events.push(NormalizedEvent::TurnCompleted {
                    turn_id: turn.turn_id.clone(),
                    outcome: TurnOutcome::Completed,
                    error: None,
                });
            }
        }
        if summary.len() > velterm_harness::MAX_HANDOFF_SUMMARY_BYTES {
            let mut cut = velterm_harness::MAX_HANDOFF_SUMMARY_BYTES;
            while cut > 0 && !summary.is_char_boundary(cut) {
                cut -= 1;
            }
            summary.truncate(cut);
        }

        let fork_title = match up_to_turn {
            Some(n) => format!("Fork (T{n}) · {}", src.title),
            None => format!("Fork · {}", src.title),
        };
        let drv = self
            .account_by_id(&src.account_id)
            .map(|a| a.driver)
            .unwrap_or(DriverKind::Claude);

        if isolate_worktree && src.host_id == "local" {
            rt.send(RuntimeCmd::CreateWorktreeThread {
                base_cwd: src.cwd,
                account_id: src.account_id,
                driver: drv,
                branch_hint,
                title_override: Some(fork_title),
                copied_events,
                pending_handoff: Some(summary),
            });
            self.set_toast("Forking thread into isolated git worktree...", false);
            return;
        }

        let new_id = velterm_harness::next_id("thr");
        let now = velterm_core::model::now_secs() as i64;
        rt.send(RuntimeCmd::PersistThread(
            velterm_harness::store::StoredThread {
                thread_id: new_id.clone(),
                host_id: src.host_id.clone(),
                account_id: src.account_id.clone(),
                driver: drv,
                title: fork_title.clone(),
                cwd: src.cwd.to_string_lossy().into_owned(),
                branch: src.branch.clone(),
                native_session_id: None,
                updated_at: now,
            },
        ));
        if !copied_events.is_empty() {
            rt.send(RuntimeCmd::PersistEvents {
                thread_id: new_id.clone(),
                events: copied_events,
            });
        }
        self.threads.insert(
            0,
            ThreadView {
                id: new_id,
                host_id: src.host_id,
                account_id: src.account_id,
                model: src.model,
                title: fork_title,
                cwd: src.cwd.clone(),
                branch: src.branch,
                native_session_id: None,
                status: ThreadStatus::Idle,
                turns: copied_turns,
                checkpoints: Vec::new(),
                diff_files: Vec::new(),
                diff_comments: Vec::new(),
                scroll_y: 0.0,
                sticky_bottom: true,
                active_turn_id: None,
                queued_prompts: Vec::new(),
                branch_status: inspect_branch_status(&src.cwd),
                pending_handoff: Some(summary),
                next_suggestions: src.next_suggestions,
                input_tokens: 0,
                output_tokens: 0,
            },
        );
        self.active_thread_idx = 0;
        self.mode = UiMode::Compose;
        self.dirty = true;
        self.set_toast("Forked thread — send a prompt to diverge cleanly", false);
    }

    fn handle_key(&mut self, kc: u32, mods: Modifiers, text: Option<char>, rt: &SdkRuntime) {
        self.dirty = true;

        // Cmd+C (macOS) / Ctrl+C (Linux) copies any active mouse selection in the timeline
        if mods.primary() && !mods.shift && kc == KEY_C && self.mode != UiMode::Term
            && let Some(selected) = self.extract_selected_timeline_text()
        {
            write_clipboard(&selected);
            let lines = selected.lines().count().max(1);
            self.set_toast(format!("Copied {lines} selected line(s)"), false);
            return;
        }

        // Universal Ctrl+Shift+* host layer (zero conflicts with composer or terminal)
        if mods.ctrl && mods.shift {
            match kc {
                KEY_B => {
                    self.rail_open = !self.rail_open;
                    return;
                }
                KEY_D => {
                    self.diff_open = !self.diff_open;
                    if self.diff_open {
                        let t = self.active_thread();
                        rt.send(RuntimeCmd::LoadDiff {
                            host_id: t.host_id.clone(),
                            thread_id: t.id.clone(),
                            cwd: t.cwd.clone(),
                            from_ref: None,
                            to_ref: None,
                        });
                    }
                    return;
                }
                KEY_T => {
                    self.pty_open = !self.pty_open;
                    if self.pty_open {
                        self.ensure_active_pty(rt);
                        self.mode = UiMode::Term;
                    } else {
                        self.mode = UiMode::Compose;
                    }
                    return;
                }
                KEY_W => {
                    if let Some(i) = self
                        .threads
                        .iter()
                        .position(|t| t.status == ThreadStatus::Waiting)
                    {
                        self.active_thread_idx = i;
                        self.set_toast("Jumped to thread needing approval", false);
                    }
                    return;
                }
                KEY_SEMICOLON => {
                    self.mode = UiMode::Cmd;
                    self.cmdbar.open(
                        ':',
                        "CMD",
                        "theme | diff | pty | ship | add-host | vault-sync | oauth | rewind | q",
                        "",
                    );
                    self.cmdbar.set_suggestions(command_suggestions(""));
                    return;
                }
                _ => {}
            }
        }

        match self.mode {
            UiMode::ModelSearch => {
                if kc == KEY_ESC {
                    self.model_popover_open = false;
                    self.model_search.clear();
                    self.mode = UiMode::Compose;
                    return;
                }
                let entries = self.filtered_model_entries();
                match kc {
                    KEY_UP => {
                        if !entries.is_empty() {
                            self.model_sel_idx =
                                (self.model_sel_idx + entries.len() - 1) % entries.len();
                            self.ensure_model_row_visible();
                        }
                    }
                    KEY_DOWN => {
                        if !entries.is_empty() {
                            self.model_sel_idx = (self.model_sel_idx + 1) % entries.len();
                            self.ensure_model_row_visible();
                        }
                    }
                    KEY_ENTER | KEY_KPENTER => {
                        if let Some((id_opt, _)) = entries.get(self.model_sel_idx) {
                            self.apply_model_choice(id_opt.clone(), rt);
                        } else {
                            let custom = self.model_search.trim().to_owned();
                            if !custom.is_empty() {
                                self.apply_model_choice(Some(custom), rt);
                            } else {
                                self.model_popover_open = false;
                                self.mode = UiMode::Compose;
                            }
                        }
                    }
                    KEY_BACKSPACE => {
                        self.model_search.pop();
                        self.model_sel_idx = 0;
                        self.model_scroll_y = 0.0;
                    }
                    _ => {
                        if !mods.ctrl
                            && !mods.cmd
                            && !mods.alt
                            && let Some(ch) = text
                            && !ch.is_control()
                        {
                            self.model_search.push(ch);
                            self.model_sel_idx = 0;
                            self.model_scroll_y = 0.0;
                        }
                    }
                }
            }
            UiMode::DiffComment => {
                if kc == KEY_ESC {
                    self.diff_draft = None;
                    self.mode = UiMode::Nav;
                    return;
                }
                match kc {
                    KEY_ENTER | KEY_KPENTER => {
                        if let Some(draft) = self.diff_draft.take() {
                            let note = draft.input.trim().to_owned();
                            if !note.is_empty() {
                                self.active_thread_mut().diff_comments.push(DiffReviewComment {
                                    file_path: draft.file_path,
                                    line_idx: draft.line_idx,
                                    line_text: draft.line_text,
                                    note,
                                });
                                self.set_toast("Pinned inline diff comment", false);
                            }
                        }
                        self.mode = UiMode::Nav;
                    }
                    KEY_BACKSPACE => {
                        if let Some(d) = &mut self.diff_draft {
                            d.input.pop();
                        }
                    }
                    _ => {
                        if !mods.ctrl
                            && !mods.alt
                            && let Some(ch) = text
                            && !ch.is_control()
                            && let Some(d) = &mut self.diff_draft
                        {
                            d.input.push(ch);
                        }
                    }
                }
            }
            UiMode::Cmd => match self.cmdbar.handle_key(kc, mods, text) {
                CommandBarEvent::Cancel => self.mode = UiMode::Nav,
                CommandBarEvent::Submit(raw) => {
                    self.mode = UiMode::Nav;
                    self.run_ex_command(&raw, rt);
                }
                CommandBarEvent::Changed => {
                    let q = self.cmdbar.input.clone();
                    self.cmdbar.set_suggestions(command_suggestions(&q));
                }
                CommandBarEvent::SelectionChanged | CommandBarEvent::None => {}
            },
            UiMode::Compose => {
                let slash_items = self.slash_matches();
                let file_items = if slash_items.is_empty() {
                    self.file_matches()
                } else {
                    Vec::new()
                };
                if kc == KEY_ESC {
                    if !slash_items.is_empty() {
                        self.slash_dismissed = true;
                    } else if !file_items.is_empty() {
                        self.file_dismissed = true;
                    } else if self.acct_popover_open
                        || self.model_popover_open
                        || self.hosts_popover_open
                    {
                        self.acct_popover_open = false;
                        self.model_popover_open = false;
                        self.hosts_popover_open = false;
                    } else {
                        self.mode = UiMode::Nav;
                    }
                    return;
                }
                if !slash_items.is_empty() {
                    match kc {
                        KEY_UP => {
                            self.slash_sel_idx =
                                (self.slash_sel_idx + slash_items.len() - 1) % slash_items.len();
                            return;
                        }
                        KEY_DOWN => {
                            self.slash_sel_idx = (self.slash_sel_idx + 1) % slash_items.len();
                            return;
                        }
                        KEY_TAB => {
                            let idx = self.slash_sel_idx.min(slash_items.len() - 1);
                            self.apply_slash_item(slash_items[idx].clone(), false, rt);
                            return;
                        }
                        KEY_ENTER | KEY_KPENTER if !mods.shift => {
                            let idx = self.slash_sel_idx.min(slash_items.len() - 1);
                            self.apply_slash_item(slash_items[idx].clone(), true, rt);
                            return;
                        }
                        _ => {}
                    }
                }
                if !file_items.is_empty() {
                    match kc {
                        KEY_UP => {
                            self.file_sel_idx =
                                (self.file_sel_idx + file_items.len() - 1) % file_items.len();
                            return;
                        }
                        KEY_DOWN => {
                            self.file_sel_idx = (self.file_sel_idx + 1) % file_items.len();
                            return;
                        }
                        KEY_TAB | KEY_ENTER | KEY_KPENTER if !mods.shift => {
                            let idx = self.file_sel_idx.min(file_items.len() - 1);
                            self.apply_file_mention(&file_items[idx]);
                            return;
                        }
                        _ => {}
                    }
                }
                if kc == KEY_TAB {
                    let n = self.active_thread().next_suggestions.len();
                    if mods.shift && self.composer.is_empty() && n > 1 {
                        self.suggestion_idx = (self.suggestion_idx + 1) % n;
                    } else if let Some(suffix) = self.active_ghost_suffix() {
                        self.composer.insert_str(&suffix);
                    }
                    return;
                }
                if mods.primary() && kc == KEY_V {
                    if let Some(clip) = read_clipboard() {
                        self.composer.insert_str(&clip);
                    } else if let Some(png) = read_clipboard_image() {
                        let tmp = std::env::temp_dir().join(format!(
                            "velterm-paste-{}.png",
                            velterm_harness::next_id("img")
                        ));
                        if std::fs::write(&tmp, png).is_ok() {
                            self.composer.insert_str(&format!("{} ", tmp.display()));
                            self.set_toast("Attached clipboard screenshot PNG", false);
                        }
                    }
                    return;
                }
                if mods.primary() && kc == KEY_Z {
                    if mods.shift {
                        self.composer.redo();
                    } else {
                        self.composer.undo();
                    }
                    return;
                }
                match kc {
                    KEY_ENTER | KEY_KPENTER => {
                        if mods.shift {
                            self.composer.insert_newline();
                        } else {
                            self.dispatch_prompt(rt);
                        }
                    }
                    KEY_BACKSPACE => {
                        self.composer.backspace();
                        self.slash_dismissed = false;
                        self.slash_sel_idx = 0;
                        self.file_dismissed = false;
                        self.file_sel_idx = 0;
                    }
                    KEY_DELETE => self.composer.delete_forward(),
                    KEY_LEFT => self.composer.move_left(),
                    KEY_RIGHT => self.composer.move_right(),
                    KEY_UP => self.composer.move_up(),
                    KEY_DOWN => self.composer.move_down(),
                    KEY_HOME => self.composer.move_home(),
                    KEY_END => self.composer.move_end(),
                    _ => {
                        if !mods.ctrl
                            && !mods.cmd
                            && !mods.alt
                            && let Some(ch) = text
                            && !ch.is_control()
                        {
                            self.composer.insert_char(ch);
                            self.slash_dismissed = false;
                            self.slash_sel_idx = 0;
                            self.file_dismissed = false;
                            self.file_sel_idx = 0;
                        }
                    }
                }
            }
            UiMode::Term => {
                if kc == KEY_ESC {
                    self.mode = UiMode::Nav;
                    return;
                }
                self.ensure_active_pty(rt);
                let tid = self.active_thread().id.clone();
                if let Some(pty) = self.ptys.get(&tid) {
                    if mods.ctrl && mods.shift && kc == KEY_V {
                        if let Some(clip) = read_clipboard() {
                            pty.write_bytes(clip.as_bytes());
                        }
                        return;
                    }
                    pty.send_key(kc, mods, text);
                }
            }
            UiMode::Nav => {
                if text == Some(':') {
                    self.mode = UiMode::Cmd;
                    self.cmdbar.open(
                        ':',
                        "CMD",
                        "theme | diff | pty | ship | add-host | vault-sync | oauth | rewind | q",
                        "",
                    );
                    self.cmdbar.set_suggestions(command_suggestions(""));
                    return;
                }
                if kc == KEY_ESC {
                    self.acct_popover_open = false;
                    self.model_popover_open = false;
                    self.hosts_popover_open = false;
                    if self.diff_open && self.diff_modal {
                        self.diff_open = false;
                    }
                    return;
                }
                // Live y / a / n approval hotkeys in [NAV]
                let pending = self.active_thread().turns.iter().find_map(|tu| {
                    tu.approval
                        .as_ref()
                        .filter(|a| a.resolved.is_none())
                        .map(|a| (a.req_id.clone(), a.kind.clone()))
                });
                if let Some((rid, kind)) = pending {
                    let tid = self.active_thread().id.clone();
                    if kind != ApprovalKind::UserQuestion {
                        if kc == KEY_Y {
                            self.resolve_approval(&tid, &rid, RuntimeReply::ApproveOnce, rt);
                            return;
                        }
                        if kc == KEY_A {
                            self.resolve_approval(&tid, &rid, RuntimeReply::ApproveSession, rt);
                            return;
                        }
                    }
                    if kc == KEY_N {
                        self.resolve_approval(
                            &tid,
                            &rid,
                            RuntimeReply::Deny { reason: None },
                            rt,
                        );
                        return;
                    }
                }
                match kc {
                    KEY_J | KEY_DOWN => {
                        if !self.threads.is_empty() {
                            self.active_thread_idx =
                                (self.active_thread_idx + 1) % self.threads.len();
                        }
                    }
                    KEY_K | KEY_UP => {
                        if !self.threads.is_empty() {
                            self.active_thread_idx =
                                (self.active_thread_idx + self.threads.len() - 1)
                                    % self.threads.len();
                        }
                    }
                    KEY_N => self.spawn_new_thread(),
                    KEY_ENTER | KEY_KPENTER => self.mode = UiMode::Compose,
                    KEY_T => self.theme = self.theme.next(),
                    _ => {}
                }
            }
        }
    }

    fn run_ex_command(&mut self, raw: &str, rt: &SdkRuntime) {
        let cmd = raw.trim().trim_start_matches(':');
        let rest = cmd
            .split_once(char::is_whitespace)
            .map(|(_, r)| r.trim())
            .unwrap_or("");
        let mut parts = cmd.split_whitespace();
        match parts.next().unwrap_or("") {
            "theme" => {
                if let Some(name) = parts.next()
                    && let Some(kind) = ThemeKind::from_name(name)
                {
                    self.theme = kind;
                    self.set_toast(format!("Theme -> {}", kind.name()), false);
                } else {
                    self.theme = self.theme.next();
                    self.set_toast(format!("Theme -> {}", self.theme.name()), false);
                }
            }
            "diff" => {
                self.diff_open = !self.diff_open;
                if self.diff_open {
                    let t = self.active_thread();
                    rt.send(RuntimeCmd::LoadDiff {
                        host_id: t.host_id.clone(),
                        thread_id: t.id.clone(),
                        cwd: t.cwd.clone(),
                        from_ref: None,
                        to_ref: None,
                    });
                }
            }
            "modal" => {
                self.diff_open = true;
                self.diff_modal = !self.diff_modal;
            }
            "pty" | "shell" => {
                self.pty_open = !self.pty_open;
                if self.pty_open {
                    self.ensure_active_pty(rt);
                    self.mode = UiMode::Term;
                } else {
                    self.mode = UiMode::Compose;
                }
            }
            "rename" => {
                let new_title = parts.collect::<Vec<_>>().join(" ");
                if new_title.is_empty() {
                    self.set_toast("Usage: :rename <new thread title>", true);
                } else {
                    let tid = self.active_thread().id.clone();
                    self.active_thread_mut().title = new_title.clone();
                    rt.send(RuntimeCmd::RenameThread {
                        thread_id: tid,
                        title: new_title.clone(),
                    });
                    self.set_toast(format!("Renamed thread -> {new_title}"), false);
                }
            }
            "delete" => {
                let tid = self.active_thread().id.clone();
                self.delete_thread_by_id(&tid, rt);
            }
            "pair" => {
                if let (Some(code), Some(relay_url)) = (parts.next(), parts.next()) {
                    rt.send(RuntimeCmd::PairHost {
                        code: code.to_owned(),
                        relay_url: relay_url.to_owned(),
                    });
                } else {
                    self.set_toast("Usage: :pair <code> <ws://relay-host:7680>", true);
                }
            }
            "hosts" | "network" => {
                self.hosts_popover_open = !self.hosts_popover_open;
                self.acct_popover_open = false;
                self.model_popover_open = false;
            }
            "rail" => self.rail_open = !self.rail_open,
            "account" | "accounts" => {
                self.acct_popover_open = !self.acct_popover_open;
                self.model_popover_open = false;
            }
            "model" | "models" => {
                if let Some(m) = parts.next() {
                    let chosen = if m.eq_ignore_ascii_case("auto")
                        || m.eq_ignore_ascii_case("default")
                    {
                        None
                    } else {
                        Some(m.to_owned())
                    };
                    let aid = self.active_thread().account_id.clone();
                    self.active_thread_mut().model = chosen.clone();
                    if let Some(a) = self.accounts.iter_mut().find(|a| a.account_id == aid) {
                        a.default_model = chosen.clone();
                    }
                    rt.send(RuntimeCmd::SetAccountDefaultModel {
                        account_id: aid,
                        model: chosen.clone(),
                    });
                    let lbl = chosen.as_deref().unwrap_or("Auto (CLI default)");
                    self.set_toast(format!("Model -> {lbl}"), false);
                } else {
                    self.model_popover_open = !self.model_popover_open;
                    self.acct_popover_open = false;
                    self.model_scroll_y = 0.0;
                    self.model_search.clear();
                    self.model_sel_idx = 0;
                    if self.model_popover_open {
                        self.mode = UiMode::ModelSearch;
                    }
                }
            }
            "accounts-refresh" => rt.send(RuntimeCmd::RefreshAccounts),
            "add-account" => {
                if let (Some(drv_str), Some(name)) = (parts.next(), parts.next()) {
                    if let Some(driver) = DriverKind::parse(drv_str) {
                        let rest: Vec<&str> = parts.collect();
                        let (display_name, custom_dir) = if let Some(last) = rest.last()
                            && (last.starts_with('/') || last.starts_with('~'))
                        {
                            let mut name_parts = vec![name];
                            name_parts.extend_from_slice(&rest[..rest.len() - 1]);
                            let expanded = if let Some(stripped) = last.strip_prefix("~/")
                                && let Some(h) = dirs::home_dir()
                            {
                                h.join(stripped)
                            } else {
                                PathBuf::from(last)
                            };
                            (name_parts.join(" "), Some(expanded))
                        } else {
                            let mut name_parts = vec![name];
                            name_parts.extend_from_slice(&rest);
                            (name_parts.join(" "), None)
                        };
                        let hid = if self.host_filter != "all" {
                            self.host_filter.clone()
                        } else {
                            self.active_thread().host_id.clone()
                        };
                        rt.send(RuntimeCmd::CreateAccount {
                            host_id: hid,
                            driver,
                            display_name,
                            config_dir: custom_dir,
                        });
                    } else {
                        self.set_toast(
                            "Unknown driver — use: claude | agy | codex | opencode",
                            true,
                        );
                    }
                } else {
                    self.set_toast(
                        "Usage: :add-account <claude|agy|codex|opencode> <Name> [path]",
                        true,
                    );
                }
            }
            "remove-account" => {
                if let Some(aid) = parts.next() {
                    let hid = self
                        .account_by_id(aid)
                        .map(|a| a.host_id.clone())
                        .unwrap_or_else(|| "local".to_owned());
                    rt.send(RuntimeCmd::RemoveAccount {
                        host_id: hid,
                        account_id: aid.to_owned(),
                    });
                } else {
                    self.set_toast("Usage: :remove-account <account_id>", true);
                }
            }
            "login" => {
                let aid = parts
                    .next()
                    .map(str::to_owned)
                    .unwrap_or_else(|| self.active_thread().account_id.clone());
                let hid = self
                    .account_by_id(&aid)
                    .map(|a| a.host_id.clone())
                    .unwrap_or_else(|| "local".to_owned());
                rt.send(RuntimeCmd::LoginAccount {
                    host_id: hid,
                    account_id: aid,
                });
            }
            "logout" => {
                let aid = parts
                    .next()
                    .map(str::to_owned)
                    .unwrap_or_else(|| self.active_thread().account_id.clone());
                let hid = self
                    .account_by_id(&aid)
                    .map(|a| a.host_id.clone())
                    .unwrap_or_else(|| "local".to_owned());
                rt.send(RuntimeCmd::LogoutAccount {
                    host_id: hid,
                    account_id: aid,
                });
            }
            "new" => self.spawn_new_thread(),
            "queue" => {
                let text = rest.trim();
                if text.is_empty() {
                    let n = self.active_thread().queued_prompts.len();
                    self.set_toast(
                        format!("{n} prompt(s) queued — usage: :queue <prompt>"),
                        false,
                    );
                } else {
                    let tid = self.active_thread().id.clone();
                    if self.active_thread().active_turn_id.is_some() {
                        self.active_thread_mut().queued_prompts.push(QueuedPrompt {
                            id: 0,
                            thread_id: tid.clone(),
                            prompt: text.to_owned(),
                            created_at: velterm_core::model::now_secs() as i64,
                        });
                        rt.send(RuntimeCmd::EnqueuePrompt {
                            thread_id: tid,
                            prompt: text.to_owned(),
                        });
                        let n = self.active_thread().queued_prompts.len();
                        self.set_toast(format!("Queued follow-up #{n}"), false);
                    } else {
                        self.dispatch_prompt_text(text.to_owned(), rt);
                    }
                }
            }
            "worktree" | "wt" => {
                let branch_hint = Some(rest.trim())
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned);
                self.spawn_worktree_thread(branch_hint, rt);
            }
            "worktree-remove" | "wt-remove" => {
                let path = self.active_thread().cwd.clone();
                let force = rest.trim() == "--force" || rest.trim() == "-f";
                rt.send(RuntimeCmd::RemoveWorktree { path, force });
            }
            "fork" => {
                let up_to = rest.trim().parse::<u32>().ok();
                self.fork_active_thread(up_to, false, None, rt);
            }
            "fork-wt" => {
                let branch_hint = Some(rest.trim())
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned);
                self.fork_active_thread(None, true, branch_hint, rt);
            }
            "rewind" => self.trigger_rewind(rt),
            "ship" | "pr" => {
                let t = self.active_thread();
                let commit_message = Some(rest.trim())
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned);
                rt.send(RuntimeCmd::ShipBranch {
                    cwd: t.cwd.clone(),
                    branch: t.branch.clone(),
                    title: t.title.clone(),
                    commit_message,
                });
                self.set_toast(format!("Shipping branch `{}`...", t.branch), false);
            }
            "add-host" => {
                if let (Some(label), Some(endpoint), Some(node_id)) =
                    (parts.next(), parts.next(), parts.next())
                {
                    rt.send(RuntimeCmd::AddHost {
                        label: label.to_owned(),
                        endpoint: endpoint.to_owned(),
                        node_id: node_id.to_owned(),
                    });
                } else {
                    self.set_toast("Usage: :add-host <label> <host:port> <sha256:...>", true);
                }
            }
            "oauth" => {
                let hid = self.active_thread().host_id.clone();
                let acct_id = parts
                    .next()
                    .map(str::to_owned)
                    .unwrap_or_else(|| self.active_thread().account_id.clone());
                rt.send(RuntimeCmd::StartRemoteOAuth {
                    host_id: hid,
                    account_id: acct_id,
                });
            }
            "vault-sync" => {
                rt.send(RuntimeCmd::SyncVault);
            }
            "stop" | "interrupt" => {
                if let Some(tid) = self.active_thread().active_turn_id.clone() {
                    rt.send(RuntimeCmd::InterruptTurn {
                        host_id: self.active_thread().host_id.clone(),
                        thread_id: self.active_thread().id.clone(),
                        turn_id: tid,
                    });
                    self.set_toast("Sent SDK interrupt", false);
                }
            }
            "q" | "quit" => self.quit = true,
            other => self.set_toast(format!("Unknown command: :{other}"), true),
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
        let dock_h = BAR_H * s;
        let body_h = (h - dock_h).max(1.0);

        dl.begin(w, h);
        self.hits.clear();

        // Full-window base canvas
        dl.rect(0.0, 0.0, w, h, R_NONE, to_u32(pal.bg));

        let rail_w = if self.rail_open { (RAIL_W * s).min(w * 0.34) } else { 0.0 };
        if self.rail_open {
            self.draw_rail(dl, text, &pal, [0.0, 0.0, rail_w, body_h], s, bdr);
        }

        let center_x = rail_w;
        let center_w = (w - rail_w).max(1.0);
        let hdr_h = HEADER_H * s;
        self.draw_header(dl, text, &pal, [center_x, 0.0, center_w, hdr_h], s, bdr);

        let work_y = hdr_h;
        let work_h = (body_h - hdr_h).max(1.0);
        let split_diff_w = if self.diff_open && !self.diff_modal {
            (center_w * 0.42).clamp(280.0 * s, 440.0 * s)
        } else {
            0.0
        };
        let tl_col_w = (center_w - split_diff_w).max(1.0);
        let pty_h = if self.pty_open {
            (PTY_DRAWER_H * s).min(work_h * 0.4)
        } else {
            0.0
        };
        let comp_h = (COMPOSER_H * s).min((work_h - pty_h) * 0.45);
        let tl_h = (work_h - pty_h - comp_h).max(1.0);

        self.draw_timeline(dl, text, &pal, [center_x, work_y, tl_col_w, tl_h], s, bdr);
        self.draw_composer(
            dl,
            text,
            &pal,
            [center_x, work_y + tl_h, tl_col_w, comp_h],
            s,
            bdr,
        );
        if self.pty_open {
            self.draw_pty_drawer(
                dl,
                text,
                &pal,
                [center_x, work_y + tl_h + comp_h, tl_col_w, pty_h],
                s,
                bdr,
            );
        }

        if self.diff_open && !self.diff_modal {
            self.draw_diff_pane(
                dl,
                text,
                &pal,
                [center_x + tl_col_w, work_y, split_diff_w, work_h],
                s,
                bdr,
            );
        }

        // Floating overlays
        if self.acct_popover_open {
            self.draw_account_popover(
                dl,
                text,
                &pal,
                center_x + 16.0 * s,
                work_y + tl_h - 8.0 * s,
                s,
                bdr,
            );
        }
        if self.model_popover_open {
            self.draw_model_popover(
                dl,
                text,
                &pal,
                center_x + 16.0 * s,
                work_y + tl_h - 8.0 * s,
                s,
                bdr,
            );
        }
        if self.hosts_popover_open {
            self.draw_hosts_popover(
                dl,
                text,
                &pal,
                center_x + 16.0 * s,
                hdr_h + 6.0 * s,
                s,
                bdr,
            );
        }
        if !self.slash_matches().is_empty() {
            let col_w = (tl_col_w - 32.0 * s).min(MAX_TIMELINE_W * s).max(180.0 * s);
            let col_x = center_x + (tl_col_w - col_w) * 0.5;
            self.draw_slash_popover(
                dl,
                text,
                &pal,
                col_x,
                work_y + tl_h - 4.0 * s,
                col_w,
                s,
                bdr,
            );
        } else if !self.file_matches().is_empty() {
            let col_w = (tl_col_w - 32.0 * s).min(MAX_TIMELINE_W * s).max(180.0 * s);
            let col_x = center_x + (tl_col_w - col_w) * 0.5;
            self.draw_file_popover(
                dl,
                text,
                &pal,
                col_x,
                work_y + tl_h - 4.0 * s,
                col_w,
                s,
                bdr,
            );
        }

        if self.diff_open && self.diff_modal {
            draw_modal_scrim(dl, w, body_h, &pal, 1.0);
            let mx = 36.0 * s;
            let my = 24.0 * s;
            let mw = (w - 72.0 * s).max(240.0 * s);
            let mh = (body_h - 48.0 * s).max(180.0 * s);
            draw_modal_card(dl, mx, my, mw, mh, s, &pal, 1.0);
            self.draw_diff_pane(dl, text, &pal, [mx, my, mw, mh], s, bdr);
        }

        // Toast
        if let Some((msg, is_err, _)) = &self.toast {
            let tw =
                (text.measure(FontFace::UiRegular, FONT_META * s, msg) + 24.0 * s).min(w * 0.65);
            let th = 28.0 * s;
            let tx = w - tw - 16.0 * s;
            let ty = hdr_h + 10.0 * s;
            dl.rect_bordered(
                tx,
                ty,
                tw,
                th,
                R_SM * s,
                to_u32(pal.sec),
                bdr,
                to_u32(if *is_err { pal.err } else { pal.acc }),
            );
            text.draw_elided(
                dl,
                FontFace::UiRegular,
                FONT_META * s,
                tx + 10.0 * s,
                baseline_center(ty, th, FONT_META * s),
                tw - 20.0 * s,
                to_u32(pal.fg),
                msg,
            );
        }

        // 26px Unified Vim Bottom Dock
        self.draw_dock(dl, text, &pal, [0.0, body_h, w, dock_h], s, bdr);

        self.last_prim_count = dl.prims.len();
        self.last_frame_ms = t0.elapsed().as_secs_f32() * 1000.0;
    }

    fn draw_rail(
        &mut self,
        dl: &mut DrawList,
        text: &mut TextEngine,
        pal: &Palette,
        rect: [f32; 4],
        s: f32,
        bdr: f32,
    ) {
        let [rx, ry, rw, rh] = rect;
        dl.rect(rx, ry, rw, rh, R_NONE, to_u32(pal.sec));
        dl.rect(rx + rw - bdr, ry, bdr, rh, R_NONE, to_u32(pal.bdr));

        // Top rail bar (38px)
        let hdr_h = HEADER_H * s;
        dl.rect(rx, ry + hdr_h - bdr, rw, bdr, R_NONE, to_u32(pal.bdr));
        dl.rect(
            rx + 12.0 * s,
            ry + hdr_h * 0.5 - 3.5 * s,
            7.0 * s,
            7.0 * s,
            3.5 * s,
            to_u32(pal.ok),
        );
        text.draw_line(
            dl,
            FontFace::UiSemiBold,
            FONT_BODY * s,
            rx + 25.0 * s,
            baseline_center(ry, hdr_h, FONT_BODY * s),
            rw - 156.0 * s,
            to_u32(pal.fg),
            "Velterm",
        );

        let wt_r = [rx + rw - 134.0 * s, ry + 7.0 * s, 38.0 * s, 24.0 * s];
        let wt_bg = if self.is_hovered(&HitTarget::NewWorktree) {
            pal.hov
        } else {
            pal.bg
        };
        dl.rect_bordered(
            wt_r[0],
            wt_r[1],
            wt_r[2],
            wt_r[3],
            R_SM * s,
            to_u32(wt_bg),
            bdr,
            to_u32(pal.bdr),
        );
        text.draw_line(
            dl,
            FontFace::Mono,
            FONT_MICRO * s,
            wt_r[0] + 6.0 * s,
            baseline_center(wt_r[1], wt_r[3], FONT_MICRO * s),
            wt_r[2] - 8.0 * s,
            to_u32(pal.mut_fg),
            "+WT",
        );
        self.hits.push(wt_r, HitTarget::NewWorktree);

        let new_r = [rx + rw - 92.0 * s, ry + 7.0 * s, 54.0 * s, 24.0 * s];
        let new_bg = if self.is_hovered(&HitTarget::NewThread) {
            pal.hov
        } else {
            pal.bg
        };
        dl.rect_bordered(
            new_r[0],
            new_r[1],
            new_r[2],
            new_r[3],
            R_SM * s,
            to_u32(new_bg),
            bdr,
            to_u32(pal.bdr),
        );
        draw_plus_icon(
            text,
            dl,
            new_r[0] + 12.0 * s,
            new_r[1] + new_r[3] * 0.5,
            11.0,
            s,
            to_u32(pal.fg),
        );
        text.draw_line(
            dl,
            FontFace::UiRegular,
            FONT_META * s,
            new_r[0] + 21.0 * s,
            baseline_center(new_r[1], new_r[3], FONT_META * s),
            new_r[2] - 24.0 * s,
            to_u32(pal.fg),
            "New",
        );
        self.hits.push(new_r, HitTarget::NewThread);

        let col_r = [rx + rw - 32.0 * s, ry + 7.0 * s, 24.0 * s, 24.0 * s];
        let col_bg = if self.is_hovered(&HitTarget::ToggleRail) {
            pal.hov
        } else {
            pal.bg
        };
        dl.rect_bordered(
            col_r[0],
            col_r[1],
            col_r[2],
            col_r[3],
            R_SM * s,
            to_u32(col_bg),
            bdr,
            to_u32(pal.bdr),
        );
        draw_sidebar_icon(
            text,
            dl,
            col_r[0] + col_r[2] * 0.5,
            col_r[1] + col_r[3] * 0.5,
            13.0,
            s,
            to_u32(pal.mut_fg),
        );
        self.hits.push(col_r, HitTarget::ToggleRail);

        // Multi-host 1:N P2P filter chips
        let chip_y = ry + hdr_h + 7.0 * s;
        let mut cx = rx + 10.0 * s;
        let mut chip_entries: Vec<(String, String, Option<u32>)> =
            vec![("all".to_owned(), "All".to_owned(), None)];
        for h in &self.hosts {
            let dot = if h.online {
                h.accent_rgba
            } else {
                to_u32(pal.err)
            };
            chip_entries.push((h.host_id.clone(), h.label.clone(), Some(dot)));
        }

        for (id, lbl, dot_opt) in chip_entries {
            let dot_pad = if dot_opt.is_some() { 11.0 * s } else { 0.0 };
            let cw = text.measure(FontFace::UiRegular, FONT_META * s, &lbl) + 16.0 * s + dot_pad;
            if cx + cw > rx + rw - 8.0 * s {
                break;
            }
            let cr = [cx, chip_y, cw, 22.0 * s];
            let tgt = HitTarget::HostFilter(id.clone());
            let active = self.host_filter == id;
            let bg = if active {
                pal.sel
            } else if self.is_hovered(&tgt) {
                pal.hov
            } else {
                pal.sec
            };
            dl.rect_bordered(
                cr[0],
                cr[1],
                cr[2],
                cr[3],
                R_SM * s,
                to_u32(bg),
                if active { bdr } else { 0.0 },
                to_u32(pal.bdr),
            );
            if let Some(dc) = dot_opt {
                dl.rect(
                    cr[0] + 7.0 * s,
                    cr[1] + 8.5 * s,
                    5.0 * s,
                    5.0 * s,
                    2.5 * s,
                    dc,
                );
            }
            text.draw_line(
                dl,
                if active {
                    FontFace::UiSemiBold
                } else {
                    FontFace::UiRegular
                },
                FONT_META * s,
                cr[0] + 8.0 * s + dot_pad,
                baseline_center(cr[1], cr[3], FONT_META * s),
                cw - 12.0 * s - dot_pad,
                to_u32(if active { pal.fg } else { pal.mut_fg }),
                &lbl,
            );
            self.hits.push(cr, tgt);
            cx += cw + 5.0 * s;
        }
        let sep_y = chip_y + 29.0 * s;
        dl.rect(rx, sep_y, rw, bdr, R_NONE, to_u32(pal.bdr));

        // Thread list + Needs Approval inbox
        let mut y = sep_y + 8.0 * s;
        dl.push_clip(rx, sep_y + bdr, rw - bdr, rh - (sep_y - ry));

        let waiting_threads: Vec<(String, String, String)> = self
            .threads
            .iter()
            .filter_map(|t| {
                t.turns.iter().find_map(|tu| {
                    tu.approval
                        .as_ref()
                        .filter(|a| a.resolved.is_none())
                        .map(|a| (t.id.clone(), t.title.clone(), a.detail.clone()))
                })
            })
            .collect();

        if !waiting_threads.is_empty() {
            let warn_col = rgba(234, 179, 84, 255);
            let warn_tint = rgba(234, 179, 84, 26);
            text.draw_line(
                dl,
                FontFace::UiSemiBold,
                FONT_META * s,
                rx + 12.0 * s,
                y + 12.0 * s,
                rw - 24.0 * s,
                warn_col,
                "Needs approval",
            );
            y += 22.0 * s;
            for (tid, title, cmd) in waiting_threads {
                let cr = [rx + 10.0 * s, y, rw - 20.0 * s, 48.0 * s];
                // Full 1px semantic border + subtle tint (zero side-stripe on rounded box!)
                dl.rect_bordered(cr[0], cr[1], cr[2], cr[3], R_SM * s, warn_tint, bdr, warn_col);
                text.draw_elided(
                    dl,
                    FontFace::Mono,
                    FONT_META * s,
                    cr[0] + 9.0 * s,
                    cr[1] + 18.0 * s,
                    cr[2] - 18.0 * s,
                    to_u32(pal.fg),
                    &cmd,
                );
                text.draw_elided(
                    dl,
                    FontFace::UiRegular,
                    FONT_MICRO * s,
                    cr[0] + 9.0 * s,
                    cr[1] + 36.0 * s,
                    cr[2] - 18.0 * s,
                    to_u32(pal.mut_fg),
                    &title,
                );
                self.hits.push(cr, HitTarget::Thread(tid));
                y += 56.0 * s;
            }
        }

        text.draw_line(
            dl,
            FontFace::UiSemiBold,
            FONT_META * s,
            rx + 12.0 * s,
            y + 12.0 * s,
            rw - 24.0 * s,
            to_u32(pal.mut_fg),
            "Threads",
        );
        y += 24.0 * s;

        for (i, th) in self.threads.iter().enumerate() {
            if self.host_filter != "all" && th.host_id != self.host_filter {
                continue;
            }
            let row = [rx, y, rw - bdr, 48.0 * s];
            let tgt = HitTarget::Thread(th.id.clone());
            let active = i == self.active_thread_idx;
            if active {
                dl.rect(row[0], row[1], row[2], row[3], R_NONE, to_u32(pal.sel));
                dl.rect(
                    row[0],
                    row[1],
                    ACCENT_BAR_W * s,
                    row[3],
                    R_NONE,
                    to_u32(pal.acc),
                );
            } else if self.is_hovered(&tgt) {
                dl.rect(row[0], row[1], row[2], row[3], R_NONE, to_u32(pal.hov));
            }
            let dot_col = match th.status {
                ThreadStatus::Working => rgba(108, 176, 255, 255),
                ThreadStatus::Waiting => rgba(234, 179, 84, 255),
                ThreadStatus::Finished => to_u32(pal.ok),
                ThreadStatus::Errored => to_u32(pal.err),
                ThreadStatus::Idle => to_u32(pal.mut_fg),
            };
            dl.rect(
                row[0] + 12.0 * s,
                row[1] + 13.0 * s,
                6.0 * s,
                6.0 * s,
                3.0 * s,
                dot_col,
            );
            text.draw_elided(
                dl,
                FontFace::UiSemiBold,
                FONT_BODY * s,
                row[0] + 24.0 * s,
                row[1] + 20.0 * s,
                row[2] - 34.0 * s,
                to_u32(pal.fg),
                &th.title,
            );
            let acct_name = self
                .account_by_id(&th.account_id)
                .map(|a| a.display_name.as_str())
                .unwrap_or(&th.account_id);
            let acct_col = self
                .account_by_id(&th.account_id)
                .map(|a| a.accent_rgba)
                .unwrap_or_else(|| to_u32(pal.acc));
            dl.rect(
                row[0] + 24.0 * s,
                row[1] + 31.0 * s,
                5.0 * s,
                5.0 * s,
                2.5 * s,
                acct_col,
            );
            let sub = format!("{acct_name} · {}", th.host_id);
            let diff_str = format!("+{} -{}", th.additions(), th.deletions());
            let dw = text.measure(FontFace::Mono, FONT_MICRO * s, &diff_str);
            text.draw_elided(
                dl,
                FontFace::UiRegular,
                FONT_MICRO * s,
                row[0] + 34.0 * s,
                row[1] + 37.0 * s,
                (row[2] - 48.0 * s - dw).max(20.0 * s),
                to_u32(pal.mut_fg),
                &sub,
            );
            if th.additions() > 0 || th.deletions() > 0 {
                text.draw_line(
                    dl,
                    FontFace::Mono,
                    FONT_MICRO * s,
                    row[0] + row[2] - dw - 10.0 * s,
                    row[1] + 37.0 * s,
                    dw + 4.0 * s,
                    to_u32(pal.ok),
                    &diff_str,
                );
            }
            let del_tgt = HitTarget::DeleteThread(th.id.clone());
            let row_hov = self.is_hovered(&tgt) || self.is_hovered(&del_tgt);
            if row_hov && self.threads.len() > 1 {
                let dr = [row[0] + row[2] - 24.0 * s, row[1] + 6.0 * s, 18.0 * s, 18.0 * s];
                if self.is_hovered(&del_tgt) {
                    dl.rect(dr[0], dr[1], dr[2], dr[3], R_SM * s, to_u32(pal.bg));
                }
                draw_close_icon(
                    text,
                    dl,
                    dr[0] + dr[2] * 0.5,
                    dr[1] + dr[3] * 0.5,
                    9.0,
                    s,
                    to_u32(pal.mut_fg),
                );
                self.hits.push(dr, del_tgt);
            }
            self.hits.push(row, tgt);
            y += 48.0 * s;
        }
        dl.pop_clip();
    }

    fn draw_header(
        &mut self,
        dl: &mut DrawList,
        text: &mut TextEngine,
        pal: &Palette,
        rect: [f32; 4],
        s: f32,
        bdr: f32,
    ) {
        let [hx, hy, hw, hh] = rect;
        dl.rect(hx, hy, hw, hh, R_NONE, to_u32(pal.sec));
        dl.rect(hx, hy + hh - bdr, hw, bdr, R_NONE, to_u32(pal.bdr));

        let mut lx = hx + 14.0 * s;
        if !self.rail_open {
            let br = [lx, hy + 7.0 * s, 26.0 * s, 24.0 * s];
            let bg = if self.is_hovered(&HitTarget::ToggleRail) {
                pal.hov
            } else {
                pal.bg
            };
            dl.rect_bordered(
                br[0],
                br[1],
                br[2],
                br[3],
                R_SM * s,
                to_u32(bg),
                bdr,
                to_u32(pal.bdr),
            );
            draw_sidebar_icon(
                text,
                dl,
                br[0] + br[2] * 0.5,
                br[1] + br[3] * 0.5,
                13.0,
                s,
                to_u32(pal.fg),
            );
            self.hits.push(br, HitTarget::ToggleRail);
            lx += 34.0 * s;
        }

        let th = self.active_thread().clone();
        let right_reserve = 285.0 * s;
        let tw = text.draw_elided(
            dl,
            FontFace::UiSemiBold,
            FONT_TITLE * s,
            lx,
            baseline_center(hy, hh, FONT_TITLE * s),
            (hw - (lx - hx) - right_reserve).min(260.0 * s).max(80.0 * s),
            to_u32(pal.fg),
            &th.title,
        );
        let route_str = self
            .host_by_id(&th.host_id)
            .map(|h| format!("{} {:.1}ms", h.route_label, h.rtt_ms))
            .unwrap_or_else(|| "Local".to_owned());
        let branch_meta = match &th.branch_status {
            Some(bs) => {
                let mut parts = Vec::new();
                if bs.is_worktree {
                    parts.push(format!("WT:{}", bs.branch));
                } else {
                    parts.push(bs.branch.clone());
                }
                if bs.dirty_files > 0 {
                    parts.push(format!("*{}", bs.dirty_files));
                }
                if bs.ahead > 0 || bs.behind > 0 {
                    parts.push(format!("+{} -{}", bs.ahead, bs.behind));
                }
                parts.join(" ")
            }
            None => th.branch.clone(),
        };
        let meta = format!("{} · {branch_meta} · {route_str}", th.host_id);
        let meta_x = lx + tw + 12.0 * s;
        let meta_max_w = (hw - (lx - hx) - tw - right_reserve - 16.0 * s).max(0.0);
        let meta_w = text.draw_elided(
            dl,
            FontFace::Mono,
            FONT_META * s,
            meta_x,
            baseline_center(hy, hh, FONT_META * s),
            meta_max_w,
            to_u32(if self.is_hovered(&HitTarget::ToggleHostsPopover) {
                pal.fg
            } else {
                pal.mut_fg
            }),
            &meta,
        );
        if meta_w > 0.0 {
            self.hits.push(
                [meta_x - 4.0 * s, hy + 6.0 * s, meta_w + 8.0 * s, hh - 12.0 * s],
                HitTarget::ToggleHostsPopover,
            );
        }

        // Right 3-button workspace control with crisp SDF icons (Shell, Diff, Turn)
        let mut rx = hx + hw - 14.0 * s;

        // Shell button
        {
            let lbl = "Shell";
            let bw = text.measure(FontFace::UiRegular, FONT_META * s, lbl) + 32.0 * s;
            rx -= bw;
            let br = [rx, hy + 7.0 * s, bw, 24.0 * s];
            let bg = if self.pty_open {
                pal.sel
            } else if self.is_hovered(&HitTarget::TogglePty) {
                pal.hov
            } else {
                pal.bg
            };
            dl.rect_bordered(
                br[0],
                br[1],
                br[2],
                br[3],
                R_SM * s,
                to_u32(bg),
                bdr,
                to_u32(if self.pty_open { pal.acc } else { pal.bdr }),
            );
            draw_terminal_icon(
                text,
                dl,
                br[0] + 13.0 * s,
                br[1] + br[3] * 0.5,
                12.0,
                s,
                to_u32(pal.fg),
            );
            text.draw_line(
                dl,
                FontFace::UiRegular,
                FONT_META * s,
                br[0] + 23.0 * s,
                baseline_center(br[1], br[3], FONT_META * s),
                bw - 26.0 * s,
                to_u32(pal.fg),
                lbl,
            );
            self.hits.push(br, HitTarget::TogglePty);
            rx -= 6.0 * s;
        }

        // Diff button
        {
            let comment_suffix = if th.diff_comments.is_empty() {
                String::new()
            } else {
                format!(" · {}", th.diff_comments.len())
            };
            let lbl = format!("+{} -{}{comment_suffix}", th.additions(), th.deletions());
            let bw = text.measure(FontFace::Mono, FONT_META * s, &lbl) + 32.0 * s;
            rx -= bw;
            let br = [rx, hy + 7.0 * s, bw, 24.0 * s];
            let bg = if self.diff_open {
                pal.sel
            } else if self.is_hovered(&HitTarget::ToggleDiff) {
                pal.hov
            } else {
                pal.bg
            };
            dl.rect_bordered(
                br[0],
                br[1],
                br[2],
                br[3],
                R_SM * s,
                to_u32(bg),
                bdr,
                to_u32(if self.diff_open { pal.acc } else { pal.bdr }),
            );
            draw_diff_icon(
                text,
                dl,
                br[0] + 13.0 * s,
                br[1] + br[3] * 0.5,
                12.0,
                s,
                to_u32(pal.ok),
            );
            text.draw_line(
                dl,
                FontFace::Mono,
                FONT_META * s,
                br[0] + 23.0 * s,
                baseline_center(br[1], br[3], FONT_META * s),
                bw - 26.0 * s,
                to_u32(pal.fg),
                &lbl,
            );
            self.hits.push(br, HitTarget::ToggleDiff);
            rx -= 6.0 * s;
        }

        // Turn checkpoint pill
        {
            let lbl = format!("Turn {}", th.checkpoints.len());
            let bw = text.measure(FontFace::UiRegular, FONT_META * s, &lbl) + 18.0 * s;
            rx -= bw;
            let br = [rx, hy + 7.0 * s, bw, 24.0 * s];
            dl.rect_bordered(
                br[0],
                br[1],
                br[2],
                br[3],
                R_SM * s,
                to_u32(pal.bg),
                bdr,
                to_u32(pal.bdr),
            );
            text.draw_line(
                dl,
                FontFace::UiRegular,
                FONT_META * s,
                br[0] + 9.0 * s,
                baseline_center(br[1], br[3], FONT_META * s),
                bw - 12.0 * s,
                to_u32(pal.mut_fg),
                &lbl,
            );
            self.hits.push(br, HitTarget::ToggleDiff);
        }
    }

    fn draw_timeline(
        &mut self,
        dl: &mut DrawList,
        text: &mut TextEngine,
        pal: &Palette,
        rect: [f32; 4],
        s: f32,
        bdr: f32,
    ) {
        let [tx, ty, tw, th] = rect;
        self.timeline_rect = rect;
        self.selectable_lines.clear();
        let scroll_y = self.active_thread().scroll_y;
        let active_sel = self.normalized_timeline_selection();
        dl.push_clip(tx, ty, tw, th);

        // Centered ~74ch editorial reading column
        let col_w = (tw - 56.0 * s).min(MAX_TIMELINE_W * s).max(180.0 * s);
        let col_x = tx + (tw - col_w) * 0.5;
        let body_fs = (FONT_BODY + 0.5) * s;
        let inline_code_fs = FONT_META * s;
        let line_h = 22.5 * s;
        let code_lh = 18.5 * s;

        let turns = self.active_thread().turns.clone();
        let active_tid = self.active_thread().id.clone();
        let mut cursor_y = ty + 24.0 * s - scroll_y;
        let start_y = cursor_y;

        let paint_sel = |dl: &mut DrawList,
                         sel_lines: &mut Vec<SelectableLine>,
                         y_top: f32,
                         y_bot: f32,
                         x_l: f32,
                         x_r: f32,
                         line_txt: String| {
            let cy_top = y_top + scroll_y;
            let cy_bot = y_bot + scroll_y;
            if let Some((sx, sy, ex, ey)) = active_sel
                && cy_bot >= sy
                && cy_top <= ey
            {
                let is_first = cy_top <= sy && sy <= cy_bot;
                let is_last = cy_top <= ey && ey <= cy_bot;
                let hl_x0 = if is_first { sx.clamp(x_l, x_r) } else { x_l };
                let hl_x1 = if is_last { ex.clamp(x_l, x_r) } else { x_r };
                if hl_x1 > hl_x0 + 1.0 {
                    dl.rect(
                        hl_x0,
                        y_top,
                        hl_x1 - hl_x0,
                        (y_bot - y_top).max(12.0 * s),
                        2.0 * s,
                        rgba(108, 176, 255, 62),
                    );
                }
            }
            sel_lines.push(SelectableLine {
                content_y_top: cy_top,
                content_y_bot: cy_bot,
                x_left: x_l,
                x_right: x_r,
                text: line_txt,
            });
        };

        for (ti, turn) in turns.iter().enumerate() {
            if turn.is_user {
                let clean = sanitize_display_text(&turn.text);
                let max_bubble_w = (col_w * 0.78).max(120.0 * s);
                let pad_x = 15.0 * s;
                let pad_y = 10.0 * s;
                let wrapped = wrap_text(&clean, max_bubble_w - pad_x * 2.0, |seg| {
                    text.measure(FontFace::UiRegular, body_fs, seg)
                });
                let max_line_w = wrapped
                    .iter()
                    .map(|l| text.measure(FontFace::UiRegular, body_fs, l))
                    .fold(0.0f32, f32::max);
                let bubble_w = (max_line_w + pad_x * 2.0)
                    .clamp(72.0 * s, max_bubble_w);
                let bubble_h = pad_y * 2.0 + (wrapped.len().max(1) as f32) * line_h - 4.0 * s;
                let bx = col_x + col_w - bubble_w;

                if cursor_y + bubble_h >= ty && cursor_y <= ty + th {
                    dl.rect_bordered(
                        bx,
                        cursor_y,
                        bubble_w,
                        bubble_h,
                        (R_MD + 4.0) * s,
                        to_u32(pal.sec),
                        bdr,
                        to_u32(pal.bdr),
                    );
                    let mut ly = cursor_y + pad_y + 13.5 * s;
                    for line in &wrapped {
                        let lw = text.measure(FontFace::UiRegular, body_fs, line);
                        paint_sel(
                            dl,
                            &mut self.selectable_lines,
                            ly - 14.0 * s,
                            ly + 5.0 * s,
                            bx + pad_x,
                            (bx + pad_x + lw).min(bx + bubble_w - pad_x),
                            line.clone(),
                        );
                        text.draw_line(
                            dl,
                            FontFace::UiRegular,
                            body_fs,
                            bx + pad_x,
                            ly,
                            bubble_w - pad_x * 2.0,
                            to_u32(pal.fg),
                            line,
                        );
                        ly += line_h;
                    }
                }
                cursor_y += bubble_h + 22.0 * s;
                continue;
            }

            // Assistant header: quiet dot + account name + subtle model tag
            let acct_name = self
                .account_by_id(&turn.account_id)
                .map(|a| a.display_name.clone())
                .unwrap_or_else(|| turn.account_id.clone());
            let acct_col = self
                .account_by_id(&turn.account_id)
                .map(|a| a.accent_rgba)
                .unwrap_or_else(|| to_u32(pal.acc));
            if cursor_y + 24.0 * s >= ty && cursor_y <= ty + th {
                dl.rect(
                    col_x,
                    cursor_y + 5.0 * s,
                    6.0 * s,
                    6.0 * s,
                    3.0 * s,
                    acct_col,
                );
                let adv = text.draw_line(
                    dl,
                    FontFace::UiSemiBold,
                    FONT_META * s,
                    col_x + 13.0 * s,
                    cursor_y + 12.0 * s,
                    col_w * 0.6,
                    to_u32(pal.fg),
                    &acct_name,
                );
                if let Some(ref mdl) = turn.model {
                    let short_m = mdl.rsplit('/').next().unwrap_or(mdl);
                    text.draw_elided(
                        dl,
                        FontFace::Mono,
                        FONT_MICRO * s,
                        col_x + 21.0 * s + adv,
                        cursor_y + 12.0 * s,
                        (col_w - adv - 76.0 * s).max(0.0),
                        to_u32(pal.ph),
                        short_m,
                    );
                }
                if !turn.text.is_empty() {
                    let cp_r = [col_x + col_w - 40.0 * s, cursor_y - 1.0 * s, 40.0 * s, 19.0 * s];
                    let cp_tgt = HitTarget::CopyTurn(ti);
                    if self.is_hovered(&cp_tgt) {
                        dl.rect(cp_r[0], cp_r[1], cp_r[2], cp_r[3], R_SM * s, to_u32(pal.hov));
                    }
                    text.draw_line(
                        dl,
                        FontFace::UiRegular,
                        FONT_MICRO * s,
                        cp_r[0] + 6.0 * s,
                        baseline_center(cp_r[1], cp_r[3], FONT_MICRO * s),
                        32.0 * s,
                        to_u32(if self.is_hovered(&cp_tgt) {
                            pal.fg
                        } else {
                            pal.ph
                        }),
                        "Copy",
                    );
                    self.hits.push_clipped(cp_r, [tx, ty, tw, th], cp_tgt);
                }
            }
            cursor_y += 24.0 * s;

            // Whisper-quiet collapsible Thinking / Reasoning disclosure
            if !turn.thinking.is_empty() {
                let clean_think = sanitize_display_text(&turn.thinking);
                let words = clean_think.split_whitespace().count();
                let lbl = format!("Thought · {words} words");
                let pill_w =
                    (text.measure(FontFace::UiRegular, FONT_META * s, &lbl) + 34.0 * s).min(col_w);
                let hdr_r = [col_x, cursor_y, pill_w, 23.0 * s];
                if hdr_r[1] + hdr_r[3] >= ty && hdr_r[1] <= ty + th {
                    let tgt = HitTarget::ToggleThinking(ti);
                    if self.is_hovered(&tgt) || turn.thinking_expanded {
                        dl.rect(
                            hdr_r[0],
                            hdr_r[1],
                            hdr_r[2],
                            hdr_r[3],
                            R_SM * s,
                            to_u32(if self.is_hovered(&tgt) { pal.hov } else { pal.sec }),
                        );
                    }
                    draw_chevron_icon(
                        text,
                        dl,
                        hdr_r[0] + 10.0 * s,
                        hdr_r[1] + hdr_r[3] * 0.5,
                        10.0,
                        s,
                        to_u32(pal.ph),
                        turn.thinking_expanded,
                    );
                    text.draw_line(
                        dl,
                        FontFace::UiRegular,
                        FONT_META * s,
                        hdr_r[0] + 21.0 * s,
                        baseline_center(hdr_r[1], hdr_r[3], FONT_META * s),
                        hdr_r[2] - 26.0 * s,
                        to_u32(pal.ph),
                        &lbl,
                    );
                    self.hits.push_clipped(hdr_r, [tx, ty, tw, th], tgt);
                }
                cursor_y += 26.0 * s;

                if turn.thinking_expanded {
                    let guide_start = cursor_y;
                    let think_lh = 18.5 * s;
                    let wrapped = wrap_text(&clean_think, col_w - 22.0 * s, |seg| {
                        text.measure(FontFace::UiRegular, FONT_META * s, seg)
                    });
                    for line in wrapped.iter().take(40) {
                        if cursor_y + think_lh >= ty && cursor_y <= ty + th {
                            let lw = text.measure(FontFace::UiRegular, FONT_META * s, line);
                            paint_sel(
                                dl,
                                &mut self.selectable_lines,
                                cursor_y,
                                cursor_y + think_lh,
                                col_x + 16.0 * s,
                                (col_x + 16.0 * s + lw).min(col_x + col_w),
                                line.clone(),
                            );
                            text.draw_line(
                                dl,
                                FontFace::UiRegular,
                                FONT_META * s,
                                col_x + 16.0 * s,
                                cursor_y + 13.0 * s,
                                col_w - 20.0 * s,
                                to_u32(pal.mut_fg),
                                line,
                            );
                        }
                        cursor_y += think_lh;
                    }
                    let guide_h = (cursor_y - guide_start - 3.0 * s).max(0.0);
                    if guide_h > 0.0 && guide_start + guide_h >= ty && guide_start <= ty + th {
                        dl.rect(
                            col_x + 6.0 * s,
                            guide_start,
                            (1.5 * s).max(1.0),
                            guide_h,
                            R_NONE,
                            to_u32(pal.bdr),
                        );
                    }
                    cursor_y += 8.0 * s;
                }
            }

            // Borderless inline tool disclosure (zero 740px form-input box!)
            if !turn.tools.is_empty() {
                let lbl = if turn.tools.len() == 1 {
                    "1 tool step".to_owned()
                } else {
                    format!("{} tool steps", turn.tools.len())
                };
                let pill_w =
                    (text.measure(FontFace::UiRegular, FONT_META * s, &lbl) + 34.0 * s).min(col_w);
                let hdr_r = [col_x, cursor_y, pill_w, 24.0 * s];
                if hdr_r[1] + hdr_r[3] >= ty && hdr_r[1] <= ty + th {
                    let tgt = HitTarget::ToggleTools(ti);
                    if self.is_hovered(&tgt) || turn.tools_expanded {
                        dl.rect(
                            hdr_r[0],
                            hdr_r[1],
                            hdr_r[2],
                            hdr_r[3],
                            R_SM * s,
                            to_u32(if self.is_hovered(&tgt) { pal.hov } else { pal.sec }),
                        );
                    }
                    draw_chevron_icon(
                        text,
                        dl,
                        hdr_r[0] + 10.0 * s,
                        hdr_r[1] + hdr_r[3] * 0.5,
                        10.0,
                        s,
                        to_u32(pal.mut_fg),
                        turn.tools_expanded,
                    );
                    text.draw_line(
                        dl,
                        FontFace::UiRegular,
                        FONT_META * s,
                        hdr_r[0] + 21.0 * s,
                        baseline_center(hdr_r[1], hdr_r[3], FONT_META * s),
                        hdr_r[2] - 26.0 * s,
                        to_u32(pal.mut_fg),
                        &lbl,
                    );
                    self.hits.push_clipped(hdr_r, [tx, ty, tw, th], tgt);
                }
                cursor_y += 28.0 * s;

                if turn.tools_expanded {
                    let guide_start = cursor_y;
                    for (si, step) in turn.tools.iter().enumerate() {
                        let sr = [col_x + 14.0 * s, cursor_y, col_w - 14.0 * s, 22.0 * s];
                        if sr[1] + sr[3] >= ty && sr[1] <= ty + th {
                            let line = format!("{}  {}", step.name, step.target);
                            text.draw_elided(
                                dl,
                                FontFace::Mono,
                                FONT_MICRO * s,
                                sr[0] + 4.0 * s,
                                baseline_center(sr[1], sr[3], FONT_MICRO * s),
                                sr[2] - 60.0 * s,
                                to_u32(pal.mut_fg),
                                &line,
                            );
                            if !step.output.is_empty() {
                                let ob = [
                                    sr[0] + sr[2] - 48.0 * s,
                                    sr[1] + 2.0 * s,
                                    44.0 * s,
                                    18.0 * s,
                                ];
                                let otgt = HitTarget::ToggleToolOutput(ti, si);
                                if self.is_hovered(&otgt) {
                                    dl.rect(ob[0], ob[1], ob[2], ob[3], R_SM * s, to_u32(pal.hov));
                                }
                                text.draw_line(
                                    dl,
                                    FontFace::UiRegular,
                                    FONT_MICRO * s,
                                    ob[0] + 5.0 * s,
                                    baseline_center(ob[1], ob[3], FONT_MICRO * s),
                                    38.0 * s,
                                    to_u32(pal.mut_fg),
                                    if step.expanded { "Hide" } else { "Output" },
                                );
                                self.hits.push_clipped(ob, [tx, ty, tw, th], otgt);
                            }
                        }
                        cursor_y += 23.0 * s;

                        if step.expanded && !step.output.is_empty() {
                            let out_lines: Vec<&str> = step.output.lines().take(12).collect();
                            let oh = (out_lines.len() as f32) * code_lh + 12.0 * s;
                            if cursor_y + oh >= ty && cursor_y <= ty + th {
                                dl.rect_bordered(
                                    col_x + 16.0 * s,
                                    cursor_y,
                                    col_w - 16.0 * s,
                                    oh,
                                    R_SM * s,
                                    to_u32(pal.sec),
                                    bdr,
                                    to_u32(pal.bdr),
                                );
                                let mut oy = cursor_y + 15.0 * s;
                                for ol in out_lines {
                                    text.draw_elided(
                                        dl,
                                        FontFace::Mono,
                                        FONT_MICRO * s,
                                        col_x + 24.0 * s,
                                        oy,
                                        col_w - 40.0 * s,
                                        to_u32(pal.mut_fg),
                                        ol,
                                    );
                                    oy += code_lh;
                                }
                            }
                            cursor_y += oh + 6.0 * s;
                        }
                    }
                    let guide_h = (cursor_y - guide_start - 4.0 * s).max(0.0);
                    if guide_h > 0.0 && guide_start + guide_h >= ty && guide_start <= ty + th {
                        dl.rect(
                            col_x + 6.0 * s,
                            guide_start,
                            (1.5 * s).max(1.0),
                            guide_h,
                            R_NONE,
                            to_u32(pal.bdr),
                        );
                    }
                    cursor_y += 8.0 * s;
                }
            }

            // Rich styled Markdown blocks (inline code pills + bold + quotes + syntax-highlighted blocks)
            if !turn.text.is_empty() {
                let clean_md = sanitize_display_text(&turn.text);
                let blocks = parse_markdown(&clean_md);
                for blk in blocks {
                    match blk {
                        MdBlock::Heading { text: heading, .. } => {
                            cursor_y += 6.0 * s;
                            if cursor_y + 26.0 * s >= ty && cursor_y <= ty + th {
                                let hw = text.measure(FontFace::UiSemiBold, (FONT_TITLE + 1.0) * s, &heading);
                                paint_sel(
                                    dl,
                                    &mut self.selectable_lines,
                                    cursor_y,
                                    cursor_y + 24.0 * s,
                                    col_x,
                                    (col_x + hw).min(col_x + col_w),
                                    heading.clone(),
                                );
                                text.draw_elided(
                                    dl,
                                    FontFace::UiSemiBold,
                                    (FONT_TITLE + 1.0) * s,
                                    col_x,
                                    cursor_y + 17.0 * s,
                                    col_w,
                                    to_u32(pal.fg),
                                    &heading,
                                );
                            }
                            cursor_y += 28.0 * s;
                        }
                        MdBlock::Paragraph { spans } => {
                            let wrapped = wrap_styled_spans(&spans, col_w, |seg, st| {
                                measure_styled_span(text, seg, st, body_fs, inline_code_fs, s)
                            });
                            for line in &wrapped {
                                if cursor_y + line_h >= ty && cursor_y <= ty + th {
                                    let lw: f32 = line
                                        .iter()
                                        .map(|sp| measure_styled_span(text, &sp.text, sp.style, body_fs, inline_code_fs, s))
                                        .sum();
                                    let plain: String = line.iter().map(|sp| sp.text.as_str()).collect();
                                    paint_sel(
                                        dl,
                                        &mut self.selectable_lines,
                                        cursor_y,
                                        cursor_y + line_h,
                                        col_x,
                                        (col_x + lw).min(col_x + col_w),
                                        plain,
                                    );
                                    draw_styled_spans_line(
                                        dl,
                                        text,
                                        pal,
                                        col_x,
                                        cursor_y + 15.0 * s,
                                        col_w,
                                        line,
                                        body_fs,
                                        inline_code_fs,
                                        to_u32(pal.fg),
                                        s,
                                        bdr,
                                    );
                                }
                                cursor_y += line_h;
                            }
                            cursor_y += 10.0 * s;
                        }
                        MdBlock::Quote { spans } => {
                            let wrapped =
                                wrap_styled_spans(&spans, col_w - 16.0 * s, |seg, st| {
                                    measure_styled_span(text, seg, st, body_fs, inline_code_fs, s)
                                });
                            let qh = (wrapped.len().max(1) as f32) * line_h;
                            if cursor_y + qh >= ty && cursor_y <= ty + th {
                                dl.rect(
                                    col_x + 2.0 * s,
                                    cursor_y + 2.0 * s,
                                    2.0 * s,
                                    (qh - 4.0 * s).max(8.0 * s),
                                    1.0 * s,
                                    to_u32(pal.bdr),
                                );
                            }
                            for line in &wrapped {
                                if cursor_y + line_h >= ty && cursor_y <= ty + th {
                                    let lw: f32 = line
                                        .iter()
                                        .map(|sp| measure_styled_span(text, &sp.text, sp.style, body_fs, inline_code_fs, s))
                                        .sum();
                                    let plain: String = line.iter().map(|sp| sp.text.as_str()).collect();
                                    paint_sel(
                                        dl,
                                        &mut self.selectable_lines,
                                        cursor_y,
                                        cursor_y + line_h,
                                        col_x + 14.0 * s,
                                        (col_x + 14.0 * s + lw).min(col_x + col_w),
                                        plain,
                                    );
                                    draw_styled_spans_line(
                                        dl,
                                        text,
                                        pal,
                                        col_x + 14.0 * s,
                                        cursor_y + 15.0 * s,
                                        col_w - 14.0 * s,
                                        line,
                                        body_fs,
                                        inline_code_fs,
                                        to_u32(pal.mut_fg),
                                        s,
                                        bdr,
                                    );
                                }
                                cursor_y += line_h;
                            }
                            cursor_y += 10.0 * s;
                        }
                        MdBlock::ListItem { spans, .. } => {
                            let wrapped =
                                wrap_styled_spans(&spans, col_w - 20.0 * s, |seg, st| {
                                    measure_styled_span(text, seg, st, body_fs, inline_code_fs, s)
                                });
                            for (li, line) in wrapped.iter().enumerate() {
                                if cursor_y + line_h >= ty && cursor_y <= ty + th {
                                    if li == 0 {
                                        dl.rect(
                                            col_x + 5.0 * s,
                                            cursor_y + 9.5 * s,
                                            4.0 * s,
                                            4.0 * s,
                                            2.0 * s,
                                            to_u32(pal.mut_fg),
                                        );
                                    }
                                    let lw: f32 = line
                                        .iter()
                                        .map(|sp| measure_styled_span(text, &sp.text, sp.style, body_fs, inline_code_fs, s))
                                        .sum();
                                    let plain: String = line.iter().map(|sp| sp.text.as_str()).collect();
                                    paint_sel(
                                        dl,
                                        &mut self.selectable_lines,
                                        cursor_y,
                                        cursor_y + line_h,
                                        col_x + 18.0 * s,
                                        (col_x + 18.0 * s + lw).min(col_x + col_w),
                                        plain,
                                    );
                                    draw_styled_spans_line(
                                        dl,
                                        text,
                                        pal,
                                        col_x + 18.0 * s,
                                        cursor_y + 15.0 * s,
                                        col_w - 18.0 * s,
                                        line,
                                        body_fs,
                                        inline_code_fs,
                                        to_u32(pal.fg),
                                        s,
                                        bdr,
                                    );
                                }
                                cursor_y += line_h;
                            }
                            cursor_y += 5.5 * s;
                        }
                        MdBlock::CodeBlock { lang, raw, lines } => {
                            let box_h =
                                28.0 * s + (lines.len().max(1) as f32) * code_lh + 12.0 * s;
                            if cursor_y + box_h >= ty && cursor_y <= ty + th {
                                dl.rect_bordered(
                                    col_x,
                                    cursor_y,
                                    col_w,
                                    box_h,
                                    R_MD * s,
                                    to_u32(pal.sec),
                                    bdr,
                                    to_u32(pal.bdr),
                                );
                                dl.rect(
                                    col_x,
                                    cursor_y + 25.0 * s,
                                    col_w,
                                    bdr,
                                    R_NONE,
                                    to_u32(pal.bdr),
                                );
                                text.draw_line(
                                    dl,
                                    FontFace::Mono,
                                    FONT_MICRO * s,
                                    col_x + 12.0 * s,
                                    cursor_y + 16.0 * s,
                                    col_w - 72.0 * s,
                                    to_u32(pal.mut_fg),
                                    if lang.is_empty() { "code" } else { &lang },
                                );
                                let cp_r = [
                                    col_x + col_w - 50.0 * s,
                                    cursor_y + 3.0 * s,
                                    44.0 * s,
                                    19.0 * s,
                                ];
                                let cp_tgt = HitTarget::CopyCode(raw);
                                if self.is_hovered(&cp_tgt) {
                                    dl.rect(
                                        cp_r[0],
                                        cp_r[1],
                                        cp_r[2],
                                        cp_r[3],
                                        R_SM * s,
                                        to_u32(pal.hov),
                                    );
                                }
                                text.draw_line(
                                    dl,
                                    FontFace::UiRegular,
                                    FONT_MICRO * s,
                                    cp_r[0] + 8.0 * s,
                                    baseline_center(cp_r[1], cp_r[3], FONT_MICRO * s),
                                    32.0 * s,
                                    to_u32(if self.is_hovered(&cp_tgt) {
                                        pal.fg
                                    } else {
                                        pal.mut_fg
                                    }),
                                    "Copy",
                                );
                                self.hits.push_clipped(cp_r, [tx, ty, tw, th], cp_tgt);
                                let mut cy = cursor_y + 42.0 * s;
                                for code_line in &lines {
                                    let plain_code: String =
                                        code_line.iter().map(|sp| sp.text.as_str()).collect();
                                    let cw = text.measure(FontFace::Mono, FONT_META * s, &plain_code);
                                    paint_sel(
                                        dl,
                                        &mut self.selectable_lines,
                                        cy - 13.0 * s,
                                        cy + 5.0 * s,
                                        col_x + 12.0 * s,
                                        (col_x + 12.0 * s + cw).min(col_x + col_w - 12.0 * s),
                                        plain_code,
                                    );
                                    let mut cx = col_x + 12.0 * s;
                                    for sp in code_line {
                                        let col = code_span_color(sp.style, pal);
                                        let adv = text.draw_line(
                                            dl,
                                            FontFace::Mono,
                                            FONT_META * s,
                                            cx,
                                            cy,
                                            (col_x + col_w - 12.0 * s - cx).max(0.0),
                                            col,
                                            &sp.text,
                                        );
                                        cx += adv;
                                    }
                                    cy += code_lh;
                                }
                            }
                            cursor_y += box_h + 12.0 * s;
                        }
                    }
                }
            }

            // Live Interactive Approval Card (full 1px semantic border + subtle tint)
            if let Some(ap) = &turn.approval {
                let card_h = if ap.resolved.is_some() { 58.0 * s } else { 104.0 * s };
                if cursor_y + card_h >= ty && cursor_y <= ty + th {
                    let (bdr_col, fill_col, title_txt) = match ap.resolved {
                        None => (
                            rgba(234, 179, 84, 255),
                            rgba(234, 179, 84, 24),
                            "Approval required",
                        ),
                        Some(true) => (to_u32(pal.bdr), rgba(74, 222, 128, 22), "Approved"),
                        Some(false) => (to_u32(pal.bdr), rgba(229, 107, 95, 22), "Denied"),
                    };
                    dl.rect_bordered(
                        col_x, cursor_y, col_w, card_h, R_MD * s, fill_col, bdr, bdr_col,
                    );
                    let kind_lbl = match ap.kind {
                        ApprovalKind::ShellCommand => "Shell",
                        ApprovalKind::FileEdit => "File Edit",
                        ApprovalKind::Permission => "Permission",
                        ApprovalKind::UserQuestion => "Question",
                    };
                    text.draw_line(
                        dl,
                        FontFace::UiSemiBold,
                        FONT_META * s,
                        col_x + 12.0 * s,
                        cursor_y + 18.0 * s,
                        col_w - 24.0 * s,
                        bdr_col,
                        &format!("{title_txt} · {kind_lbl} · {}", ap.summary),
                    );
                    dl.rect_bordered(
                        col_x + 12.0 * s,
                        cursor_y + 26.0 * s,
                        col_w - 24.0 * s,
                        26.0 * s,
                        R_SM * s,
                        to_u32(pal.bg),
                        bdr,
                        to_u32(pal.bdr),
                    );
                    text.draw_elided(
                        dl,
                        FontFace::Mono,
                        FONT_META * s,
                        col_x + 20.0 * s,
                        baseline_center(cursor_y + 26.0 * s, 26.0 * s, FONT_META * s),
                        col_w - 40.0 * s,
                        to_u32(pal.fg),
                        &ap.detail,
                    );
                    if ap.resolved.is_none() {
                        let by = cursor_y + 62.0 * s;
                        if ap.kind == ApprovalKind::UserQuestion {
                            text.draw_line(
                                dl,
                                FontFace::UiRegular,
                                FONT_META * s,
                                col_x + 12.0 * s,
                                baseline_center(by, 28.0 * s, FONT_META * s),
                                col_w - 116.0 * s,
                                to_u32(pal.mut_fg),
                                "Type your answer in the composer below and press Enter",
                            );
                            let b3 = [col_x + col_w - 92.0 * s, by, 80.0 * s, 28.0 * s];
                            dl.rect_bordered(
                                b3[0],
                                b3[1],
                                b3[2],
                                b3[3],
                                R_SM * s,
                                to_u32(pal.bg),
                                bdr,
                                to_u32(pal.err),
                            );
                            text.draw_line(
                                dl,
                                FontFace::UiRegular,
                                FONT_META * s,
                                b3[0] + 10.0 * s,
                                baseline_center(b3[1], b3[3], FONT_META * s),
                                64.0 * s,
                                to_u32(pal.err),
                                "Cancel [n]",
                            );
                            self.hits.push_clipped(
                                b3,
                                [tx, ty, tw, th],
                                HitTarget::DenyApproval(active_tid.clone(), ap.req_id.clone()),
                            );
                        } else {
                            let b1 = [col_x + 12.0 * s, by, 96.0 * s, 28.0 * s];
                            let b2 = [col_x + 116.0 * s, by, 96.0 * s, 28.0 * s];
                            let b3 = [col_x + 220.0 * s, by, 80.0 * s, 28.0 * s];
                            dl.rect(b1[0], b1[1], b1[2], b1[3], R_SM * s, to_u32(pal.ok));
                            text.draw_line(
                                dl,
                                FontFace::UiSemiBold,
                                FONT_META * s,
                                b1[0] + 12.0 * s,
                                baseline_center(b1[1], b1[3], FONT_META * s),
                                80.0 * s,
                                rgba(10, 10, 11, 255),
                                "Approve [y]",
                            );
                            dl.rect_bordered(
                                b2[0],
                                b2[1],
                                b2[2],
                                b2[3],
                                R_SM * s,
                                to_u32(pal.bg),
                                bdr,
                                to_u32(pal.bdr),
                            );
                            text.draw_line(
                                dl,
                                FontFace::UiRegular,
                                FONT_META * s,
                                b2[0] + 12.0 * s,
                                baseline_center(b2[1], b2[3], FONT_META * s),
                                80.0 * s,
                                to_u32(pal.fg),
                                "Session [a]",
                            );
                            dl.rect_bordered(
                                b3[0],
                                b3[1],
                                b3[2],
                                b3[3],
                                R_SM * s,
                                to_u32(pal.bg),
                                bdr,
                                to_u32(pal.err),
                            );
                            text.draw_line(
                                dl,
                                FontFace::UiRegular,
                                FONT_META * s,
                                b3[0] + 14.0 * s,
                                baseline_center(b3[1], b3[3], FONT_META * s),
                                64.0 * s,
                                to_u32(pal.err),
                                "Deny [n]",
                            );

                            self.hits.push_clipped(
                                b1,
                                [tx, ty, tw, th],
                                HitTarget::ApproveOnce(active_tid.clone(), ap.req_id.clone()),
                            );
                            self.hits.push_clipped(
                                b2,
                                [tx, ty, tw, th],
                                HitTarget::ApproveSession(active_tid.clone(), ap.req_id.clone()),
                            );
                            self.hits.push_clipped(
                                b3,
                                [tx, ty, tw, th],
                                HitTarget::DenyApproval(active_tid.clone(), ap.req_id.clone()),
                            );
                        }
                    }
                }
                cursor_y += card_h + 12.0 * s;
            }

            // Whisper-quiet hairline checkpoint strip (NO heavy box; only shown when files changed)
            if let Some(cp) = &turn.checkpoint
                && cp.files_changed > 0
            {
                let row_h = 26.0 * s;
                if cursor_y + row_h >= ty && cursor_y <= ty + th {
                    dl.rect(col_x, cursor_y, col_w, bdr, R_NONE, to_u32(pal.bdr));
                    let base_y = baseline_center(cursor_y + 2.0 * s, row_h, FONT_MICRO * s);
                    let mut mx = col_x;
                    let turn_lbl = format!("Turn {}  ", cp.turn_number);
                    mx += text.draw_line(
                        dl,
                        FontFace::UiRegular,
                        FONT_MICRO * s,
                        mx,
                        base_y,
                        80.0 * s,
                        to_u32(pal.ph),
                        &turn_lbl,
                    );
                    let add_lbl = format!("+{} ", cp.additions);
                    mx += text.draw_line(
                        dl,
                        FontFace::Mono,
                        FONT_MICRO * s,
                        mx,
                        base_y,
                        80.0 * s,
                        to_u32(pal.ok),
                        &add_lbl,
                    );
                    let del_lbl = format!("-{}  ", cp.deletions);
                    mx += text.draw_line(
                        dl,
                        FontFace::Mono,
                        FONT_MICRO * s,
                        mx,
                        base_y,
                        80.0 * s,
                        to_u32(pal.err),
                        &del_lbl,
                    );
                    let files_lbl = format!("{} files", cp.files_changed);
                    text.draw_line(
                        dl,
                        FontFace::Mono,
                        FONT_MICRO * s,
                        mx,
                        base_y,
                        120.0 * s,
                        to_u32(pal.ph),
                        &files_lbl,
                    );

                    let vd = [col_x + col_w - 162.0 * s, cursor_y + 3.0 * s, 60.0 * s, 22.0 * s];
                    let fk = [col_x + col_w - 96.0 * s, cursor_y + 3.0 * s, 38.0 * s, 22.0 * s];
                    let rw = [col_x + col_w - 52.0 * s, cursor_y + 3.0 * s, 52.0 * s, 22.0 * s];
                    if self.is_hovered(&HitTarget::ToggleDiff) {
                        dl.rect(vd[0], vd[1], vd[2], vd[3], R_SM * s, to_u32(pal.hov));
                    }
                    let fk_tgt = HitTarget::ForkThread(Some(cp.turn_number));
                    if self.is_hovered(&fk_tgt) {
                        dl.rect(fk[0], fk[1], fk[2], fk[3], R_SM * s, to_u32(pal.hov));
                    }
                    if self.is_hovered(&HitTarget::RewindLatest) {
                        dl.rect(rw[0], rw[1], rw[2], rw[3], R_SM * s, to_u32(pal.hov));
                    }
                    text.draw_line(
                        dl,
                        FontFace::UiRegular,
                        FONT_MICRO * s,
                        vd[0] + 4.0 * s,
                        base_y,
                        56.0 * s,
                        to_u32(pal.mut_fg),
                        "View diff",
                    );
                    text.draw_line(
                        dl,
                        FontFace::UiRegular,
                        FONT_MICRO * s,
                        fk[0] + 6.0 * s,
                        base_y,
                        30.0 * s,
                        to_u32(pal.mut_fg),
                        "Fork",
                    );
                    text.draw_line(
                        dl,
                        FontFace::UiRegular,
                        FONT_MICRO * s,
                        rw[0] + 6.0 * s,
                        base_y,
                        46.0 * s,
                        to_u32(pal.mut_fg),
                        "Rewind",
                    );
                    self.hits.push_clipped(vd, [tx, ty, tw, th], HitTarget::ToggleDiff);
                    self.hits.push_clipped(fk, [tx, ty, tw, th], fk_tgt);
                    self.hits.push_clipped(rw, [tx, ty, tw, th], HitTarget::RewindLatest);
                }
                cursor_y += row_h + 6.0 * s;
            }

            cursor_y += 22.0 * s;
        }

        let total_h = (cursor_y - start_y).max(0.0);
        let max_scroll = (total_h + 32.0 * s - th).max(0.0);
        if self.active_thread().sticky_bottom {
            self.active_thread_mut().scroll_y = max_scroll;
        } else {
            let cur = self.active_thread().scroll_y.clamp(0.0, max_scroll);
            self.active_thread_mut().scroll_y = cur;
        }

        if let Some(sb) = ScrollbarGeom::compute(
            tx + tw - 8.0 * s,
            ty + 4.0 * s,
            4.0 * s,
            th - 8.0 * s,
            total_h + 32.0 * s,
            self.active_thread().scroll_y,
            24.0 * s,
        ) {
            dl.rect(
                sb.thumb[0],
                sb.thumb[1],
                sb.thumb[2],
                sb.thumb[3],
                2.0 * s,
                to_u32(pal.bdr),
            );
        }

        dl.pop_clip();
    }

    fn draw_composer(
        &mut self,
        dl: &mut DrawList,
        text: &mut TextEngine,
        pal: &Palette,
        rect: [f32; 4],
        s: f32,
        bdr: f32,
    ) {
        let [cx, cy, cw, ch] = rect;
        dl.rect(cx, cy, cw, ch, R_NONE, to_u32(pal.sec));
        dl.rect(cx, cy, cw, bdr, R_NONE, to_u32(pal.bdr));

        let col_w = (cw - 32.0 * s).min(MAX_TIMELINE_W * s).max(180.0 * s);
        let col_x = cx + (cw - col_w) * 0.5;
        let box_r = [col_x, cy + 10.0 * s, col_w, ch - 20.0 * s];
        let focused = self.mode == UiMode::Compose && self.window_focused;
        dl.rect_bordered(
            box_r[0],
            box_r[1],
            box_r[2],
            box_r[3],
            R_MD * s,
            to_u32(pal.bg),
            bdr,
            to_u32(if focused { pal.acc } else { pal.bdr }),
        );
        self.hits
            .push_cursor(box_r, HitTarget::FocusComposer, CursorShape::Text);

        let ghost_suffix = self.active_ghost_suffix();
        let sug_count = self.active_thread().next_suggestions.len();
        let text_area_h = (box_r[3] - 34.0 * s).max(18.0 * s);
        dl.push_clip(
            box_r[0] + 10.0 * s,
            box_r[1] + 6.0 * s,
            box_r[2] - 20.0 * s,
            text_area_h,
        );
        let has_question = self.active_thread().pending_question().is_some();
        let next_queued_preview = self
            .active_thread()
            .queued_prompts
            .first()
            .map(|q| format!("Next queued: {}", q.prompt));
        if self.composer.is_empty() {
            let ghost_owned: String = if has_question {
                "Answer agent's question and press Enter...".to_owned()
            } else if let Some(ref qprev) = next_queued_preview {
                qprev.clone()
            } else {
                ghost_suffix
                    .as_deref()
                    .unwrap_or("Message agent via native SDK... (/ for commands, Shift+Enter newline)")
                    .to_owned()
            };
            let show_tab_hint = !has_question && next_queued_preview.is_none() && ghost_suffix.is_some();
            let hint_lbl = if show_tab_hint && sug_count > 1 {
                format!("Tab  {}/{}", (self.suggestion_idx % sug_count) + 1, sug_count)
            } else {
                "Tab".to_owned()
            };
            let tab_w = if show_tab_hint {
                text.measure(FontFace::Mono, FONT_MICRO * s, &hint_lbl) + 14.0 * s
            } else {
                0.0
            };
            text.draw_elided(
                dl,
                FontFace::UiRegular,
                FONT_BODY * s,
                box_r[0] + 14.0 * s,
                box_r[1] + 22.0 * s,
                (box_r[2] - 28.0 * s - tab_w).max(40.0 * s),
                if has_question {
                    rgba(234, 179, 84, 230)
                } else {
                    to_u32(pal.ph)
                },
                &ghost_owned,
            );
            if show_tab_hint {
                let tr = [
                    box_r[0] + box_r[2] - tab_w - 10.0 * s,
                    box_r[1] + 10.0 * s,
                    tab_w,
                    18.0 * s,
                ];
                dl.rect_bordered(
                    tr[0],
                    tr[1],
                    tr[2],
                    tr[3],
                    3.0 * s,
                    to_u32(pal.sec),
                    bdr,
                    to_u32(pal.bdr),
                );
                text.draw_line(
                    dl,
                    FontFace::Mono,
                    FONT_MICRO * s,
                    tr[0] + 6.0 * s,
                    baseline_center(tr[1], tr[3], FONT_MICRO * s),
                    tab_w - 8.0 * s,
                    to_u32(pal.mut_fg),
                    &hint_lbl,
                );
            }
            if focused {
                dl.rect(
                    box_r[0] + 12.0 * s,
                    box_r[1] + 10.0 * s,
                    1.8 * s,
                    15.0 * s,
                    0.0,
                    to_u32(pal.acc),
                );
            }
        } else {
            let lh = 17.0 * s;
            let start_row = self.composer.row.saturating_sub(2);
            for (vi, row_idx) in (start_row..self.composer.lines.len()).take(3).enumerate() {
                let line = &self.composer.lines[row_idx];
                let base_y = box_r[1] + 21.0 * s + (vi as f32) * lh;
                let drawn_w = text.draw_line(
                    dl,
                    FontFace::UiRegular,
                    FONT_BODY * s,
                    box_r[0] + 12.0 * s,
                    base_y,
                    box_r[2] - 24.0 * s,
                    to_u32(pal.fg),
                    line,
                );
                if row_idx == 0
                    && let Some(ref suf) = ghost_suffix
                {
                    let gx = box_r[0] + 12.0 * s + drawn_w;
                    let rem = (box_r[0] + box_r[2] - 54.0 * s - gx).max(0.0);
                    if rem > 12.0 * s {
                        text.draw_elided(
                            dl,
                            FontFace::UiRegular,
                            FONT_BODY * s,
                            gx,
                            base_y,
                            rem,
                            to_u32(pal.ph),
                            suf,
                        );
                        let tr = [
                            box_r[0] + box_r[2] - 42.0 * s,
                            box_r[1] + 10.0 * s,
                            32.0 * s,
                            18.0 * s,
                        ];
                        dl.rect_bordered(
                            tr[0],
                            tr[1],
                            tr[2],
                            tr[3],
                            3.0 * s,
                            to_u32(pal.sec),
                            bdr,
                            to_u32(pal.bdr),
                        );
                        text.draw_line(
                            dl,
                            FontFace::Mono,
                            FONT_MICRO * s,
                            tr[0] + 6.0 * s,
                            baseline_center(tr[1], tr[3], FONT_MICRO * s),
                            24.0 * s,
                            to_u32(pal.mut_fg),
                            "Tab",
                        );
                    }
                }
                if focused && row_idx == self.composer.row {
                    let prefix = &line[..self.composer.col.min(line.len())];
                    let cx_pos = box_r[0]
                        + 12.0 * s
                        + text.measure(FontFace::UiRegular, FONT_BODY * s, prefix);
                    dl.rect(
                        cx_pos,
                        base_y - 12.0 * s,
                        1.8 * s,
                        15.0 * s,
                        0.0,
                        to_u32(pal.acc),
                    );
                }
            }
        }
        dl.pop_clip();

        // Bottom control strip inside composer
        let bar_y = box_r[1] + box_r[3] - 30.0 * s;
        let acct = self.account_by_id(&self.active_thread().account_id).cloned();
        let acct_lbl = acct
            .as_ref()
            .map(|a| {
                if a.auth_state == AuthState::LoginRequired {
                    format!("{} · Sign in", a.display_name)
                } else if let Some(q) = a.quotas.first() {
                    format!("{} · {} {}%", a.display_name, q.label, q.used_pct.round() as u32)
                } else {
                    a.display_name.clone()
                }
            })
            .unwrap_or_else(|| self.active_thread().account_id.clone());
        let acct_col = acct
            .as_ref()
            .map(|a| a.accent_rgba)
            .unwrap_or_else(|| to_u32(pal.acc));

        let ap_w = text.measure(FontFace::UiRegular, FONT_META * s, &acct_lbl) + 28.0 * s;
        let ap_r = [box_r[0] + 10.0 * s, bar_y, ap_w, 24.0 * s];
        let ap_bg = if self.is_hovered(&HitTarget::ToggleAcctPopover) {
            pal.hov
        } else {
            pal.sec
        };
        dl.rect_bordered(
            ap_r[0],
            ap_r[1],
            ap_r[2],
            ap_r[3],
            R_SM * s,
            to_u32(ap_bg),
            bdr,
            to_u32(pal.bdr),
        );
        dl.rect(
            ap_r[0] + 8.0 * s,
            ap_r[1] + 9.0 * s,
            6.0 * s,
            6.0 * s,
            3.0 * s,
            acct_col,
        );
        text.draw_line(
            dl,
            FontFace::UiRegular,
            FONT_META * s,
            ap_r[0] + 19.0 * s,
            baseline_center(ap_r[1], ap_r[3], FONT_META * s),
            ap_w - 22.0 * s,
            to_u32(pal.fg),
            &acct_lbl,
        );
        self.hits.push(ap_r, HitTarget::ToggleAcctPopover);

        // Live Model selector pill right beside Account pill
        let active_model_id = self
            .active_thread()
            .model
            .clone()
            .or_else(|| acct.as_ref().and_then(|a| a.default_model.clone()));
        let model_lbl = match active_model_id.as_deref() {
            Some(mid) => acct
                .as_ref()
                .and_then(|a| a.models.iter().find(|m| m.id == mid))
                .map(|m| m.label.clone())
                .unwrap_or_else(|| mid.to_owned()),
            None => "Model · Auto".to_owned(),
        };
        let md_w = (text.measure(FontFace::UiRegular, FONT_META * s, &model_lbl) + 20.0 * s)
            .min(185.0 * s);
        let md_r = [ap_r[0] + ap_r[2] + 6.0 * s, bar_y, md_w, 24.0 * s];
        let md_bg = if self.model_popover_open {
            pal.sel
        } else if self.is_hovered(&HitTarget::ToggleModelPopover) {
            pal.hov
        } else {
            pal.sec
        };
        dl.rect_bordered(
            md_r[0],
            md_r[1],
            md_r[2],
            md_r[3],
            R_SM * s,
            to_u32(md_bg),
            bdr,
            to_u32(if self.model_popover_open { pal.acc } else { pal.bdr }),
        );
        text.draw_elided(
            dl,
            FontFace::UiRegular,
            FONT_META * s,
            md_r[0] + 9.0 * s,
            baseline_center(md_r[1], md_r[3], FONT_META * s),
            md_w - 16.0 * s,
            to_u32(pal.fg),
            &model_lbl,
        );
        self.hits.push(md_r, HitTarget::ToggleModelPopover);

        let pm_lbl = self.perm_mode.label();
        let pm_w = text.measure(FontFace::UiRegular, FONT_META * s, pm_lbl) + 18.0 * s;
        let pm_r = [md_r[0] + md_r[2] + 6.0 * s, bar_y, pm_w, 24.0 * s];
        let pm_bg = if self.is_hovered(&HitTarget::CyclePermMode) {
            pal.hov
        } else {
            pal.sec
        };
        dl.rect_bordered(
            pm_r[0],
            pm_r[1],
            pm_r[2],
            pm_r[3],
            R_SM * s,
            to_u32(pm_bg),
            bdr,
            to_u32(pal.bdr),
        );
        text.draw_line(
            dl,
            FontFace::UiRegular,
            FONT_META * s,
            pm_r[0] + 9.0 * s,
            baseline_center(pm_r[1], pm_r[3], FONT_META * s),
            pm_w - 14.0 * s,
            to_u32(pal.mut_fg),
            pm_lbl,
        );
        self.hits.push(pm_r, HitTarget::CyclePermMode);

        let mut next_x = pm_r[0] + pm_r[2] + 8.0 * s;
        if self.active_thread().pending_handoff.is_some() {
            let hl = "Handoff armed";
            let hw = text.measure(FontFace::UiSemiBold, FONT_MICRO * s, hl) + 16.0 * s;
            dl.rect_bordered(
                next_x,
                bar_y,
                hw,
                24.0 * s,
                R_SM * s,
                rgba(234, 179, 84, 24),
                bdr,
                rgba(234, 179, 84, 255),
            );
            text.draw_line(
                dl,
                FontFace::UiSemiBold,
                FONT_MICRO * s,
                next_x + 8.0 * s,
                baseline_center(bar_y, 24.0 * s, FONT_MICRO * s),
                hw - 10.0 * s,
                rgba(234, 179, 84, 255),
                hl,
            );
            next_x += hw + 6.0 * s;
        }

        let q_len = self.active_thread().queued_prompts.len();
        if q_len > 0 {
            let steer_lbl = format!("Steer ({q_len})");
            let sw_btn = text.measure(FontFace::UiSemiBold, FONT_MICRO * s, &steer_lbl) + 18.0 * s;
            let st_r = [next_x, bar_y, sw_btn, 24.0 * s];
            dl.rect_bordered(
                st_r[0],
                st_r[1],
                st_r[2],
                st_r[3],
                R_SM * s,
                rgba(108, 176, 255, 28),
                bdr,
                rgba(108, 176, 255, 255),
            );
            text.draw_line(
                dl,
                FontFace::UiSemiBold,
                FONT_MICRO * s,
                st_r[0] + 9.0 * s,
                baseline_center(st_r[1], st_r[3], FONT_MICRO * s),
                sw_btn - 12.0 * s,
                to_u32(pal.fg),
                &steer_lbl,
            );
            self.hits.push(st_r, HitTarget::SteerNow);
            let mut qx = st_r[0] + st_r[2] + 4.0 * s;
            if q_len > 1 {
                let pop_r = [qx, bar_y, 34.0 * s, 24.0 * s];
                dl.rect_bordered(
                    pop_r[0],
                    pop_r[1],
                    pop_r[2],
                    pop_r[3],
                    R_SM * s,
                    to_u32(pal.sec),
                    bdr,
                    to_u32(pal.bdr),
                );
                text.draw_line(
                    dl,
                    FontFace::UiRegular,
                    FONT_MICRO * s,
                    pop_r[0] + 7.0 * s,
                    baseline_center(pop_r[1], pop_r[3], FONT_MICRO * s),
                    24.0 * s,
                    to_u32(pal.mut_fg),
                    "Pop",
                );
                self.hits.push(pop_r, HitTarget::DropNextQueued);
                qx += pop_r[2] + 4.0 * s;
            }
            let cn_r = [qx, bar_y, 24.0 * s, 24.0 * s];
            dl.rect_bordered(
                cn_r[0],
                cn_r[1],
                cn_r[2],
                cn_r[3],
                R_SM * s,
                to_u32(pal.sec),
                bdr,
                to_u32(pal.bdr),
            );
            draw_close_icon(
                text,
                dl,
                cn_r[0] + cn_r[2] * 0.5,
                cn_r[1] + cn_r[3] * 0.5,
                11.0,
                s,
                to_u32(pal.mut_fg),
            );
            self.hits.push(cn_r, HitTarget::CancelQueue);
        }

        // Send button with crisp SDF arrow icon
        let send_lbl = if has_question {
            "Answer"
        } else if self.active_thread().active_turn_id.is_some() {
            "Queue"
        } else {
            "Send"
        };
        let sw = 72.0 * s;
        let sr = [box_r[0] + box_r[2] - sw - 10.0 * s, bar_y, sw, 24.0 * s];
        dl.rect(sr[0], sr[1], sr[2], sr[3], R_SM * s, to_u32(pal.acc));
        draw_send_icon(
            text,
            dl,
            sr[0] + 15.0 * s,
            sr[1] + sr[3] * 0.5,
            11.0,
            s,
            to_u32(pal.acc_fg),
        );
        text.draw_line(
            dl,
            FontFace::UiSemiBold,
            FONT_META * s,
            sr[0] + 25.0 * s,
            baseline_center(sr[1], sr[3], FONT_META * s),
            sw - 28.0 * s,
            to_u32(pal.acc_fg),
            send_lbl,
        );
        self.hits.push(sr, HitTarget::SendPrompt);
    }

    fn draw_account_popover(
        &mut self,
        dl: &mut DrawList,
        text: &mut TextEngine,
        pal: &Palette,
        x: f32,
        bottom_y: f32,
        s: f32,
        bdr: f32,
    ) {
        let pw = 452.0 * s;
        let row_h = 66.0 * s;
        let hdr_h = 34.0 * s;
        let ph = hdr_h + (self.accounts.len().max(1) as f32) * row_h + 10.0 * s;
        let py = (bottom_y - ph).max(HEADER_H * s + 8.0 * s);

        draw_modal_card(dl, x, py, pw, ph, s, pal, 1.0);
        text.draw_line(
            dl,
            FontFace::UiSemiBold,
            FONT_META * s,
            x + 12.0 * s,
            baseline_center(py, hdr_h, FONT_META * s),
            pw - 148.0 * s,
            to_u32(pal.fg),
            "Accounts & Live Auth",
        );

        let rf_r = [x + pw - 126.0 * s, py + 5.0 * s, 58.0 * s, 24.0 * s];
        let add_r = [x + pw - 62.0 * s, py + 5.0 * s, 52.0 * s, 24.0 * s];
        dl.rect_bordered(
            rf_r[0],
            rf_r[1],
            rf_r[2],
            rf_r[3],
            R_SM * s,
            to_u32(if self.is_hovered(&HitTarget::RefreshAccounts) {
                pal.hov
            } else {
                pal.bg
            }),
            bdr,
            to_u32(pal.bdr),
        );
        text.draw_line(
            dl,
            FontFace::UiRegular,
            FONT_MICRO * s,
            rf_r[0] + 9.0 * s,
            baseline_center(rf_r[1], rf_r[3], FONT_MICRO * s),
            44.0 * s,
            to_u32(pal.mut_fg),
            "Refresh",
        );
        self.hits.push(rf_r, HitTarget::RefreshAccounts);

        dl.rect_bordered(
            add_r[0],
            add_r[1],
            add_r[2],
            add_r[3],
            R_SM * s,
            to_u32(if self.is_hovered(&HitTarget::OpenAddAccountCmd) {
                pal.hov
            } else {
                pal.bg
            }),
            bdr,
            to_u32(pal.acc),
        );
        draw_plus_icon(
            text,
            dl,
            add_r[0] + 12.0 * s,
            add_r[1] + add_r[3] * 0.5,
            10.0,
            s,
            to_u32(pal.fg),
        );
        text.draw_line(
            dl,
            FontFace::UiSemiBold,
            FONT_MICRO * s,
            add_r[0] + 21.0 * s,
            baseline_center(add_r[1], add_r[3], FONT_MICRO * s),
            28.0 * s,
            to_u32(pal.fg),
            "Add",
        );
        self.hits.push(add_r, HitTarget::OpenAddAccountCmd);

        dl.rect(x, py + hdr_h, pw, bdr, R_NONE, to_u32(pal.bdr));

        let active_id = self.active_thread().account_id.clone();
        let active_cont = self
            .account_by_id(&active_id)
            .map(|a| a.continuation_key.clone())
            .unwrap_or_default();

        let mut ry = py + hdr_h + 4.0 * s;
        for ac in &self.accounts {
            let rr = [x + 4.0 * s, ry, pw - 8.0 * s, row_h - 4.0 * s];
            let pick_w = rr[2] - 88.0 * s;
            let pick_r = [rr[0], rr[1], pick_w, rr[3]];
            let tgt = HitTarget::PickAccount(ac.account_id.clone());
            let is_active = ac.account_id == active_id;
            if is_active {
                dl.rect(rr[0], rr[1], rr[2], rr[3], R_SM * s, to_u32(pal.sel));
            } else if self.is_hovered(&tgt) {
                dl.rect(rr[0], rr[1], rr[2], rr[3], R_SM * s, to_u32(pal.hov));
            }
            dl.rect(
                rr[0] + 10.0 * s,
                rr[1] + 11.0 * s,
                6.0 * s,
                6.0 * s,
                3.0 * s,
                ac.accent_rgba,
            );
            text.draw_elided(
                dl,
                FontFace::UiSemiBold,
                FONT_BODY * s,
                rr[0] + 22.0 * s,
                rr[1] + 18.0 * s,
                pick_w - 110.0 * s,
                to_u32(pal.fg),
                &ac.display_name,
            );

            // Real auth state + swap strategy tag
            let (auth_lbl, auth_col) = match ac.auth_state {
                AuthState::Ready => {
                    if is_active {
                        ("Active", to_u32(pal.ok))
                    } else if ac.continuation_key == active_cont {
                        ("In-place", to_u32(pal.ok))
                    } else {
                        ("Ready", to_u32(pal.ok))
                    }
                }
                AuthState::LoginRequired => ("Sign in", rgba(234, 179, 84, 255)),
                AuthState::Expired => ("Expired", to_u32(pal.err)),
                AuthState::Unavailable => ("Missing", to_u32(pal.err)),
                AuthState::Checking => ("Checking", to_u32(pal.mut_fg)),
            };
            let aw = text.measure(FontFace::UiSemiBold, FONT_MICRO * s, auth_lbl);
            text.draw_line(
                dl,
                FontFace::UiSemiBold,
                FONT_MICRO * s,
                rr[0] + pick_w - aw - 8.0 * s,
                rr[1] + 18.0 * s,
                aw + 4.0 * s,
                auth_col,
                auth_lbl,
            );

            // Line 2: Real verified identity detail (email / org / path)
            let detail = ac
                .identity_detail
                .as_deref()
                .unwrap_or("Probing auth...");
            let dir_hint = ac
                .config_dir_display
                .as_deref()
                .unwrap_or(&ac.isolation_label);
            let sub = format!("{detail} · {dir_hint} · {}", ac.host_id);
            text.draw_elided(
                dl,
                FontFace::Mono,
                FONT_MICRO * s,
                rr[0] + 22.0 * s,
                rr[1] + 34.0 * s,
                pick_w - 28.0 * s,
                to_u32(pal.mut_fg),
                &sub,
            );

            // Line 3: Real live quota bar (only when CLI reports real quota; zero fake numbers!)
            let bar_x = rr[0] + 22.0 * s;
            let bar_y = rr[1] + 48.0 * s;
            if let Some(q) = ac.quotas.first() {
                let q_txt = ac
                    .quotas
                    .iter()
                    .take(2)
                    .map(|w| format!("{} {}%", w.label, w.used_pct.round() as u32))
                    .collect::<Vec<_>>()
                    .join(" · ");
                let bar_w = 96.0 * s;
                let bar_h = 3.5 * s;
                dl.rect(bar_x, bar_y - 4.0 * s, bar_w, bar_h, 1.5 * s, to_u32(pal.bg));
                let fill_col = if q.used_pct >= 85.0 {
                    to_u32(pal.err)
                } else if q.used_pct >= 65.0 {
                    rgba(234, 179, 84, 255)
                } else {
                    ac.accent_rgba
                };
                let fw = (bar_w * (q.used_pct / 100.0).clamp(0.0, 1.0)).max(2.0 * s);
                dl.rect(bar_x, bar_y - 4.0 * s, fw, bar_h, 1.5 * s, fill_col);
                text.draw_elided(
                    dl,
                    FontFace::Mono,
                    FONT_MICRO * s,
                    bar_x + bar_w + 8.0 * s,
                    bar_y,
                    pick_w - bar_w - 36.0 * s,
                    to_u32(pal.mut_fg),
                    &q_txt,
                );
            } else {
                let msg = format!("{} · live CLI quota N/A", ac.isolation_label);
                text.draw_elided(
                    dl,
                    FontFace::Mono,
                    FONT_MICRO * s,
                    bar_x,
                    bar_y,
                    pick_w - 28.0 * s,
                    to_u32(pal.ph),
                    &msg,
                );
            }

            self.hits.push(pick_r, tgt);

            // Inline Login / Logout button
            let is_signed_in = ac.auth_state == AuthState::Ready;
            let auth_btn = [rr[0] + rr[2] - 84.0 * s, rr[1] + 18.0 * s, 54.0 * s, 24.0 * s];
            let auth_tgt = if is_signed_in {
                HitTarget::LogoutAccount(ac.host_id.clone(), ac.account_id.clone())
            } else {
                HitTarget::LoginAccount(ac.host_id.clone(), ac.account_id.clone())
            };
            dl.rect_bordered(
                auth_btn[0],
                auth_btn[1],
                auth_btn[2],
                auth_btn[3],
                R_SM * s,
                to_u32(if self.is_hovered(&auth_tgt) {
                    pal.hov
                } else {
                    pal.bg
                }),
                bdr,
                to_u32(if is_signed_in { pal.bdr } else { pal.acc }),
            );
            text.draw_line(
                dl,
                FontFace::UiRegular,
                FONT_MICRO * s,
                auth_btn[0] + 8.0 * s,
                baseline_center(auth_btn[1], auth_btn[3], FONT_MICRO * s),
                42.0 * s,
                to_u32(pal.fg),
                if is_signed_in { "Logout" } else { "Login" },
            );
            self.hits.push(auth_btn, auth_tgt);

            // Inline Remove account button
            let rm_btn = [rr[0] + rr[2] - 26.0 * s, rr[1] + 18.0 * s, 22.0 * s, 24.0 * s];
            let rm_tgt = HitTarget::RemoveAccount(ac.host_id.clone(), ac.account_id.clone());
            dl.rect_bordered(
                rm_btn[0],
                rm_btn[1],
                rm_btn[2],
                rm_btn[3],
                R_SM * s,
                to_u32(if self.is_hovered(&rm_tgt) {
                    pal.hov
                } else {
                    pal.bg
                }),
                bdr,
                to_u32(pal.bdr),
            );
            draw_close_icon(
                text,
                dl,
                rm_btn[0] + rm_btn[2] * 0.5,
                rm_btn[1] + rm_btn[3] * 0.5,
                10.0,
                s,
                to_u32(pal.mut_fg),
            );
            self.hits.push(rm_btn, rm_tgt);

            ry += row_h;
        }
    }

    fn apply_model_choice(&mut self, model_opt: Option<String>, rt: &SdkRuntime) {
        self.model_popover_open = false;
        self.model_search.clear();
        self.mode = UiMode::Compose;
        let aid = self.active_thread().account_id.clone();
        self.active_thread_mut().model = model_opt.clone();
        if let Some(a) = self.accounts.iter_mut().find(|a| a.account_id == aid) {
            a.default_model = model_opt.clone();
        }
        rt.send(RuntimeCmd::SetAccountDefaultModel {
            account_id: aid,
            model: model_opt.clone(),
        });
        let lbl = model_opt.as_deref().unwrap_or("Auto (CLI default)");
        self.set_toast(format!("Model -> {lbl}"), false);
    }

    fn filtered_model_entries(&self) -> Vec<(Option<String>, String)> {
        let acct = self.account_by_id(&self.active_thread().account_id);
        let tokens: Vec<String> = self
            .model_search
            .split_whitespace()
            .map(|t| t.to_ascii_lowercase())
            .collect();

        let mut out = Vec::new();
        if tokens.is_empty()
            || tokens
                .iter()
                .all(|t| "auto cli default".contains(t.as_str()))
        {
            out.push((None, "Auto (CLI default)".to_owned()));
        }
        if let Some(a) = acct {
            for m in &a.models {
                if tokens.is_empty() {
                    out.push((Some(m.id.clone()), m.label.clone()));
                } else {
                    let hay = format!("{} {}", m.label.to_ascii_lowercase(), m.id.to_ascii_lowercase());
                    if tokens.iter().all(|t| hay.contains(t.as_str())) {
                        out.push((Some(m.id.clone()), m.label.clone()));
                    }
                }
            }
        }
        out
    }

    fn ensure_model_row_visible(&mut self) {
        let s = self.scale;
        let row_h = 38.0 * s;
        let max_list_h = (300.0 * s).min(self.height * 0.5);
        let row_top = (self.model_sel_idx as f32) * row_h;
        let row_bot = row_top + row_h;
        if row_top < self.model_scroll_y {
            self.model_scroll_y = row_top;
        } else if row_bot > self.model_scroll_y + max_list_h {
            self.model_scroll_y = (row_bot - max_list_h).max(0.0);
        }
    }

    fn draw_model_popover(
        &mut self,
        dl: &mut DrawList,
        text: &mut TextEngine,
        pal: &Palette,
        x: f32,
        bottom_y: f32,
        s: f32,
        bdr: f32,
    ) {
        let acct = self.account_by_id(&self.active_thread().account_id).cloned();
        let active_model = self
            .active_thread()
            .model
            .clone()
            .or_else(|| acct.as_ref().and_then(|a| a.default_model.clone()));
        let entries = self.filtered_model_entries();
        if !entries.is_empty() && self.model_sel_idx >= entries.len() {
            self.model_sel_idx = entries.len() - 1;
        }

        let pw = 396.0 * s;
        let hdr_h = 30.0 * s;
        let search_h = 34.0 * s;
        let row_h = 38.0 * s;
        let max_list_h = (300.0 * s).min(self.height * 0.5);
        let content_h = (entries.len().max(1) as f32) * row_h + 8.0 * s;
        let list_h = content_h.min(max_list_h);
        let ph = hdr_h + search_h + list_h;
        let py = (bottom_y - ph).max(HEADER_H * s + 8.0 * s);

        let max_scroll = (content_h - list_h).max(0.0);
        self.model_scroll_y = self.model_scroll_y.clamp(0.0, max_scroll);

        draw_modal_card(dl, x, py, pw, ph, s, pal, 1.0);
        let total_models = acct.as_ref().map(|a| a.models.len()).unwrap_or(0);
        let shown = entries.len().saturating_sub(if self.model_search.is_empty() { 1 } else { 0 });
        let title = match acct.as_ref() {
            Some(a) => format!("Models · {} ({shown}/{total_models})", a.display_name),
            None => "Models".to_owned(),
        };
        text.draw_elided(
            dl,
            FontFace::UiSemiBold,
            FONT_META * s,
            x + 12.0 * s,
            baseline_center(py, hdr_h, FONT_META * s),
            pw - 24.0 * s,
            to_u32(pal.fg),
            &title,
        );

        // Live search input bar inside popover
        let sy = py + hdr_h;
        let sb_r = [x + 10.0 * s, sy + 3.0 * s, pw - 20.0 * s, search_h - 8.0 * s];
        dl.rect_bordered(
            sb_r[0],
            sb_r[1],
            sb_r[2],
            sb_r[3],
            R_SM * s,
            to_u32(pal.bg),
            bdr,
            to_u32(pal.acc),
        );
        if self.model_search.is_empty() {
            text.draw_elided(
                dl,
                FontFace::UiRegular,
                FONT_META * s,
                sb_r[0] + 9.0 * s,
                baseline_center(sb_r[1], sb_r[3], FONT_META * s),
                sb_r[2] - 18.0 * s,
                to_u32(pal.ph),
                "Search models (e.g. opus, neon, flash, openrouter)...",
            );
            dl.rect(
                sb_r[0] + 9.0 * s,
                sb_r[1] + 5.0 * s,
                1.6 * s,
                sb_r[3] - 10.0 * s,
                0.0,
                to_u32(pal.acc),
            );
        } else {
            let adv = text.draw_elided(
                dl,
                FontFace::Mono,
                FONT_META * s,
                sb_r[0] + 9.0 * s,
                baseline_center(sb_r[1], sb_r[3], FONT_META * s),
                sb_r[2] - 22.0 * s,
                to_u32(pal.fg),
                &self.model_search,
            );
            dl.rect(
                sb_r[0] + 9.0 * s + adv + 1.0 * s,
                sb_r[1] + 5.0 * s,
                1.6 * s,
                sb_r[3] - 10.0 * s,
                0.0,
                to_u32(pal.acc),
            );
        }

        let list_y = sy + search_h;
        dl.rect(x, list_y, pw, bdr, R_NONE, to_u32(pal.bdr));

        let clip = [x + 2.0 * s, list_y + bdr, pw - 4.0 * s, list_h - bdr];
        dl.push_clip(clip[0], clip[1], clip[2], clip[3]);

        let mut ry = list_y + 4.0 * s - self.model_scroll_y;
        if entries.is_empty() {
            let custom = self.model_search.trim();
            let rr = [x + 6.0 * s, ry, pw - 16.0 * s, row_h - 3.0 * s];
            dl.rect(rr[0], rr[1], rr[2], rr[3], R_SM * s, to_u32(pal.sel));
            text.draw_elided(
                dl,
                FontFace::UiSemiBold,
                FONT_BODY * s,
                rr[0] + 10.0 * s,
                rr[1] + 15.0 * s,
                rr[2] - 20.0 * s,
                to_u32(pal.fg),
                &format!("Use custom model ID: {custom}"),
            );
            text.draw_line(
                dl,
                FontFace::Mono,
                FONT_MICRO * s,
                rr[0] + 10.0 * s,
                rr[1] + 29.0 * s,
                rr[2] - 20.0 * s,
                to_u32(pal.mut_fg),
                "Press Enter to apply",
            );
            self.hits
                .push_clipped(rr, clip, HitTarget::PickModel(Some(custom.to_owned())));
        } else {
            for (idx, (id_opt, label)) in entries.iter().enumerate() {
                let rr = [x + 6.0 * s, ry, pw - 16.0 * s, row_h - 3.0 * s];
                let tgt = HitTarget::PickModel(id_opt.clone());
                let is_active = active_model == *id_opt;
                let is_kbd_sel = idx == self.model_sel_idx;
                if rr[1] + rr[3] >= clip[1] && rr[1] <= clip[1] + clip[3] {
                    if is_kbd_sel {
                        dl.rect(rr[0], rr[1], rr[2], rr[3], R_SM * s, to_u32(pal.sel));
                    } else if self.is_hovered(&tgt) {
                        dl.rect(rr[0], rr[1], rr[2], rr[3], R_SM * s, to_u32(pal.hov));
                    }
                    if is_active {
                        dl.rect(
                            rr[0] + rr[2] - 14.0 * s,
                            rr[1] + rr[3] * 0.5 - 3.0 * s,
                            6.0 * s,
                            6.0 * s,
                            3.0 * s,
                            to_u32(pal.ok),
                        );
                    }
                    text.draw_elided(
                        dl,
                        FontFace::UiSemiBold,
                        FONT_BODY * s,
                        rr[0] + 10.0 * s,
                        rr[1] + 15.0 * s,
                        rr[2] - 30.0 * s,
                        to_u32(pal.fg),
                        label,
                    );
                    let sub = id_opt
                        .as_deref()
                        .unwrap_or("Uses harness account's configured default model");
                    text.draw_elided(
                        dl,
                        FontFace::Mono,
                        FONT_MICRO * s,
                        rr[0] + 10.0 * s,
                        rr[1] + 29.0 * s,
                        rr[2] - 30.0 * s,
                        to_u32(if is_active { pal.ok } else { pal.mut_fg }),
                        sub,
                    );
                    self.hits.push_clipped(rr, clip, tgt);
                }
                ry += row_h;
            }
        }

        if let Some(sb) = ScrollbarGeom::compute(
            x + pw - 7.0 * s,
            list_y + 4.0 * s,
            3.5 * s,
            list_h - 8.0 * s,
            content_h,
            self.model_scroll_y,
            20.0 * s,
        ) {
            dl.rect(
                sb.thumb[0],
                sb.thumb[1],
                sb.thumb[2],
                sb.thumb[3],
                2.0 * s,
                to_u32(pal.bdr),
            );
        }

        dl.pop_clip();
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_slash_popover(
        &mut self,
        dl: &mut DrawList,
        text: &mut TextEngine,
        pal: &Palette,
        x: f32,
        bottom_y: f32,
        max_w: f32,
        s: f32,
        bdr: f32,
    ) {
        let items = self.slash_matches();
        if items.is_empty() {
            return;
        }
        if self.slash_sel_idx >= items.len() {
            self.slash_sel_idx = items.len() - 1;
        }

        let pw = max_w.min(480.0 * s);
        let hdr_h = 26.0 * s;
        let row_h = 30.0 * s;
        let ph = hdr_h + (items.len() as f32) * row_h + 8.0 * s;
        let py = (bottom_y - ph).max(HEADER_H * s + 8.0 * s);

        draw_modal_card(dl, x, py, pw, ph, s, pal, 1.0);
        text.draw_line(
            dl,
            FontFace::UiSemiBold,
            FONT_MICRO * s,
            x + 12.0 * s,
            baseline_center(py, hdr_h, FONT_MICRO * s),
            pw - 130.0 * s,
            to_u32(pal.mut_fg),
            "Slash commands & skills",
        );
        text.draw_line(
            dl,
            FontFace::Mono,
            FONT_MICRO * s,
            x + pw - 116.0 * s,
            baseline_center(py, hdr_h, FONT_MICRO * s),
            106.0 * s,
            to_u32(pal.ph),
            "Tab / Enter",
        );
        dl.rect(x, py + hdr_h, pw, bdr, R_NONE, to_u32(pal.bdr));

        let mut ry = py + hdr_h + 4.0 * s;
        for (idx, item) in items.iter().enumerate() {
            let rr = [x + 5.0 * s, ry, pw - 10.0 * s, row_h - 2.0 * s];
            let tgt = HitTarget::PickSlash(idx);
            if idx == self.slash_sel_idx {
                dl.rect(rr[0], rr[1], rr[2], rr[3], R_SM * s, to_u32(pal.sel));
            } else if self.is_hovered(&tgt) {
                dl.rect(rr[0], rr[1], rr[2], rr[3], R_SM * s, to_u32(pal.hov));
            }

            let badge = item.kind.badge();
            let badge_col = match item.kind {
                SlashKind::Workspace => to_u32(pal.acc),
                SlashKind::Skill => rgba(184, 148, 255, 255),
                SlashKind::Agent => to_u32(pal.ok),
            };
            let bw = text.measure(FontFace::MonoBold, FONT_MICRO * s, badge) + 10.0 * s;
            let br = [rr[0] + 8.0 * s, rr[1] + 5.0 * s, bw, 18.0 * s];
            dl.rect_bordered(br[0], br[1], br[2], br[3], 3.0 * s, to_u32(pal.bg), bdr, badge_col);
            text.draw_line(
                dl,
                FontFace::MonoBold,
                FONT_MICRO * s,
                br[0] + 5.0 * s,
                baseline_center(br[1], br[3], FONT_MICRO * s),
                bw - 6.0 * s,
                badge_col,
                badge,
            );

            let name_x = br[0] + bw + 8.0 * s;
            let name_w = text.draw_line(
                dl,
                FontFace::MonoBold,
                FONT_META * s,
                name_x,
                baseline_center(rr[1], rr[3], FONT_META * s),
                140.0 * s,
                to_u32(pal.fg),
                &item.name,
            );
            let desc_x = name_x + name_w + 10.0 * s;
            let desc_w = (rr[0] + rr[2] - desc_x - 8.0 * s).max(0.0);
            text.draw_elided(
                dl,
                FontFace::UiRegular,
                FONT_MICRO * s,
                desc_x,
                baseline_center(rr[1], rr[3], FONT_MICRO * s),
                desc_w,
                to_u32(pal.mut_fg),
                &item.description,
            );
            self.hits.push(rr, tgt);
            ry += row_h;
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_file_popover(
        &mut self,
        dl: &mut DrawList,
        text: &mut TextEngine,
        pal: &Palette,
        x: f32,
        bottom_y: f32,
        max_w: f32,
        s: f32,
        bdr: f32,
    ) {
        let items = self.file_matches();
        if items.is_empty() {
            return;
        }
        if self.file_sel_idx >= items.len() {
            self.file_sel_idx = items.len() - 1;
        }

        let pw = max_w.min(480.0 * s);
        let hdr_h = 26.0 * s;
        let row_h = 28.0 * s;
        let ph = hdr_h + (items.len() as f32) * row_h + 8.0 * s;
        let py = (bottom_y - ph).max(HEADER_H * s + 8.0 * s);

        draw_modal_card(dl, x, py, pw, ph, s, pal, 1.0);
        text.draw_line(
            dl,
            FontFace::UiSemiBold,
            FONT_MICRO * s,
            x + 12.0 * s,
            baseline_center(py, hdr_h, FONT_MICRO * s),
            pw - 130.0 * s,
            to_u32(pal.mut_fg),
            "Mention workspace file (@)",
        );
        text.draw_line(
            dl,
            FontFace::Mono,
            FONT_MICRO * s,
            x + pw - 116.0 * s,
            baseline_center(py, hdr_h, FONT_MICRO * s),
            106.0 * s,
            to_u32(pal.ph),
            "Tab / Enter",
        );
        dl.rect(x, py + hdr_h, pw, bdr, R_NONE, to_u32(pal.bdr));

        let mut ry = py + hdr_h + 4.0 * s;
        for (idx, rel_path) in items.iter().enumerate() {
            let rr = [x + 5.0 * s, ry, pw - 10.0 * s, row_h - 2.0 * s];
            let tgt = HitTarget::PickFile(idx);
            if idx == self.file_sel_idx {
                dl.rect(rr[0], rr[1], rr[2], rr[3], R_SM * s, to_u32(pal.sel));
            } else if self.is_hovered(&tgt) {
                dl.rect(rr[0], rr[1], rr[2], rr[3], R_SM * s, to_u32(pal.hov));
            }
            let (dir, base) = match rel_path.rsplit_once('/') {
                Some((d, b)) => (Some(d), b),
                None => (None, rel_path.as_str()),
            };
            let bw = text.draw_line(
                dl,
                FontFace::MonoBold,
                FONT_META * s,
                rr[0] + 10.0 * s,
                baseline_center(rr[1], rr[3], FONT_META * s),
                (rr[2] * 0.55).max(110.0 * s),
                to_u32(pal.fg),
                base,
            );
            if let Some(d) = dir {
                let dx = rr[0] + 18.0 * s + bw;
                let dw = (rr[0] + rr[2] - dx - 8.0 * s).max(0.0);
                text.draw_elided(
                    dl,
                    FontFace::Mono,
                    FONT_MICRO * s,
                    dx,
                    baseline_center(rr[1], rr[3], FONT_MICRO * s),
                    dw,
                    to_u32(pal.ph),
                    d,
                );
            }
            self.hits.push(rr, tgt);
            ry += row_h;
        }
    }

    fn draw_hosts_popover(
        &mut self,
        dl: &mut DrawList,
        text: &mut TextEngine,
        pal: &Palette,
        x: f32,
        y: f32,
        s: f32,
        bdr: f32,
    ) {
        let pw = 468.0 * s;
        let hdr_h = 34.0 * s;
        let id_h = 34.0 * s;
        let row_h = 52.0 * s;
        let ph = hdr_h + id_h + (self.hosts.len().max(1) as f32) * row_h + 10.0 * s;

        draw_modal_card(dl, x, y, pw, ph, s, pal, 1.0);
        text.draw_line(
            dl,
            FontFace::UiSemiBold,
            FONT_META * s,
            x + 12.0 * s,
            baseline_center(y, hdr_h, FONT_META * s),
            pw - 180.0 * s,
            to_u32(pal.fg),
            "1:N P2P Network & Hosts",
        );

        let vault_r = [x + pw - 148.0 * s, y + 5.0 * s, 72.0 * s, 24.0 * s];
        let pair_r = [x + pw - 70.0 * s, y + 5.0 * s, 60.0 * s, 24.0 * s];
        dl.rect_bordered(
            vault_r[0],
            vault_r[1],
            vault_r[2],
            vault_r[3],
            R_SM * s,
            to_u32(if self.is_hovered(&HitTarget::SyncVaultNow) {
                pal.hov
            } else {
                pal.bg
            }),
            bdr,
            to_u32(pal.bdr),
        );
        text.draw_line(
            dl,
            FontFace::UiRegular,
            FONT_MICRO * s,
            vault_r[0] + 8.0 * s,
            baseline_center(vault_r[1], vault_r[3], FONT_MICRO * s),
            60.0 * s,
            to_u32(pal.mut_fg),
            "Vault Sync",
        );
        self.hits.push(vault_r, HitTarget::SyncVaultNow);

        dl.rect_bordered(
            pair_r[0],
            pair_r[1],
            pair_r[2],
            pair_r[3],
            R_SM * s,
            to_u32(if self.is_hovered(&HitTarget::OpenPairCmd) {
                pal.hov
            } else {
                pal.bg
            }),
            bdr,
            to_u32(pal.acc),
        );
        text.draw_line(
            dl,
            FontFace::UiSemiBold,
            FONT_MICRO * s,
            pair_r[0] + 10.0 * s,
            baseline_center(pair_r[1], pair_r[3], FONT_MICRO * s),
            44.0 * s,
            to_u32(pal.fg),
            "+ Pair",
        );
        self.hits.push(pair_r, HitTarget::OpenPairCmd);

        dl.rect(x, y + hdr_h, pw, bdr, R_NONE, to_u32(pal.bdr));

        // Local P-256 identity & LAN beacon strip
        let id_y = y + hdr_h + bdr;
        dl.rect(x + bdr, id_y, pw - bdr * 2.0, id_h, R_NONE, to_u32(pal.bg));
        let short_nid: String = if self.local_node_id.len() > 22 {
            format!("{}…", &self.local_node_id[..22])
        } else {
            self.local_node_id.clone()
        };
        let short_room: String = self.local_cluster_room.chars().take(10).collect();
        let id_lbl = format!("This Mac: {short_nid} · room {short_room} · LAN beacon on");
        text.draw_elided(
            dl,
            FontFace::Mono,
            FONT_MICRO * s,
            x + 12.0 * s,
            baseline_center(id_y, id_h, FONT_MICRO * s),
            pw - 86.0 * s,
            to_u32(pal.mut_fg),
            &id_lbl,
        );
        let cp_r = [x + pw - 68.0 * s, id_y + 6.0 * s, 58.0 * s, 22.0 * s];
        dl.rect_bordered(
            cp_r[0],
            cp_r[1],
            cp_r[2],
            cp_r[3],
            R_SM * s,
            to_u32(if self.is_hovered(&HitTarget::CopyLocalNodeId) {
                pal.hov
            } else {
                pal.sec
            }),
            bdr,
            to_u32(pal.bdr),
        );
        text.draw_line(
            dl,
            FontFace::UiRegular,
            FONT_MICRO * s,
            cp_r[0] + 10.0 * s,
            baseline_center(cp_r[1], cp_r[3], FONT_MICRO * s),
            44.0 * s,
            to_u32(pal.fg),
            "Copy ID",
        );
        self.hits.push(cp_r, HitTarget::CopyLocalNodeId);
        dl.rect(x, id_y + id_h, pw, bdr, R_NONE, to_u32(pal.bdr));

        // Host rows
        let mut ry = id_y + id_h + 4.0 * s;
        for h in &self.hosts {
            let rr = [x + 6.0 * s, ry, pw - 12.0 * s, row_h - 4.0 * s];
            let dot_col = if h.online {
                to_u32(pal.ok)
            } else if h.reconnecting {
                rgba(234, 179, 84, 255)
            } else {
                to_u32(pal.err)
            };
            dl.rect(rr[0] + 8.0 * s, rr[1] + 11.0 * s, 6.0 * s, 6.0 * s, 3.0 * s, dot_col);
            text.draw_elided(
                dl,
                FontFace::UiSemiBold,
                FONT_BODY * s,
                rr[0] + 20.0 * s,
                rr[1] + 18.0 * s,
                160.0 * s,
                to_u32(pal.fg),
                &h.label,
            );
            let tier = if h.online {
                format!("{} · {:.1}ms", h.route_label, h.rtt_ms)
            } else {
                h.route_label.clone()
            };
            text.draw_elided(
                dl,
                FontFace::Mono,
                FONT_MICRO * s,
                rr[0] + 184.0 * s,
                rr[1] + 18.0 * s,
                rr[2] - 270.0 * s,
                dot_col,
                &tier,
            );

            let ep_txt = h.endpoint.as_deref().unwrap_or("no active route");
            let rc_suffix = if h.reconnects > 0 {
                format!(" · {} reconnects", h.reconnects)
            } else {
                String::new()
            };
            let sub = format!("{ep_txt}{rc_suffix}");
            text.draw_elided(
                dl,
                FontFace::Mono,
                FONT_MICRO * s,
                rr[0] + 20.0 * s,
                rr[1] + 36.0 * s,
                rr[2] - 106.0 * s,
                to_u32(pal.mut_fg),
                &sub,
            );

            if h.host_id != "local" {
                let rec_r = [rr[0] + rr[2] - 74.0 * s, rr[1] + 12.0 * s, 68.0 * s, 24.0 * s];
                let rtgt = HitTarget::ReconnectHost(h.host_id.clone());
                dl.rect_bordered(
                    rec_r[0],
                    rec_r[1],
                    rec_r[2],
                    rec_r[3],
                    R_SM * s,
                    to_u32(if self.is_hovered(&rtgt) {
                        pal.hov
                    } else {
                        pal.bg
                    }),
                    bdr,
                    to_u32(pal.bdr),
                );
                text.draw_line(
                    dl,
                    FontFace::UiRegular,
                    FONT_MICRO * s,
                    rec_r[0] + 8.0 * s,
                    baseline_center(rec_r[1], rec_r[3], FONT_MICRO * s),
                    56.0 * s,
                    to_u32(pal.fg),
                    "Reconnect",
                );
                self.hits.push(rec_r, rtgt);
            }
            ry += row_h;
        }
    }

    fn draw_diff_pane(
        &mut self,
        dl: &mut DrawList,
        text: &mut TextEngine,
        pal: &Palette,
        rect: [f32; 4],
        s: f32,
        bdr: f32,
    ) {
        let [dx, dy, dw, dh] = rect;
        dl.rect(dx, dy, dw, dh, R_NONE, to_u32(pal.sec));
        dl.rect(dx, dy, bdr, dh, R_NONE, to_u32(pal.bdr));

        let hdr_h = 34.0 * s;
        dl.rect(dx, dy + hdr_h - bdr, dw, bdr, R_NONE, to_u32(pal.bdr));
        text.draw_line(
            dl,
            FontFace::UiSemiBold,
            FONT_BODY * s,
            dx + 12.0 * s,
            baseline_center(dy, hdr_h, FONT_BODY * s),
            dw - 176.0 * s,
            to_u32(pal.fg),
            "Checkpoint Diff",
        );

        let rw_r = [dx + dw - 160.0 * s, dy + 5.0 * s, 66.0 * s, 24.0 * s];
        let md_r = [dx + dw - 88.0 * s, dy + 5.0 * s, 52.0 * s, 24.0 * s];
        let cl_r = [dx + dw - 30.0 * s, dy + 5.0 * s, 24.0 * s, 24.0 * s];

        // Rewind button with SDF icon
        dl.rect_bordered(
            rw_r[0],
            rw_r[1],
            rw_r[2],
            rw_r[3],
            R_SM * s,
            to_u32(if self.is_hovered(&HitTarget::RewindLatest) {
                pal.hov
            } else {
                pal.bg
            }),
            bdr,
            to_u32(pal.bdr),
        );
        draw_rewind_icon(
            text,
            dl,
            rw_r[0] + 12.0 * s,
            rw_r[1] + rw_r[3] * 0.5,
            11.0,
            s,
            to_u32(pal.fg),
        );
        text.draw_line(
            dl,
            FontFace::UiRegular,
            FONT_MICRO * s,
            rw_r[0] + 22.0 * s,
            baseline_center(rw_r[1], rw_r[3], FONT_MICRO * s),
            rw_r[2] - 24.0 * s,
            to_u32(pal.fg),
            "Rewind",
        );
        self.hits.push(rw_r, HitTarget::RewindLatest);

        // Modal / Split toggle with SDF icon
        dl.rect_bordered(
            md_r[0],
            md_r[1],
            md_r[2],
            md_r[3],
            R_SM * s,
            to_u32(if self.is_hovered(&HitTarget::ToggleDiffModal) {
                pal.hov
            } else {
                pal.bg
            }),
            bdr,
            to_u32(pal.bdr),
        );
        draw_expand_icon(
            text,
            dl,
            md_r[0] + 11.0 * s,
            md_r[1] + md_r[3] * 0.5,
            10.0,
            s,
            to_u32(pal.mut_fg),
        );
        text.draw_line(
            dl,
            FontFace::UiRegular,
            FONT_MICRO * s,
            md_r[0] + 20.0 * s,
            baseline_center(md_r[1], md_r[3], FONT_MICRO * s),
            md_r[2] - 22.0 * s,
            to_u32(pal.fg),
            if self.diff_modal { "Split" } else { "Full" },
        );
        self.hits.push(md_r, HitTarget::ToggleDiffModal);

        // Close button with SDF icon
        dl.rect_bordered(
            cl_r[0],
            cl_r[1],
            cl_r[2],
            cl_r[3],
            R_SM * s,
            to_u32(if self.is_hovered(&HitTarget::CloseDiff) {
                pal.hov
            } else {
                pal.bg
            }),
            bdr,
            to_u32(pal.bdr),
        );
        draw_close_icon(
            text,
            dl,
            cl_r[0] + cl_r[2] * 0.5,
            cl_r[1] + cl_r[3] * 0.5,
            11.0,
            s,
            to_u32(pal.mut_fg),
        );
        self.hits.push(cl_r, HitTarget::CloseDiff);

        let files = self.active_thread().diff_files.clone();
        if files.is_empty() {
            text.draw_line(
                dl,
                FontFace::UiRegular,
                FONT_BODY * s,
                dx + 14.0 * s,
                dy + hdr_h + 26.0 * s,
                dw - 28.0 * s,
                to_u32(pal.mut_fg),
                "Working tree clean — diffs appear here after a turn edits files.",
            );
            return;
        }

        // File selector list
        let list_h = ((files.len().min(4) as f32) * 24.0 * s) + 4.0 * s;
        let mut fy = dy + hdr_h + 2.0 * s;
        for (i, f) in files.iter().take(4).enumerate() {
            let fr = [dx + bdr, fy, dw - bdr, 24.0 * s];
            let tgt = HitTarget::DiffFile(i);
            if i == self.diff_file_idx {
                dl.rect(fr[0], fr[1], fr[2], fr[3], R_NONE, to_u32(pal.sel));
                dl.rect(
                    fr[0],
                    fr[1],
                    ACCENT_BAR_W * s,
                    fr[3],
                    R_NONE,
                    to_u32(pal.acc),
                );
            } else if self.is_hovered(&tgt) {
                dl.rect(fr[0], fr[1], fr[2], fr[3], R_NONE, to_u32(pal.hov));
            }
            text.draw_elided(
                dl,
                FontFace::Mono,
                FONT_MICRO * s,
                fr[0] + 10.0 * s,
                baseline_center(fr[1], fr[3], FONT_MICRO * s),
                fr[2] - 74.0 * s,
                to_u32(pal.fg),
                &f.path,
            );
            let stat = format!("+{} -{}", f.additions, f.deletions);
            text.draw_line(
                dl,
                FontFace::Mono,
                FONT_MICRO * s,
                fr[0] + fr[2] - 60.0 * s,
                baseline_center(fr[1], fr[3], FONT_MICRO * s),
                54.0 * s,
                to_u32(pal.ok),
                &stat,
            );
            self.hits.push(fr, tgt);
            fy += 24.0 * s;
        }

        let comments = self.active_thread().diff_comments.clone();
        let footer_h = if comments.is_empty() { 0.0 } else { 36.0 * s };
        let code_y = dy + hdr_h + list_h;
        let code_h = (dh - hdr_h - list_h - footer_h).max(1.0);
        let code_clip = [dx + bdr, code_y + bdr, dw - bdr, code_h - bdr];
        dl.rect(dx, code_y, dw, bdr, R_NONE, to_u32(pal.bdr));
        dl.rect(
            code_clip[0],
            code_clip[1],
            code_clip[2],
            code_clip[3],
            R_NONE,
            to_u32(pal.bg),
        );
        dl.push_clip(code_clip[0], code_clip[1], code_clip[2], code_clip[3]);

        let f = &files[self.diff_file_idx.min(files.len() - 1)];
        let diff_lang = lang_from_path(&f.path);
        let lh = 17.5 * s;
        let mut ly = code_y + 8.0 * s - self.diff_scroll_y;
        let active_draft = self.diff_draft.clone();

        for (li, ln) in f.lines.iter().enumerate() {
            let line_rect = [dx + bdr, ly, dw - bdr, lh];
            let tgt = HitTarget::DiffLine(li);
            let line_hovered = self.is_hovered(&tgt);
            if ly + lh >= code_y && ly <= code_y + code_h {
                let (bg, sign_col, prefix) = match ln.kind {
                    DiffLineKind::Add => (Some(rgba(74, 222, 128, 24)), to_u32(pal.ok), "+"),
                    DiffLineKind::Del => (Some(rgba(229, 107, 95, 26)), to_u32(pal.err), "-"),
                    DiffLineKind::Hunk => {
                        (Some(to_u32(pal.sec)), rgba(108, 176, 255, 255), "")
                    }
                    DiffLineKind::Context => (None, to_u32(pal.ph), " "),
                };
                if line_hovered {
                    dl.rect(
                        line_rect[0],
                        line_rect[1],
                        line_rect[2],
                        line_rect[3],
                        R_NONE,
                        to_u32(pal.hov),
                    );
                } else if let Some(bgc) = bg {
                    dl.rect(
                        line_rect[0],
                        line_rect[1],
                        line_rect[2],
                        line_rect[3],
                        R_NONE,
                        bgc,
                    );
                }
                if line_hovered {
                    draw_comment_icon(
                        text,
                        dl,
                        dx + dw - 14.0 * s,
                        ly + lh * 0.5,
                        10.0,
                        s,
                        to_u32(pal.acc),
                    );
                }
                if ln.kind == DiffLineKind::Hunk {
                    text.draw_elided(
                        dl,
                        FontFace::Mono,
                        FONT_MICRO * s,
                        dx + 10.0 * s,
                        ly + 12.5 * s,
                        dw - 30.0 * s,
                        sign_col,
                        &ln.text,
                    );
                } else {
                    let sign_w = text.draw_line(
                        dl,
                        FontFace::MonoBold,
                        FONT_MICRO * s,
                        dx + 10.0 * s,
                        ly + 12.5 * s,
                        14.0 * s,
                        sign_col,
                        prefix,
                    );
                    let mut cx = dx + 10.0 * s + sign_w;
                    let right_lim = dx + dw - 22.0 * s;
                    let spans = highlight_code_line_for_lang(&ln.text, diff_lang);
                    for sp in &spans {
                        let rem = (right_lim - cx).max(0.0);
                        if rem <= 1.0 {
                            break;
                        }
                        let col = if ln.kind == DiffLineKind::Context && sp.style == SpanStyle::Plain {
                            to_u32(pal.mut_fg)
                        } else {
                            code_span_color(sp.style, pal)
                        };
                        cx += text.draw_line(
                            dl,
                            FontFace::Mono,
                            FONT_MICRO * s,
                            cx,
                            ly + 12.5 * s,
                            rem,
                            col,
                            &sp.text,
                        );
                    }
                }
                self.hits.push_clipped(line_rect, code_clip, tgt);
            }
            ly += lh;

            // Existing pinned inline review comments on this line
            for cm in comments
                .iter()
                .filter(|c| c.file_path == f.path && c.line_idx == li)
            {
                let ch = 26.0 * s;
                if ly + ch >= code_y && ly <= code_y + code_h {
                    dl.rect_bordered(
                        dx + 12.0 * s,
                        ly + 2.0 * s,
                        dw - 24.0 * s,
                        ch - 4.0 * s,
                        R_SM * s,
                        to_u32(pal.sec),
                        bdr,
                        to_u32(pal.acc),
                    );
                    draw_comment_icon(
                        text,
                        dl,
                        dx + 22.0 * s,
                        ly + ch * 0.5,
                        10.0,
                        s,
                        to_u32(pal.acc),
                    );
                    text.draw_elided(
                        dl,
                        FontFace::UiRegular,
                        FONT_MICRO * s,
                        dx + 32.0 * s,
                        baseline_center(ly + 2.0 * s, ch - 4.0 * s, FONT_MICRO * s),
                        dw - 48.0 * s,
                        to_u32(pal.fg),
                        &cm.note,
                    );
                }
                ly += ch;
            }

            // Active inline comment draft editor right under the clicked line
            if let Some(ref d) = active_draft
                && d.file_path == f.path
                && d.line_idx == li
            {
                let dh_box = 32.0 * s;
                if ly + dh_box >= code_y && ly <= code_y + code_h {
                    dl.rect_bordered(
                        dx + 12.0 * s,
                        ly + 2.0 * s,
                        dw - 24.0 * s,
                        dh_box - 4.0 * s,
                        R_SM * s,
                        to_u32(pal.bg),
                        bdr,
                        to_u32(pal.acc),
                    );
                    let display = if d.input.is_empty() {
                        "Type inline review note (Enter to pin, Esc to cancel)..."
                    } else {
                        d.input.as_str()
                    };
                    let col = if d.input.is_empty() { pal.ph } else { pal.fg };
                    text.draw_elided(
                        dl,
                        FontFace::UiRegular,
                        FONT_MICRO * s,
                        dx + 20.0 * s,
                        baseline_center(ly + 2.0 * s, dh_box - 4.0 * s, FONT_MICRO * s),
                        dw - 40.0 * s,
                        to_u32(col),
                        display,
                    );
                }
                ly += dh_box;
            }
        }
        dl.pop_clip();

        // Dispatch footer when >=1 inline review comments are anchored
        if !comments.is_empty() {
            let fy = dy + dh - footer_h;
            dl.rect(dx, fy, dw, footer_h, R_NONE, to_u32(pal.sec));
            dl.rect(dx, fy, dw, bdr, R_NONE, to_u32(pal.bdr));
            let lbl = format!("Send {} note(s) to agent", comments.len());
            let sb_w = text.measure(FontFace::UiSemiBold, FONT_META * s, &lbl) + 22.0 * s;
            let sb_r = [dx + 10.0 * s, fy + 6.0 * s, sb_w, 24.0 * s];
            dl.rect(
                sb_r[0],
                sb_r[1],
                sb_r[2],
                sb_r[3],
                R_SM * s,
                to_u32(pal.acc),
            );
            text.draw_line(
                dl,
                FontFace::UiSemiBold,
                FONT_META * s,
                sb_r[0] + 11.0 * s,
                baseline_center(sb_r[1], sb_r[3], FONT_META * s),
                sb_w - 14.0 * s,
                to_u32(pal.acc_fg),
                &lbl,
            );
            self.hits.push(sb_r, HitTarget::SendDiffComments);

            let clr_r = [sb_r[0] + sb_r[2] + 6.0 * s, fy + 6.0 * s, 46.0 * s, 24.0 * s];
            dl.rect_bordered(
                clr_r[0],
                clr_r[1],
                clr_r[2],
                clr_r[3],
                R_SM * s,
                to_u32(pal.bg),
                bdr,
                to_u32(pal.bdr),
            );
            text.draw_line(
                dl,
                FontFace::UiRegular,
                FONT_MICRO * s,
                clr_r[0] + 9.0 * s,
                baseline_center(clr_r[1], clr_r[3], FONT_MICRO * s),
                32.0 * s,
                to_u32(pal.mut_fg),
                "Clear",
            );
            self.hits.push(clr_r, HitTarget::ClearDiffComments);
        }
    }

    fn draw_pty_drawer(
        &mut self,
        dl: &mut DrawList,
        text: &mut TextEngine,
        pal: &Palette,
        rect: [f32; 4],
        s: f32,
        bdr: f32,
    ) {
        let [px, py, pw, ph] = rect;
        dl.rect(px, py, pw, ph, R_NONE, to_u32(pal.bg));
        dl.rect(px, py, pw, bdr, R_NONE, to_u32(pal.bdr));
        let hdr_h = 26.0 * s;
        dl.rect(px, py + bdr, pw, hdr_h, R_NONE, to_u32(pal.sec));
        dl.rect(px, py + hdr_h, pw, bdr, R_NONE, to_u32(pal.bdr));
        let cwd_str = self.active_thread().cwd.to_string_lossy().into_owned();
        text.draw_elided(
            dl,
            FontFace::Mono,
            FONT_MICRO * s,
            px + 12.0 * s,
            baseline_center(py, hdr_h, FONT_MICRO * s),
            pw - 86.0 * s,
            to_u32(pal.mut_fg),
            &format!("Interactive VT100 PTY · {cwd_str}"),
        );
        let cl_r = [px + pw - 28.0 * s, py + 3.0 * s, 20.0 * s, 20.0 * s];
        draw_close_icon(
            text,
            dl,
            cl_r[0] + cl_r[2] * 0.5,
            cl_r[1] + cl_r[3] * 0.5,
            10.0,
            s,
            to_u32(pal.mut_fg),
        );
        self.hits.push(cl_r, HitTarget::TogglePty);

        let body_rect = [px, py + hdr_h + bdr, pw, (ph - hdr_h - bdr).max(1.0)];
        let tid = self.active_thread().id.clone();
        let focused = self.mode == UiMode::Term;
        if let Some(pty) = self.ptys.get(&tid) {
            pty.draw(dl, text, pal, body_rect, s, focused);
        }
        self.hits.push(body_rect, HitTarget::FocusPtyInput);
    }

    fn draw_dock(
        &mut self,
        dl: &mut DrawList,
        text: &mut TextEngine,
        pal: &Palette,
        rect: [f32; 4],
        s: f32,
        bdr: f32,
    ) {
        let [bx, by, bw, bh] = rect;
        if self.mode == UiMode::Cmd {
            let _ = self
                .cmdbar
                .draw_docked(text, dl, pal, rect, by, s, true, None, "", None);
            return;
        }

        dl.rect(bx, by, bw, bh, R_NONE, to_u32(pal.sec));
        dl.rect(bx, by, bw, bdr, R_NONE, to_u32(pal.bdr));

        let mode_col = match self.mode {
            UiMode::Compose | UiMode::ModelSearch => rgba(108, 176, 255, 255),
            UiMode::Term => to_u32(pal.ok),
            UiMode::DiffComment => rgba(234, 179, 84, 255),
            UiMode::Nav | UiMode::Cmd => to_u32(pal.acc),
        };
        let mode_fg = if matches!(
            self.mode,
            UiMode::Compose | UiMode::Term | UiMode::DiffComment | UiMode::ModelSearch
        ) {
            rgba(10, 10, 11, 255)
        } else {
            to_u32(pal.acc_fg)
        };
        let mlbl = self.mode.label();
        let mw = text.measure(FontFace::MonoBold, FONT_MICRO * s, mlbl) + 12.0 * s;
        dl.rect(
            bx + 8.0 * s,
            by + 4.0 * s,
            mw,
            bh - 8.0 * s,
            3.0 * s,
            mode_col,
        );
        text.draw_line(
            dl,
            FontFace::MonoBold,
            FONT_MICRO * s,
            bx + 14.0 * s,
            baseline_center(by, bh, FONT_MICRO * s),
            mw,
            mode_fg,
            mlbl,
        );

        let hud = format!(
            "1 draw · {}/65k prims · {:.1}ms · 0.0 idle",
            self.last_prim_count, self.last_frame_ms
        );
        let hw = text.measure(FontFace::Mono, FONT_MICRO * s, &hud);
        let hint_x = bx + 16.0 * s + mw;
        let hint_w = (bw - (hint_x - bx) - hw - 20.0 * s).max(0.0);
        text.draw_elided(
            dl,
            FontFace::UiRegular,
            FONT_MICRO * s,
            hint_x,
            baseline_center(by, bh, FONT_MICRO * s),
            hint_w,
            to_u32(pal.mut_fg),
            "Press : for commands · y/a/n approve · Ctrl+Shift+D diff · Ctrl+Shift+T shell",
        );
        self.hits.push([hint_x, by, hint_w, bh], HitTarget::OpenCmdBar);

        text.draw_line(
            dl,
            FontFace::Mono,
            FONT_MICRO * s,
            bx + bw - hw - 10.0 * s,
            baseline_center(by, bh, FONT_MICRO * s),
            hw + 4.0 * s,
            to_u32(pal.mut_fg),
            &hud,
        );
    }
}

fn rebuild_thread_from_hydrated(h: HydratedThread) -> ThreadView {
    let mut turns = Vec::new();
    for ev in h.events {
        match ev.event {
            NormalizedEvent::UserPrompt {
                turn_id,
                account_id,
                text,
            } => {
                turns.push(TurnView {
                    is_user: true,
                    turn_id,
                    account_id,
                    model: None,
                    thinking: String::new(),
            thinking_expanded: false,
                    text,
                    tools: Vec::new(),
                    tools_expanded: false,
                    approval: None,
                    checkpoint: None,
                });
            }
            NormalizedEvent::TurnStarted {
                turn_id,
                model,
                account_id,
            } => {
                turns.push(TurnView {
                    is_user: false,
                    turn_id,
                    account_id,
                    model,
                    thinking: String::new(),
            thinking_expanded: false,
                    text: String::new(),
                    tools: Vec::new(),
                    tools_expanded: false,
                    approval: None,
                    checkpoint: None,
                });
            }
            NormalizedEvent::TextDelta { chunk, .. } => {
                if let Some(last) = turns.last_mut() {
                    last.text.push_str(&chunk);
                }
            }
            NormalizedEvent::ThinkingDelta { chunk, .. } => {
                if let Some(last) = turns.last_mut() {
                    last.thinking.push_str(&chunk);
                }
            }
            NormalizedEvent::ToolCall {
                item_id,
                name,
                target,
                status,
                ..
            } => {
                if let Some(last) = turns.last_mut() {
                    if let Some(existing) = last.tools.iter_mut().find(|s| s.item_id == item_id) {
                        existing.status = status;
                        existing.target = target;
                    } else {
                        last.tools.push(ToolStep {
                            item_id,
                            name,
                            target,
                            status,
                            output: String::new(),
                            expanded: false,
                        });
                    }
                }
            }
            _ => {}
        }
    }
    if turns.is_empty() {
        turns.push(TurnView {
            is_user: false,
            turn_id: "hydrated".to_owned(),
            account_id: h.thread.account_id.clone(),
            model: None,
            thinking: String::new(),
            thinking_expanded: false,
            text: "Hydrated persisted thread from SQLite WAL. Send a message below to resume."
                .to_owned(),
            tools: Vec::new(),
            tools_expanded: false,
            approval: None,
            checkpoint: h.checkpoints.last().cloned(),
        });
    } else if let (Some(last_turn), Some(last_cp)) = (turns.last_mut(), h.checkpoints.last()) {
        last_turn.checkpoint = Some(last_cp.clone());
    }

    let next_suggestions = suggest_next_prompts(&NextPromptContext {
        is_empty_thread: false,
        last_assistant_text: turns.last().map(|t| t.text.clone()).unwrap_or_default(),
        files_changed: h.checkpoints.last().map(|c| c.files_changed).unwrap_or(0),
        ..Default::default()
    });

    ThreadView {
        id: h.thread.thread_id,
        host_id: h.thread.host_id,
        account_id: h.thread.account_id,
        model: None,
        title: h.thread.title,
        cwd: PathBuf::from(h.thread.cwd),
        branch: h.thread.branch,
        native_session_id: h.thread.native_session_id,
        status: ThreadStatus::Idle,
        turns,
        checkpoints: h.checkpoints,
        diff_files: Vec::new(),
        diff_comments: Vec::new(),
        scroll_y: 0.0,
        sticky_bottom: true,
        active_turn_id: None,
        queued_prompts: h.queued_prompts,
        branch_status: h.branch_status,
        pending_handoff: None,
        next_suggestions,
        input_tokens: 0,
        output_tokens: 0,
    }
}

fn is_workspace_slash_cmd(cmd: &str) -> bool {
    matches!(
        cmd,
        "theme"
            | "diff"
            | "modal"
            | "pty"
            | "shell"
            | "rail"
            | "account"
            | "accounts"
            | "accounts-refresh"
            | "model"
            | "models"
            | "add-account"
            | "remove-account"
            | "login"
            | "logout"
            | "new"
            | "queue"
            | "worktree"
            | "wt"
            | "worktree-remove"
            | "wt-remove"
            | "fork"
            | "fork-wt"
            | "rename"
            | "delete"
            | "rewind"
            | "ship"
            | "pr"
            | "pair"
            | "hosts"
            | "network"
            | "add-host"
            | "oauth"
            | "vault-sync"
            | "stop"
            | "interrupt"
            | "q"
            | "quit"
    )
}

fn command_suggestions(query: &str) -> Vec<Suggestion> {
    let q = query.trim().trim_start_matches(':').to_ascii_lowercase();
    let items = [
        ("theme monolith", "Gallery monochrome palette"),
        ("theme atelier", "Warm anodized charcoal + Braun amber"),
        ("theme espresso", "Deep espresso + champagne brass"),
        ("theme paper", "Warm Paper light + kiln terracotta"),
        ("diff", "Toggle hidden-ref checkpoint diff inspector"),
        ("modal", "Toggle Diff Split / Fullscreen Modal mode"),
        ("pty", "Toggle auxiliary worktree shell drawer"),
        ("rail", "Toggle multi-host thread rail"),
        ("account", "Open Account Manager (live auth, quotas, login/add/remove)"),
        ("model", "Open live Model Selector (or :model <id|auto>)"),
        ("add-account ", "Create isolated account (<claude|agy|codex|opencode> <Name> [path])"),
        ("remove-account ", "Remove an account from registry (<account_id>)"),
        ("login", "Launch isolated sign-in for active (or named) account"),
        ("logout", "Sign out active (or named) isolated account"),
        ("accounts-refresh", "Re-probe live CLI auth status and quotas"),
        ("new", "Start a new SDK thread"),
        ("queue ", "Queue follow-up prompt in SQLite FIFO (:queue <prompt>)"),
        ("worktree ", "Create isolated git worktree thread (:worktree [branch])"),
        ("worktree-remove", "Remove active linked git worktree (add --force if dirty)"),
        ("fork", "Fork active thread into a sibling thread (:fork [turn])"),
        ("fork-wt ", "Fork active thread into a new isolated git worktree [branch]"),
        ("rename ", "Rename active thread (<new title>)"),
        ("delete", "Delete active thread from SQLite"),
        ("rewind", "Rewind isolated worktree to latest checkpoint"),
        ("ship ", "Auto-commit, push branch, and open/update GitHub PR [commit msg]"),
        ("pr ", "Alias for :ship (commit, push, and create/update GitHub PR)"),
        ("pair ", "Pair remote velterm-hostd via SPAKE2 (<code> <ws://relay>)"),
        ("hosts", "Open 1:N P2P Network & Hosts Inspector"),
        ("add-host ", "Pin standalone velterm-hostd (<label> <host:port> <sha256:...>)"),
        ("oauth", "Start local 127.0.0.1 OAuth callback capture"),
        ("vault-sync", "Seal E2EE Account Vault (persistent cluster.key) & sync"),
        ("stop", "Interrupt active SDK turn"),
        ("q", "Quit Velterm v2"),
    ];
    items
        .into_iter()
        .filter(|(c, d)| q.is_empty() || c.contains(&q) || d.to_ascii_lowercase().contains(&q))
        .map(|(c, d)| Suggestion::new(c, c, d))
        .collect()
}

/// Strips non-BMP color-emoji codepoints and variation selectors that monochrome vector font
/// fallbacks would otherwise render as tofu boxes.
fn sanitize_display_text(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        let cp = ch as u32;
        if cp >= 0x1F000 || cp == 0xFE0F || cp == 0xFE0E || cp == 0x200D {
            continue;
        }
        out.push(ch);
    }
    out
}

fn word_bounds_x(ln: &SelectableLine, click_x: f32) -> (f32, f32) {
    let chars: Vec<char> = ln.text.chars().collect();
    if chars.is_empty() {
        return (ln.x_left, ln.x_right);
    }
    let w = (ln.x_right - ln.x_left).max(1.0);
    let frac = ((click_x - ln.x_left) / w).clamp(0.0, 0.999);
    let idx = ((frac * chars.len() as f32).floor() as usize).min(chars.len() - 1);
    let is_word = |c: char| c.is_alphanumeric() || matches!(c, '_' | '-' | '/' | '.');
    let target_word = is_word(chars[idx]);
    let mut start = idx;
    while start > 0 && is_word(chars[start - 1]) == target_word {
        start -= 1;
    }
    let mut end = idx + 1;
    while end < chars.len() && is_word(chars[end]) == target_word {
        end += 1;
    }
    let x0 = ln.x_left + (start as f32 / chars.len() as f32) * w;
    let x1 = ln.x_left + (end as f32 / chars.len() as f32) * w;
    (x0, x1)
}

fn code_span_color(style: SpanStyle, pal: &Palette) -> u32 {
    match style {
        SpanStyle::Keyword => to_u32(pal.acc),
        SpanStyle::TypeName => rgba(108, 176, 255, 255),
        SpanStyle::StringLit => to_u32(pal.ok),
        SpanStyle::Comment => to_u32(pal.ph),
        SpanStyle::Number => rgba(234, 179, 84, 255),
        SpanStyle::Macro => rgba(184, 148, 255, 255),
        SpanStyle::Property => rgba(94, 212, 200, 255),
        _ => to_u32(pal.fg),
    }
}

fn measure_styled_span(
    text: &mut TextEngine,
    seg: &str,
    style: SpanStyle,
    body_fs: f32,
    code_fs: f32,
    s: f32,
) -> f32 {
    match style {
        SpanStyle::Bold => text.measure(FontFace::UiSemiBold, body_fs, seg),
        SpanStyle::CodeInline => text.measure(FontFace::Mono, code_fs, seg) + 12.0 * s,
        _ => text.measure(FontFace::UiRegular, body_fs, seg),
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_styled_spans_line(
    dl: &mut DrawList,
    text: &mut TextEngine,
    pal: &Palette,
    x: f32,
    baseline_y: f32,
    max_w: f32,
    spans: &[StyledSpan],
    body_fs: f32,
    code_fs: f32,
    base_color: u32,
    s: f32,
    bdr: f32,
) {
    let mut cx = x;
    let right_limit = x + max_w;
    for sp in spans {
        let rem = (right_limit - cx).max(0.0);
        if rem <= 1.0 {
            break;
        }
        match sp.style {
            SpanStyle::Bold => {
                cx += text.draw_line(
                    dl,
                    FontFace::UiSemiBold,
                    body_fs,
                    cx,
                    baseline_y,
                    rem,
                    to_u32(pal.fg),
                    &sp.text,
                );
            }
            SpanStyle::CodeInline => {
                let tw = text.measure(FontFace::Mono, code_fs, &sp.text);
                let pad_x = 5.0 * s;
                let pill_w = (tw + pad_x * 2.0).min(rem);
                let pill_h = 18.0 * s;
                let pill_y = baseline_y - 13.0 * s;
                dl.rect_bordered(
                    cx + 1.0 * s,
                    pill_y,
                    (pill_w - 2.0 * s).max(4.0 * s),
                    pill_h,
                    R_SM * s,
                    to_u32(pal.sec),
                    bdr,
                    to_u32(pal.bdr),
                );
                text.draw_elided(
                    dl,
                    FontFace::Mono,
                    code_fs,
                    cx + pad_x,
                    baseline_y - 0.5 * s,
                    (pill_w - pad_x * 2.0).max(0.0),
                    to_u32(pal.fg),
                    &sp.text,
                );
                cx += pill_w + 2.0 * s;
            }
            _ => {
                cx += text.draw_line(
                    dl,
                    FontFace::UiRegular,
                    body_fs,
                    cx,
                    baseline_y,
                    rem,
                    base_color,
                    &sp.text,
                );
            }
        }
    }
}
