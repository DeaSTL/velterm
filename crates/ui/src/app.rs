//! `veltermui` application state, layout, keyboard/mouse input, and 1-draw-call renderer.
//!
//! Features:
//! - Resizable/toggleable project & session rail with drag-to-reorder & cross-group drop
//! - Embedded live Vulkan terminal with drag-to-select, VT100 replies, box-drawing, Bold/Italic
//! - Inline git diff review (`Ctrl+Shift+D`) with line-anchored comments -> agent review prompt (`Shift+C`)
//! - Git worktree spawning (`n` toggle) and saved prompt templates (`~/.config/velterm/config.toml`)

use crate::commands::{
    CmdMode, ExAction, HostExAction, RemoteDirCache, VELTERM_OPACITY_ZONES,
    build_suggestions_with_context, detect_remote_dir_query, parse_ex_command, status_color,
};
use crate::icons::{AgIcon, draw_icon_centered};
use crate::media::{
    EntryKind, FetchJob, GalleryKeyAction, GalleryView, ListRow, aspect_fit, display_path,
    format_bytes, group_title, list_rows, local_hhmm, mime_label,
};
use crate::term::{EmbeddedTerm, cell_metrics};
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::time::{Duration, Instant};
use vellum::atlas::{ThumbAtlas, TileInfo};
use vellum::clipboard::read_clipboard;
use vellum::cmdbar::{CommandBar, CommandBarEvent, fuzzy_match};
use vellum::input::{TextInputOutcome, TextInputState};
use vellum::opacity::{OpacityAction, OpacityConfig, load_opacity, zone_tint};
use vellum::prim::{DrawList, hit_rect, modulate_alpha, rgba};
use vellum::style::{
    ACCENT_BAR_W, BAR_H, FONT_BODY, FONT_META, FONT_MICRO, FONT_TITLE, R_MD, R_NONE, R_SM,
    baseline_center,
};
use vellum::text::{FontFace, TextEngine};
use vellum::theme::{Palette, ThemeKind, is_monochrome_palette, to_rgb3, to_u32, with_alpha};
use vellum::event::{
    BTN_LEFT, BTN_MIDDLE, BTN_RIGHT, CursorShape, KEY_0, KEY_1, KEY_2, KEY_3, KEY_4, KEY_5, KEY_6,
    KEY_7, KEY_8, KEY_9, KEY_A, KEY_B, KEY_BACKSPACE, KEY_C, KEY_D, KEY_DELETE, KEY_DOT, KEY_DOWN,
    KEY_E, KEY_END, KEY_ENTER, KEY_ESC, KEY_G, KEY_H, KEY_HOME, KEY_I, KEY_J, KEY_K, KEY_KPENTER,
    KEY_L, KEY_LEFT, KEY_LEFTBRACE, KEY_N, KEY_O, KEY_P, KEY_PAGEDOWN, KEY_PAGEUP, KEY_Q, KEY_R,
    KEY_RIGHT, KEY_RIGHTBRACE, KEY_SEMICOLON, KEY_SLASH, KEY_SPACE, KEY_T, KEY_TAB, KEY_UP, KEY_V,
    KEY_X, KEY_Y, Modifiers, WindowEvent,
};
use vellum::widgets::{HitList, ScrollbarGeom, draw_throbber, mix_rgba};
use velterm_core::model::{
    DaemonStatus, DiffLineKind, ExternalSession, Group, HostConnectionState, HostInfo,
    ImportSessionItem, LOCAL_HOST_ID, Session, SessionDiff, SessionSortMode, SessionStatus,
    ToolInfo, compare_sessions_by_recency, format_age, home_dir_str, is_local_host,
    normalize_host_id, now_secs, shorten_home,
};
use velterm_core::protocol::{Request, Response};
use velterm_core::tools::find_tool;

const MIN_RAIL_W: f32 = 188.0;
const MAX_RAIL_W: f32 = 420.0;
const DEFAULT_RAIL_W: f32 = 258.0;
const HEADER_H: f32 = 38.0;
const GROUP_ROW_H: f32 = 28.0;
const SESS_ROW_H: f32 = 44.0;
const RAIL_TOP_PAD: f32 = 6.0;
const OFFLINE_BANNER_H: f32 = 34.0;
const MODAL_FOOTER_H: f32 = 48.0;
const TOAST_INFO_MS: u64 = 2600;
const TOAST_ERROR_MS: u64 = 4800;
const AUTO_DETACH_Q_GUARD_MS: u64 = 1500;

// Editorial typography & radius aliases backed by `vellum::style`.
const TEXT_XS: f32 = FONT_MICRO;
const TEXT_SM: f32 = FONT_META;
const TEXT_MD: f32 = FONT_BODY;
const TEXT_LG: f32 = FONT_TITLE;
const R_CTRL: f32 = R_SM;
const R_SURFACE: f32 = R_MD;

#[inline]
fn zone_tint_u32(color: [f32; 4], zone_alpha: f32) -> u32 {
    to_u32(zone_tint(color, zone_alpha))
}

fn parse_hex_rgba(hex: &str) -> Option<[f32; 4]> {
    let raw = hex.trim().trim_start_matches('#');
    if raw.len() != 6 {
        return None;
    }
    let r = u8::from_str_radix(&raw[0..2], 16).ok()?;
    let g = u8::from_str_radix(&raw[2..4], 16).ok()?;
    let b = u8::from_str_radix(&raw[4..6], 16).ok()?;
    Some([r as f32 / 255.0, g as f32 / 255.0, b as f32 / 255.0, 1.0])
}

fn warn_rgba(pal: &Palette) -> [f32; 4] {
    if is_monochrome_palette(pal) {
        pal.fg
    } else if pal.light {
        [0.73, 0.39, 0.12, 1.0]
    } else {
        [0.91, 0.58, 0.27, 1.0]
    }
}

fn host_accent_rgba(host: Option<&HostInfo>, pal: &Palette) -> [f32; 4] {
    if let Some(h) = host {
        match h.state {
            HostConnectionState::AuthRequired => return warn_rgba(pal),
            HostConnectionState::VersionMismatch => return pal.err,
            HostConnectionState::Offline => return pal.mut_fg,
            HostConnectionState::Connecting | HostConnectionState::Reconnecting => {
                return warn_rgba(pal);
            }
            HostConnectionState::Local | HostConnectionState::Connected => {
                if let Some(col) = h.color.as_deref().and_then(parse_hex_rgba) {
                    return col;
                }
                return if h.state == HostConnectionState::Local {
                    pal.acc
                } else {
                    pal.ok
                };
            }
        }
    }
    pal.acc
}

fn plural(count: usize, singular: &str, plural_word: &str) -> String {
    if count == 1 {
        format!("1 {singular}")
    } else {
        format!("{count} {plural_word}")
    }
}

fn wrap_two_lines(
    text: &mut TextEngine,
    face: FontFace,
    px: f32,
    body: &str,
    max_w: f32,
) -> (String, Option<String>) {
    if text.measure(face, px, body) <= max_w {
        return (body.to_owned(), None);
    }
    let mut line1 = String::new();
    let mut rest_start: Option<usize> = None;
    for (idx, word) in body.split_whitespace().enumerate() {
        let cand = if line1.is_empty() {
            word.to_owned()
        } else {
            format!("{line1} {word}")
        };
        if !line1.is_empty() && text.measure(face, px, &cand) > max_w {
            rest_start = Some(idx);
            break;
        }
        line1 = cand;
    }
    let Some(start) = rest_start else {
        return (line1, None);
    };
    let line2: Vec<&str> = body.split_whitespace().skip(start).collect();
    if line2.is_empty() {
        (line1, None)
    } else {
        (line1, Some(line2.join(" ")))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FocusMode {
    Nav,
    Term,
}

#[derive(Debug, Clone)]
pub struct MergedGroup {
    pub key: String,
    pub name: String,
    pub backing: Vec<(String, String)>, // (host_id, group_id)
    pub collapsed: bool,
    pub primary_group_idx: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RailItem {
    GroupHeader { merged_idx: usize },
    SessionRow { sess_idx: usize, indented: bool },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HitTarget {
    RailDivider,
    RailScrollbar,
    ToggleRail,
    HostChip(usize),
    HostAddBtn,
    RailNewSessionBtn,
    RailEmptyNewSessionBtn,
    WelcomeNewSessionBtn,
    WelcomeNewShellBtn,
    RailNewGroupBtn,
    WelcomeNewGroupBtn,
    RailImportBtn,
    RailSortBtn,
    WelcomeImportBtn,
    ThemeBtn,
    HelpBtn,
    OfflineRespawnBtn,
    GroupRow(usize),
    GroupAddBtn(usize),
    SessionRow(usize),
    TermArea,
    ActionDiff,
    ActionKillOrRevive,
    NoticeRevive,
    NoticeRestart,
    NoticeDelete,
    ModalBackdrop,
    ModalBody,
    ModalSubmit,
    ModalCancel,
    ModalCloseBtn,
    ModalField(usize),
    ModalHost(usize),
    ModalTool(usize),
    DiffFileRow(usize),
    DiffLineRow(usize),
    DiffCommentEdit(usize),
    DiffCommentDelete(usize),
    DiffCommentInput,
    DiffConfirmDiscard,
    DiffCancelDiscard,
    DiffSendReview,
    DiffRefresh,
    ImportFilter(ImportToolFilter),
    ImportHost(usize),
    ImportSearchInput,
    ImportRow(usize),
    ImportSubmit(bool), // launch
    ImportRefresh,
    CmdBarOpen,
    CmdBarRow(usize),
    MediaEntryRow(usize),
    MediaVersionThumb(usize),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReviewComment {
    pub file_path: String,
    pub line_idx: usize,
    pub line_num: u32,
    pub body: String,
}

#[derive(Debug, Clone)]
pub struct DiffCommentCompose {
    pub line_idx: usize,
    pub editing_comment_idx: Option<usize>,
    pub input: TextInputState,
}

#[derive(Debug, Clone)]
pub struct DiffViewState {
    pub host_id: String,
    pub session_id: String,
    pub session_name: String,
    pub loading: bool,
    pub diff: Option<SessionDiff>,
    pub file_idx: usize,
    pub file_scroll: usize,
    pub file_pane_rect: [f32; 4],
    pub line_idx: usize,
    pub scroll_lines: usize,
    pub h_scroll: usize,
    pub diff_visible_rows: usize,
    pub comments: Vec<ReviewComment>,
    pub composing: Option<DiffCommentCompose>,
    pub confirm_discard: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImportToolFilter {
    All,
    Claude,
    Agy,
}

impl ImportToolFilter {
    fn next(self) -> Self {
        match self {
            Self::All => Self::Claude,
            Self::Claude => Self::Agy,
            Self::Agy => Self::All,
        }
    }
}

#[derive(Debug, Clone)]
pub struct ImportViewState {
    pub host_id: String,
    pub loading: bool,
    pub items: Vec<ExternalSession>,
    pub selected: Vec<String>, // external_ids checked for import
    pub filter: ImportToolFilter,
    pub query: TextInputState,
    pub cursor: usize,
    pub scroll: usize,
    pub visible_rows: usize,
}

impl ImportViewState {
    fn filtered_indices(&self) -> Vec<usize> {
        let q = self.query.as_str().trim().to_ascii_lowercase();
        self.items
            .iter()
            .enumerate()
            .filter(|(_, item)| {
                let tool_ok = match self.filter {
                    ImportToolFilter::All => true,
                    ImportToolFilter::Claude => item.tool == "claude",
                    ImportToolFilter::Agy => item.tool == "agy",
                };
                if !tool_ok {
                    return false;
                }
                if q.is_empty() {
                    return true;
                }
                item.title.to_ascii_lowercase().contains(&q)
                    || item.directory.to_ascii_lowercase().contains(&q)
                    || item.tool.to_ascii_lowercase().contains(&q)
                    || item.external_id.to_ascii_lowercase().contains(&q)
            })
            .map(|(i, _)| i)
            .collect()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfirmKind {
    DeleteSession {
        host_id: Option<String>,
        session_id: String,
    },
    DeleteSessions {
        targets: Vec<(Option<String>, String)>,
        clear_marks: bool,
    },
    DeleteGroup {
        targets: Vec<(Option<String>, String)>,
    },
    RestartSession {
        host_id: Option<String>,
        session_id: String,
    },
    RestartSessions {
        targets: Vec<(Option<String>, String)>,
        clear_marks: bool,
    },
    QuitDaemon,
}

#[derive(Debug, Clone)]
struct PendingBatch {
    tag: &'static str,
    verb_past: &'static str,
    total: usize,
    succeeded: usize,
    failed: usize,
    skipped: usize,
    skipped_reason: Option<&'static str>,
    suppress_focus: bool,
}

#[derive(Debug, Clone)]
pub enum Overlay {
    None,
    NewSession {
        host_id: String,
        tool_idx: usize,
        name: TextInputState,
        directory: TextInputState,
        dir_edited: bool,
        group_idx: usize, // 0 = ungrouped, 1.. = host_groups[idx-1]
        prompt: TextInputState,
        worktree: bool,
        saved_idx: usize, // 0 = none, 1.. = saved_prompts[idx-1]
        field: usize,     // 0=tool, 1=name, 2=dir, 3=group, 4=worktree, 5=saved, 6=prompt
        scroll_y: f32,
    },
    NewGroup {
        host_id: String,
        name: TextInputState,
        directory: TextInputState,
        field: usize, // 0=name, 1=dir
    },
    Rename {
        host_id: Option<String>,
        target_id: String,
        is_group: bool,
        group_targets: Vec<(Option<String>, String)>,
        input: TextInputState,
    },
    ConfirmAction {
        title: String,
        body: String,
        submit_label: String,
        destructive: bool,
        kind: ConfirmKind,
    },
    DiffReview(Box<DiffViewState>),
    Media(Box<GalleryView>),
    ImportSessions(Box<ImportViewState>),
    CommandBar {
        mode: CmdMode,
        prev_focus: FocusMode,
    },
    Help {
        scroll_y: f32,
    },
}

#[derive(Debug, Clone)]
pub struct RailDrag {
    pub sess_host: String,
    pub sess_id: String,
    pub sess_name: String,
    pub already_active: bool,
    pub start_y: f32,
    pub active: bool,
    pub drop_rail_idx: usize,
    pub drop_to_root: bool,
}

pub enum UiAction {
    Rpc(Request),
    RespawnDaemon,
    SaveTheme(ThemeKind),
    SaveOpacity(OpacityConfig),
    SaveSortMode(SessionSortMode),
    AttachTerm {
        host_id: Option<String>,
        session_id: String,
    },
    DetachTerm,
    TermKey {
        keycode: u32,
        modifiers: Modifiers,
        text: Option<char>,
    },
    TermPaste(String),
    TermCopy,
    TermMouseButton {
        button_code: u8,
        pressed: bool,
        col: u16,
        row: u16,
        modifiers: Modifiers,
    },
    TermMouseMotion {
        col: u16,
        row: u16,
        held_button: Option<u8>,
        modifiers: Modifiers,
    },
    TermHoverUpdate {
        cell: Option<(u16, u16)>,
        ctrl: bool,
    },
    TermOpenHyperlink {
        row: u16,
        col: u16,
    },
    TermPointerLeave,
    TermSelectStart {
        row: u16,
        col: u16,
    },
    TermSelectUpdate {
        row: u16,
        col: u16,
    },
    TermSelectFinish,
    TermWheel {
        dy: f32,
        col: u16,
        row: u16,
        modifiers: Modifiers,
    },
    TermScroll(isize),
    /// Fetch one cached image into the UI's media cache (images view).
    MediaFetch(FetchJob),
    /// Decode these fetched files onto the stage texture, left to right.
    MediaStage {
        token: u64,
        paths: Vec<PathBuf>,
    },
    /// The images view closed: drop stage work and queued fetches.
    MediaStop,
    CopyText(String),
    OpenPath(PathBuf),
}

/// A fetched image in the UI's media cache, by media id.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MediaFile {
    Pending,
    Ready(PathBuf),
    Failed(String),
}

pub struct Toast {
    pub tag: String,
    pub detail: String,
    pub is_error: bool,
    pub created: Instant,
}

impl Toast {
    fn duration_ms(&self) -> u64 {
        if self.is_error {
            TOAST_ERROR_MS
        } else {
            TOAST_INFO_MS
        }
    }

    fn deadline(&self) -> Instant {
        self.created + Duration::from_millis(self.duration_ms())
    }

    fn is_expired(&self, now: Instant) -> bool {
        now >= self.deadline()
    }
}

pub struct AppState {
    pub theme: ThemeKind,
    pub opacity: OpacityConfig,
    pub window_focused: bool,
    pub width: u32,
    pub height: u32,
    pub scale: f32,
    pub dirty: bool,
    pub title_dirty: bool,
    pub quit: bool,
    pub frame: u64,
    pub last_cpu_us: u64,
    pub last_prims: usize,

    pub connected: bool,
    pub status: DaemonStatus,
    pub merged_groups: Vec<MergedGroup>,
    pub hidden_hosts: HashSet<String>,
    pub solo_host: Option<String>,
    pub pending_reattach: Option<(String, String)>,
    pub remote_dir_cache: Option<RemoteDirCache>,
    pub remote_dir_inflight: Option<(String, String)>,
    pub rail_items: Vec<RailItem>,
    pub selected_idx: usize,
    pub marked_sessions: HashSet<(String, String)>,
    pending_batches: VecDeque<PendingBatch>,
    pub active_session_id: Option<String>,
    pub active_session_host: Option<String>,
    pub pending_focus_session: Option<String>,
    pub attached_session: Option<(String, String)>,
    pub attach_error: Option<String>,
    pub auto_detached_at: Option<Instant>,

    pub focus: FocusMode,
    pub show_rail: bool,
    pub sort_mode: SessionSortMode,
    pub rail_width_logical: f32,
    pub rail_scroll: f32,
    pub rail_content_h: f32,
    pub rail_viewport: [f32; 4],
    pub rail_scrollbar: Option<ScrollbarGeom>,
    pub dragging_rail_scrollbar: Option<f32>,
    pub term_rect: [f32; 4],
    pub term_font_px: f32,
    pub cell_w: f32,
    pub cell_h: f32,
    any_visible_throbber: bool,

    pub overlay: Overlay,
    pub cmdbar: CommandBar,
    cmd_active_mode: Option<CmdMode>,
    cmd_history_ex: Vec<String>,
    cmd_history_jump: Vec<String>,
    cmd_history_prompt: Vec<String>,
    pub toast: Option<Toast>,
    pub anim_tick: u64,

    pub mouse_x: f32,
    pub mouse_y: f32,
    pub modifiers: Modifiers,
    pub hovered: Option<HitTarget>,
    pub dragging_divider: bool,
    pub divider_drag_start_x: f32,
    pub divider_drag_start_w: f32,
    pub rail_drag: Option<RailDrag>,
    pub term_selecting: bool,
    pub term_mouse_reporting: bool,
    pub term_mouse_button: Option<u8>,
    pub term_hover_hyperlink: bool,
    pub hits: HitList<HitTarget>,

    /// Fetched images by media id (content-addressed, so shared across sessions).
    pub media_files: HashMap<String, MediaFile>,
    /// Thumbnail tiles for the images view, refreshed by `prepare_media_tiles` each frame.
    media_tiles: HashMap<String, TileInfo>,

    actions: Vec<UiAction>,
}

#[derive(Clone, Copy)]
struct ZoneAlphas {
    terminal: f32,
    rail: f32,
    header: f32,
    bar: f32,
    overlays: f32,
    scrim: f32,
    cell_bg: f32,
}

struct RenderCtx<'a> {
    text: &'a mut TextEngine,
    dl: &'a mut DrawList,
    pal: &'a Palette,
    s: f32,
    alphas: ZoneAlphas,
}

#[derive(Clone, Copy)]
enum ModalFieldValue<'a> {
    Editable(&'a TextInputState),
    Picker(&'a str),
    Toggle { checked: bool, label: &'a str },
}

struct ModalInput<'a> {
    label: &'a str,
    value: ModalFieldValue<'a>,
    placeholder: &'a str,
    focused: bool,
    field_idx: usize,
}

fn draw_row_scrollbar(
    ctx: &mut RenderCtx<'_>,
    track: [f32; 4],
    total_rows: usize,
    vis_rows: usize,
    start_row: usize,
    alpha: f32,
) {
    if total_rows <= vis_rows || vis_rows == 0 || track[3] <= 1.0 {
        return;
    }
    let row_scale = track[3] / vis_rows as f32;
    let content_h = total_rows as f32 * row_scale;
    let scroll_y = start_row.min(total_rows) as f32 * row_scale;
    if let Some(sb) = ScrollbarGeom::compute(
        track[0],
        track[1],
        track[2],
        track[3],
        content_h,
        scroll_y,
        18.0 * ctx.s,
    ) {
        ctx.dl.rect(
            sb.thumb[0],
            sb.thumb[1],
            sb.thumb[2],
            sb.thumb[3],
            track[2] * 0.5,
            to_u32(with_alpha(ctx.pal.mut_fg, alpha)),
        );
    }
}

impl AppState {
    pub fn new(
        theme: ThemeKind,
        width: u32,
        height: u32,
        scale: f32,
        initial_session: Option<String>,
    ) -> Self {
        let mut st = Self {
            theme,
            opacity: load_opacity("velterm"),
            window_focused: true,
            width,
            height,
            scale: scale.max(0.5),
            dirty: true,
            title_dirty: true,
            quit: false,
            frame: 0,
            last_cpu_us: 0,
            last_prims: 0,
            connected: false,
            status: DaemonStatus::default(),
            merged_groups: Vec::new(),
            hidden_hosts: HashSet::new(),
            solo_host: None,
            pending_reattach: None,
            remote_dir_cache: None,
            remote_dir_inflight: None,
            rail_items: Vec::new(),
            selected_idx: 0,
            marked_sessions: HashSet::new(),
            pending_batches: VecDeque::new(),
            active_session_id: None,
            active_session_host: None,
            pending_focus_session: initial_session,
            attached_session: None,
            attach_error: None,
            auto_detached_at: None,
            focus: FocusMode::Nav,
            show_rail: true,
            sort_mode: SessionSortMode::Recency,
            rail_width_logical: DEFAULT_RAIL_W,
            rail_scroll: 0.0,
            rail_content_h: 0.0,
            rail_viewport: [0.0; 4],
            rail_scrollbar: None,
            dragging_rail_scrollbar: None,
            term_rect: [0.0; 4],
            term_font_px: 13.0,
            cell_w: 8.0,
            cell_h: 17.0,
            any_visible_throbber: false,
            overlay: Overlay::None,
            cmdbar: CommandBar::new(':', "CMD", "command…"),
            cmd_active_mode: None,
            cmd_history_ex: Vec::new(),
            cmd_history_jump: Vec::new(),
            cmd_history_prompt: Vec::new(),
            toast: None,
            anim_tick: 0,
            mouse_x: -1.0,
            mouse_y: -1.0,
            modifiers: Modifiers::default(),
            hovered: None,
            dragging_divider: false,
            divider_drag_start_x: 0.0,
            divider_drag_start_w: DEFAULT_RAIL_W,
            rail_drag: None,
            term_selecting: false,
            term_mouse_reporting: false,
            term_mouse_button: None,
            term_hover_hyperlink: false,
            hits: HitList::new(),
            media_files: HashMap::new(),
            media_tiles: HashMap::new(),
            actions: Vec::new(),
        };
        st.recompute_layout_metrics();
        st
    }

    pub fn clear_rgba(&self, transparent: bool) -> [f32; 4] {
        if transparent {
            [0.0, 0.0, 0.0, 0.0]
        } else {
            let rgb = to_rgb3(self.theme.palette().bg);
            [rgb[0], rgb[1], rgb[2], 1.0]
        }
    }

    pub fn needs_transparency(&self) -> bool {
        !self.opacity.is_opaque(self.window_focused)
    }

    pub fn set_window_focused(&mut self, focused: bool) {
        if self.window_focused != focused {
            self.window_focused = focused;
            if self.opacity.unfocused < 0.999 {
                self.dirty = true;
            }
        }
    }

    pub fn set_connected(&mut self, connected: bool) {
        if self.connected != connected {
            self.connected = connected;
            if !connected {
                self.clear_modal_loading_flags();
            }
            self.recompute_layout_metrics();
            self.dirty = true;
        }
    }

    pub fn on_daemon_disconnected(&mut self, detail: impl Into<String>) {
        self.set_connected(false);
        self.clear_modal_loading_flags();
        self.notify_error("ERR", detail);
    }

    fn clear_modal_loading_flags(&mut self) {
        if let Overlay::DiffReview(dv) = &mut self.overlay {
            dv.loading = false;
        }
        if let Overlay::Media(gv) = &mut self.overlay {
            gv.loading = false;
        }
        if let Overlay::ImportSessions(iv) = &mut self.overlay {
            iv.loading = false;
        }
    }

    pub fn take_actions(&mut self) -> Vec<UiAction> {
        std::mem::take(&mut self.actions)
    }

    pub fn notify(&mut self, tag: impl Into<String>, detail: impl Into<String>) {
        let tag = tag.into();
        let is_error = matches!(
            tag.to_ascii_uppercase().as_str(),
            "ERR" | "DEAD" | "PTY" | "CMD" | "JUMP"
        );
        self.toast = Some(Toast {
            tag,
            detail: detail.into(),
            is_error,
            created: Instant::now(),
        });
        self.dirty = true;
    }

    pub fn notify_error(&mut self, tag: impl Into<String>, detail: impl Into<String>) {
        self.toast = Some(Toast {
            tag: tag.into(),
            detail: detail.into(),
            is_error: true,
            created: Instant::now(),
        });
        self.dirty = true;
    }

    pub fn window_title(&self) -> String {
        let c = self.status.counts();
        if let Some(s) = self.active_session() {
            let label = if !s.is_local() {
                format!("{}:{}", s.effective_host(), s.name)
            } else {
                s.name.clone()
            };
            if c.waiting > 0 {
                format!("velterm · {label} [{} WAIT]", c.waiting)
            } else {
                format!("velterm · {label}")
            }
        } else {
            "velterm".to_owned()
        }
    }

    pub fn cursor_shape(&self) -> CursorShape {
        if self.rail_drag.as_ref().is_some_and(|d| d.active) {
            return CursorShape::Grabbing;
        }
        if self.dragging_divider || matches!(self.hovered, Some(HitTarget::RailDivider)) {
            return CursorShape::EwResize;
        }
        if self.dragging_rail_scrollbar.is_some() {
            return CursorShape::Pointer;
        }
        match self.hovered {
            Some(HitTarget::TermArea) if self.term_hover_hyperlink => CursorShape::Pointer,
            Some(
                HitTarget::TermArea
                | HitTarget::ImportSearchInput
                | HitTarget::DiffCommentInput,
            ) => CursorShape::Text,
            Some(
                HitTarget::RailScrollbar
                | HitTarget::ToggleRail
                | HitTarget::HostChip(_)
                | HitTarget::HostAddBtn
                | HitTarget::RailNewSessionBtn
                | HitTarget::RailEmptyNewSessionBtn
                | HitTarget::WelcomeNewSessionBtn
                | HitTarget::WelcomeNewShellBtn
                | HitTarget::RailNewGroupBtn
                | HitTarget::WelcomeNewGroupBtn
                | HitTarget::RailImportBtn
                | HitTarget::RailSortBtn
                | HitTarget::WelcomeImportBtn
                | HitTarget::ThemeBtn
                | HitTarget::HelpBtn
                | HitTarget::OfflineRespawnBtn
                | HitTarget::GroupRow(_)
                | HitTarget::GroupAddBtn(_)
                | HitTarget::SessionRow(_)
                | HitTarget::ActionDiff
                | HitTarget::ActionKillOrRevive
                | HitTarget::NoticeRevive
                | HitTarget::NoticeRestart
                | HitTarget::NoticeDelete
                | HitTarget::ModalSubmit
                | HitTarget::ModalCancel
                | HitTarget::ModalCloseBtn
                | HitTarget::ModalHost(_)
                | HitTarget::ModalTool(_)
                | HitTarget::DiffFileRow(_)
                | HitTarget::DiffLineRow(_)
                | HitTarget::DiffCommentEdit(_)
                | HitTarget::DiffCommentDelete(_)
                | HitTarget::DiffConfirmDiscard
                | HitTarget::DiffCancelDiscard
                | HitTarget::DiffSendReview
                | HitTarget::DiffRefresh
                | HitTarget::ImportFilter(_)
                | HitTarget::ImportHost(_)
                | HitTarget::ImportRow(_)
                | HitTarget::ImportSubmit(_)
                | HitTarget::ImportRefresh
                | HitTarget::CmdBarOpen
                | HitTarget::CmdBarRow(_)
                | HitTarget::MediaEntryRow(_)
                | HitTarget::MediaVersionThumb(_),
            ) => CursorShape::Pointer,
            Some(HitTarget::ModalField(f)) => {
                if matches!(self.overlay, Overlay::NewSession { .. }) && matches!(f, 3..=5) {
                    CursorShape::Pointer
                } else {
                    CursorShape::Text
                }
            }
            _ => CursorShape::Default,
        }
    }

    pub fn has_active_throbber(&self) -> bool {
        let modal_loading = matches!(
            &self.overlay,
            Overlay::DiffReview(dv) if dv.loading
        ) || matches!(
            &self.overlay,
            Overlay::ImportSessions(iv) if iv.loading
        ) || matches!(
            &self.overlay,
            Overlay::Media(gv) if gv.loading
                || (gv.stage_uvs.is_none() && gv.stage_error.is_none() && !gv.stage_ids.is_empty())
        );
        let host_connecting = self
            .status
            .hosts
            .iter()
            .any(|h| h.state.is_connecting());
        (self.show_rail && (self.any_visible_throbber || host_connecting)) || modal_loading
    }

    pub fn toast_deadline(&self) -> Option<Instant> {
        self.toast.as_ref().map(Toast::deadline)
    }

    pub fn tick_anim(&mut self, now: Instant, advance_throbber: bool) -> bool {
        let mut changed = false;
        if advance_throbber {
            self.anim_tick = self.anim_tick.wrapping_add(1);
            changed = true;
        }
        if let Some(t) = &self.toast
            && t.is_expired(now)
        {
            self.toast = None;
            changed = true;
        }
        changed
    }

    fn close_overlay(&mut self) {
        if matches!(self.overlay, Overlay::Media(_)) {
            self.actions.push(UiAction::MediaStop);
            self.media_tiles.clear();
            // Queued fetches are dropped with the view; forget them so they are retried.
            self.media_files
                .retain(|_, f| !matches!(f, MediaFile::Pending));
        }
        self.overlay = Overlay::None;
        self.hovered = None;
        self.dirty = true;
    }

    pub fn recompute_layout_metrics(&mut self) {
        let w = self.width as f32;
        let h = self.height as f32;
        let s = self.scale;
        let rail_w = if self.show_rail {
            (self.rail_width_logical * s).min(w * 0.48).round()
        } else {
            0.0
        };
        let main_x = rail_w;
        let main_w = (w - rail_w).max(1.0);
        let header_h = (HEADER_H * s).round();
        let offline_h = if self.connected {
            0.0
        } else {
            (OFFLINE_BANNER_H * s).round()
        };
        let dock_h = (BAR_H * s).round();
        let content_h = (h - dock_h).max(header_h + offline_h + 40.0);
        let pad_x = (10.0 * s).round();
        let pad_y = (8.0 * s).round();
        let pane_top = header_h + offline_h;
        self.term_rect = [
            main_x + pad_x,
            pane_top + pad_y,
            (main_w - pad_x * 2.0).max(40.0),
            (content_h - pane_top - pad_y * 2.0).max(40.0),
        ];
        self.term_font_px = (13.0 * s).round().max(10.0);
    }

    pub fn is_host_visible(&self, host_id: &str) -> bool {
        let norm = normalize_host_id(host_id);
        !self.hidden_hosts.contains(&norm)
    }

    pub fn visible_host_count(&self) -> usize {
        if self.status.hosts.is_empty() {
            return 1;
        }
        self.status
            .hosts
            .iter()
            .filter(|h| self.is_host_visible(&h.id))
            .count()
    }

    pub fn toggle_host_filter(&mut self, host_id: &str) {
        let norm = normalize_host_id(host_id);
        self.solo_host = None;
        if !self.hidden_hosts.remove(&norm) {
            self.hidden_hosts.insert(norm);
        }
        self.rebuild_rail();
        self.dirty = true;
    }

    pub fn solo_host_filter(&mut self, host_id: &str) {
        let norm = normalize_host_id(host_id);
        if self
            .solo_host
            .as_deref()
            .is_some_and(|s| s.eq_ignore_ascii_case(&norm))
        {
            self.solo_host = None;
            self.hidden_hosts.clear();
        } else {
            self.solo_host = Some(norm.clone());
            self.hidden_hosts.clear();
            for h in &self.status.hosts {
                let hid = normalize_host_id(&h.id);
                if !hid.eq_ignore_ascii_case(&norm) {
                    self.hidden_hosts.insert(hid);
                }
            }
        }
        self.rebuild_rail();
        self.dirty = true;
    }

    pub fn show_all_hosts(&mut self) {
        self.solo_host = None;
        self.hidden_hosts.clear();
        self.rebuild_rail();
        self.dirty = true;
    }

    fn ensure_host_visible(&mut self, host_id: &str) {
        let norm = normalize_host_id(host_id);
        if self.hidden_hosts.remove(&norm) {
            self.solo_host = None;
        }
    }

    /// Picks the best default host for spawning/creating a group:
    /// solo-filtered host if active, else the active session's host, else local.
    fn default_target_host(&self) -> String {
        if let Some(solo) = self.solo_host.as_deref()
            && self.status.find_host(solo).is_some()
        {
            return solo.to_owned();
        }
        if let Some(s) = self.active_session() {
            return s.effective_host().to_owned();
        }
        let visible: Vec<&HostInfo> = self
            .status
            .hosts
            .iter()
            .filter(|h| self.is_host_visible(&h.id))
            .collect();
        if visible.len() == 1 {
            return visible[0].id.clone();
        }
        LOCAL_HOST_ID.to_owned()
    }

    fn tools_for_host(&self, host_id: &str) -> &[ToolInfo] {
        if let Some(h) = self.status.find_host(host_id)
            && !h.tools.is_empty()
        {
            return &h.tools;
        }
        &self.status.tools
    }

    fn groups_for_host(&self, host_id: &str) -> Vec<&Group> {
        let norm = normalize_host_id(host_id);
        self.status
            .groups
            .iter()
            .filter(|g| g.effective_host().eq_ignore_ascii_case(&norm))
            .collect()
    }

    fn host_has_hidden_attention(&self, host_id: &str) -> bool {
        let norm = normalize_host_id(host_id);
        self.status.sessions.iter().any(|s| {
            !s.archived
                && s.effective_host().eq_ignore_ascii_case(&norm)
                && matches!(s.status, SessionStatus::Waiting | SessionStatus::Errored)
        })
    }

    fn host_id_opt(host_id: &str) -> Option<String> {
        if is_local_host(host_id) {
            None
        } else {
            Some(normalize_host_id(host_id))
        }
    }

    fn set_active_session_ref(&mut self, host_id: &str, session_id: String) {
        self.active_session_id = Some(session_id);
        self.active_session_host = Some(normalize_host_id(host_id));
    }

    fn active_session_idx(&self) -> Option<usize> {
        let id = self.active_session_id.as_deref()?;
        if let Some(h) = self.active_session_host.as_deref() {
            self.status
                .sessions
                .iter()
                .position(|s| s.id == id && s.effective_host().eq_ignore_ascii_case(h))
                .or_else(|| self.status.sessions.iter().position(|s| s.id == id))
        } else {
            self.status.sessions.iter().position(|s| s.id == id)
        }
    }

    pub fn active_session(&self) -> Option<&Session> {
        self.active_session_idx()
            .and_then(|i| self.status.sessions.get(i))
    }

    pub fn selected_group(&self) -> Option<&Group> {
        match self.rail_items.get(self.selected_idx)? {
            RailItem::GroupHeader { merged_idx } => self
                .merged_groups
                .get(*merged_idx)
                .and_then(|mg| self.status.groups.get(mg.primary_group_idx)),
            RailItem::SessionRow { sess_idx, .. } => {
                let s = self.status.sessions.get(*sess_idx)?;
                self.status.groups.iter().find(|g| {
                    g.id == s.group_id
                        && g.effective_host()
                            .eq_ignore_ascii_case(s.effective_host())
                })
            }
        }
    }

    fn installed_tool_indices_for(&self, host_id: &str) -> Vec<usize> {
        let tools = self.tools_for_host(host_id);
        let mut out: Vec<usize> = tools
            .iter()
            .enumerate()
            .filter(|(_, t)| t.installed)
            .map(|(i, _)| i)
            .collect();
        if out.is_empty() && !tools.is_empty() {
            out.push(0);
        }
        out
    }

    fn rail_item_bounds(&self, target_idx: usize) -> (f32, f32) {
        let s = self.scale;
        let group_h = (GROUP_ROW_H * s).round();
        let sess_h = (SESS_ROW_H * s).round();
        let mut y = RAIL_TOP_PAD * s;
        for (i, item) in self.rail_items.iter().enumerate() {
            let h = match item {
                RailItem::GroupHeader { .. } => group_h,
                RailItem::SessionRow { .. } => sess_h,
            };
            if i == target_idx {
                return (y, h);
            }
            y += h;
        }
        (y, sess_h)
    }

    fn rail_drop_index_for_y(&self, mouse_y: f32) -> usize {
        let s = self.scale;
        let group_h = (GROUP_ROW_H * s).round();
        let sess_h = (SESS_ROW_H * s).round();
        let rel_y = mouse_y - self.rail_viewport[1] + self.rail_scroll;
        let mut y = RAIL_TOP_PAD * s;
        for (i, item) in self.rail_items.iter().enumerate() {
            let h = match item {
                RailItem::GroupHeader { .. } => group_h,
                RailItem::SessionRow { .. } => sess_h,
            };
            if rel_y < y + h * 0.5 {
                return i;
            }
            y += h;
        }
        self.rail_items.len()
    }

    pub fn handle_response(&mut self, resp: Response) {
        match resp {
            Response::Status(st) => {
                self.status = *st;
                // Auto-reattach active remote terminal seamlessly when its host recovers!
                if let Some((ref phost, ref psid)) = self.pending_reattach.clone()
                    && self.status.host_is_online(phost)
                    && self.status.sessions.iter().any(|s| {
                        s.id == *psid
                            && s.effective_host().eq_ignore_ascii_case(phost)
                            && s.status.is_alive()
                    })
                {
                    self.pending_reattach = None;
                    self.attach_error = None;
                    if self.active_session_id.as_deref() == Some(psid.as_str()) {
                        self.attached_session = None;
                        self.notify("SSH", format!("reconnected to {phost} — reattaching"));
                    }
                }
                self.rebuild_rail();
                self.sync_active_attachment(true);
                self.check_gallery_revision();
                self.title_dirty = true;
                self.dirty = true;
            }
            Response::Session(sess) => {
                let id = sess.id.clone();
                let host = sess.effective_host().to_owned();
                let name = sess.name.clone();
                let gid = sess.group_id.clone();
                self.ensure_host_visible(&host);
                if let Some(existing) = self.status.sessions.iter_mut().find(|s| {
                    s.id == id && s.effective_host().eq_ignore_ascii_case(&host)
                }) {
                    *existing = *sess;
                } else {
                    self.status.sessions.push(*sess);
                }
                let batch_suppress_focus = self
                    .pending_batches
                    .front()
                    .is_some_and(|b| b.suppress_focus);
                if !batch_suppress_focus
                    && !gid.is_empty()
                    && let Some(g) = self.status.groups.iter_mut().find(|g| {
                        g.id == gid && g.effective_host().eq_ignore_ascii_case(&host)
                    })
                    && g.collapsed
                {
                    g.collapsed = false;
                    self.actions.push(UiAction::Rpc(Request::ToggleGroup {
                        host_id: Self::host_id_opt(&host),
                        group_id: gid,
                    }));
                }
                if !batch_suppress_focus {
                    self.pending_focus_session = Some(if is_local_host(&host) {
                        id
                    } else {
                        format!("{host}/{id}")
                    });
                }
                self.rebuild_rail();
                self.sync_active_attachment(true);
                self.check_gallery_revision();
                if !self.record_batch_result(true) {
                    self.notify("SESSION", name);
                }
                self.title_dirty = true;
                self.dirty = true;
            }
            Response::Group(g) => {
                self.notify("GROUP", g.name);
                self.dirty = true;
            }
            Response::FocusSession {
                host_id,
                session_id,
            } => {
                self.pending_focus_session = Some(if is_local_host(&host_id) {
                    session_id
                } else {
                    format!("{host_id}/{session_id}")
                });
                self.rebuild_rail();
                self.sync_active_attachment(true);
                self.title_dirty = true;
                self.dirty = true;
            }
            Response::Diff(diff) => {
                if let Overlay::DiffReview(dv) = &mut self.overlay
                    && dv.session_id == diff.session_id
                {
                    dv.loading = false;
                    if diff.files.is_empty() {
                        dv.file_idx = 0;
                        dv.file_scroll = 0;
                        dv.line_idx = 0;
                        dv.scroll_lines = 0;
                    } else {
                        if dv.file_idx >= diff.files.len() {
                            dv.file_idx = 0;
                            dv.line_idx = 0;
                            dv.scroll_lines = 0;
                        }
                        dv.file_scroll = dv.file_scroll.min(diff.files.len().saturating_sub(1));
                        let line_count = diff.files[dv.file_idx].lines.len();
                        dv.line_idx = dv.line_idx.min(line_count.saturating_sub(1));
                        let vis_rows = dv.diff_visible_rows.max(1);
                        dv.scroll_lines =
                            dv.scroll_lines.min(line_count.saturating_sub(vis_rows));
                    }
                    dv.composing = None;
                    dv.diff = Some(*diff);
                    self.dirty = true;
                }
            }
            Response::Ok { message } => {
                if message != "acknowledged" && message != "noop" && message != "window shown"
                    && !self.record_batch_result(true)
                {
                    self.notify("OK", message);
                }
            }
            Response::Error { message } => {
                // The images view shows its own list error in place (e.g. remote hosts).
                if let Overlay::Media(gv) = &mut self.overlay
                    && gv.loading
                {
                    gv.loading = false;
                    gv.error = Some(message);
                    self.dirty = true;
                    return;
                }
                let mut modal_err = false;
                if let Overlay::DiffReview(dv) = &mut self.overlay
                    && dv.loading
                {
                    dv.loading = false;
                    modal_err = true;
                }
                if let Overlay::ImportSessions(iv) = &mut self.overlay
                    && iv.loading
                {
                    iv.loading = false;
                    modal_err = true;
                }
                if modal_err || !self.record_batch_result(false) {
                    self.notify("ERR", message);
                }
            }
            Response::ExternalSessions {
                host_id, sessions, ..
            } => {
                if let Overlay::ImportSessions(iv) = &mut self.overlay
                    && normalize_host_id(&iv.host_id)
                        .eq_ignore_ascii_case(&normalize_host_id(&host_id))
                {
                    iv.loading = false;
                    iv.items = sessions;
                    iv.cursor = 0;
                    iv.scroll = 0;
                    self.dirty = true;
                }
            }
            Response::Imported {
                host_id,
                sessions,
                skipped,
            } => {
                if let Some(first) = sessions.first() {
                    let h = if !first.host_id.is_empty() {
                        first.host_id.as_str()
                    } else {
                        host_id.as_str()
                    };
                    self.pending_focus_session = Some(if is_local_host(h) {
                        first.id.clone()
                    } else {
                        format!("{h}/{}", first.id)
                    });
                }
                let detail = if sessions.is_empty() {
                    format!("0 imported ({skipped} skipped)")
                } else if sessions.len() == 1 {
                    format!("imported {}", sessions[0].name)
                } else {
                    format!("imported {} sessions", sessions.len())
                };
                self.notify("IMPORT", detail);
                self.dirty = true;
            }
            Response::DirCompletions {
                host_id,
                prefix,
                entries,
            } => {
                self.remote_dir_inflight = None;
                self.remote_dir_cache = Some(RemoteDirCache {
                    host_id: normalize_host_id(&host_id),
                    prefix,
                    entries,
                });
                if let Overlay::CommandBar { mode, .. } = self.overlay {
                    self.refresh_command_bar_suggestions(mode);
                    self.dirty = true;
                }
            }
            Response::Media { session_id, items } => {
                if let Overlay::Media(gv) = &mut self.overlay
                    && gv.session_id == session_id
                {
                    gv.set_items(&items);
                    self.sync_gallery_media();
                    self.dirty = true;
                }
            }
            Response::PeerPaired { peer, sas } => {
                self.notify("Mesh", format!("paired {} (SAS {sas})", peer.name));
            }
            Response::AiRenamed {
                renamed,
                skipped,
                tool_used,
                ..
            } => {
                if renamed.is_empty() {
                    self.notify("AI RENAME", format!("no changes ({skipped} skipped)"));
                } else if renamed.len() == 1 {
                    let entry = &renamed[0];
                    self.notify(
                        "AI RENAME",
                        format!("{} → {} ({tool_used})", entry.old_name, entry.new_name),
                    );
                } else {
                    let skip_note = if skipped > 0 {
                        format!(" · {skipped} skipped")
                    } else {
                        String::new()
                    };
                    self.notify(
                        "AI RENAME",
                        format!(
                            "renamed {} via {tool_used}{skip_note}",
                            plural(renamed.len(), "session", "sessions")
                        ),
                    );
                }
                self.dirty = true;
            }
            Response::Pane { .. }
            | Response::WaitResult { .. }
            | Response::MediaData { .. }
            | Response::MediaInline { .. }
            | Response::MuxReply { .. }
            | Response::MeshStatus { .. }
            | Response::PairInvite { .. } => {}
        }
    }

    fn rebuild_rail(&mut self) {
        let prev_identity: Option<(bool, String, String)> =
            match self.rail_items.get(self.selected_idx) {
                Some(RailItem::GroupHeader { merged_idx }) => self
                    .merged_groups
                    .get(*merged_idx)
                    .map(|mg| (true, mg.key.clone(), String::new())),
                Some(RailItem::SessionRow { sess_idx, .. }) => self
                    .status
                    .sessions
                    .get(*sess_idx)
                    .map(|s| (false, s.id.clone(), s.effective_host().to_owned())),
                None => None,
            };

        self.prune_marked_sessions();

        // Ensure host visibility if pending focus targets a specific host.
        if let Some(target) = self.pending_focus_session.clone()
            && let Some(s) = self.status.find_session(&target)
        {
            let h = s.effective_host().to_owned();
            self.ensure_host_visible(&h);
        }

        self.rail_items.clear();
        self.merged_groups.clear();

        // 1. Ungrouped root sessions from visible hosts.
        let mut ungrouped: Vec<usize> = self
            .status
            .sessions
            .iter()
            .enumerate()
            .filter_map(|(sess_idx, s)| {
                (!s.archived && s.group_id.is_empty() && self.is_host_visible(s.effective_host()))
                    .then_some(sess_idx)
            })
            .collect();
        if self.sort_mode == SessionSortMode::Recency {
            ungrouped.sort_by(|&a, &b| {
                compare_sessions_by_recency(&self.status.sessions[a], &self.status.sessions[b])
            });
        }
        for sess_idx in ungrouped {
            self.rail_items.push(RailItem::SessionRow {
                sess_idx,
                indented: false,
            });
        }

        // 2. Merge visible hosts' groups by case-insensitive group name (shared workspace!).
        for (group_idx, g) in self.status.groups.iter().enumerate() {
            let ghost = g.effective_host().to_owned();
            if !self.is_host_visible(&ghost) {
                continue;
            }
            let key = g.name.trim().to_ascii_lowercase();
            if let Some(mg) = self.merged_groups.iter_mut().find(|m| m.key == key) {
                mg.backing.push((ghost, g.id.clone()));
                // Keep merged group expanded if ANY backing host group is expanded.
                mg.collapsed = mg.collapsed && g.collapsed;
            } else {
                self.merged_groups.push(MergedGroup {
                    key,
                    name: g.name.clone(),
                    backing: vec![(ghost, g.id.clone())],
                    collapsed: g.collapsed,
                    primary_group_idx: group_idx,
                });
            }
        }

        for merged_idx in 0..self.merged_groups.len() {
            self.rail_items.push(RailItem::GroupHeader { merged_idx });
            if !self.merged_groups[merged_idx].collapsed {
                let mut members: Vec<usize> = self
                    .status
                    .sessions
                    .iter()
                    .enumerate()
                    .filter_map(|(sess_idx, s)| {
                        if s.archived || s.group_id.is_empty() {
                            return None;
                        }
                        let shost = s.effective_host();
                        if !self.is_host_visible(shost) {
                            return None;
                        }
                        let belongs = self.merged_groups[merged_idx].backing.iter().any(|(h, gid)| {
                            gid == &s.group_id && h.eq_ignore_ascii_case(shost)
                        });
                        belongs.then_some(sess_idx)
                    })
                    .collect();
                if self.sort_mode == SessionSortMode::Recency {
                    members.sort_by(|&a, &b| {
                        compare_sessions_by_recency(
                            &self.status.sessions[a],
                            &self.status.sessions[b],
                        )
                    });
                }
                for sess_idx in members {
                    self.rail_items.push(RailItem::SessionRow {
                        sess_idx,
                        indented: true,
                    });
                }
            }
        }

        if let Some(target) = self.pending_focus_session.clone()
            && let Some(found) = self.status.find_session(&target).cloned()
            && !found.archived
            && let Some(sess_idx) = self.status.sessions.iter().position(|s| {
                s.id == found.id
                    && s.effective_host()
                        .eq_ignore_ascii_case(found.effective_host())
            })
        {
            let sid = self.status.sessions[sess_idx].id.clone();
            let shost = self.status.sessions[sess_idx].effective_host().to_owned();
            let alive = self.status.sessions[sess_idx].status.is_alive();
            self.set_active_session_ref(&shost, sid);
            if let Some(ridx) = self.rail_items.iter().position(|it| {
                matches!(it, RailItem::SessionRow { sess_idx: i, .. } if *i == sess_idx)
            }) {
                self.selected_idx = ridx;
                self.ensure_selected_visible();
            }
            if alive && matches!(self.overlay, Overlay::None) {
                self.focus = FocusMode::Term;
            }
            self.pending_focus_session = None;
            return;
        }

        if let Some((is_group, id_or_key, host)) = prev_identity {
            let found = self.rail_items.iter().position(|it| match (it, is_group) {
                (RailItem::GroupHeader { merged_idx }, true) => self
                    .merged_groups
                    .get(*merged_idx)
                    .is_some_and(|mg| mg.key == id_or_key),
                (RailItem::SessionRow { sess_idx, .. }, false) => self
                    .status
                    .sessions
                    .get(*sess_idx)
                    .is_some_and(|s| {
                        s.id == id_or_key && s.effective_host().eq_ignore_ascii_case(&host)
                    }),
                _ => false,
            });
            if let Some(idx) = found {
                self.selected_idx = idx;
            } else {
                self.selected_idx = self.selected_idx.min(self.rail_items.len().saturating_sub(1));
            }
        } else {
            self.selected_idx = 0;
        }

        // Keep currently attached active session even if its host chip is toggled OFF!
        let active_exists = self.active_session().is_some_and(|s| !s.archived);
        if !active_exists {
            let next_active = self
                .rail_items
                .iter()
                .find_map(|it| match *it {
                    RailItem::SessionRow { sess_idx, .. } => self.status.sessions.get(sess_idx),
                    RailItem::GroupHeader { .. } => None,
                })
                .or_else(|| {
                    self.status
                        .sessions
                        .iter()
                        .find(|s| !s.archived && self.is_host_visible(s.effective_host()))
                })
                .or_else(|| self.status.sessions.iter().find(|s| !s.archived))
                .map(|s| (s.effective_host().to_owned(), s.id.clone()));
            if let Some((h, sid)) = next_active {
                self.set_active_session_ref(&h, sid.clone());
                if let Some(ridx) = self.rail_items.iter().position(|it| {
                    matches!(
                        it,
                        RailItem::SessionRow { sess_idx, .. }
                            if self.status.sessions.get(*sess_idx).is_some_and(|s| {
                                s.id == sid && s.effective_host().eq_ignore_ascii_case(&h)
                            })
                    )
                }) {
                    self.selected_idx = ridx;
                }
            } else {
                self.active_session_id = None;
                self.active_session_host = None;
            }
        }
    }

    fn select_session_by_idx(&mut self, sess_idx: usize) {
        let Some((shost, sid)) = self
            .status
            .sessions
            .get(sess_idx)
            .map(|s| (s.effective_host().to_owned(), s.id.clone()))
        else {
            return;
        };
        self.pending_reattach = None;
        self.set_active_session_ref(&shost, sid);
        if let Some(ridx) = self.rail_items.iter().position(|it| {
            matches!(it, RailItem::SessionRow { sess_idx: i, .. } if *i == sess_idx)
        }) {
            self.selected_idx = ridx;
            self.ensure_selected_visible();
        }
        self.sync_active_attachment(false);
        self.title_dirty = true;
    }

    fn sync_active_attachment(&mut self, unexpected: bool) {
        let desired = self.active_session().and_then(|s| {
            let host = s.effective_host().to_owned();
            if s.status.is_alive() && self.status.host_is_online(&host) {
                Some((host, s.id.clone()))
            } else {
                None
            }
        });
        if desired != self.attached_session {
            self.attached_session = desired.clone();
            self.attach_error = None;
            match desired {
                Some((host, session_id)) => {
                    self.auto_detached_at = None;
                    self.pending_reattach = None;
                    self.actions.push(UiAction::AttachTerm {
                        host_id: Self::host_id_opt(&host),
                        session_id,
                    });
                }
                None => {
                    self.actions.push(UiAction::DetachTerm);
                    if self.focus == FocusMode::Term {
                        self.focus = FocusMode::Nav;
                        self.auto_detached_at = unexpected.then(Instant::now);
                    }
                }
            }
        }
    }

    pub fn on_term_detached(&mut self, err: Option<String>) {
        // Arm automatic re-attach if we detached from a remote session due to connection loss.
        if let Some((host, sid)) = self.attached_session.take()
            && !is_local_host(&host)
            && self
                .status
                .sessions
                .iter()
                .any(|s| s.id == sid && s.effective_host().eq_ignore_ascii_case(&host) && s.status.is_alive())
        {
            self.pending_reattach = Some((host, sid));
        }
        self.term_selecting = false;
        self.term_mouse_button = None;
        self.term_hover_hyperlink = false;
        if let Some(msg) = err {
            self.attach_error = Some(msg.clone());
            self.notify_error("PTY", msg);
        }
        if self.focus == FocusMode::Term {
            self.focus = FocusMode::Nav;
            self.auto_detached_at = Some(Instant::now());
        }
        self.dirty = true;
    }

    pub fn is_text_input_active(&self) -> bool {
        match &self.overlay {
            Overlay::NewSession { .. }
            | Overlay::NewGroup { .. }
            | Overlay::Rename { .. }
            | Overlay::ImportSessions(_)
            | Overlay::CommandBar { .. } => true,
            Overlay::DiffReview(dv) => dv.composing.is_some(),
            _ => false,
        }
    }

    /// Overlay-first key-repeat gate so `FocusMode::Term` never causes modal hotkeys
    /// (`q`, `r`, `Tab`, `c`, `y`, `n`) to auto-repeat inside overlays.
    pub fn is_key_repeatable(&self, keycode: u32, mods: Modifiers, text: Option<char>) -> bool {
        let is_text_edit = matches!(
            keycode,
            KEY_BACKSPACE | KEY_DELETE | KEY_LEFT | KEY_RIGHT
        ) || (!mods.ctrl && !mods.alt && text.is_some_and(|c| !c.is_control()));

        match &self.overlay {
            Overlay::None => match self.focus {
                FocusMode::Term => true,
                FocusMode::Nav => matches!(
                    keycode,
                    KEY_J | KEY_K | KEY_UP | KEY_DOWN | KEY_PAGEUP | KEY_PAGEDOWN
                ),
            },
            Overlay::CommandBar { .. } => {
                !matches!(keycode, KEY_ENTER | KEY_KPENTER | KEY_ESC | KEY_TAB)
            }
            Overlay::NewSession { field, .. } => {
                if matches!(keycode, KEY_UP | KEY_DOWN) {
                    true
                } else if matches!(*field, 1 | 2 | 6) {
                    is_text_edit
                } else {
                    false
                }
            }
            Overlay::NewGroup { .. } | Overlay::Rename { .. } => {
                matches!(keycode, KEY_UP | KEY_DOWN) || is_text_edit
            }
            Overlay::DiffReview(dv) => {
                if dv.confirm_discard {
                    false
                } else if dv.composing.is_some() {
                    is_text_edit
                } else {
                    matches!(
                        keycode,
                        KEY_J
                            | KEY_K
                            | KEY_H
                            | KEY_L
                            | KEY_UP
                            | KEY_DOWN
                            | KEY_LEFT
                            | KEY_RIGHT
                            | KEY_PAGEUP
                            | KEY_PAGEDOWN
                    )
                }
            }
            Overlay::Media(_) => matches!(
                keycode,
                KEY_J | KEY_K | KEY_H | KEY_L | KEY_UP | KEY_DOWN | KEY_LEFT | KEY_RIGHT
            ),
            Overlay::ImportSessions(_) => {
                if mods.ctrl {
                    false
                } else {
                    matches!(keycode, KEY_UP | KEY_DOWN | KEY_PAGEUP | KEY_PAGEDOWN) || is_text_edit
                }
            }
            Overlay::Help { .. } => matches!(
                keycode,
                KEY_J | KEY_K | KEY_UP | KEY_DOWN | KEY_PAGEUP | KEY_PAGEDOWN
            ),
            Overlay::ConfirmAction { .. } => false,
        }
    }

    fn refresh_hover(&mut self) {
        self.hovered = self.hits.hit_at(self.mouse_x, self.mouse_y).cloned();
    }

    fn pointer_to_cell(&self, x: f32, y: f32) -> (u16, u16) {
        let col = ((x - self.term_rect[0]) / self.cell_w.max(6.0)).max(0.0) as u16;
        let row = ((y - self.term_rect[1]) / self.cell_h.max(10.0)).max(0.0) as u16;
        (col, row)
    }

    pub fn handle_event(&mut self, ev: WindowEvent) {
        match ev {
            WindowEvent::Close => self.quit = true,
            WindowEvent::Resize {
                width,
                height,
                scale,
            } => {
                self.width = width;
                self.height = height;
                self.scale = scale.max(0.5);
                self.recompute_layout_metrics();
                self.dirty = true;
            }
            WindowEvent::Frame => {
                self.dirty = true;
            }
            WindowEvent::PointerMove { x, y } => {
                self.mouse_x = x;
                self.mouse_y = y;
                if self.dragging_divider {
                    let dx = (x - self.divider_drag_start_x) / self.scale;
                    let max_for_win = ((self.width as f32 / self.scale) * 0.48).max(MIN_RAIL_W);
                    self.rail_width_logical = (self.divider_drag_start_w + dx)
                        .clamp(MIN_RAIL_W, MAX_RAIL_W.min(max_for_win));
                    self.recompute_layout_metrics();
                    self.dirty = true;
                    return;
                }
                if let Some(grab) = self.dragging_rail_scrollbar {
                    if let Some(sb) = self.rail_scrollbar {
                        self.rail_scroll = sb.scroll_from_pointer(y, grab);
                        self.dirty = true;
                    }
                    return;
                }
                if let Some(mut drag) = self.rail_drag.take() {
                    if !drag.active && (y - drag.start_y).abs() >= 6.0 * self.scale {
                        drag.active = true;
                    }
                    if drag.active {
                        let root_zone_bottom = self.rail_viewport[1] + 28.0 * self.scale;
                        drag.drop_to_root = y <= root_zone_bottom;
                        drag.drop_rail_idx = self.rail_drop_index_for_y(y);
                        self.dirty = true;
                    }
                    self.rail_drag = Some(drag);
                    return;
                }
                if self.term_selecting {
                    let (col, row) = self.pointer_to_cell(x, y);
                    self.actions.push(UiAction::TermSelectUpdate { row, col });
                    self.dirty = true;
                    return;
                }
                if matches!(self.overlay, Overlay::None) {
                    if hit_rect(self.term_rect, x, y) {
                        let (col, row) = self.pointer_to_cell(x, y);
                        if self.term_mouse_reporting {
                            self.actions.push(UiAction::TermMouseMotion {
                                col,
                                row,
                                held_button: self.term_mouse_button,
                                modifiers: self.modifiers,
                            });
                        }
                        if self.modifiers.ctrl || self.term_hover_hyperlink {
                            self.actions.push(UiAction::TermHoverUpdate {
                                cell: Some((row, col)),
                                ctrl: self.modifiers.ctrl,
                            });
                        }
                    } else {
                        if self.term_mouse_reporting && self.term_mouse_button.is_some() {
                            let cx = x.clamp(self.term_rect[0], self.term_rect[0] + self.term_rect[2]);
                            let cy = y.clamp(self.term_rect[1], self.term_rect[1] + self.term_rect[3]);
                            let (col, row) = self.pointer_to_cell(cx, cy);
                            self.actions.push(UiAction::TermMouseMotion {
                                col,
                                row,
                                held_button: self.term_mouse_button,
                                modifiers: self.modifiers,
                            });
                        }
                        if self.term_hover_hyperlink {
                            self.actions.push(UiAction::TermHoverUpdate {
                                cell: None,
                                ctrl: false,
                            });
                        }
                    }
                } else if self.term_hover_hyperlink {
                    self.actions.push(UiAction::TermHoverUpdate {
                        cell: None,
                        ctrl: false,
                    });
                }
                let next_hover = self.hits.hit_at(x, y).cloned();
                if next_hover != self.hovered {
                    self.hovered = next_hover;
                    self.dirty = true;
                }
            }
            WindowEvent::PointerLeave => {
                if let Some(btn) = self.term_mouse_button.take() {
                    let clamped_x = self
                        .mouse_x
                        .clamp(self.term_rect[0], self.term_rect[0] + self.term_rect[2]);
                    let clamped_y = self
                        .mouse_y
                        .clamp(self.term_rect[1], self.term_rect[1] + self.term_rect[3]);
                    let (col, row) = self.pointer_to_cell(clamped_x, clamped_y);
                    self.actions.push(UiAction::TermMouseButton {
                        button_code: btn,
                        pressed: false,
                        col,
                        row,
                        modifiers: self.modifiers,
                    });
                }
                self.actions.push(UiAction::TermPointerLeave);
                self.mouse_x = -1.0;
                self.mouse_y = -1.0;
                self.dragging_divider = false;
                self.dragging_rail_scrollbar = None;
                self.rail_drag = None;
                if self.term_selecting {
                    self.term_selecting = false;
                    self.actions.push(UiAction::TermSelectFinish);
                }
                if self.hovered.is_some() {
                    self.hovered = None;
                    self.dirty = true;
                }
            }
            WindowEvent::PointerButton {
                button,
                pressed,
                x,
                y,
            } => {
                self.mouse_x = x;
                self.mouse_y = y;
                match button {
                    BTN_LEFT => {
                        if !pressed {
                            if self.dragging_divider {
                                self.dragging_divider = false;
                                self.dirty = true;
                            }
                            if self.dragging_rail_scrollbar.take().is_some() {
                                self.dirty = true;
                            }
                            if let Some(drag) = self.rail_drag.take() {
                                if drag.active {
                                    self.commit_rail_drop(&drag);
                                } else if drag.already_active {
                                    // Deferred from mouse-down so dragging an active dead session
                                    // never accidentally revives it.
                                    let alive = self
                                        .status
                                        .sessions
                                        .iter()
                                        .find(|s| {
                                            s.id == drag.sess_id
                                                && s.effective_host()
                                                    .eq_ignore_ascii_case(&drag.sess_host)
                                        })
                                        .is_some_and(|s| s.status.is_alive());
                                    if alive {
                                        self.focus = FocusMode::Term;
                                    } else {
                                        self.actions.push(UiAction::Rpc(Request::ReviveSession {
                                            host_id: Self::host_id_opt(&drag.sess_host),
                                            session_id: drag.sess_id,
                                        }));
                                    }
                                }
                                self.dirty = true;
                                return;
                            }
                            if self.term_selecting {
                                self.term_selecting = false;
                                self.actions.push(UiAction::TermSelectFinish);
                                self.dirty = true;
                            }
                            if self.term_mouse_button == Some(0) {
                                self.term_mouse_button = None;
                                let (col, row) = self.pointer_to_cell(x, y);
                                self.actions.push(UiAction::TermMouseButton {
                                    button_code: 0,
                                    pressed: false,
                                    col,
                                    row,
                                    modifiers: self.modifiers,
                                });
                                self.dirty = true;
                            }
                            return;
                        }
                        self.handle_left_click(x, y);
                    }
                    BTN_MIDDLE if pressed => {
                        if matches!(self.overlay, Overlay::None)
                            && hit_rect(self.term_rect, x, y)
                            && let Some(clip) = read_clipboard()
                        {
                            self.actions.push(UiAction::TermPaste(clip));
                            self.dirty = true;
                        }
                    }
                    BTN_RIGHT if pressed && matches!(self.overlay, Overlay::None) => {
                        if let Some(HitTarget::HostChip(idx)) = self.hits.hit_at(x, y).cloned()
                            && let Some(host_id) = self.status.hosts.get(idx).map(|h| h.id.clone())
                        {
                            self.solo_host_filter(&host_id);
                            return;
                        }
                        if self.focus == FocusMode::Term && hit_rect(self.term_rect, x, y) {
                            let (col, row) = self.pointer_to_cell(x, y);
                            if self.term_mouse_reporting {
                                self.term_mouse_button = Some(2);
                            }
                            self.actions.push(UiAction::TermMouseButton {
                                button_code: 2,
                                pressed: true,
                                col,
                                row,
                                modifiers: self.modifiers,
                            });
                        }
                    }
                    BTN_RIGHT
                        if !pressed
                            && matches!(self.overlay, Overlay::None)
                            && self.focus == FocusMode::Term
                            && hit_rect(self.term_rect, x, y) =>
                    {
                        let (col, row) = self.pointer_to_cell(x, y);
                        if self.term_mouse_button == Some(2) {
                            self.term_mouse_button = None;
                        }
                        self.actions.push(UiAction::TermMouseButton {
                            button_code: 2,
                            pressed: false,
                            col,
                            row,
                            modifiers: self.modifiers,
                        });
                    }
                    _ => {}
                }
            }
            WindowEvent::PointerScroll { dy, .. } => {
                if let Overlay::Media(gv) = &mut self.overlay {
                    if hit_rect(gv.list_rect, self.mouse_x, self.mouse_y)
                        && gv.scroll_list(if dy > 0.0 { 3 } else { -3 })
                    {
                        self.dirty = true;
                    }
                    return;
                }
                if let Overlay::DiffReview(dv) = &mut self.overlay {
                    let step = if dy > 0.0 { 3isize } else { -3isize };
                    if hit_rect(dv.file_pane_rect, self.mouse_x, self.mouse_y) {
                        let file_count = dv.diff.as_ref().map_or(0, |d| d.files.len());
                        let frow_h = (30.0 * self.scale).round().max(1.0);
                        let vis_files = ((dv.file_pane_rect[3] / frow_h).floor() as usize).max(1);
                        let max_f = file_count.saturating_sub(vis_files);
                        dv.file_scroll = (dv.file_scroll as isize + if dy > 0.0 { 2 } else { -2 })
                            .clamp(0, max_f as isize) as usize;
                    } else {
                        let total_lines = dv
                            .diff
                            .as_ref()
                            .and_then(|d| d.files.get(dv.file_idx))
                            .map_or(0, |f| f.lines.len());
                        let vis = dv.diff_visible_rows.max(1);
                        let max_s = total_lines.saturating_sub(vis.min(total_lines));
                        dv.scroll_lines =
                            (dv.scroll_lines as isize + step).clamp(0, max_s as isize) as usize;
                    }
                    self.dirty = true;
                    return;
                }
                if let Overlay::ImportSessions(iv) = &mut self.overlay {
                    let step = if dy > 0.0 { 2isize } else { -2isize };
                    let total = iv.filtered_indices().len();
                    let vis = iv.visible_rows.max(1);
                    let max_s = total.saturating_sub(vis);
                    iv.scroll = (iv.scroll as isize + step).clamp(0, max_s as isize) as usize;
                    self.dirty = true;
                    return;
                }
                if let Overlay::Help { scroll_y } = &mut self.overlay {
                    *scroll_y = (*scroll_y + dy * 2.5 * self.scale).max(0.0);
                    self.dirty = true;
                    return;
                }
                if let Overlay::NewSession { scroll_y, .. } = &mut self.overlay {
                    *scroll_y = (*scroll_y + dy * 2.5 * self.scale).max(0.0);
                    self.dirty = true;
                    return;
                }
                if matches!(self.overlay, Overlay::CommandBar { .. }) {
                    let step = if dy > 0.0 { 2isize } else { -2isize };
                    self.cmdbar.scroll_suggestions(step);
                    self.dirty = true;
                    return;
                }
                if !matches!(self.overlay, Overlay::None) {
                    return;
                }
                if self.show_rail && hit_rect(self.rail_viewport, self.mouse_x, self.mouse_y) {
                    let max_s = (self.rail_content_h - self.rail_viewport[3]).max(0.0);
                    self.rail_scroll = (self.rail_scroll + dy * 2.5 * self.scale).clamp(0.0, max_s);
                    self.refresh_hover();
                    self.dirty = true;
                } else if hit_rect(self.term_rect, self.mouse_x, self.mouse_y) {
                    let (col, row) = self.pointer_to_cell(self.mouse_x, self.mouse_y);
                    self.actions.push(UiAction::TermWheel {
                        dy,
                        col,
                        row,
                        modifiers: self.modifiers,
                    });
                    self.dirty = true;
                }
            }
            WindowEvent::Key {
                keycode,
                pressed,
                modifiers,
                text,
            } => {
                let prev_ctrl = self.modifiers.ctrl;
                self.modifiers = modifiers;
                if prev_ctrl != modifiers.ctrl && matches!(self.overlay, Overlay::None) {
                    if modifiers.ctrl && hit_rect(self.term_rect, self.mouse_x, self.mouse_y) {
                        let (col, row) = self.pointer_to_cell(self.mouse_x, self.mouse_y);
                        self.actions.push(UiAction::TermHoverUpdate {
                            cell: Some((row, col)),
                            ctrl: true,
                        });
                    } else if self.term_hover_hyperlink {
                        self.actions.push(UiAction::TermHoverUpdate {
                            cell: None,
                            ctrl: false,
                        });
                    }
                }
                if !pressed {
                    return;
                }
                self.handle_key(keycode, modifiers, text);
            }
            WindowEvent::KeyboardLeave => {
                self.modifiers = Modifiers::default();
                if self.term_hover_hyperlink {
                    self.actions.push(UiAction::TermHoverUpdate {
                        cell: None,
                        ctrl: false,
                    });
                }
            }
        }
    }

    fn commit_rail_drop(&mut self, drag: &RailDrag) {
        let host_opt = Self::host_id_opt(&drag.sess_host);
        if drag.drop_to_root {
            let first_root = self
                .status
                .sessions
                .iter()
                .find(|s| {
                    !s.archived
                        && s.group_id.is_empty()
                        && s.effective_host().eq_ignore_ascii_case(&drag.sess_host)
                        && s.id != drag.sess_id
                })
                .map(|s| s.id.clone());
            self.actions.push(UiAction::Rpc(Request::ReorderSession {
                host_id: host_opt,
                session_id: drag.sess_id.clone(),
                target_group_id: String::new(),
                target_group_name: None,
                before_session_id: first_root,
            }));
            return;
        }

        // Helper: resolve merged group -> (same-host group_id, fallback auto-create group_name).
        let resolve_merged_for_host =
            |merged_idx: usize| -> (String, Option<String>) {
                let Some(mg) = self.merged_groups.get(merged_idx) else {
                    return (String::new(), None);
                };
                if let Some((_, gid)) = mg
                    .backing
                    .iter()
                    .find(|(h, _)| h.eq_ignore_ascii_case(&drag.sess_host))
                {
                    (gid.clone(), None)
                } else {
                    // Auto-create matching group on the dragged session's host!
                    (String::new(), Some(mg.name.clone()))
                }
            };

        let drop_idx = drag.drop_rail_idx.min(self.rail_items.len());
        let (target_group_id, target_group_name, before_session_id) =
            if drop_idx < self.rail_items.len() {
                match self.rail_items[drop_idx] {
                    RailItem::GroupHeader { merged_idx } => {
                        let (gid, gname) = resolve_merged_for_host(merged_idx);
                        let first_in_group = if gid.is_empty() {
                            None
                        } else {
                            self.status
                                .sessions
                                .iter()
                                .find(|s| {
                                    !s.archived
                                        && s.group_id == gid
                                        && s.effective_host()
                                            .eq_ignore_ascii_case(&drag.sess_host)
                                        && s.id != drag.sess_id
                                })
                                .map(|s| s.id.clone())
                        };
                        (gid, gname, first_in_group)
                    }
                    RailItem::SessionRow { sess_idx, .. } => {
                        let target_s = self.status.sessions.get(sess_idx);
                        if let Some(ts) = target_s {
                            if ts.group_id.is_empty() {
                                let bid = if ts.effective_host()
                                    .eq_ignore_ascii_case(&drag.sess_host)
                                    && ts.id != drag.sess_id
                                {
                                    Some(ts.id.clone())
                                } else {
                                    None
                                };
                                (String::new(), None, bid)
                            } else if ts
                                .effective_host()
                                .eq_ignore_ascii_case(&drag.sess_host)
                            {
                                let bid = (ts.id != drag.sess_id).then(|| ts.id.clone());
                                (ts.group_id.clone(), None, bid)
                            } else {
                                // Target row belongs to another host in a merged group: resolve group by name.
                                let target_gname = self
                                    .status
                                    .groups
                                    .iter()
                                    .find(|g| {
                                        g.id == ts.group_id
                                            && g.effective_host()
                                                .eq_ignore_ascii_case(ts.effective_host())
                                    })
                                    .map(|g| g.name.clone());
                                if let Some(gn) = target_gname {
                                    if let Some(local_g) = self.status.groups.iter().find(|g| {
                                        g.effective_host()
                                            .eq_ignore_ascii_case(&drag.sess_host)
                                            && g.name.eq_ignore_ascii_case(&gn)
                                    }) {
                                        (local_g.id.clone(), None, None)
                                    } else {
                                        (String::new(), Some(gn), None)
                                    }
                                } else {
                                    (String::new(), None, None)
                                }
                            }
                        } else {
                            (String::new(), None, None)
                        }
                    }
                }
            } else {
                // Dropped past the end of the rail: join last item's group (or root).
                match self.rail_items.last().copied() {
                    Some(RailItem::GroupHeader { merged_idx }) => {
                        let (gid, gname) = resolve_merged_for_host(merged_idx);
                        (gid, gname, None)
                    }
                    Some(RailItem::SessionRow { sess_idx, .. }) => {
                        if let Some(ts) = self.status.sessions.get(sess_idx) {
                            if ts.group_id.is_empty() {
                                (String::new(), None, None)
                            } else if ts
                                .effective_host()
                                .eq_ignore_ascii_case(&drag.sess_host)
                            {
                                (ts.group_id.clone(), None, None)
                            } else {
                                let gn = self
                                    .status
                                    .groups
                                    .iter()
                                    .find(|g| {
                                        g.id == ts.group_id
                                            && g.effective_host()
                                                .eq_ignore_ascii_case(ts.effective_host())
                                    })
                                    .map(|g| g.name.clone());
                                if let Some(gn) = gn {
                                    if let Some(same) = self.status.groups.iter().find(|g| {
                                        g.effective_host()
                                            .eq_ignore_ascii_case(&drag.sess_host)
                                            && g.name.eq_ignore_ascii_case(&gn)
                                    }) {
                                        (same.id.clone(), None, None)
                                    } else {
                                        (String::new(), Some(gn), None)
                                    }
                                } else {
                                    (String::new(), None, None)
                                }
                            }
                        } else {
                            (String::new(), None, None)
                        }
                    }
                    None => (String::new(), None, None),
                }
            };

        // If dragging to manually reorder within the same group while sorted by recency,
        // switch to Manual sort so the user's explicit drag order is immediately visible.
        if self.sort_mode == SessionSortMode::Recency
            && target_group_name.is_none()
            && self.status.sessions.iter().any(|s| {
                s.id == drag.sess_id
                    && s.effective_host().eq_ignore_ascii_case(&drag.sess_host)
                    && s.group_id == target_group_id
            })
        {
            self.sort_mode = SessionSortMode::Manual;
            self.actions.push(UiAction::SaveSortMode(SessionSortMode::Manual));
            self.rebuild_rail();
            self.notify("SORT", "switched to manual order (o to toggle)");
        }

        self.actions.push(UiAction::Rpc(Request::ReorderSession {
            host_id: host_opt,
            session_id: drag.sess_id.clone(),
            target_group_id,
            target_group_name,
            before_session_id,
        }));
    }

    fn handle_left_click(&mut self, x: f32, y: f32) {
        let Some(hit) = self.hits.hit_at(x, y).cloned() else {
            return;
        };
        match hit {
            HitTarget::ModalBody
            | HitTarget::ImportSearchInput
            | HitTarget::DiffCommentInput => {}
            HitTarget::RailDivider => {
                self.dragging_divider = true;
                self.divider_drag_start_x = x;
                self.divider_drag_start_w = self.rail_width_logical;
            }
            HitTarget::RailScrollbar => {
                if let Some(sb) = self.rail_scrollbar {
                    let grab = if y >= sb.thumb[1] && y <= sb.thumb[1] + sb.thumb[3] {
                        y - sb.thumb[1]
                    } else {
                        let g = sb.thumb[3] * 0.5;
                        self.rail_scroll = sb.scroll_from_pointer(y, g);
                        g
                    };
                    self.dragging_rail_scrollbar = Some(grab);
                    self.dirty = true;
                }
            }
            HitTarget::ToggleRail => {
                self.show_rail = !self.show_rail;
                self.recompute_layout_metrics();
                self.dirty = true;
            }
            HitTarget::HostChip(idx) => {
                if let Some(h) = self.status.hosts.get(idx).cloned() {
                    if self.modifiers.shift {
                        self.solo_host_filter(&h.id);
                    } else if h.state == HostConnectionState::Offline {
                        self.ensure_host_visible(&h.id);
                        self.actions
                            .push(UiAction::Rpc(Request::PeerConnect { target: h.id.clone() }));
                        self.notify("Mesh", format!("connecting to {}…", h.id));
                    } else {
                        self.toggle_host_filter(&h.id);
                    }
                }
            }
            HitTarget::HostAddBtn => {
                self.open_command_bar(CmdMode::Ex, "host connect ");
            }
            HitTarget::RailNewSessionBtn
            | HitTarget::RailEmptyNewSessionBtn
            | HitTarget::WelcomeNewSessionBtn => self.open_new_session_modal(None),
            HitTarget::WelcomeNewShellBtn => self.spawn_quick_shell(),
            HitTarget::RailNewGroupBtn | HitTarget::WelcomeNewGroupBtn => {
                self.open_new_group_modal();
            }
            HitTarget::RailImportBtn | HitTarget::WelcomeImportBtn => self.open_import_modal(),
            HitTarget::RailSortBtn => self.toggle_sort_mode(),
            HitTarget::ThemeBtn => self.cycle_theme(),
            HitTarget::HelpBtn => {
                self.overlay = if matches!(self.overlay, Overlay::Help { .. }) {
                    Overlay::None
                } else {
                    Overlay::Help { scroll_y: 0.0 }
                };
                self.hovered = None;
                self.dirty = true;
            }
            HitTarget::OfflineRespawnBtn => {
                self.actions.push(UiAction::RespawnDaemon);
                self.notify("DAEMON", "reconnecting / respawning veltermd…");
            }
            HitTarget::GroupRow(merged_idx) => {
                self.focus = FocusMode::Nav;
                if let Some(idx) = self.rail_items.iter().position(|it| {
                    matches!(it, RailItem::GroupHeader { merged_idx: i } if *i == merged_idx)
                }) {
                    self.selected_idx = idx;
                }
                if self.modifiers.ctrl && !self.modifiers.shift && !self.modifiers.alt {
                    self.toggle_mark_group(merged_idx);
                    return;
                }
                if let Some(mg) = self.merged_groups.get(merged_idx).cloned() {
                    let target_collapsed = !mg.collapsed;
                    for (host, gid) in mg.backing {
                        let currently_collapsed = self
                            .status
                            .groups
                            .iter()
                            .find(|g| g.id == gid && g.effective_host().eq_ignore_ascii_case(&host))
                            .is_some_and(|g| g.collapsed);
                        if currently_collapsed != target_collapsed {
                            self.actions.push(UiAction::Rpc(Request::ToggleGroup {
                                host_id: Self::host_id_opt(&host),
                                group_id: gid,
                            }));
                        }
                    }
                    self.dirty = true;
                }
            }
            HitTarget::GroupAddBtn(merged_idx) => {
                let gname = self
                    .merged_groups
                    .get(merged_idx)
                    .map(|mg| mg.name.clone());
                self.open_new_session_modal(gname);
            }
            HitTarget::SessionRow(sess_idx) => {
                let Some((shost, sid, sname)) = self
                    .status
                    .sessions
                    .get(sess_idx)
                    .map(|s| (s.effective_host().to_owned(), s.id.clone(), s.name.clone()))
                else {
                    return;
                };
                if self.modifiers.ctrl && !self.modifiers.shift && !self.modifiers.alt {
                    self.focus = FocusMode::Nav;
                    self.select_session_by_idx(sess_idx);
                    self.toggle_mark_session(&shost, &sid);
                    self.dirty = true;
                    return;
                }
                let already_active = self.active_session_id.as_deref() == Some(sid.as_str())
                    && self
                        .active_session_host
                        .as_deref()
                        .is_none_or(|h| h.eq_ignore_ascii_case(&shost));
                // Arm drag-to-reorder (activates once moved >= 6px).
                // Defer FocusMode::Term / ReviveSession on an already-active row to mouse-up
                // when !drag.active so dragging a dead active row never accidentally revives it.
                self.rail_drag = Some(RailDrag {
                    sess_host: shost.clone(),
                    sess_id: sid.clone(),
                    sess_name: sname,
                    already_active,
                    start_y: y,
                    active: false,
                    drop_rail_idx: self.selected_idx,
                    drop_to_root: false,
                });

                self.select_session_by_idx(sess_idx);
                self.acknowledge_if_finished(&shost, &sid);
                if !already_active {
                    self.focus = FocusMode::Nav;
                }
                self.dirty = true;
            }
            HitTarget::TermArea => {
                if let Some((shost, sid, alive)) = self
                    .active_session()
                    .map(|s| (s.effective_host().to_owned(), s.id.clone(), s.status.is_alive()))
                    && alive
                {
                    let was_focused = self.focus == FocusMode::Term;
                    self.focus = FocusMode::Term;
                    self.acknowledge_if_finished(&shost, &sid);
                    if hit_rect(self.term_rect, x, y) {
                        let (col, row) = self.pointer_to_cell(x, y);
                        // Ctrl+Click opens OSC 8 hyperlinks (bypassing selection and mouse reporting).
                        // Shift+drag always forces local text selection, even inside mouse-reporting TUIs.
                        // Otherwise, when guest mouse reporting is active, forward clicks without starting
                        // a local selection so button release is never swallowed.
                        if self.modifiers.ctrl && !self.modifiers.shift && !self.modifiers.alt {
                            self.actions.push(UiAction::TermOpenHyperlink { row, col });
                        } else if self.modifiers.shift {
                            self.term_selecting = true;
                            self.actions.push(UiAction::TermSelectStart { row, col });
                        } else if self.term_mouse_reporting {
                            if was_focused {
                                self.term_mouse_button = Some(0);
                                self.actions.push(UiAction::TermMouseButton {
                                    button_code: 0,
                                    pressed: true,
                                    col,
                                    row,
                                    modifiers: self.modifiers,
                                });
                            }
                        } else {
                            self.term_selecting = true;
                            self.actions.push(UiAction::TermSelectStart { row, col });
                        }
                    }
                    self.dirty = true;
                }
            }
            HitTarget::ActionDiff => self.open_diff_review(),
            HitTarget::NoticeRevive => {
                if let Some((host, sid)) = self
                    .active_session()
                    .filter(|s| !s.status.is_alive())
                    .map(|s| (s.effective_host().to_owned(), s.id.clone()))
                {
                    self.actions.push(UiAction::Rpc(Request::ReviveSession {
                        host_id: Self::host_id_opt(&host),
                        session_id: sid,
                    }));
                }
            }
            HitTarget::ActionKillOrRevive => {
                if let Some((host, sid, alive)) = self
                    .active_session()
                    .map(|s| (s.effective_host().to_owned(), s.id.clone(), s.status.is_alive()))
                {
                    let host_id = Self::host_id_opt(&host);
                    if alive {
                        self.actions.push(UiAction::Rpc(Request::KillSession {
                            host_id,
                            session_id: sid,
                        }));
                    } else {
                        self.actions.push(UiAction::Rpc(Request::ReviveSession {
                            host_id,
                            session_id: sid,
                        }));
                    }
                }
            }
            HitTarget::NoticeRestart => {
                if let Some(s) = self.active_session().cloned() {
                    self.request_restart_session(&s);
                }
            }
            HitTarget::NoticeDelete => {
                if let Some((host, sid, sname)) = self
                    .active_session()
                    .map(|s| (s.effective_host().to_owned(), s.id.clone(), s.name.clone()))
                {
                    self.open_confirm_delete_session(Self::host_id_opt(&host), sid, sname);
                }
            }
            HitTarget::ModalBackdrop | HitTarget::ModalCancel | HitTarget::ModalCloseBtn => {
                if let Overlay::DiffReview(dv) = &mut self.overlay
                    && !dv.comments.is_empty()
                    && !dv.confirm_discard
                {
                    dv.confirm_discard = true;
                    self.dirty = true;
                    return;
                }
                if let Overlay::CommandBar { prev_focus, .. } = self.overlay {
                    self.save_cmdbar_history();
                    self.focus = prev_focus;
                }
                self.close_overlay();
            }
            HitTarget::ModalSubmit => self.submit_overlay(),
            HitTarget::ModalField(f) => {
                let modal_host = match &self.overlay {
                    Overlay::NewSession { host_id, .. } => host_id.clone(),
                    _ => LOCAL_HOST_ID.to_owned(),
                };
                let host_groups: Vec<(String, String)> = self
                    .groups_for_host(&modal_host)
                    .into_iter()
                    .map(|g| {
                        let d = if g.directory.is_empty() {
                            String::new()
                        } else {
                            self.status.shorten_path_for_host(&modal_host, &g.directory)
                        };
                        (g.id.clone(), d)
                    })
                    .collect();
                let group_count = host_groups.len() + 1;
                let saved_count = self.status.saved_prompts.len() + 1;
                match &mut self.overlay {
                    Overlay::NewSession {
                        field,
                        group_idx,
                        directory,
                        dir_edited,
                        worktree,
                        saved_idx,
                        ..
                    } => {
                        *field = f;
                        if f == 3 {
                            *group_idx = (*group_idx + 1) % group_count;
                            if !*dir_edited
                                && *group_idx > 0
                                && let Some((_, gdir)) = host_groups.get(*group_idx - 1)
                                && !gdir.is_empty()
                            {
                                directory.set(gdir.clone());
                            }
                        } else if f == 4 {
                            *worktree = !*worktree;
                        } else if f == 5 {
                            *saved_idx = (*saved_idx + 1) % saved_count;
                        }
                    }
                    Overlay::NewGroup { field, .. } => *field = f,
                    _ => {}
                }
                self.dirty = true;
            }
            HitTarget::ModalHost(idx) => {
                if let Some(h) = self.status.hosts.get(idx).cloned() {
                    let target_host = h.id.clone();
                    let installed = self.installed_tool_indices_for(&target_host);
                    let tools = self.tools_for_host(&target_host);
                    let default_tool = if !h.default_tool.is_empty() {
                        h.default_tool.as_str()
                    } else {
                        self.status.default_tool.as_str()
                    };
                    let new_tool_idx = tools
                        .iter()
                        .position(|t| t.installed && t.id == default_tool)
                        .or_else(|| installed.first().copied())
                        .unwrap_or(0);
                    let new_default_dir = if is_local_host(&target_host) {
                        shorten_home(home_dir_str())
                    } else {
                        "~".to_owned()
                    };
                    match &mut self.overlay {
                        Overlay::NewSession {
                            host_id,
                            tool_idx,
                            group_idx,
                            directory,
                            dir_edited,
                            ..
                        } => {
                            *host_id = target_host;
                            *tool_idx = new_tool_idx;
                            *group_idx = 0;
                            if !*dir_edited {
                                directory.set(new_default_dir);
                            }
                        }
                        Overlay::NewGroup {
                            host_id, directory, ..
                        } => {
                            *host_id = target_host;
                            if directory.as_str().trim().is_empty() {
                                directory.set(new_default_dir);
                            }
                        }
                        _ => {}
                    }
                    self.dirty = true;
                }
            }
            HitTarget::ModalTool(idx) => {
                if let Overlay::NewSession { tool_idx, .. } = &mut self.overlay {
                    *tool_idx = idx;
                    self.dirty = true;
                }
            }
            HitTarget::MediaEntryRow(idx) => {
                if let Overlay::Media(gv) = &mut self.overlay
                    && gv.select_entry_by_click(idx)
                {
                    self.sync_gallery_media();
                    self.dirty = true;
                }
            }
            HitTarget::MediaVersionThumb(idx) => {
                if let Overlay::Media(gv) = &mut self.overlay
                    && gv.select_version_by_click(idx)
                {
                    self.sync_gallery_media();
                    self.dirty = true;
                }
            }
            HitTarget::DiffFileRow(fidx) => {
                if let Overlay::DiffReview(dv) = &mut self.overlay {
                    dv.file_idx = fidx;
                    dv.line_idx = 0;
                    dv.scroll_lines = 0;
                    dv.h_scroll = 0;
                    dv.composing = None;
                    self.dirty = true;
                }
            }
            HitTarget::DiffLineRow(lidx) => {
                if let Overlay::DiffReview(dv) = &mut self.overlay {
                    dv.line_idx = lidx;
                    let is_hunk = dv
                        .diff
                        .as_ref()
                        .and_then(|d| d.files.get(dv.file_idx))
                        .and_then(|f| f.lines.get(lidx))
                        .is_some_and(|l| l.kind == DiffLineKind::Hunk);
                    if !is_hunk {
                        dv.composing = Some(DiffCommentCompose {
                            line_idx: lidx,
                            editing_comment_idx: None,
                            input: TextInputState::default(),
                        });
                    }
                    self.dirty = true;
                }
            }
            HitTarget::DiffCommentEdit(ci) => {
                if let Overlay::DiffReview(dv) = &mut self.overlay
                    && let Some(c) = dv.comments.get(ci).cloned()
                {
                    dv.line_idx = c.line_idx;
                    dv.composing = Some(DiffCommentCompose {
                        line_idx: c.line_idx,
                        editing_comment_idx: Some(ci),
                        input: TextInputState::new(c.body),
                    });
                    self.dirty = true;
                }
            }
            HitTarget::DiffCommentDelete(ci) => {
                if let Overlay::DiffReview(dv) = &mut self.overlay
                    && ci < dv.comments.len()
                {
                    dv.comments.remove(ci);
                    if let Some(comp) = dv.composing.as_mut()
                        && let Some(edit_idx) = comp.editing_comment_idx
                    {
                        if edit_idx == ci {
                            dv.composing = None;
                        } else if edit_idx > ci {
                            comp.editing_comment_idx = Some(edit_idx - 1);
                        }
                    }
                    self.dirty = true;
                }
            }
            HitTarget::DiffConfirmDiscard => self.close_overlay(),
            HitTarget::DiffCancelDiscard => {
                if let Overlay::DiffReview(dv) = &mut self.overlay {
                    dv.confirm_discard = false;
                    self.dirty = true;
                }
            }
            HitTarget::DiffRefresh => {
                if let Overlay::DiffReview(dv) = &mut self.overlay {
                    dv.loading = true;
                    let sid = dv.session_id.clone();
                    let host_id = Self::host_id_opt(&dv.host_id);
                    self.actions.push(UiAction::Rpc(Request::GetDiff {
                        host_id,
                        session_id: sid,
                    }));
                    self.dirty = true;
                }
            }
            HitTarget::DiffSendReview => self.send_diff_review_comments(),
            HitTarget::ImportFilter(f) => {
                if let Overlay::ImportSessions(iv) = &mut self.overlay {
                    iv.filter = f;
                    iv.cursor = 0;
                    iv.scroll = 0;
                    self.dirty = true;
                }
            }
            HitTarget::ImportHost(idx) => {
                if let Some(h) = self.status.hosts.get(idx).cloned()
                    && let Overlay::ImportSessions(iv) = &mut self.overlay
                    && !iv.host_id.eq_ignore_ascii_case(&h.id)
                {
                    iv.host_id = h.id.clone();
                    iv.loading = true;
                    iv.items.clear();
                    iv.selected.clear();
                    iv.cursor = 0;
                    iv.scroll = 0;
                    self.actions.push(UiAction::Rpc(Request::DiscoverExternal {
                        host_id: Self::host_id_opt(&h.id),
                        tool: None,
                        limit: 60,
                        exclude_imported: false,
                    }));
                    self.dirty = true;
                }
            }
            HitTarget::ImportRow(item_idx) => {
                if let Overlay::ImportSessions(iv) = &mut self.overlay {
                    let filtered = iv.filtered_indices();
                    if let Some(pos) = filtered.iter().position(|&i| i == item_idx) {
                        iv.cursor = pos;
                    }
                    if let Some(item) = iv.items.get(item_idx)
                        && !item.already_imported
                    {
                        if let Some(p) = iv.selected.iter().position(|id| id == &item.external_id) {
                            iv.selected.remove(p);
                        } else {
                            iv.selected.push(item.external_id.clone());
                        }
                    }
                    self.dirty = true;
                }
            }
            HitTarget::ImportSubmit(launch) => self.submit_import_modal(launch),
            HitTarget::ImportRefresh => {
                if let Overlay::ImportSessions(iv) = &mut self.overlay {
                    iv.loading = true;
                    let host_id = Self::host_id_opt(&iv.host_id);
                    self.actions.push(UiAction::Rpc(Request::DiscoverExternal {
                        host_id,
                        tool: None,
                        limit: 60,
                        exclude_imported: false,
                    }));
                    self.dirty = true;
                }
            }
            HitTarget::CmdBarOpen => {
                if !matches!(self.overlay, Overlay::CommandBar { .. }) {
                    self.open_command_bar(CmdMode::Ex, "");
                }
            }
            HitTarget::CmdBarRow(idx) => {
                if let Overlay::CommandBar { mode, prev_focus } = self.overlay {
                    if let Some(cmd) = self.cmdbar.select_and_submit(idx) {
                        self.save_cmdbar_history();
                        self.close_overlay();
                        self.focus = prev_focus;
                        self.execute_command_bar(mode, &cmd);
                    }
                    self.dirty = true;
                }
            }
        }
    }

    pub fn handle_key(&mut self, keycode: u32, mods: Modifiers, text: Option<char>) {
        // 1. Overlays own keyboard input exclusively.
        if !matches!(self.overlay, Overlay::None) {
            self.handle_overlay_key(keycode, mods, text);
            return;
        }

        // 1b. Universal Vim host layer (`Ctrl+Shift+*`): zero conflict with embedded terminal apps!
        // Every single plain `Ctrl+<key>`, `Alt+<key>`, and `Esc` passes untouched to the agent/shell.
        if mods.ctrl && mods.shift && !mods.alt {
            match keycode {
                // Command mode (`Ctrl+Shift+:` / `Ctrl+Shift+P`) & Fuzzy jump (`Ctrl+Shift+/`)
                KEY_SEMICOLON | KEY_P => {
                    self.open_command_bar(CmdMode::Ex, "");
                    return;
                }
                KEY_SLASH => {
                    self.open_command_bar(CmdMode::Jump, "");
                    return;
                }
                // Spatial Vim navigation (`Ctrl+Shift+HJKL`) across rail <-> terminal & sessions
                KEY_H => {
                    if self.focus == FocusMode::Term {
                        if !self.show_rail {
                            self.show_rail = true;
                            self.recompute_layout_metrics();
                        }
                        self.focus = FocusMode::Nav;
                        self.dirty = true;
                    } else {
                        self.collapse_or_jump_group();
                    }
                    return;
                }
                KEY_L => {
                    if self.focus == FocusMode::Nav {
                        self.activate_selected();
                    }
                    return;
                }
                KEY_J => {
                    self.step_session_keeping_focus(1);
                    return;
                }
                KEY_K => {
                    self.step_session_keeping_focus(-1);
                    return;
                }
                // Host utilities (`Ctrl+Shift+D` diff review, `Ctrl+Shift+I` images,
                // `Ctrl+Shift+B` toggle rail)
                KEY_D => {
                    self.open_diff_review();
                    return;
                }
                KEY_I => {
                    self.open_media_gallery();
                    return;
                }
                KEY_B => {
                    self.show_rail = !self.show_rail;
                    self.recompute_layout_metrics();
                    self.dirty = true;
                    return;
                }
                _ => {}
            }
        }

        // 2. Embedded terminal focus mode: forward everything else straight to the PTY.
        if self.focus == FocusMode::Term {
            if mods.ctrl && mods.shift && keycode == KEY_C {
                self.actions.push(UiAction::TermCopy);
                return;
            }
            if mods.ctrl && mods.shift && keycode == KEY_V {
                if let Some(clip) = read_clipboard() {
                    self.actions.push(UiAction::TermPaste(clip));
                    self.dirty = true;
                }
                return;
            }
            if mods.shift && !mods.ctrl && keycode == KEY_PAGEUP {
                self.actions.push(UiAction::TermScroll(12));
                self.dirty = true;
                return;
            }
            if mods.shift && !mods.ctrl && keycode == KEY_PAGEDOWN {
                self.actions.push(UiAction::TermScroll(-12));
                self.dirty = true;
                return;
            }
            self.actions.push(UiAction::TermKey {
                keycode,
                modifiers: mods,
                text,
            });
            return;
        }

        // 3. Navigation mode (`[NAV]`): ranger-style mark-then-act + Ex command bar.
        if mods.ctrl {
            if keycode == KEY_B {
                self.show_rail = !self.show_rail;
                self.recompute_layout_metrics();
                self.dirty = true;
            } else if keycode == KEY_A && !mods.shift && !mods.alt {
                self.toggle_mark_all_visible();
            }
            return;
        }

        if keycode == KEY_SEMICOLON && mods.shift {
            self.open_command_bar(CmdMode::Ex, "");
            return;
        }
        if keycode == KEY_SLASH && !mods.shift {
            self.open_command_bar(CmdMode::Jump, "");
            return;
        }
        if keycode == KEY_DOT && mods.shift {
            self.open_command_bar(CmdMode::Prompt, "");
            return;
        }

        if !mods.shift && !mods.alt
            && let Some(n) = digit_key_index(keycode)
        {
            self.jump_to_nth_session(n);
            return;
        }

        match keycode {
            KEY_ESC => {
                self.clear_marks();
            }
            KEY_Q => {
                if self
                    .auto_detached_at
                    .is_some_and(|t| t.elapsed() < Duration::from_millis(AUTO_DETACH_Q_GUARD_MS))
                {
                    self.auto_detached_at = None;
                    self.notify("INFO", "Session exited — press q again to close window");
                } else {
                    self.quit = true;
                }
            }
            KEY_J | KEY_DOWN => self.move_selection(1),
            KEY_K | KEY_UP => self.move_selection(-1),
            KEY_HOME => self.jump_selection(0),
            KEY_END => self.jump_selection(self.rail_items.len().saturating_sub(1)),
            KEY_G if mods.shift => self.jump_selection(self.rail_items.len().saturating_sub(1)),
            KEY_PAGEUP => self.move_selection(-8),
            KEY_PAGEDOWN => self.move_selection(8),
            KEY_TAB => self.jump_next_attention_or_focus(),
            KEY_H | KEY_LEFT => self.collapse_or_jump_group(),
            KEY_I if mods.shift => self.open_import_modal(),
            KEY_L | KEY_RIGHT | KEY_ENTER | KEY_KPENTER | KEY_I => self.activate_selected(),
            KEY_SPACE => self.toggle_mark_selected_and_step(),
            KEY_N => self.open_new_session_modal(None),
            KEY_G => self.open_new_group_modal(),
            KEY_O if !mods.shift && !mods.alt => self.toggle_sort_mode(),
            KEY_A if mods.shift => self.request_ai_rename(None, false, false, true),
            KEY_T if mods.shift => self.spawn_quick_shell(),
            KEY_T => self.cycle_theme(),
            KEY_SLASH if mods.shift => {
                self.overlay = Overlay::Help { scroll_y: 0.0 };
                self.hovered = None;
                self.dirty = true;
            }
            _ => {}
        }
    }

    fn open_diff_review(&mut self) {
        let Some((host, sid, sname)) = self
            .active_session()
            .map(|s| (s.effective_host().to_owned(), s.id.clone(), s.name.clone()))
        else {
            self.notify("DIFF", "select a session first");
            return;
        };
        self.open_diff_review_for(host, sid, sname);
    }

    fn open_diff_review_for(&mut self, host: String, sid: String, sname: String) {
        let host_opt = Self::host_id_opt(&host);
        self.overlay = Overlay::DiffReview(Box::new(DiffViewState {
            host_id: host,
            session_id: sid.clone(),
            session_name: sname,
            loading: true,
            diff: None,
            file_idx: 0,
            file_scroll: 0,
            file_pane_rect: [0.0; 4],
            line_idx: 0,
            scroll_lines: 0,
            h_scroll: 0,
            diff_visible_rows: 24,
            comments: Vec::new(),
            composing: None,
            confirm_discard: false,
        }));
        self.hovered = None;
        self.actions.push(UiAction::Rpc(Request::GetDiff {
            host_id: host_opt,
            session_id: sid,
        }));
        self.dirty = true;
    }

    fn send_diff_review_comments(&mut self) {
        let Overlay::DiffReview(dv) = &self.overlay else {
            return;
        };
        if dv.comments.is_empty() {
            self.notify("DIFF", "press c on a line to add comments first");
            return;
        }
        let branch = dv
            .diff
            .as_ref()
            .map(|d| d.branch.as_str())
            .unwrap_or("working tree");
        let mut prompt = format!("Please address these diff review comments ({branch}):\n");
        for (i, c) in dv.comments.iter().enumerate() {
            prompt.push_str(&format!(
                "\n{}. `{}:{}` — {}",
                i + 1,
                c.file_path,
                c.line_num,
                c.body
            ));
        }
        let host_opt = Self::host_id_opt(&dv.host_id);
        let sid = dv.session_id.clone();
        let count = dv.comments.len();
        self.close_overlay();
        self.actions.push(UiAction::Rpc(Request::SendPrompt {
            host_id: host_opt,
            session_id: sid,
            prompt,
        }));
        self.notify(
            "REVIEW",
            format!("sent {} to agent", plural(count, "comment", "comments")),
        );
    }

    fn handle_diff_review_key(&mut self, keycode: u32, mods: Modifiers, text: Option<char>) {
        let Overlay::DiffReview(dv) = &mut self.overlay else {
            return;
        };

        // Discard-comments confirmation sub-mode.
        if dv.confirm_discard {
            if matches!(keycode, KEY_ENTER | KEY_KPENTER | KEY_Y) {
                self.close_overlay();
            } else if matches!(keycode, KEY_ESC | KEY_N) {
                dv.confirm_discard = false;
                self.dirty = true;
            }
            return;
        }

        // Comment composer sub-mode.
        if let Some(comp) = dv.composing.as_mut() {
            let line_idx = comp.line_idx;
            let editing_idx = comp.editing_comment_idx;
            if keycode == KEY_ESC {
                dv.composing = None;
                self.dirty = true;
                return;
            }
            if matches!(keycode, KEY_ENTER | KEY_KPENTER) {
                let body = comp.input.as_str().trim().to_owned();
                if let Some(edit_i) = editing_idx {
                    if body.is_empty() {
                        if edit_i < dv.comments.len() {
                            dv.comments.remove(edit_i);
                        }
                    } else if let Some(existing) = dv.comments.get_mut(edit_i) {
                        existing.body = body;
                    }
                } else if !body.is_empty()
                    && let Some(file) = dv.diff.as_ref().and_then(|d| d.files.get(dv.file_idx))
                    && let Some(line) = file.lines.get(line_idx)
                    && line.kind != DiffLineKind::Hunk
                {
                    let line_num = line.new_line.or(line.old_line).unwrap_or(1);
                    dv.comments.push(ReviewComment {
                        file_path: file.path.clone(),
                        line_idx,
                        line_num,
                        body,
                    });
                }
                dv.composing = None;
                self.dirty = true;
                return;
            }
            if comp
                .input
                .handle_key(keycode, mods, text, read_clipboard)
                != TextInputOutcome::Ignored
            {
                self.dirty = true;
            }
            return;
        }

        // Diff browser keybindings.
        let file_count = dv.diff.as_ref().map_or(0, |d| d.files.len());
        let line_count = dv
            .diff
            .as_ref()
            .and_then(|d| d.files.get(dv.file_idx))
            .map_or(0, |f| f.lines.len());
        let vis_rows = dv.diff_visible_rows.max(1);

        match keycode {
            KEY_ESC | KEY_Q => {
                if !dv.comments.is_empty() {
                    dv.confirm_discard = true;
                    self.dirty = true;
                } else {
                    self.close_overlay();
                }
            }
            KEY_J | KEY_DOWN if line_count > 0 => {
                dv.line_idx = (dv.line_idx + 1).min(line_count - 1);
                if dv.line_idx >= dv.scroll_lines + vis_rows {
                    dv.scroll_lines = dv.line_idx + 1 - vis_rows;
                }
                self.dirty = true;
            }
            KEY_K | KEY_UP if line_count > 0 => {
                dv.line_idx = dv.line_idx.saturating_sub(1);
                if dv.line_idx < dv.scroll_lines {
                    dv.scroll_lines = dv.line_idx;
                }
                self.dirty = true;
            }
            KEY_L | KEY_RIGHT => {
                dv.h_scroll = dv.h_scroll.saturating_add(8);
                self.dirty = true;
            }
            KEY_H | KEY_LEFT => {
                dv.h_scroll = dv.h_scroll.saturating_sub(8);
                self.dirty = true;
            }
            KEY_0 | KEY_HOME => {
                dv.h_scroll = 0;
                self.dirty = true;
            }
            KEY_PAGEDOWN if line_count > 0 => {
                let page = (vis_rows * 2 / 3).max(4);
                dv.line_idx = (dv.line_idx + page).min(line_count - 1);
                if dv.line_idx >= dv.scroll_lines + vis_rows {
                    dv.scroll_lines = dv.line_idx + 1 - vis_rows;
                }
                self.dirty = true;
            }
            KEY_PAGEUP if line_count > 0 => {
                let page = (vis_rows * 2 / 3).max(4);
                dv.line_idx = dv.line_idx.saturating_sub(page);
                if dv.line_idx < dv.scroll_lines {
                    dv.scroll_lines = dv.line_idx;
                }
                self.dirty = true;
            }
            KEY_TAB | KEY_RIGHTBRACE if file_count > 0 => {
                dv.file_idx = if mods.shift {
                    (dv.file_idx + file_count - 1) % file_count
                } else {
                    (dv.file_idx + 1) % file_count
                };
                dv.line_idx = 0;
                dv.scroll_lines = 0;
                dv.h_scroll = 0;
                self.dirty = true;
            }
            KEY_LEFTBRACE if file_count > 0 => {
                dv.file_idx = (dv.file_idx + file_count - 1) % file_count;
                dv.line_idx = 0;
                dv.scroll_lines = 0;
                dv.h_scroll = 0;
                self.dirty = true;
            }
            KEY_C if mods.shift => {
                self.send_diff_review_comments();
            }
            KEY_C if line_count > 0 => {
                let is_hunk = dv
                    .diff
                    .as_ref()
                    .and_then(|d| d.files.get(dv.file_idx))
                    .and_then(|f| f.lines.get(dv.line_idx))
                    .is_some_and(|l| l.kind == DiffLineKind::Hunk);
                if is_hunk {
                    self.notify("DIFF", "select a code line (not @@ hunk header) to comment");
                } else {
                    dv.composing = Some(DiffCommentCompose {
                        line_idx: dv.line_idx,
                        editing_comment_idx: None,
                        input: TextInputState::default(),
                    });
                    self.dirty = true;
                }
            }
            KEY_E if line_count > 0 => {
                if let Some(fpath) = dv
                    .diff
                    .as_ref()
                    .and_then(|d| d.files.get(dv.file_idx))
                    .map(|f| f.path.as_str())
                    && let Some(ci) = dv
                        .comments
                        .iter()
                        .position(|c| c.file_path == fpath && c.line_idx == dv.line_idx)
                {
                    let body = dv.comments[ci].body.clone();
                    dv.composing = Some(DiffCommentCompose {
                        line_idx: dv.line_idx,
                        editing_comment_idx: Some(ci),
                        input: TextInputState::new(body),
                    });
                    self.dirty = true;
                }
            }
            KEY_D | KEY_X if line_count > 0 => {
                if let Some(fpath) = dv
                    .diff
                    .as_ref()
                    .and_then(|d| d.files.get(dv.file_idx))
                    .map(|f| f.path.as_str())
                    && let Some(ci) = dv
                        .comments
                        .iter()
                        .rposition(|c| c.file_path == fpath && c.line_idx == dv.line_idx)
                {
                    dv.comments.remove(ci);
                    self.dirty = true;
                }
            }
            KEY_R => {
                dv.loading = true;
                let sid = dv.session_id.clone();
                let host_id = Self::host_id_opt(&dv.host_id);
                self.actions.push(UiAction::Rpc(Request::GetDiff {
                    host_id,
                    session_id: sid,
                }));
                self.dirty = true;
            }
            _ => {}
        }
    }

    fn open_media_gallery(&mut self) {
        let Some((host, sid, sname, dir, rev)) = self.active_session().map(|s| {
            (
                s.effective_host().to_owned(),
                s.id.clone(),
                s.name.clone(),
                s.directory.clone(),
                s.media_revision,
            )
        }) else {
            self.notify("IMAGES", "select a session first");
            return;
        };
        self.open_media_gallery_for(host, sid, sname, dir, rev);
    }

    fn open_media_gallery_for(
        &mut self,
        host: String,
        sid: String,
        sname: String,
        dir: String,
        revision: u64,
    ) {
        // Give images that failed to fetch last time another chance.
        self.media_files
            .retain(|_, f| !matches!(f, MediaFile::Failed(_)));
        let host_opt = Self::host_id_opt(&host);
        self.overlay = Overlay::Media(Box::new(GalleryView::new(
            host,
            sid.clone(),
            sname,
            dir,
            revision,
        )));
        self.hovered = None;
        self.actions.push(UiAction::Rpc(Request::ListMedia {
            host_id: host_opt,
            session_id: sid,
        }));
        self.dirty = true;
    }

    /// Refetches the open images view's list when its session gained an image.
    fn check_gallery_revision(&mut self) {
        let Overlay::Media(gv) = &mut self.overlay else {
            return;
        };
        let Some(rev) = self
            .status
            .sessions
            .iter()
            .find(|s| s.id == gv.session_id && s.effective_host().eq_ignore_ascii_case(&gv.host_id))
            .map(|s| s.media_revision)
        else {
            return;
        };
        if rev != gv.seen_revision {
            gv.seen_revision = rev;
            self.actions.push(UiAction::Rpc(Request::ListMedia {
                host_id: Self::host_id_opt(&gv.host_id),
                session_id: gv.session_id.clone(),
            }));
        }
    }

    /// Queues fetches for what the images view shows (stage first, then the version strip)
    /// and sends the stage request once every shown image is fetched.
    fn sync_gallery_media(&mut self) {
        let Overlay::Media(gv) = &mut self.overlay else {
            return;
        };
        let host_opt = Self::host_id_opt(&gv.host_id);
        let shown: Vec<String> = gv.shown_items().iter().map(|i| i.id.clone()).collect();
        let mut wanted: Vec<(String, String)> = gv
            .shown_items()
            .iter()
            .map(|i| (i.id.clone(), i.mime.clone()))
            .collect();
        if let Some(entry) = gv.selected_entry() {
            for v in entry.versions.iter().rev() {
                if !wanted.iter().any(|(id, _)| *id == v.id) {
                    wanted.push((v.id.clone(), v.mime.clone()));
                }
            }
        }
        for (id, mime) in wanted {
            if !self.media_files.contains_key(&id) {
                self.media_files.insert(id.clone(), MediaFile::Pending);
                self.actions.push(UiAction::MediaFetch(FetchJob {
                    host_id: host_opt.clone(),
                    session_id: gv.session_id.clone(),
                    id,
                    mime,
                }));
            }
        }

        if shown != gv.stage_ids {
            gv.stage_ids = shown;
            gv.stage_uvs = None;
            gv.stage_error = None;
            gv.stage_requested = false;
        }
        if gv.stage_requested || gv.stage_ids.is_empty() {
            return;
        }
        let mut paths = Vec::with_capacity(gv.stage_ids.len());
        for id in &gv.stage_ids {
            match self.media_files.get(id) {
                Some(MediaFile::Ready(p)) => paths.push(p.clone()),
                Some(MediaFile::Failed(msg)) => {
                    gv.stage_error = Some(msg.clone());
                    gv.stage_requested = true;
                    return;
                }
                Some(MediaFile::Pending) | None => return,
            }
        }
        gv.stage_token += 1;
        gv.stage_requested = true;
        self.actions.push(UiAction::MediaStage {
            token: gv.stage_token,
            paths,
        });
    }

    pub fn on_media_fetched(&mut self, id: String, path: PathBuf) {
        self.media_files.insert(id, MediaFile::Ready(path));
        self.sync_gallery_media();
        self.dirty = true;
    }

    pub fn on_media_fetch_failed(&mut self, id: String, message: String) {
        self.media_files.insert(id, MediaFile::Failed(message));
        self.sync_gallery_media();
        self.dirty = true;
    }

    /// Fetched files deleted to stay within the cache budget; refetched when next needed.
    pub fn on_media_evicted(&mut self, ids: Vec<String>) {
        for id in ids {
            if matches!(self.media_files.get(&id), Some(MediaFile::Ready(_))) {
                self.media_files.remove(&id);
            }
        }
    }

    pub fn on_gallery_stage_ready(&mut self, token: u64, uvs: Vec<[f32; 4]>) {
        if let Overlay::Media(gv) = &mut self.overlay
            && gv.stage_token == token
        {
            gv.stage_uvs = Some(uvs);
            self.dirty = true;
        }
    }

    pub fn on_gallery_stage_failed(&mut self, token: u64, message: String) {
        if let Overlay::Media(gv) = &mut self.overlay
            && gv.stage_token == token
        {
            gv.stage_error = Some(message);
            self.dirty = true;
        }
    }

    /// True while the images view waits on a stage upload for `token`.
    pub fn gallery_wants_stage(&self, token: u64) -> bool {
        matches!(&self.overlay, Overlay::Media(gv) if gv.stage_token == token)
    }

    /// Looks up (and bumps in the LRU) the version-strip thumbnails of the images view,
    /// queueing decodes for fetched ones not in the atlas yet. Call before drawing.
    pub fn prepare_media_tiles(&mut self, thumbs: &mut ThumbAtlas) {
        self.media_tiles.clear();
        let Overlay::Media(gv) = &self.overlay else {
            return;
        };
        let Some(entry) = gv.selected_entry() else {
            return;
        };
        for v in &entry.versions {
            if let Some(tile) = thumbs.get_tile(&v.id, self.frame) {
                self.media_tiles.insert(v.id.clone(), tile);
            } else if let Some(MediaFile::Ready(path)) = self.media_files.get(&v.id)
                && thumbs.needs_decode(&v.id)
            {
                thumbs.submit_path(v.id.clone(), path.clone());
            }
        }
    }

    fn handle_media_key(&mut self, keycode: u32, mods: Modifiers) {
        let Overlay::Media(gv) = &mut self.overlay else {
            return;
        };
        match gv.handle_key(keycode, mods) {
            GalleryKeyAction::Ignored => {}
            GalleryKeyAction::SelectionChanged => {
                self.sync_gallery_media();
                self.dirty = true;
            }
            GalleryKeyAction::Close => self.close_overlay(),
            GalleryKeyAction::CopyPath => self.copy_media_path(),
            GalleryKeyAction::Open => self.open_media_file(),
            GalleryKeyAction::Notice(msg) => self.notify("IMAGES", msg),
        }
    }

    fn copy_media_path(&mut self) {
        let Overlay::Media(gv) = &self.overlay else {
            return;
        };
        let Some(item) = gv.selected_item() else {
            return;
        };
        let path = if !item.path.is_empty() {
            item.path.clone()
        } else if let Some(MediaFile::Ready(p)) = self.media_files.get(&item.id) {
            p.display().to_string()
        } else {
            self.notify("IMAGES", "this screenshot isn't fetched yet");
            return;
        };
        self.actions.push(UiAction::CopyText(path.clone()));
        self.notify("COPY", path);
    }

    fn open_media_file(&mut self) {
        let Overlay::Media(gv) = &self.overlay else {
            return;
        };
        let Some(item) = gv.selected_item() else {
            return;
        };
        match self.media_files.get(&item.id).cloned() {
            Some(MediaFile::Ready(p)) => {
                self.notify("OPEN", p.display().to_string());
                self.actions.push(UiAction::OpenPath(p));
            }
            Some(MediaFile::Failed(msg)) => self.notify_error("IMAGES", msg),
            Some(MediaFile::Pending) | None => self.notify("IMAGES", "still fetching this image"),
        }
    }

    fn open_import_modal(&mut self) {
        let host_id = self.default_target_host();
        let host_opt = Self::host_id_opt(&host_id);
        self.overlay = Overlay::ImportSessions(Box::new(ImportViewState {
            host_id,
            loading: true,
            items: Vec::new(),
            selected: Vec::new(),
            filter: ImportToolFilter::All,
            query: TextInputState::default(),
            cursor: 0,
            scroll: 0,
            visible_rows: 10,
        }));
        self.hovered = None;
        self.actions.push(UiAction::Rpc(Request::DiscoverExternal {
            host_id: host_opt,
            tool: None,
            limit: 60,
            exclude_imported: false,
        }));
        self.dirty = true;
    }

    fn submit_import_modal(&mut self, launch: bool) {
        let Overlay::ImportSessions(iv) = &self.overlay else {
            return;
        };
        let host_opt = Self::host_id_opt(&iv.host_id);
        let filtered = iv.filtered_indices();
        let mut to_import: Vec<ImportSessionItem> = Vec::new();
        if !iv.selected.is_empty() {
            for item in &iv.items {
                if !item.already_imported
                    && iv.selected.iter().any(|id| id == &item.external_id)
                {
                    to_import.push(ImportSessionItem {
                        tool: item.tool.clone(),
                        external_id: item.external_id.clone(),
                        name: item.title.clone(),
                        directory: item.directory.clone(),
                        updated_at: item.updated_at,
                    });
                }
            }
        } else if let Some(&idx) = filtered.get(iv.cursor)
            && let Some(item) = iv.items.get(idx)
            && !item.already_imported
        {
            to_import.push(ImportSessionItem {
                tool: item.tool.clone(),
                external_id: item.external_id.clone(),
                name: item.title.clone(),
                directory: item.directory.clone(),
                updated_at: item.updated_at,
            });
        }

        if to_import.is_empty() {
            self.notify("IMPORT", "select at least one unimported session");
            return;
        }

        self.close_overlay();
        self.actions.push(UiAction::Rpc(Request::ImportSessions {
            host_id: host_opt,
            items: to_import,
            group_id: None,
            launch,
        }));
    }

    fn handle_import_key(&mut self, keycode: u32, mods: Modifiers, text: Option<char>) {
        if keycode == KEY_ESC {
            self.close_overlay();
            return;
        }

        if matches!(keycode, KEY_ENTER | KEY_KPENTER) {
            let launch = if let Overlay::ImportSessions(iv) = &self.overlay {
                if iv.selected.is_empty() {
                    !mods.shift
                } else {
                    mods.ctrl
                }
            } else {
                false
            };
            self.submit_import_modal(launch);
            return;
        }

        let Overlay::ImportSessions(iv) = &mut self.overlay else {
            return;
        };

        let filtered = iv.filtered_indices();
        let total = filtered.len();
        let vis_rows = iv.visible_rows.max(1);

        if mods.ctrl && !mods.alt {
            match keycode {
                KEY_SPACE => {
                    if let Some(&idx) = filtered.get(iv.cursor)
                        && let Some(item) = iv.items.get(idx)
                        && !item.already_imported
                    {
                        if let Some(p) = iv.selected.iter().position(|id| id == &item.external_id) {
                            iv.selected.remove(p);
                        } else {
                            iv.selected.push(item.external_id.clone());
                        }
                        self.dirty = true;
                    }
                    return;
                }
                KEY_A => {
                    let unimported_ids: Vec<String> = filtered
                        .iter()
                        .filter_map(|&idx| iv.items.get(idx))
                        .filter(|it| !it.already_imported)
                        .map(|it| it.external_id.clone())
                        .collect();
                    let all_selected = !unimported_ids.is_empty()
                        && unimported_ids
                            .iter()
                            .all(|id| iv.selected.iter().any(|s| s == id));
                    if all_selected {
                        iv.selected.retain(|s| !unimported_ids.contains(s));
                    } else {
                        for id in unimported_ids {
                            if !iv.selected.contains(&id) {
                                iv.selected.push(id);
                            }
                        }
                    }
                    self.dirty = true;
                    return;
                }
                KEY_R => {
                    iv.loading = true;
                    let host_id = Self::host_id_opt(&iv.host_id);
                    self.actions.push(UiAction::Rpc(Request::DiscoverExternal {
                        host_id,
                        tool: None,
                        limit: 60,
                        exclude_imported: false,
                    }));
                    self.dirty = true;
                    return;
                }
                _ => {
                    // Delegate Ctrl+U / Ctrl+W / Ctrl+E / Ctrl+V to TextInputState.
                    let outcome = iv.query.handle_key(keycode, mods, text, read_clipboard);
                    if outcome == TextInputOutcome::Edited {
                        iv.cursor = 0;
                        iv.scroll = 0;
                        self.dirty = true;
                    } else if outcome == TextInputOutcome::CursorMoved {
                        self.dirty = true;
                    }
                    return;
                }
            }
        }

        match keycode {
            KEY_TAB => {
                iv.filter = iv.filter.next();
                iv.cursor = 0;
                iv.scroll = 0;
                self.dirty = true;
            }
            KEY_DOWN => {
                if total > 0 {
                    iv.cursor = (iv.cursor + 1).min(total - 1);
                    if iv.cursor >= iv.scroll + vis_rows {
                        iv.scroll = iv.cursor + 1 - vis_rows;
                    }
                    self.dirty = true;
                }
            }
            KEY_UP => {
                if total > 0 {
                    iv.cursor = iv.cursor.saturating_sub(1);
                    if iv.cursor < iv.scroll {
                        iv.scroll = iv.cursor;
                    }
                    self.dirty = true;
                }
            }
            KEY_PAGEDOWN => {
                if total > 0 {
                    let page = vis_rows.saturating_sub(1).max(1);
                    iv.cursor = (iv.cursor + page).min(total - 1);
                    if iv.cursor >= iv.scroll + vis_rows {
                        iv.scroll = iv.cursor + 1 - vis_rows;
                    }
                    self.dirty = true;
                }
            }
            KEY_PAGEUP => {
                if total > 0 {
                    let page = vis_rows.saturating_sub(1).max(1);
                    iv.cursor = iv.cursor.saturating_sub(page);
                    if iv.cursor < iv.scroll {
                        iv.scroll = iv.cursor;
                    }
                    self.dirty = true;
                }
            }
            _ => {
                // Space and all regular characters type into the search input!
                let outcome = iv.query.handle_key(keycode, mods, text, read_clipboard);
                if outcome == TextInputOutcome::Edited {
                    iv.cursor = 0;
                    iv.scroll = 0;
                    self.dirty = true;
                } else if outcome == TextInputOutcome::CursorMoved {
                    self.dirty = true;
                }
            }
        }
    }

    fn save_cmdbar_history(&mut self) {
        let Some(mode) = self.cmd_active_mode.take() else {
            return;
        };
        let hist = self.cmdbar.replace_history(Vec::new());
        match mode {
            CmdMode::Ex => self.cmd_history_ex = hist,
            CmdMode::Jump => self.cmd_history_jump = hist,
            CmdMode::Prompt => self.cmd_history_prompt = hist,
        }
    }

    fn load_cmdbar_history(&mut self, mode: CmdMode) {
        self.save_cmdbar_history();
        let next_hist = match mode {
            CmdMode::Ex => std::mem::take(&mut self.cmd_history_ex),
            CmdMode::Jump => std::mem::take(&mut self.cmd_history_jump),
            CmdMode::Prompt => std::mem::take(&mut self.cmd_history_prompt),
        };
        let _ = self.cmdbar.replace_history(next_hist);
        self.cmd_active_mode = Some(mode);
    }

    fn open_command_bar(&mut self, mode: CmdMode, initial: &str) {
        let marked = self.visible_marked_sessions();
        let marked_n = marked.len();
        if mode == CmdMode::Prompt {
            if marked_n > 0 {
                if !marked.iter().any(|s| s.status.is_alive()) {
                    self.notify("SEND", "no marked sessions are running");
                    return;
                }
            } else if self
                .active_session()
                .is_none_or(|s| !s.status.is_alive())
            {
                self.notify("SEND", "select a running session first");
                return;
            }
        }
        let prev_focus = self.focus;
        self.load_cmdbar_history(mode);
        let (label, placeholder) = match (mode, marked_n) {
            (CmdMode::Ex, n) if n > 0 => (
                format!("CMD · {n} marked"),
                format!("command on {n} marked…"),
            ),
            (CmdMode::Prompt, n) if n > 0 => (
                format!("SEND · {n} marked"),
                format!("send prompt to {n} marked (Tab for saved)…"),
            ),
            _ => (mode.label().to_owned(), mode.placeholder().to_owned()),
        };
        self.cmdbar
            .open(mode.prefix(), label, placeholder, initial);
        self.refresh_command_bar_suggestions(mode);
        self.overlay = Overlay::CommandBar { mode, prev_focus };
        self.hovered = None;
        self.dirty = true;
    }

    fn command_base_dir(&self) -> std::path::PathBuf {
        if let Some(s) = self.active_session()
            && !s.directory.is_empty()
            && std::path::Path::new(&s.directory).is_dir()
        {
            return std::path::PathBuf::from(&s.directory);
        }
        if let Some(g) = self.selected_group()
            && !g.directory.is_empty()
            && std::path::Path::new(&g.directory).is_dir()
        {
            return std::path::PathBuf::from(&g.directory);
        }
        std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from(home_dir_str()))
    }

    fn refresh_command_bar_suggestions(&mut self, mode: CmdMode) {
        let pal = self.theme.palette();
        let base_dir = self.command_base_dir();
        let default_host = self.default_target_host();

        // Trigger async remote directory completion when typing a remote path in `:spawn` / `:group`.
        if let Some((target_host, dir_prefix)) =
            detect_remote_dir_query(mode, &self.cmdbar.input, &default_host)
            && self.status.host_is_online(&target_host)
        {
            let parent_key = match dir_prefix.rfind('/') {
                Some(idx) => dir_prefix[..=idx].to_owned(),
                None => String::new(),
            };
            let cache_hit = self.remote_dir_cache.as_ref().is_some_and(|c| {
                c.host_id.eq_ignore_ascii_case(&target_host) && c.prefix == parent_key
            });
            let inflight_same = self.remote_dir_inflight.as_ref().is_some_and(|(h, p)| {
                h.eq_ignore_ascii_case(&target_host) && *p == parent_key
            });
            if !cache_hit && !inflight_same {
                let remote_base = self
                    .active_session()
                    .filter(|s| s.effective_host().eq_ignore_ascii_case(&target_host))
                    .map(|s| s.directory.clone());
                self.remote_dir_inflight = Some((target_host.clone(), parent_key.clone()));
                self.actions.push(UiAction::Rpc(Request::CompleteDir {
                    host_id: Some(target_host),
                    prefix: parent_key,
                    base_dir: remote_base,
                }));
            }
        }

        let sugs = build_suggestions_with_context(
            mode,
            &self.cmdbar.input,
            &self.status,
            &base_dir,
            &default_host,
            self.remote_dir_cache.as_ref(),
            &pal,
        );
        self.cmdbar.set_suggestions(sugs);
    }

    fn handle_command_bar_key(&mut self, keycode: u32, mods: Modifiers, text: Option<char>) {
        let Overlay::CommandBar { mode, prev_focus } = self.overlay else {
            return;
        };
        // Wire Ctrl+V / Ctrl+Shift+V Wayland clipboard paste into command bar at caret.
        if mods.ctrl && !mods.alt && keycode == KEY_V {
            if let Some(clip) = read_clipboard()
                && self.cmdbar.insert_text(&clip)
            {
                self.refresh_command_bar_suggestions(mode);
                self.dirty = true;
            }
            return;
        }
        match self.cmdbar.handle_key(keycode, mods, text) {
            CommandBarEvent::None => {}
            CommandBarEvent::Changed => {
                self.refresh_command_bar_suggestions(mode);
                self.dirty = true;
            }
            CommandBarEvent::SelectionChanged => {
                self.dirty = true;
            }
            CommandBarEvent::Cancel => {
                self.save_cmdbar_history();
                self.focus = prev_focus;
                self.close_overlay();
            }
            CommandBarEvent::Submit(cmd) => {
                self.save_cmdbar_history();
                self.focus = prev_focus;
                self.close_overlay();
                self.execute_command_bar(mode, &cmd);
            }
        }
    }

    fn execute_command_bar(&mut self, mode: CmdMode, raw: &str) {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return;
        }
        match mode {
            CmdMode::Jump => {
                if let Some(sid) = trimmed.strip_prefix("__session:") {
                    self.focus_session_by_key(sid, true);
                } else if let Some(gid) = trimmed.strip_prefix("__group:") {
                    if let Some(ridx) = self.rail_items.iter().position(|it| {
                        matches!(it, RailItem::GroupHeader { merged_idx }
                            if self.merged_groups.get(*merged_idx).is_some_and(|mg| {
                                mg.backing.iter().any(|(_, id)| id == gid)
                            }))
                    }) {
                        self.selected_idx = ridx;
                        self.focus = FocusMode::Nav;
                        self.ensure_selected_visible();
                    }
                } else {
                    self.focus_session_by_key(trimmed, true);
                }
            }
            CmdMode::Prompt => {
                self.send_prompt_to_context(trimmed.to_owned());
            }
            CmdMode::Ex => {
                let base_dir = self.command_base_dir();
                match parse_ex_command(trimmed, &base_dir) {
                ExAction::OpenNewSessionModal => self.open_new_session_modal(None),
                ExAction::Host(hact) => match hact {
                    HostExAction::Connect(target) => {
                        self.ensure_host_visible(&target);
                        self.actions
                            .push(UiAction::Rpc(Request::PeerConnect { target }));
                    }
                    HostExAction::Disconnect(target) | HostExAction::Quit(target) => {
                        self.actions
                            .push(UiAction::Rpc(Request::PeerDisconnect { target }));
                    }
                    HostExAction::Add { name, .. } => {
                        self.notify(
                            "Mesh",
                            format!("pair '{name}' from terminal with `velterm pair`"),
                        );
                    }
                    HostExAction::Remove(target) => {
                        self.actions
                            .push(UiAction::Rpc(Request::PeerUntrust { target }));
                    }
                    HostExAction::Auth(target) => {
                        self.notify(
                            "Mesh",
                            format!("approve '{target}' with `velterm peer approve {target}`"),
                        );
                    }
                    HostExAction::Solo(host_id) => {
                        self.solo_host_filter(&host_id);
                    }
                    HostExAction::ShowAll => {
                        self.show_all_hosts();
                    }
                },
                ExAction::Spawn {
                    host_id,
                    tool,
                    directory,
                    name,
                    worktree,
                    saved_prompt,
                } => {
                    let target_host = host_id.unwrap_or_else(|| self.default_target_host());
                    let is_remote = !is_local_host(&target_host);
                    let (dir, group_id) = if let Some(explicit_dir) = directory {
                        let matched_group = self
                            .status
                            .groups
                            .iter()
                            .find(|g| {
                                g.effective_host().eq_ignore_ascii_case(&target_host)
                                    && !g.directory.is_empty()
                                    && g.directory == explicit_dir
                            })
                            .map(|g| g.id.clone());
                        (Some(explicit_dir), matched_group)
                    } else if let Some(active) = self
                        .active_session()
                        .filter(|s| s.effective_host().eq_ignore_ascii_case(&target_host))
                    {
                        let g = (!active.group_id.is_empty()).then(|| active.group_id.clone());
                        (Some(active.directory.clone()), g)
                    } else if is_remote {
                        (None, None)
                    } else {
                        (Some(base_dir.to_string_lossy().into_owned()), None)
                    };
                    self.actions.push(UiAction::Rpc(Request::CreateSession {
                        host_id: Self::host_id_opt(&target_host),
                        name,
                        tool: Some(tool),
                        directory: dir,
                        group_id,
                        prompt: None,
                        saved_prompt,
                        worktree,
                    }));
                }
                ExAction::GoSession(target) => {
                    self.focus_session_by_key(&target, true);
                }
                ExAction::SendToSession { target, prompt } => {
                    if let Some((host, sid)) = self.resolve_session_ref(&target) {
                        self.actions.push(UiAction::Rpc(Request::SendPrompt {
                            host_id: Self::host_id_opt(&host),
                            session_id: sid,
                            prompt,
                        }));
                    } else {
                        self.notify("CMD", format!("session not found: {target}"));
                    }
                }
                ExAction::PromptActive(prompt) => {
                    self.send_prompt_to_context(prompt);
                }
                ExAction::OpenImport(filter) => {
                    self.open_import_modal();
                    if let Some(f) = filter
                        && let Overlay::ImportSessions(iv) = &mut self.overlay
                    {
                        iv.filter = match f.as_str() {
                            "claude" => ImportToolFilter::Claude,
                            "agy" => ImportToolFilter::Agy,
                            _ => ImportToolFilter::All,
                        };
                    }
                }
                ExAction::OpenImages => {
                    let marked = self.visible_marked_sessions();
                    if marked.len() > 1 {
                        self.notify("IMAGES", "the images view shows a single session");
                    } else if let Some(s) = marked.into_iter().next() {
                        self.open_media_gallery_for(
                            s.effective_host().to_owned(),
                            s.id,
                            s.name,
                            s.directory,
                            s.media_revision,
                        );
                    } else {
                        self.open_media_gallery();
                    }
                }
                ExAction::OpenDiff => {
                    let marked = self.visible_marked_sessions();
                    if marked.len() > 1 {
                        self.notify("DIFF", "diff review only applies to a single session");
                    } else if let Some(s) = marked.into_iter().next() {
                        self.open_diff_review_for(
                            s.effective_host().to_owned(),
                            s.id,
                            s.name,
                        );
                    } else {
                        self.open_diff_review();
                    }
                }
                ExAction::Kill(target) => {
                    if let Some(t) = target.as_deref() {
                        if let Some((host, sid)) = self.resolve_session_ref(t) {
                            self.actions.push(UiAction::Rpc(Request::KillSession {
                                host_id: Self::host_id_opt(&host),
                                session_id: sid,
                            }));
                        } else {
                            self.notify("CMD", format!("session not found: {t}"));
                        }
                    } else {
                        let marked = self.visible_marked_sessions();
                        if !marked.is_empty() {
                            let live: Vec<Session> = marked
                                .iter()
                                .filter(|s| s.status.is_alive())
                                .cloned()
                                .collect();
                            let skipped = marked.len().saturating_sub(live.len());
                            if live.is_empty() {
                                self.notify("KILL", "all marked sessions are already stopped");
                                return;
                            }
                            if marked.len() > 1 || skipped > 0 {
                                self.push_pending_batch(
                                    "KILL",
                                    "killed",
                                    live.len(),
                                    skipped,
                                    (skipped > 0).then_some("already stopped"),
                                    true,
                                );
                            }
                            for s in live {
                                self.actions.push(UiAction::Rpc(Request::KillSession {
                                    host_id: Self::host_id_opt(s.effective_host()),
                                    session_id: s.id,
                                }));
                            }
                            self.clear_marks();
                        } else if let Some((host, sid)) = self
                            .active_session()
                            .filter(|s| s.status.is_alive())
                            .map(|s| (s.effective_host().to_owned(), s.id.clone()))
                        {
                            self.actions.push(UiAction::Rpc(Request::KillSession {
                                host_id: Self::host_id_opt(&host),
                                session_id: sid,
                            }));
                        } else {
                            self.notify("CMD", "no running session to kill");
                        }
                    }
                }
                ExAction::Revive(target) => {
                    if let Some(t) = target.as_deref() {
                        if let Some((host, sid)) = self.resolve_session_ref(t) {
                            self.actions.push(UiAction::Rpc(Request::ReviveSession {
                                host_id: Self::host_id_opt(&host),
                                session_id: sid,
                            }));
                        } else {
                            self.notify("CMD", format!("session not found: {t}"));
                        }
                    } else {
                        let marked = self.visible_marked_sessions();
                        if !marked.is_empty() {
                            let dead: Vec<Session> = marked
                                .iter()
                                .filter(|s| !s.status.is_alive())
                                .cloned()
                                .collect();
                            let skipped = marked.len().saturating_sub(dead.len());
                            if dead.is_empty() {
                                self.notify("REVIVE", "all marked sessions are already running");
                                return;
                            }
                            if marked.len() > 1 || skipped > 0 {
                                self.push_pending_batch(
                                    "REVIVE",
                                    "revived",
                                    dead.len(),
                                    skipped,
                                    (skipped > 0).then_some("already running"),
                                    marked.len() > 1,
                                );
                            }
                            for s in dead {
                                self.actions.push(UiAction::Rpc(Request::ReviveSession {
                                    host_id: Self::host_id_opt(s.effective_host()),
                                    session_id: s.id,
                                }));
                            }
                            self.clear_marks();
                        } else if let Some((host, sid)) = self
                            .active_session()
                            .filter(|s| !s.status.is_alive())
                            .map(|s| (s.effective_host().to_owned(), s.id.clone()))
                        {
                            self.actions.push(UiAction::Rpc(Request::ReviveSession {
                                host_id: Self::host_id_opt(&host),
                                session_id: sid,
                            }));
                        } else {
                            self.notify("CMD", "no stopped session to revive");
                        }
                    }
                }
                ExAction::Restart(target) => {
                    if let Some(t) = target.as_deref() {
                        let resolved = self.resolve_session_ref(t).and_then(|(h, id)| {
                            self.status
                                .sessions
                                .iter()
                                .find(|s| s.id == id && s.effective_host().eq_ignore_ascii_case(&h))
                                .cloned()
                        });
                        if let Some(sess) = resolved {
                            self.request_restart_session(&sess);
                        } else {
                            self.notify("CMD", format!("session not found: {t}"));
                        }
                    } else {
                        let marked = self.visible_marked_sessions();
                        if !marked.is_empty() {
                            self.request_restart_sessions(&marked, true);
                        } else if let Some(sess) = self.active_session().cloned() {
                            self.request_restart_session(&sess);
                        } else {
                            self.notify("CMD", "no session selected");
                        }
                    }
                }
                ExAction::Rename(new_name) => {
                    let marked = self.visible_marked_sessions();
                    if marked.len() > 1 {
                        self.notify("CMD", "rename only applies to a single session");
                        return;
                    }
                    if let Some(s) = marked.into_iter().next() {
                        match new_name {
                            Some(name) => {
                                self.actions.push(UiAction::Rpc(Request::RenameSession {
                                    host_id: Self::host_id_opt(s.effective_host()),
                                    session_id: s.id,
                                    name,
                                }));
                                self.clear_marks();
                            }
                            None => {
                                self.open_rename_modal_for_session(&s);
                            }
                        }
                    } else if let Some(name) = new_name {
                        if self.focus == FocusMode::Nav
                            && let Some(RailItem::GroupHeader { merged_idx }) =
                                self.rail_items.get(self.selected_idx).copied()
                            && let Some(mg) = self.merged_groups.get(merged_idx).cloned()
                        {
                            for (host, gid) in mg.backing {
                                self.actions.push(UiAction::Rpc(Request::RenameGroup {
                                    host_id: Self::host_id_opt(&host),
                                    group_id: gid,
                                    name: name.clone(),
                                }));
                            }
                        } else if let Some((host, sid)) = self
                            .active_session()
                            .map(|s| (s.effective_host().to_owned(), s.id.clone()))
                        {
                            self.actions.push(UiAction::Rpc(Request::RenameSession {
                                host_id: Self::host_id_opt(&host),
                                session_id: sid,
                                name,
                            }));
                        } else {
                            self.notify("CMD", "no session or group selected");
                        }
                    } else {
                        self.open_rename_modal();
                    }
                }
                ExAction::MoveToGroup(grp) => {
                    let marked = self.visible_marked_sessions();
                    let targets: Vec<Session> = if !marked.is_empty() {
                        marked
                    } else if let Some(s) = self.active_session().cloned() {
                        vec![s]
                    } else {
                        self.notify("CMD", "no session selected");
                        return;
                    };
                    let used_marks = !self.visible_marked_sessions().is_empty();
                    let is_root = grp.eq_ignore_ascii_case("root");
                    let canonical_group_name = self
                        .merged_groups
                        .iter()
                        .find(|m| m.name.eq_ignore_ascii_case(&grp))
                        .map(|m| m.name.clone())
                        .or_else(|| {
                            self.status
                                .groups
                                .iter()
                                .find(|g| g.id == grp || g.name.eq_ignore_ascii_case(&grp))
                                .map(|g| g.name.clone())
                        });
                    if !is_root && canonical_group_name.is_none() {
                        self.notify("CMD", format!("group not found: {grp}"));
                        return;
                    }
                    let mut reqs: Vec<Request> = Vec::with_capacity(targets.len());
                    for s in &targets {
                        let host = s.effective_host();
                        let host_opt = Self::host_id_opt(host);
                        if is_root {
                            reqs.push(Request::MoveSession {
                                host_id: host_opt,
                                session_id: s.id.clone(),
                                group_id: String::new(),
                            });
                        } else if let Some(g) = self.status.groups.iter().find(|g| {
                            g.effective_host().eq_ignore_ascii_case(host)
                                && (g.id == grp || g.name.eq_ignore_ascii_case(&grp))
                        }) {
                            reqs.push(Request::MoveSession {
                                host_id: host_opt,
                                session_id: s.id.clone(),
                                group_id: g.id.clone(),
                            });
                        } else if let Some(ref gname) = canonical_group_name {
                            // Auto-create the merged group on this session's host.
                            reqs.push(Request::ReorderSession {
                                host_id: host_opt,
                                session_id: s.id.clone(),
                                target_group_id: String::new(),
                                target_group_name: Some(gname.clone()),
                                before_session_id: None,
                            });
                        }
                    }
                    if reqs.len() > 1 {
                        self.push_pending_batch("MOVE", "moved", reqs.len(), 0, None, true);
                    }
                    for req in reqs {
                        self.actions.push(UiAction::Rpc(req));
                    }
                    if used_marks {
                        self.clear_marks();
                    }
                }
                ExAction::CreateGroup {
                    host_id,
                    name,
                    directory,
                } => {
                    let target_host = host_id.unwrap_or_else(|| self.default_target_host());
                    let dir = if directory.is_empty() {
                        self.active_session()
                            .filter(|s| s.effective_host().eq_ignore_ascii_case(&target_host))
                            .map(|s| s.directory.clone())
                            .unwrap_or_default()
                    } else {
                        directory
                    };
                    self.actions.push(UiAction::Rpc(Request::CreateGroup {
                        host_id: Self::host_id_opt(&target_host),
                        name,
                        directory: dir,
                    }));
                }
                ExAction::Delete(target) => {
                    if let Some(t) = target.as_deref() {
                        let resolved = self.resolve_session_ref(t).and_then(|(h, id)| {
                            self.status
                                .sessions
                                .iter()
                                .find(|s| s.id == id && s.effective_host().eq_ignore_ascii_case(&h))
                                .map(|s| {
                                    (
                                        Self::host_id_opt(s.effective_host()),
                                        s.id.clone(),
                                        s.name.clone(),
                                    )
                                })
                        });
                        if let Some((host_opt, sid, sname)) = resolved {
                            self.open_confirm_delete_session(host_opt, sid, sname);
                        } else {
                            self.notify("CMD", format!("session not found: {t}"));
                        }
                        return;
                    }
                    let marked = self.visible_marked_sessions();
                    if !marked.is_empty() {
                        self.open_confirm_delete_sessions(&marked, true);
                        return;
                    }
                    if self.focus == FocusMode::Nav
                        && let Some(RailItem::GroupHeader { merged_idx }) =
                            self.rail_items.get(self.selected_idx).copied()
                        && let Some(mg) = self.merged_groups.get(merged_idx).cloned()
                    {
                        let targets = mg
                            .backing
                            .into_iter()
                            .map(|(h, gid)| (Self::host_id_opt(&h), gid))
                            .collect();
                        self.open_confirm_delete_group(targets, mg.name);
                        return;
                    }
                    if let Some(s) = self.active_session().cloned() {
                        self.open_confirm_delete_session(
                            Self::host_id_opt(s.effective_host()),
                            s.id,
                            s.name,
                        );
                    } else {
                        self.notify("CMD", "no session to delete");
                    }
                }
                ExAction::SetTheme(kind) => {
                    self.theme = kind;
                    self.actions.push(UiAction::SaveTheme(kind));
                    self.notify("THEME", kind.name());
                }
                ExAction::Opacity(op_action) => match op_action {
                    OpacityAction::Show => {
                        self.notify(
                            "OPACITY",
                            self.opacity.summary_for(VELTERM_OPACITY_ZONES),
                        );
                    }
                    OpacityAction::ShowZone(zone) => {
                        if let Some(val) = self.opacity.get_zone(&zone) {
                            self.notify(
                                "OPACITY",
                                format!("{zone} = {val:.2} (:op {zone} <0.0..1.0|%>)"),
                            );
                        } else {
                            self.notify_error("OPACITY", format!("unknown zone: {zone}"));
                        }
                    }
                    OpacityAction::Preset(name) => {
                        if let Some(cfg) = OpacityConfig::preset(&name) {
                            self.opacity = cfg;
                            self.dirty = true;
                            self.actions.push(UiAction::SaveOpacity(cfg));
                            self.notify(
                                "OPACITY",
                                format!(
                                    "preset: {name} ({})",
                                    cfg.summary_for(VELTERM_OPACITY_ZONES)
                                ),
                            );
                        } else {
                            self.notify_error("OPACITY", format!("unknown preset: {name}"));
                        }
                    }
                    OpacityAction::Set { zone, value } => {
                        if self.opacity.set_zone(&zone, value) {
                            let cfg = self.opacity;
                            self.dirty = true;
                            self.actions.push(UiAction::SaveOpacity(cfg));
                            self.notify(
                                "OPACITY",
                                format!("{zone} = {:.2}", value.clamp(0.0, 1.0)),
                            );
                        } else {
                            self.notify_error("OPACITY", format!("unknown zone: {zone}"));
                        }
                    }
                },
                ExAction::AiRename {
                    target,
                    all,
                    only_default_names,
                    force,
                } => {
                    self.request_ai_rename(target, all, only_default_names, force);
                }
                ExAction::SetSortMode(mode) => {
                    match mode {
                        Some(m) => self.set_sort_mode(m),
                        None => self.toggle_sort_mode(),
                    }
                }
                ExAction::ToggleRail => {
                    self.show_rail = !self.show_rail;
                    self.recompute_layout_metrics();
                }
                ExAction::QuickShell => self.spawn_quick_shell(),
                ExAction::OpenHelp => self.overlay = Overlay::Help { scroll_y: 0.0 },
                ExAction::QuitWindow => self.quit = true,
                ExAction::QuitDaemon => {
                    self.open_confirm_quit_daemon();
                }
                ExAction::Reconnect => {
                    self.actions.push(UiAction::RespawnDaemon);
                    self.notify("DAEMON", "reconnecting / respawning veltermd…");
                }
                ExAction::Error(msg) => self.notify("CMD", msg),
            }
            }
        }
    }

    pub fn set_sort_mode(&mut self, mode: SessionSortMode) {
        if self.sort_mode == mode {
            self.notify("SORT", format!("already {}", mode.as_str()));
            return;
        }
        self.sort_mode = mode;
        self.rebuild_rail();
        self.actions.push(UiAction::SaveSortMode(mode));
        self.notify("SORT", format!("sessions sorted by {}", mode.as_str()));
        self.dirty = true;
    }

    pub fn toggle_sort_mode(&mut self) {
        self.set_sort_mode(self.sort_mode.toggle());
    }

    fn request_ai_rename(
        &mut self,
        target: Option<String>,
        all: bool,
        only_default_names: bool,
        force: bool,
    ) {
        let mut used_marks = false;
        let targets: Vec<Session> = if let Some(t) = target.as_deref() {
            if let Some((h, id)) = self.resolve_session_ref(t)
                && let Some(s) = self
                    .status
                    .sessions
                    .iter()
                    .find(|s| s.id == id && s.effective_host().eq_ignore_ascii_case(&h))
                    .cloned()
            {
                vec![s]
            } else {
                self.notify("AI RENAME", format!("session not found: {t}"));
                return;
            }
        } else if all {
            self.status
                .sessions
                .iter()
                .filter(|s| {
                    !s.archived
                        && self.is_host_visible(s.effective_host())
                        && (!only_default_names || s.has_default_name())
                })
                .cloned()
                .collect()
        } else {
            let marked = self.visible_marked_sessions();
            if !marked.is_empty() {
                used_marks = true;
                marked
            } else if let Some(s) = self.active_session().cloned() {
                vec![s]
            } else {
                self.notify("AI RENAME", "no session selected");
                return;
            }
        };

        if targets.is_empty() {
            self.notify("AI RENAME", "no matching sessions to rename");
            return;
        }

        // Batch per host so each Node runs a single throwaway CLI call for all its sessions.
        let mut by_host: Vec<(String, Vec<String>)> = Vec::new();
        for s in &targets {
            let h = s.effective_host().to_owned();
            if let Some((_, ids)) = by_host.iter_mut().find(|(eh, _)| eh.eq_ignore_ascii_case(&h)) {
                ids.push(s.id.clone());
            } else {
                by_host.push((h, vec![s.id.clone()]));
            }
        }

        let total = targets.len();
        for (host, session_ids) in by_host {
            self.actions.push(UiAction::Rpc(Request::AiRenameSessions {
                host_id: Self::host_id_opt(&host),
                session_ids,
                only_default_names,
                force,
            }));
        }
        if used_marks {
            self.clear_marks();
        }
        self.notify(
            "AI RENAME",
            format!("naming {}…", plural(total, "session", "sessions")),
        );
    }

    fn resolve_session_ref(&self, key: &str) -> Option<(String, String)> {
        let q = key.trim();
        if q.is_empty() {
            return None;
        }
        let (host_prefix, target) = self.status.split_host_prefix(q);
        let low = target.to_ascii_lowercase();
        let host_ok = |s: &Session| {
            host_prefix.is_none_or(|h| s.effective_host().eq_ignore_ascii_case(h))
        };
        self.status
            .sessions
            .iter()
            .find(|s| !s.archived && host_ok(s) && s.id.eq_ignore_ascii_case(&low))
            .or_else(|| {
                self.status
                    .sessions
                    .iter()
                    .find(|s| !s.archived && host_ok(s) && s.name.eq_ignore_ascii_case(&low))
            })
            .or_else(|| {
                self.status.sessions.iter().find(|s| {
                    !s.archived && host_ok(s) && s.name.to_ascii_lowercase().contains(&low)
                })
            })
            .or_else(|| {
                self.status
                    .sessions
                    .iter()
                    .filter(|s| !s.archived && host_ok(s))
                    .filter_map(|s| fuzzy_match(target, &s.name).map(|(score, _)| (score, s)))
                    .max_by_key(|(score, _)| *score)
                    .map(|(_, s)| s)
            })
            .map(|s| (s.effective_host().to_owned(), s.id.clone()))
    }

    fn focus_session_by_key(&mut self, key: &str, enter_term: bool) {
        let Some((shost, sid)) = self.resolve_session_ref(key) else {
            self.notify("JUMP", format!("session not found: {key}"));
            return;
        };
        // Auto-unhide host chip when jumping directly to a session on a hidden host!
        if !self.is_host_visible(&shost) {
            self.ensure_host_visible(&shost);
            self.rebuild_rail();
        }
        if let Some(ridx) = self.rail_items.iter().position(|it| {
            matches!(it, RailItem::SessionRow { sess_idx, .. }
                if self.status.sessions.get(*sess_idx).is_some_and(|s| {
                    s.id == sid && s.effective_host().eq_ignore_ascii_case(&shost)
                }))
        }) {
            self.selected_idx = ridx;
            self.ensure_selected_visible();
        }
        self.set_active_session_ref(&shost, sid.clone());
        self.sync_active_attachment(false);
        self.acknowledge_if_finished(&shost, &sid);
        if enter_term
            && self.status.sessions.iter().any(|s| {
                s.id == sid
                    && s.effective_host().eq_ignore_ascii_case(&shost)
                    && s.status.is_alive()
            })
        {
            self.focus = FocusMode::Term;
        }
        self.title_dirty = true;
        self.dirty = true;
    }

    /// Steps to the next/previous session row in the rail (skipping group headers),
    /// preserving `[TERM]` focus if already in `[TERM]`!
    fn step_session_keeping_focus(&mut self, delta: isize) {
        let session_rows: Vec<(usize, usize)> = self
            .rail_items
            .iter()
            .enumerate()
            .filter_map(|(ridx, item)| match *item {
                RailItem::SessionRow { sess_idx, .. } => Some((ridx, sess_idx)),
                RailItem::GroupHeader { .. } => None,
            })
            .collect();
        if session_rows.is_empty() {
            return;
        }
        let cur_pos = session_rows
            .iter()
            .position(|(ridx, _)| *ridx == self.selected_idx)
            .or_else(|| {
                let active = self.active_session_id.as_deref()?;
                let active_host = self.active_session_host.as_deref();
                session_rows.iter().position(|(_, sidx)| {
                    self.status.sessions.get(*sidx).is_some_and(|s| {
                        s.id == active
                            && active_host
                                .is_none_or(|h| s.effective_host().eq_ignore_ascii_case(h))
                    })
                })
            })
            .unwrap_or(0);
        let next_pos = ((cur_pos as isize + delta).rem_euclid(session_rows.len() as isize)) as usize;
        let (ridx, sidx) = session_rows[next_pos];
        self.selected_idx = ridx;
        if let Some(sess) = self.status.sessions.get(sidx) {
            let shost = sess.effective_host().to_owned();
            let sid = sess.id.clone();
            self.set_active_session_ref(&shost, sid.clone());
            self.sync_active_attachment(false);
            self.acknowledge_if_finished(&shost, &sid);
        }
        self.ensure_selected_visible();
        self.title_dirty = true;
        self.dirty = true;
    }

    fn handle_overlay_key(&mut self, keycode: u32, mods: Modifiers, text: Option<char>) {
        if matches!(self.overlay, Overlay::CommandBar { .. }) {
            self.handle_command_bar_key(keycode, mods, text);
            return;
        }
        if matches!(self.overlay, Overlay::DiffReview(_)) {
            self.handle_diff_review_key(keycode, mods, text);
            return;
        }
        if matches!(self.overlay, Overlay::Media(_)) {
            self.handle_media_key(keycode, mods);
            return;
        }
        if matches!(self.overlay, Overlay::ImportSessions(_)) {
            self.handle_import_key(keycode, mods, text);
            return;
        }

        if keycode == KEY_ESC {
            self.close_overlay();
            return;
        }

        if let Overlay::Help { scroll_y } = &mut self.overlay {
            match keycode {
                KEY_J | KEY_DOWN => {
                    *scroll_y += 28.0 * self.scale;
                    self.dirty = true;
                }
                KEY_K | KEY_UP => {
                    *scroll_y = (*scroll_y - 28.0 * self.scale).max(0.0);
                    self.dirty = true;
                }
                KEY_PAGEDOWN => {
                    *scroll_y += 140.0 * self.scale;
                    self.dirty = true;
                }
                KEY_PAGEUP => {
                    *scroll_y = (*scroll_y - 140.0 * self.scale).max(0.0);
                    self.dirty = true;
                }
                KEY_Q | KEY_ENTER | KEY_SPACE => {
                    self.close_overlay();
                }
                KEY_SLASH if mods.shift => {
                    self.close_overlay();
                }
                _ => {}
            }
            return;
        }

        if matches!(self.overlay, Overlay::ConfirmAction { .. }) {
            if matches!(keycode, KEY_ENTER | KEY_KPENTER | KEY_Y) {
                self.submit_overlay();
            } else if keycode == KEY_N {
                self.close_overlay();
            }
            return;
        }

        match &mut self.overlay {
            Overlay::Rename { input, .. } => {
                if matches!(keycode, KEY_ENTER | KEY_KPENTER) {
                    self.submit_overlay();
                    return;
                }
                if input.handle_key(keycode, mods, text, read_clipboard)
                    != TextInputOutcome::Ignored
                {
                    self.dirty = true;
                }
                return;
            }
            Overlay::NewGroup {
                name,
                directory,
                field,
                ..
            } => {
                match keycode {
                    KEY_TAB => {
                        *field = (*field + 1) % 2;
                        self.dirty = true;
                    }
                    KEY_DOWN => {
                        *field = (*field + 1).min(1);
                        self.dirty = true;
                    }
                    KEY_UP => {
                        *field = field.saturating_sub(1);
                        self.dirty = true;
                    }
                    KEY_ENTER | KEY_KPENTER => self.submit_overlay(),
                    _ => {
                        let target = if *field == 0 { name } else { directory };
                        if target.handle_key(keycode, mods, text, read_clipboard)
                            != TextInputOutcome::Ignored
                        {
                            self.dirty = true;
                        }
                    }
                }
                return;
            }
            Overlay::NewSession { .. } => {}
            Overlay::None
            | Overlay::Help { .. }
            | Overlay::ConfirmAction { .. }
            | Overlay::DiffReview(_)
            | Overlay::Media(_)
            | Overlay::ImportSessions(_)
            | Overlay::CommandBar { .. } => return,
        }

        let modal_host = match &self.overlay {
            Overlay::NewSession { host_id, .. } => host_id.clone(),
            _ => LOCAL_HOST_ID.to_owned(),
        };
        let installed_tools = self.installed_tool_indices_for(&modal_host);
        let host_groups: Vec<String> = self
            .groups_for_host(&modal_host)
            .into_iter()
            .map(|g| {
                if g.directory.is_empty() {
                    String::new()
                } else {
                    self.status.shorten_path_for_host(&modal_host, &g.directory)
                }
            })
            .collect();
        let group_count = host_groups.len() + 1;
        let saved_count = self.status.saved_prompts.len() + 1;
        let group_dirs = host_groups;

        if let Overlay::NewSession {
            tool_idx,
            name,
            directory,
            dir_edited,
            group_idx,
            prompt,
            worktree,
            saved_idx,
            field,
            ..
        } = &mut self.overlay
        {
                let cycle_tool = |cur: usize, forward: bool| -> usize {
                    if installed_tools.is_empty() {
                        return 0;
                    }
                    let pos = installed_tools
                        .iter()
                        .position(|&i| i == cur)
                        .unwrap_or(0);
                    let next_pos = if forward {
                        (pos + 1) % installed_tools.len()
                    } else {
                        (pos + installed_tools.len() - 1) % installed_tools.len()
                    };
                    installed_tools[next_pos]
                };
                let sync_group_dir = |gidx: usize, dir: &mut TextInputState, edited: bool| {
                    if !edited
                        && gidx > 0
                        && let Some(gd) = group_dirs.get(gidx - 1)
                        && !gd.is_empty()
                    {
                        dir.set(gd.clone());
                    }
                };

                match keycode {
                    KEY_TAB if mods.shift => {
                        *field = (*field + 6) % 7;
                        self.dirty = true;
                    }
                    KEY_TAB => {
                        *field = (*field + 1) % 7;
                        self.dirty = true;
                    }
                    KEY_DOWN => {
                        *field = (*field + 1).min(6);
                        self.dirty = true;
                    }
                    KEY_UP => {
                        *field = field.saturating_sub(1);
                        self.dirty = true;
                    }
                    KEY_LEFT if *field == 0 => {
                        *tool_idx = cycle_tool(*tool_idx, false);
                        self.dirty = true;
                    }
                    KEY_RIGHT if *field == 0 => {
                        *tool_idx = cycle_tool(*tool_idx, true);
                        self.dirty = true;
                    }
                    KEY_LEFT if *field == 3 => {
                        *group_idx = (*group_idx + group_count - 1) % group_count;
                        sync_group_dir(*group_idx, directory, *dir_edited);
                        self.dirty = true;
                    }
                    KEY_RIGHT if *field == 3 => {
                        *group_idx = (*group_idx + 1) % group_count;
                        sync_group_dir(*group_idx, directory, *dir_edited);
                        self.dirty = true;
                    }
                    KEY_LEFT | KEY_RIGHT if *field == 4 => {
                        *worktree = !*worktree;
                        self.dirty = true;
                    }
                    KEY_LEFT if *field == 5 => {
                        *saved_idx = (*saved_idx + saved_count - 1) % saved_count;
                        self.dirty = true;
                    }
                    KEY_RIGHT if *field == 5 => {
                        *saved_idx = (*saved_idx + 1) % saved_count;
                        self.dirty = true;
                    }
                    KEY_ENTER | KEY_KPENTER => self.submit_overlay(),
                    _ => match *field {
                        1 => {
                            if name.handle_key(keycode, mods, text, read_clipboard)
                                != TextInputOutcome::Ignored
                            {
                                self.dirty = true;
                            }
                        }
                        2 => {
                            let outcome =
                                directory.handle_key(keycode, mods, text, read_clipboard);
                            if outcome == TextInputOutcome::Edited {
                                *dir_edited = true;
                                self.dirty = true;
                            } else if outcome == TextInputOutcome::CursorMoved {
                                self.dirty = true;
                            }
                        }
                        6 => {
                            if prompt.handle_key(keycode, mods, text, read_clipboard)
                                != TextInputOutcome::Ignored
                            {
                                self.dirty = true;
                            }
                        }
                        0 if text == Some(' ') => {
                            *tool_idx = cycle_tool(*tool_idx, true);
                            self.dirty = true;
                        }
                        3 if text == Some(' ') => {
                            *group_idx = (*group_idx + 1) % group_count;
                            sync_group_dir(*group_idx, directory, *dir_edited);
                            self.dirty = true;
                        }
                        4 if text == Some(' ') => {
                            *worktree = !*worktree;
                            self.dirty = true;
                        }
                        5 if text == Some(' ') => {
                            *saved_idx = (*saved_idx + 1) % saved_count;
                            self.dirty = true;
                        }
                        _ => {}
                    },
                }
        }
    }

    fn submit_overlay(&mut self) {
        match &mut self.overlay {
            Overlay::NewGroup { name, field, .. } if name.as_str().trim().is_empty() => {
                *field = 0;
                self.notify("ERR", "group name required");
                return;
            }
            Overlay::Rename { input, .. } if input.as_str().trim().is_empty() => {
                self.notify("ERR", "name required");
                return;
            }
            _ => {}
        }

        let ov = std::mem::replace(&mut self.overlay, Overlay::None);
        self.hovered = None;
        match ov {
            Overlay::NewSession {
                host_id,
                tool_idx,
                name,
                directory,
                group_idx,
                prompt,
                worktree,
                saved_idx,
                ..
            } => {
                let host_tools = self.tools_for_host(&host_id);
                let host_default_tool = self
                    .status
                    .find_host(&host_id)
                    .filter(|h| !h.default_tool.is_empty())
                    .map(|h| h.default_tool.clone())
                    .unwrap_or_else(|| self.status.default_tool.clone());
                let tool = host_tools
                    .get(tool_idx)
                    .filter(|t| t.installed)
                    .map(|t| t.id.clone())
                    .or(Some(host_default_tool));
                let host_groups = self.groups_for_host(&host_id);
                let group_id = if group_idx > 0 {
                    host_groups.get(group_idx - 1).map(|g| g.id.clone())
                } else {
                    None
                };
                let saved_prompt = if saved_idx > 0 {
                    self.status
                        .saved_prompts
                        .get(saved_idx - 1)
                        .map(|p| p.name.clone())
                } else {
                    None
                };
                let name_t = name.as_str().trim();
                let dir_t = directory.as_str().trim();
                let prompt_t = prompt.as_str().trim();
                self.actions.push(UiAction::Rpc(Request::CreateSession {
                    host_id: Self::host_id_opt(&host_id),
                    name: (!name_t.is_empty()).then(|| name_t.to_owned()),
                    tool,
                    directory: (!dir_t.is_empty()).then(|| dir_t.to_owned()),
                    group_id,
                    prompt: (!prompt_t.is_empty()).then(|| prompt_t.to_owned()),
                    saved_prompt,
                    worktree,
                }));
            }
            Overlay::NewGroup {
                host_id,
                name,
                directory,
                ..
            } => {
                self.actions.push(UiAction::Rpc(Request::CreateGroup {
                    host_id: Self::host_id_opt(&host_id),
                    name: name.as_str().trim().to_owned(),
                    directory: directory.as_str().trim().to_owned(),
                }));
            }
            Overlay::Rename {
                host_id,
                target_id,
                is_group,
                group_targets,
                input,
            } => {
                let new_name = input.as_str().trim().to_owned();
                if is_group {
                    if group_targets.is_empty() {
                        self.actions.push(UiAction::Rpc(Request::RenameGroup {
                            host_id,
                            group_id: target_id,
                            name: new_name,
                        }));
                    } else {
                        for (h, gid) in group_targets {
                            self.actions.push(UiAction::Rpc(Request::RenameGroup {
                                host_id: h,
                                group_id: gid,
                                name: new_name.clone(),
                            }));
                        }
                    }
                } else {
                    let host_str = host_id.as_deref().unwrap_or(LOCAL_HOST_ID);
                    if self.is_session_marked(host_str, &target_id) {
                        self.clear_marks();
                    }
                    self.actions.push(UiAction::Rpc(Request::RenameSession {
                        host_id,
                        session_id: target_id,
                        name: new_name,
                    }));
                }
            }
            Overlay::ConfirmAction { kind, .. } => match kind {
                ConfirmKind::DeleteSession {
                    host_id,
                    session_id,
                } => {
                    self.actions.push(UiAction::Rpc(Request::DeleteSession {
                        host_id,
                        session_id,
                    }));
                }
                ConfirmKind::DeleteSessions {
                    targets,
                    clear_marks,
                } => {
                    if targets.len() > 1 {
                        self.push_pending_batch("DELETE", "deleted", targets.len(), 0, None, true);
                    }
                    for (host_id, session_id) in targets {
                        self.actions.push(UiAction::Rpc(Request::DeleteSession {
                            host_id,
                            session_id,
                        }));
                    }
                    if clear_marks {
                        self.clear_marks();
                    }
                }
                ConfirmKind::DeleteGroup { targets } => {
                    for (host_id, group_id) in targets {
                        self.actions.push(UiAction::Rpc(Request::DeleteGroup {
                            host_id,
                            group_id,
                        }));
                    }
                }
                ConfirmKind::RestartSession {
                    host_id,
                    session_id,
                } => {
                    self.actions.push(UiAction::Rpc(Request::RestartSession {
                        host_id,
                        session_id,
                    }));
                }
                ConfirmKind::RestartSessions {
                    targets,
                    clear_marks,
                } => {
                    if targets.len() > 1 {
                        self.push_pending_batch(
                            "RESTART",
                            "restarted",
                            targets.len(),
                            0,
                            None,
                            true,
                        );
                    }
                    for (host_id, session_id) in targets {
                        self.actions.push(UiAction::Rpc(Request::RestartSession {
                            host_id,
                            session_id,
                        }));
                    }
                    if clear_marks {
                        self.clear_marks();
                    }
                }
                ConfirmKind::QuitDaemon => {
                    self.actions.push(UiAction::Rpc(Request::Quit));
                    self.quit = true;
                }
            },
            Overlay::Help { .. }
            | Overlay::None
            | Overlay::DiffReview(_)
            | Overlay::Media(_)
            | Overlay::ImportSessions(_)
            | Overlay::CommandBar { .. } => {}
        }
        self.dirty = true;
    }

    fn open_confirm_delete_session(
        &mut self,
        host_id: Option<String>,
        session_id: String,
        session_name: String,
    ) {
        self.overlay = Overlay::ConfirmAction {
            title: format!("Delete session \"{session_name}\"?"),
            body: "Kills PTY process and cleans up worktree if clean.".to_owned(),
            submit_label: "Delete".to_owned(),
            destructive: true,
            kind: ConfirmKind::DeleteSession {
                host_id,
                session_id,
            },
        };
        self.hovered = None;
        self.dirty = true;
    }

    fn format_session_preview(sessions: &[Session]) -> String {
        let shown: Vec<&str> = sessions.iter().take(3).map(|s| s.name.as_str()).collect();
        let mut out = shown.join(", ");
        if sessions.len() > 3 {
            out.push_str(&format!(", +{} more", sessions.len() - 3));
        }
        out
    }

    fn open_confirm_delete_sessions(&mut self, sessions: &[Session], clear_marks: bool) {
        if sessions.is_empty() {
            return;
        }
        let targets: Vec<(Option<String>, String)> = sessions
            .iter()
            .map(|s| (Self::host_id_opt(s.effective_host()), s.id.clone()))
            .collect();
        let (title, body, submit_label) = if sessions.len() == 1 {
            (
                format!("Delete session \"{}\"?", sessions[0].name),
                "Kills PTY process and cleans up worktree if clean.".to_owned(),
                "Delete".to_owned(),
            )
        } else {
            let preview = Self::format_session_preview(sessions);
            (
                format!("Delete {} sessions?", sessions.len()),
                format!("{preview} — kills PTYs and cleans up clean worktrees."),
                format!("Delete {}", sessions.len()),
            )
        };
        self.overlay = Overlay::ConfirmAction {
            title,
            body,
            submit_label,
            destructive: true,
            kind: ConfirmKind::DeleteSessions {
                targets,
                clear_marks,
            },
        };
        self.hovered = None;
        self.dirty = true;
    }

    fn request_restart_sessions(&mut self, sessions: &[Session], clear_marks: bool) {
        if sessions.is_empty() {
            return;
        }
        let live_count = sessions.iter().filter(|s| s.status.is_alive()).count();
        let targets: Vec<(Option<String>, String)> = sessions
            .iter()
            .map(|s| (Self::host_id_opt(s.effective_host()), s.id.clone()))
            .collect();
        if live_count == 0 {
            if targets.len() > 1 {
                self.push_pending_batch("RESTART", "restarted", targets.len(), 0, None, true);
            }
            for (host_id, session_id) in targets {
                self.actions.push(UiAction::Rpc(Request::RestartSession {
                    host_id,
                    session_id,
                }));
            }
            if clear_marks {
                self.clear_marks();
            }
            return;
        }
        let (title, body, submit_label) = if sessions.len() == 1 {
            (
                format!("Restart live session \"{}\"?", sessions[0].name),
                "Kills the running PTY and starts a fresh conversation.".to_owned(),
                "Restart".to_owned(),
            )
        } else {
            let preview = Self::format_session_preview(sessions);
            (
                format!("Restart {} sessions ({live_count} live)?", sessions.len()),
                format!("{preview} — kills running PTYs and starts fresh conversations."),
                format!("Restart {}", sessions.len()),
            )
        };
        self.overlay = Overlay::ConfirmAction {
            title,
            body,
            submit_label,
            destructive: true,
            kind: ConfirmKind::RestartSessions {
                targets,
                clear_marks,
            },
        };
        self.hovered = None;
        self.dirty = true;
    }

    fn send_prompt_to_context(&mut self, prompt: String) {
        let marked = self.visible_marked_sessions();
        if !marked.is_empty() {
            let live: Vec<Session> = marked
                .iter()
                .filter(|s| s.status.is_alive())
                .cloned()
                .collect();
            let skipped = marked.len().saturating_sub(live.len());
            if live.is_empty() {
                self.notify("SEND", "no marked sessions are running");
                return;
            }
            if marked.len() > 1 || skipped > 0 {
                self.push_pending_batch(
                    "SEND",
                    "sent prompt to",
                    live.len(),
                    skipped,
                    (skipped > 0).then_some("not running"),
                    true,
                );
            }
            for s in live {
                self.actions.push(UiAction::Rpc(Request::SendPrompt {
                    host_id: Self::host_id_opt(s.effective_host()),
                    session_id: s.id,
                    prompt: prompt.clone(),
                }));
            }
            self.clear_marks();
        } else if let Some((host, sid)) = self
            .active_session()
            .filter(|s| s.status.is_alive())
            .map(|s| (s.effective_host().to_owned(), s.id.clone()))
        {
            self.actions.push(UiAction::Rpc(Request::SendPrompt {
                host_id: Self::host_id_opt(&host),
                session_id: sid,
                prompt,
            }));
        } else {
            self.notify("CMD", "no running session active");
        }
    }

    fn session_mark_key(host: &str, session_id: &str) -> (String, String) {
        (
            normalize_host_id(host).to_ascii_lowercase(),
            session_id.to_owned(),
        )
    }

    fn is_session_marked(&self, host: &str, session_id: &str) -> bool {
        self.marked_sessions
            .contains(&Self::session_mark_key(host, session_id))
    }

    fn prune_marked_sessions(&mut self) {
        if self.marked_sessions.is_empty() {
            return;
        }
        let existing: HashSet<(String, String)> = self
            .status
            .sessions
            .iter()
            .filter(|s| !s.archived)
            .map(|s| Self::session_mark_key(s.effective_host(), &s.id))
            .collect();
        self.marked_sessions.retain(|k| existing.contains(k));
    }

    fn visible_marked_sessions(&self) -> Vec<Session> {
        if self.marked_sessions.is_empty() {
            return Vec::new();
        }
        self.status
            .sessions
            .iter()
            .filter(|s| {
                !s.archived
                    && self.is_host_visible(s.effective_host())
                    && self.is_session_marked(s.effective_host(), &s.id)
            })
            .cloned()
            .collect()
    }

    fn visible_marked_count(&self) -> usize {
        if self.marked_sessions.is_empty() {
            return 0;
        }
        self.status
            .sessions
            .iter()
            .filter(|s| {
                !s.archived
                    && self.is_host_visible(s.effective_host())
                    && self.is_session_marked(s.effective_host(), &s.id)
            })
            .count()
    }

    fn group_marked_counts(&self, mg: &MergedGroup) -> (usize, usize) {
        let mut marked = 0usize;
        let mut total = 0usize;
        for s in &self.status.sessions {
            if s.archived || s.group_id.is_empty() || !self.is_host_visible(s.effective_host()) {
                continue;
            }
            let belongs = mg.backing.iter().any(|(h, gid)| {
                *gid == s.group_id && s.effective_host().eq_ignore_ascii_case(h)
            });
            if belongs {
                total += 1;
                if self.is_session_marked(s.effective_host(), &s.id) {
                    marked += 1;
                }
            }
        }
        (marked, total)
    }

    fn toggle_mark_session(&mut self, host: &str, session_id: &str) -> bool {
        let key = Self::session_mark_key(host, session_id);
        let now_marked = if self.marked_sessions.remove(&key) {
            false
        } else {
            self.marked_sessions.insert(key);
            true
        };
        self.dirty = true;
        now_marked
    }

    fn toggle_mark_group(&mut self, merged_idx: usize) {
        let Some(mg) = self.merged_groups.get(merged_idx).cloned() else {
            return;
        };
        let keys: Vec<(String, String)> = self
            .status
            .sessions
            .iter()
            .filter(|s| {
                !s.archived
                    && !s.group_id.is_empty()
                    && self.is_host_visible(s.effective_host())
                    && mg.backing.iter().any(|(h, gid)| {
                        *gid == s.group_id && s.effective_host().eq_ignore_ascii_case(h)
                    })
            })
            .map(|s| Self::session_mark_key(s.effective_host(), &s.id))
            .collect();
        if keys.is_empty() {
            return;
        }
        let all_marked = keys.iter().all(|k| self.marked_sessions.contains(k));
        if all_marked {
            for k in keys {
                self.marked_sessions.remove(&k);
            }
        } else {
            for k in keys {
                self.marked_sessions.insert(k);
            }
        }
        self.dirty = true;
    }

    fn toggle_mark_all_visible(&mut self) {
        let keys: Vec<(String, String)> = self
            .status
            .sessions
            .iter()
            .filter(|s| !s.archived && self.is_host_visible(s.effective_host()))
            .map(|s| Self::session_mark_key(s.effective_host(), &s.id))
            .collect();
        if keys.is_empty() {
            return;
        }
        let all_marked = keys.iter().all(|k| self.marked_sessions.contains(k));
        if all_marked {
            for k in keys {
                self.marked_sessions.remove(&k);
            }
        } else {
            for k in keys {
                self.marked_sessions.insert(k);
            }
        }
        self.dirty = true;
    }

    fn clear_marks(&mut self) -> bool {
        if self.marked_sessions.is_empty() {
            return false;
        }
        self.marked_sessions.clear();
        self.dirty = true;
        true
    }

    fn toggle_mark_selected_and_step(&mut self) {
        match self.rail_items.get(self.selected_idx).copied() {
            Some(RailItem::SessionRow { sess_idx, .. }) => {
                if let Some((shost, sid)) = self
                    .status
                    .sessions
                    .get(sess_idx)
                    .map(|s| (s.effective_host().to_owned(), s.id.clone()))
                {
                    self.toggle_mark_session(&shost, &sid);
                    if self.selected_idx + 1 < self.rail_items.len() {
                        self.move_selection(1);
                    }
                }
            }
            Some(RailItem::GroupHeader { merged_idx }) => {
                self.toggle_mark_group(merged_idx);
            }
            None => {}
        }
    }

    fn push_pending_batch(
        &mut self,
        tag: &'static str,
        verb_past: &'static str,
        total: usize,
        skipped: usize,
        skipped_reason: Option<&'static str>,
        suppress_focus: bool,
    ) {
        if total == 0 {
            return;
        }
        self.pending_batches.push_back(PendingBatch {
            tag,
            verb_past,
            total,
            succeeded: 0,
            failed: 0,
            skipped,
            skipped_reason,
            suppress_focus,
        });
    }

    fn record_batch_result(&mut self, ok: bool) -> bool {
        let Some(batch) = self.pending_batches.front_mut() else {
            return false;
        };
        if ok {
            batch.succeeded += 1;
        } else {
            batch.failed += 1;
        }
        if batch.succeeded + batch.failed >= batch.total
            && let Some(done) = self.pending_batches.pop_front()
        {
            let plural = |n: usize| if n == 1 { "session" } else { "sessions" };
            let skip_suffix = if done.skipped > 0 {
                format!(
                    " ({} {})",
                    done.skipped,
                    done.skipped_reason.unwrap_or("skipped")
                )
            } else {
                String::new()
            };
            if done.failed == 0 {
                self.notify(
                    done.tag,
                    format!(
                        "{} {} {}{}",
                        done.verb_past,
                        done.succeeded,
                        plural(done.succeeded),
                        skip_suffix
                    ),
                );
            } else {
                self.notify_error(
                    done.tag,
                    format!(
                        "{} {}/{} ({} failed){}",
                        done.verb_past, done.succeeded, done.total, done.failed, skip_suffix
                    ),
                );
            }
        }
        true
    }

    fn open_confirm_delete_group(
        &mut self,
        targets: Vec<(Option<String>, String)>,
        group_name: String,
    ) {
        self.overlay = Overlay::ConfirmAction {
            title: format!("Delete group \"{group_name}\"?"),
            body: "Removes the group folder; sessions inside move to ungrouped root.".to_owned(),
            submit_label: "Delete group".to_owned(),
            destructive: true,
            kind: ConfirmKind::DeleteGroup { targets },
        };
        self.hovered = None;
        self.dirty = true;
    }

    fn request_restart_session(&mut self, sess: &Session) {
        let host_id = Self::host_id_opt(sess.effective_host());
        if sess.status.is_alive() {
            self.overlay = Overlay::ConfirmAction {
                title: format!("Restart live session \"{}\"?", sess.name),
                body: "Kills the running PTY and starts a fresh conversation.".to_owned(),
                submit_label: "Restart".to_owned(),
                destructive: true,
                kind: ConfirmKind::RestartSession {
                    host_id,
                    session_id: sess.id.clone(),
                },
            };
            self.hovered = None;
            self.dirty = true;
        } else {
            self.actions.push(UiAction::Rpc(Request::RestartSession {
                host_id,
                session_id: sess.id.clone(),
            }));
        }
    }

    fn open_confirm_quit_daemon(&mut self) {
        let local_alive = self
            .status
            .sessions
            .iter()
            .filter(|s| s.is_local() && !s.archived && s.status.is_alive())
            .count();
        let has_remotes = self.status.is_multi_host();
        let body = if local_alive > 0 && has_remotes {
            format!(
                "Stops local veltermd ({}) and disconnects SSH tunnels (remote sessions stay alive).",
                plural(local_alive, "local session", "local sessions")
            )
        } else if local_alive > 0 {
            format!(
                "Stops veltermd and terminates {}.",
                plural(local_alive, "live session", "live sessions")
            )
        } else if has_remotes {
            "Stops local veltermd and disconnects SSH tunnels (remote daemons stay running)."
                .to_owned()
        } else {
            "Stops veltermd daemon completely.".to_owned()
        };
        self.overlay = Overlay::ConfirmAction {
            title: "Shut down local veltermd daemon?".to_owned(),
            body,
            submit_label: "Shut down".to_owned(),
            destructive: true,
            kind: ConfirmKind::QuitDaemon,
        };
        self.hovered = None;
        self.dirty = true;
    }

    fn jump_selection(&mut self, target: usize) {
        if self.rail_items.is_empty() {
            return;
        }
        let next = target.min(self.rail_items.len() - 1);
        if next != self.selected_idx {
            self.selected_idx = next;
            if let Some(RailItem::SessionRow { sess_idx, .. }) = self.rail_items.get(next).copied()
                && let Some((shost, sid)) = self
                    .status
                    .sessions
                    .get(sess_idx)
                    .map(|s| (s.effective_host().to_owned(), s.id.clone()))
            {
                self.set_active_session_ref(&shost, sid.clone());
                self.sync_active_attachment(false);
                self.acknowledge_if_finished(&shost, &sid);
                self.title_dirty = true;
            }
            self.ensure_selected_visible();
            self.dirty = true;
        }
    }

    fn move_selection(&mut self, delta: isize) {
        if self.rail_items.is_empty() {
            return;
        }
        let len = self.rail_items.len() as isize;
        let next = (self.selected_idx as isize + delta).clamp(0, len - 1) as usize;
        self.jump_selection(next);
    }

    fn jump_to_nth_session(&mut self, n: usize) {
        let found = self
            .rail_items
            .iter()
            .enumerate()
            .filter(|(_, it)| matches!(it, RailItem::SessionRow { .. }))
            .nth(n)
            .map(|(ridx, _)| ridx);
        if let Some(ridx) = found {
            self.jump_selection(ridx);
        }
    }

    fn jump_next_attention_or_focus(&mut self) {
        let len = self.rail_items.len();
        if len > 0 {
            for offset in 1..=len {
                let idx = (self.selected_idx + offset) % len;
                if let RailItem::SessionRow { sess_idx, .. } = self.rail_items[idx]
                    && let Some(s) = self.status.sessions.get(sess_idx)
                    && matches!(
                        s.status,
                        SessionStatus::Waiting | SessionStatus::Finished | SessionStatus::Errored
                    )
                {
                    self.jump_selection(idx);
                    return;
                }
            }
        }
        if self.active_session().is_some_and(|s| s.status.is_alive()) {
            self.focus = FocusMode::Term;
            self.dirty = true;
        }
    }

    fn ensure_selected_visible(&mut self) {
        let vh = self.rail_viewport[3];
        if vh <= 1.0 {
            return;
        }
        let (y, row_h) = self.rail_item_bounds(self.selected_idx);
        let max_s = (self.rail_content_h - vh).max(0.0);
        if y < self.rail_scroll {
            self.rail_scroll = y.clamp(0.0, max_s);
        } else if y + row_h > self.rail_scroll + vh {
            self.rail_scroll = (y + row_h - vh).clamp(0.0, max_s);
        }
    }

    fn collapse_or_jump_group(&mut self) {
        match self.rail_items.get(self.selected_idx).copied() {
            Some(RailItem::GroupHeader { merged_idx }) => {
                if let Some(mg) = self.merged_groups.get(merged_idx).cloned()
                    && !mg.collapsed
                {
                    for (host, gid) in mg.backing {
                        let is_collapsed = self
                            .status
                            .groups
                            .iter()
                            .find(|g| g.id == gid && g.effective_host().eq_ignore_ascii_case(&host))
                            .is_some_and(|g| g.collapsed);
                        if !is_collapsed {
                            self.actions.push(UiAction::Rpc(Request::ToggleGroup {
                                host_id: Self::host_id_opt(&host),
                                group_id: gid,
                            }));
                        }
                    }
                }
            }
            Some(RailItem::SessionRow {
                sess_idx,
                indented: true,
            }) => {
                if let Some(s) = self.status.sessions.get(sess_idx)
                    && let Some(idx) = self.rail_items.iter().position(|it| {
                        matches!(
                            it,
                            RailItem::GroupHeader { merged_idx }
                                if self.merged_groups.get(*merged_idx).is_some_and(|mg| {
                                    mg.backing.iter().any(|(h, gid)| {
                                        gid == &s.group_id
                                            && h.eq_ignore_ascii_case(s.effective_host())
                                    })
                                })
                        )
                    })
                {
                    self.selected_idx = idx;
                    self.ensure_selected_visible();
                    self.dirty = true;
                }
            }
            _ => {}
        }
    }

    fn activate_selected(&mut self) {
        match self.rail_items.get(self.selected_idx).copied() {
            Some(RailItem::GroupHeader { merged_idx }) => {
                if let Some(mg) = self.merged_groups.get(merged_idx).cloned() {
                    let target_collapsed = !mg.collapsed;
                    for (host, gid) in mg.backing {
                        let cur_collapsed = self
                            .status
                            .groups
                            .iter()
                            .find(|g| g.id == gid && g.effective_host().eq_ignore_ascii_case(&host))
                            .is_some_and(|g| g.collapsed);
                        if cur_collapsed != target_collapsed {
                            self.actions.push(UiAction::Rpc(Request::ToggleGroup {
                                host_id: Self::host_id_opt(&host),
                                group_id: gid,
                            }));
                        }
                    }
                }
            }
            Some(RailItem::SessionRow { sess_idx, .. }) => {
                let Some((shost, sid, alive)) = self
                    .status
                    .sessions
                    .get(sess_idx)
                    .map(|s| (s.effective_host().to_owned(), s.id.clone(), s.status.is_alive()))
                else {
                    return;
                };
                self.select_session_by_idx(sess_idx);
                self.acknowledge_if_finished(&shost, &sid);
                if alive {
                    self.focus = FocusMode::Term;
                } else {
                    self.notify("DEAD", "run :revive (:v) or :restart (:R)");
                }
                self.dirty = true;
            }
            None => self.open_new_session_modal(None),
        }
    }

    fn acknowledge_if_finished(&mut self, host_id: &str, session_id: &str) {
        if self.status.sessions.iter().any(|s| {
            s.id == session_id
                && s.effective_host().eq_ignore_ascii_case(host_id)
                && s.status == SessionStatus::Finished
        }) {
            self.actions.push(UiAction::Rpc(Request::AcknowledgeSession {
                host_id: Self::host_id_opt(host_id),
                session_id: session_id.to_owned(),
            }));
        }
    }

    fn open_new_session_modal(&mut self, preselect_group: Option<String>) {
        let host_id = self.default_target_host();
        let installed = self.installed_tool_indices_for(&host_id);
        let host_tools = self.tools_for_host(&host_id);
        let default_tool = self
            .status
            .find_host(&host_id)
            .filter(|h| !h.default_tool.is_empty())
            .map(|h| h.default_tool.as_str())
            .unwrap_or(self.status.default_tool.as_str());
        let tool_idx = host_tools
            .iter()
            .position(|t| t.installed && t.id == default_tool)
            .or_else(|| installed.first().copied())
            .unwrap_or(0);
        let host_groups = self.groups_for_host(&host_id);
        let group_idx = preselect_group
            .as_deref()
            .or_else(|| self.selected_group().map(|g| g.name.as_str()))
            .and_then(|want| {
                host_groups
                    .iter()
                    .position(|g| g.id == want || g.name.eq_ignore_ascii_case(want))
            })
            .map(|i| i + 1)
            .unwrap_or(0);
        let default_dir = if group_idx > 0 && !host_groups[group_idx - 1].directory.is_empty() {
            self.status
                .shorten_path_for_host(&host_id, &host_groups[group_idx - 1].directory)
        } else if let Some(s) = self
            .active_session()
            .filter(|s| s.effective_host().eq_ignore_ascii_case(&host_id))
        {
            self.status.shorten_path_for_host(&host_id, &s.directory)
        } else if is_local_host(&host_id) {
            shorten_home(home_dir_str())
        } else {
            "~".to_owned()
        };

        self.overlay = Overlay::NewSession {
            host_id,
            tool_idx,
            name: TextInputState::default(),
            directory: TextInputState::new(default_dir),
            dir_edited: false,
            group_idx,
            prompt: TextInputState::default(),
            worktree: false,
            saved_idx: 0,
            field: 1,
            scroll_y: 0.0,
        };
        self.hovered = None;
        self.dirty = true;
    }

    fn open_new_group_modal(&mut self) {
        let host_id = self.default_target_host();
        let dir = self
            .active_session()
            .filter(|s| s.effective_host().eq_ignore_ascii_case(&host_id))
            .map(|s| self.status.shorten_path_for_host(&host_id, &s.directory))
            .unwrap_or_else(|| {
                if is_local_host(&host_id) {
                    shorten_home(home_dir_str())
                } else {
                    "~".to_owned()
                }
            });
        self.overlay = Overlay::NewGroup {
            host_id,
            name: TextInputState::default(),
            directory: TextInputState::new(dir),
            field: 0,
        };
        self.hovered = None;
        self.dirty = true;
    }

    fn open_rename_modal_for_session(&mut self, s: &Session) {
        self.overlay = Overlay::Rename {
            host_id: Self::host_id_opt(s.effective_host()),
            target_id: s.id.clone(),
            is_group: false,
            group_targets: Vec::new(),
            input: TextInputState::new(s.name.clone()),
        };
        self.hovered = None;
        self.dirty = true;
    }

    fn open_rename_modal(&mut self) {
        match self.rail_items.get(self.selected_idx).copied() {
            Some(RailItem::GroupHeader { merged_idx }) => {
                if let Some(mg) = self.merged_groups.get(merged_idx).cloned() {
                    let group_targets = mg
                        .backing
                        .iter()
                        .map(|(h, gid)| (Self::host_id_opt(h), gid.clone()))
                        .collect();
                    let primary_id = mg
                        .backing
                        .first()
                        .map(|(_, gid)| gid.clone())
                        .unwrap_or_default();
                    let primary_host = mg
                        .backing
                        .first()
                        .and_then(|(h, _)| Self::host_id_opt(h));
                    self.overlay = Overlay::Rename {
                        host_id: primary_host,
                        target_id: primary_id,
                        is_group: true,
                        group_targets,
                        input: TextInputState::new(mg.name),
                    };
                    self.hovered = None;
                    self.dirty = true;
                }
            }
            Some(RailItem::SessionRow { sess_idx, .. }) => {
                if let Some(s) = self.status.sessions.get(sess_idx) {
                    self.overlay = Overlay::Rename {
                        host_id: Self::host_id_opt(s.effective_host()),
                        target_id: s.id.clone(),
                        is_group: false,
                        group_targets: Vec::new(),
                        input: TextInputState::new(s.name.clone()),
                    };
                    self.hovered = None;
                    self.dirty = true;
                }
            }
            None => {}
        }
    }

    fn spawn_quick_shell(&mut self) {
        let target_host = self.default_target_host();
        let dir = self
            .active_session()
            .filter(|s| s.effective_host().eq_ignore_ascii_case(&target_host))
            .map(|s| s.directory.clone())
            .or_else(|| {
                self.selected_group()
                    .filter(|g| {
                        g.effective_host().eq_ignore_ascii_case(&target_host)
                            && !g.directory.is_empty()
                    })
                    .map(|g| g.directory.clone())
            })
            .or_else(|| is_local_host(&target_host).then(|| home_dir_str().to_owned()));
        let group_id = self
            .selected_group()
            .filter(|g| g.effective_host().eq_ignore_ascii_case(&target_host))
            .map(|g| g.id.clone())
            .or_else(|| {
                self.active_session()
                    .filter(|s| s.effective_host().eq_ignore_ascii_case(&target_host))
                    .map(|s| s.group_id.clone())
            })
            .filter(|id| !id.is_empty());
        self.actions.push(UiAction::Rpc(Request::CreateSession {
            host_id: Self::host_id_opt(&target_host),
            name: None,
            tool: Some("shell".to_owned()),
            directory: dir,
            group_id,
            prompt: None,
            saved_prompt: None,
            worktree: false,
        }));
    }

    fn cycle_theme(&mut self) {
        self.theme = self.theme.next();
        self.actions.push(UiAction::SaveTheme(self.theme));
        self.notify("THEME", self.theme.name());
        self.dirty = true;
    }

    pub fn populate_bench_data(&mut self) {
        self.connected = true;
        self.status = DaemonStatus {
            groups: vec![
                Group {
                    id: "g1".into(),
                    name: "workspace".into(),
                    directory: "/home/user/projects".into(),
                    collapsed: false,
                    host_id: String::new(),
                },
                Group {
                    id: "g2".into(),
                    name: "homelab".into(),
                    directory: "/home/user/projects/k8s".into(),
                    collapsed: false,
                    host_id: String::new(),
                },
            ],
            sessions: vec![
                Session {
                    id: "s1".into(),
                    name: "velterm-vk".into(),
                    tool: "claude".into(),
                    group_id: "g1".into(),
                    directory: "/home/user/projects/velterm".into(),
                    agent_session_id: None,
                    worktree_branch: Some("ag/velterm-vk".into()),
                    worktree_repo: None,
                    status: SessionStatus::Working,
                    summary: "Building 1-draw-call embedded terminal".into(),
                    archived: false,
                    created_at: now_secs().saturating_sub(120),
                    updated_at: now_secs(),
                    host_id: String::new(),
                    media_count: 0,
                    media_revision: 0,
                },
                Session {
                    id: "s2".into(),
                    name: "vellum-icons".into(),
                    tool: "agy".into(),
                    group_id: "g1".into(),
                    directory: "/home/user/projects/vellum".into(),
                    agent_session_id: None,
                    worktree_branch: None,
                    worktree_repo: None,
                    status: SessionStatus::Waiting,
                    summary: "Approve cargo test run?".into(),
                    archived: false,
                    created_at: now_secs().saturating_sub(420),
                    updated_at: now_secs().saturating_sub(15),
                    host_id: String::new(),
                    media_count: 0,
                    media_revision: 0,
                },
                Session {
                    id: "s3".into(),
                    name: "ingress-audit".into(),
                    tool: "opencode".into(),
                    group_id: "g2".into(),
                    directory: "/home/user/projects/k8s".into(),
                    agent_session_id: None,
                    worktree_branch: None,
                    worktree_repo: None,
                    status: SessionStatus::Finished,
                    summary: "Verified all 4 Traefik routes".into(),
                    archived: false,
                    created_at: now_secs().saturating_sub(900),
                    updated_at: now_secs().saturating_sub(90),
                    host_id: String::new(),
                    media_count: 0,
                    media_revision: 0,
                },
            ],
            tools: vec![ToolInfo {
                id: "claude".into(),
                label: "Claude Code".into(),
                badge: "CL".into(),
                command: "claude".into(),
                installed: true,
                is_shell: false,
            }],
            saved_prompts: Vec::new(),
            default_tool: "claude".into(),
            window_open: true,
            revision: 1,
            protocol_version: velterm_core::protocol::PROTOCOL_VERSION,
            home_dir: "/home/user".into(),
            hosts: Vec::new(),
        };
        self.rebuild_rail();
        self.active_session_id = Some("s1".into());
    }

    pub fn build_draw_list(
        &mut self,
        text: &mut TextEngine,
        dl: &mut DrawList,
        term: Option<&EmbeddedTerm>,
    ) {
        let w = self.width as f32;
        let h = self.height as f32;
        let s = self.scale;
        let pal = self.theme.palette();

        self.recompute_layout_metrics();
        let (cw, ch) = cell_metrics(text, self.term_font_px);
        self.cell_w = cw;
        self.cell_h = ch;

        dl.begin(w, h);
        self.hits.clear();
        self.any_visible_throbber = false;

        let rail_w = if self.show_rail {
            (self.rail_width_logical * s).min(w * 0.48).round()
        } else {
            0.0
        };
        let main_x = rail_w;
        let main_w = (w - rail_w).max(1.0);
        let header_h = (HEADER_H * s).round();
        let bar_h = (BAR_H * s).round();
        let dock_y = (h - bar_h).max(header_h + 40.0);

        let focused = self.window_focused;
        let op = &self.opacity;
        let alphas = ZoneAlphas {
            terminal: op.effective(op.content, focused),
            rail: op.effective(op.rail, focused),
            header: op.effective(op.header, focused),
            bar: op.effective(op.bar, focused),
            overlays: op.effective(op.overlays, focused),
            scrim: op.scrim.clamp(0.0, 1.0),
            cell_bg: op.cell_bg.clamp(0.0, 1.0),
        };

        let mut ctx = RenderCtx {
            text,
            dl,
            pal: &pal,
            s,
            alphas,
        };

        if self.show_rail {
            self.draw_rail(&mut ctx, rail_w, dock_y, header_h);
            let div_active = self.dragging_divider
                || matches!(self.hovered, Some(HitTarget::RailDivider));
            let div_col = if div_active {
                to_u32(ctx.pal.acc)
            } else {
                to_u32(ctx.pal.bdr)
            };
            let div_w = if div_active {
                (1.5 * s).max(1.5)
            } else {
                (1.0 * s).max(1.0)
            };
            ctx.dl.rect(rail_w - div_w, 0.0, div_w, dock_y, R_NONE, div_col);
            self.hits.push(
                [rail_w - 4.0 * s, 0.0, 8.0 * s, dock_y],
                HitTarget::RailDivider,
            );
        }

        self.draw_main_header(&mut ctx, main_x, main_w, header_h);

        let offline_h = if self.connected {
            0.0
        } else {
            let bh = (OFFLINE_BANNER_H * s).round();
            self.draw_offline_banner(&mut ctx, [main_x, header_h, main_w, bh]);
            bh
        };
        let pane_top = header_h + offline_h;
        let pane_bg_h = (dock_y - pane_top).max(0.0);
        if pane_bg_h > 0.0 {
            ctx.dl.rect(
                main_x,
                pane_top,
                main_w,
                pane_bg_h,
                R_NONE,
                to_u32(with_alpha(ctx.pal.bg, ctx.alphas.terminal)),
            );
        }

        self.hits.push(
            [main_x, pane_top, main_w, (dock_y - pane_top).max(1.0)],
            HitTarget::TermArea,
        );

        let active_idx = self.active_session_idx();

        let pane_rect = [main_x, pane_top, main_w, (dock_y - pane_top).max(40.0)];
        if let Some(aidx) = active_idx {
            let alive = self.status.sessions[aidx].status.is_alive();
            let sname = self.status.sessions[aidx].name.clone();
            let shost = self.status.sessions[aidx].effective_host().to_owned();
            let host_online = self.status.host_is_online(&shost);
            if alive && host_online {
                if let Some(t) = term {
                    t.draw(
                        ctx.text,
                        ctx.dl,
                        ctx.pal,
                        self.term_rect,
                        self.term_font_px,
                        s,
                        self.focus == FocusMode::Term,
                        ctx.alphas.terminal,
                        ctx.alphas.cell_bg,
                    );
                } else if let Some(err) = self.attach_error.clone() {
                    self.draw_center_notice(&mut ctx, pane_rect, "Attach failed", &err, false);
                } else {
                    let msg = if is_local_host(&shost) {
                        format!("Connecting to {sname}…")
                    } else {
                        format!("Connecting to {shost}:{sname}…")
                    };
                    self.draw_center_notice(&mut ctx, pane_rect, "Attaching", &msg, false);
                }
            } else if !host_online {
                let heading = format!("{sname} ({shost})");
                let (state, err_msg) = self
                    .status
                    .find_host(&shost)
                    .map(|h| (h.state, h.error.clone()))
                    .unwrap_or((HostConnectionState::Offline, None));
                let detail = match state {
                    HostConnectionState::AuthRequired => {
                        "SSH authentication required — click the host chip or run :host auth"
                            .to_owned()
                    }
                    HostConnectionState::Connecting | HostConnectionState::Reconnecting => {
                        format!("Reconnecting to {shost} — terminal will reattach automatically…")
                    }
                    HostConnectionState::VersionMismatch => err_msg.unwrap_or_else(|| {
                        format!("Protocol version mismatch on {shost} — upgrade remote velterm")
                    }),
                    HostConnectionState::Offline => err_msg.unwrap_or_else(|| {
                        format!("Host {shost} is offline — run :host connect {shost} to reconnect")
                    }),
                    HostConnectionState::Local | HostConnectionState::Connected => {
                        "Reconnecting…".to_owned()
                    }
                };
                self.draw_center_notice(&mut ctx, pane_rect, &heading, &detail, false);
            } else {
                let detail = self
                    .attach_error
                    .as_deref()
                    .unwrap_or("Session stopped. Conversation history is preserved.")
                    .to_owned();
                self.draw_center_notice(&mut ctx, pane_rect, &sname, &detail, true);
            }
        } else {
            self.draw_welcome_surface(&mut ctx, pane_rect);
        }

        // Single unified 26px Vim status + echo / command bar.
        self.draw_bottom_dock(&mut ctx, w, dock_y, bar_h, term);

        if !matches!(self.overlay, Overlay::None | Overlay::CommandBar { .. }) {
            self.draw_overlay(&mut ctx, w, h);
        }
    }

    fn draw_offline_banner(&mut self, ctx: &mut RenderCtx<'_>, rect: [f32; 4]) {
        let RenderCtx {
            text,
            dl,
            pal,
            s,
            alphas,
        } = ctx;
        let s = *s;
        let alphas = *alphas;
        let [x, y, w, h] = rect;
        let bdr = (1.0 * s).max(1.0);
        let bg = mix_rgba(pal.sec, pal.err, if pal.light { 0.14 } else { 0.18 });
        dl.rect(x, y, w, h, R_NONE, to_u32(with_alpha(bg, alphas.header)));
        dl.rect(x, y + h - bdr, w, bdr, R_NONE, to_u32(with_alpha(pal.err, 0.65)));

        let btn_lbl = "Respawn daemon";
        let btn_px = TEXT_XS * s;
        let btn_w = text.measure(FontFace::MonoBold, btn_px, btn_lbl) + 18.0 * s;
        let btn_h = (h - 10.0 * s).max(20.0 * s);
        let btn_x = x + w - btn_w - 12.0 * s;
        let btn_y = y + (h - btn_h) * 0.5;
        let hov = matches!(self.hovered, Some(HitTarget::OfflineRespawnBtn));
        let btn_fill = to_u32(if hov {
            with_alpha(pal.err, 0.88)
        } else {
            pal.err
        });
        let btn_fg = if pal.light {
            rgba(0xff, 0xff, 0xff, 255)
        } else {
            to_u32(pal.acc_fg)
        };
        dl.rect_bordered(
            btn_x,
            btn_y,
            btn_w,
            btn_h,
            R_CTRL * s,
            btn_fill,
            bdr,
            to_u32(pal.err),
        );
        text.draw_line(
            dl,
            FontFace::MonoBold,
            btn_px,
            btn_x + 9.0 * s,
            baseline_center(btn_y, btn_h, btn_px),
            btn_w - 12.0 * s,
            btn_fg,
            btn_lbl,
        );
        self.hits
            .push([btn_x, btn_y, btn_w, btn_h], HitTarget::OfflineRespawnBtn);

        let msg_px = TEXT_SM * s;
        let msg_w = (btn_x - x - 24.0 * s).max(40.0 * s);
        text.draw_elided(
            dl,
            FontFace::Mono,
            msg_px,
            x + 12.0 * s,
            baseline_center(y, h, msg_px),
            msg_w,
            to_u32(pal.fg),
            "Disconnected from veltermd — retrying automatically",
        );
    }

    fn hover_hint(&self) -> Option<String> {
        match self.hovered {
            Some(HitTarget::HostChip(idx)) => self.status.hosts.get(idx).map(|h| match h.state {
                HostConnectionState::AuthRequired => {
                    format!("{} · SSH auth required · Click to authenticate", h.id)
                }
                HostConnectionState::VersionMismatch => format!(
                    "{} · {} · Upgrade remote velterm",
                    h.id,
                    h.error.as_deref().unwrap_or("protocol mismatch")
                ),
                HostConnectionState::Offline => format!(
                    "{} (offline) · Click toggle · :host connect {}",
                    h.id, h.id
                ),
                _ => format!(
                    "{} ({}) · Click toggle · Shift/Right-click solo",
                    h.id,
                    h.state.as_str()
                ),
            }),
            Some(HitTarget::HostAddBtn) => Some("Pair peers via `velterm pair`".to_owned()),
            Some(
                HitTarget::RailNewSessionBtn
                | HitTarget::RailEmptyNewSessionBtn
                | HitTarget::WelcomeNewSessionBtn,
            ) => Some("n · New session".to_owned()),
            Some(HitTarget::RailNewGroupBtn | HitTarget::WelcomeNewGroupBtn) => {
                Some("g · New group".to_owned())
            }
            Some(HitTarget::RailImportBtn | HitTarget::WelcomeImportBtn) => {
                Some("Shift+I · Import sessions".to_owned())
            }
            Some(HitTarget::WelcomeNewShellBtn) => Some("Shift+T · Quick shell".to_owned()),
            Some(HitTarget::ToggleRail) => Some("Ctrl+Shift+B · Toggle rail".to_owned()),
            Some(HitTarget::ActionDiff) => Some("Ctrl+Shift+D · Diff review".to_owned()),
            Some(HitTarget::ActionKillOrRevive | HitTarget::NoticeRevive) => {
                Some(":revive (:v) · Revive session".to_owned())
            }
            Some(HitTarget::NoticeRestart) => Some(":restart (:R) · Restart fresh".to_owned()),
            Some(HitTarget::NoticeDelete) => Some(":rm · Delete session".to_owned()),
            Some(HitTarget::ThemeBtn) => Some("t · Cycle theme".to_owned()),
            Some(HitTarget::HelpBtn) => Some("? · Keybindings".to_owned()),
            Some(HitTarget::GroupAddBtn(_)) => Some("New session in group".to_owned()),
            Some(HitTarget::OfflineRespawnBtn) => Some(":reconnect · Respawn daemon".to_owned()),
            _ => None,
        }
    }

    fn draw_bottom_dock(
        &mut self,
        ctx: &mut RenderCtx<'_>,
        w: f32,
        dock_y: f32,
        bar_h: f32,
        term: Option<&EmbeddedTerm>,
    ) {
        let RenderCtx {
            text,
            dl,
            pal,
            s,
            alphas,
        } = ctx;
        let s = *s;
        let alphas = *alphas;
        let bdr = (1.0 * s).max(1.0);
        let cmd_active = matches!(self.overlay, Overlay::CommandBar { .. });

        if cmd_active {
            // Click anywhere above the bar to dismiss command mode cleanly.
            self.hits.push([0.0, 0.0, w, dock_y], HitTarget::ModalBackdrop);
            let hovered_row = match self.hovered {
                Some(HitTarget::CmdBarRow(i)) => Some(i),
                _ => None,
            };
            let bar_rect = [0.0, dock_y, w, bar_h];
            let mut cmd_pal = *(*pal);
            cmd_pal.bg = with_alpha(pal.bg, alphas.bar);
            cmd_pal.sec = with_alpha(pal.sec, alphas.overlays);
            if alphas.overlays < 0.999 {
                cmd_pal.sel = with_alpha(pal.sel, (pal.sel[3] * alphas.overlays).max(0.22));
                cmd_pal.hov = with_alpha(pal.hov, (pal.hov[3] * alphas.overlays).max(0.22));
            }
            let layout = self.cmdbar.draw_docked(
                text,
                dl,
                &cmd_pal,
                bar_rect,
                dock_y,
                s,
                true,
                None,
                "",
                hovered_row,
            );
            self.hits.push(layout.bar_rect, HitTarget::ModalBody);
            if let Some(dr) = layout.drawer_rect {
                self.hits.push(dr, HitTarget::ModalBody);
            }
            for (rect, idx) in layout.row_rects {
                self.hits.push(rect, HitTarget::CmdBarRow(idx));
            }
            return;
        }

        // Single unified 26px Vim status + echo bar.
        dl.rect(
            0.0,
            dock_y,
            w,
            bar_h,
            R_NONE,
            to_u32(with_alpha(pal.sec, alphas.bar)),
        );
        dl.rect(0.0, dock_y, w, bdr, R_NONE, to_u32(pal.bdr));

        let xs_px = TEXT_XS * s;
        let baseline = baseline_center(dock_y, bar_h, xs_px);

        // Left: mode pill (solid pal.acc in TERM, quiet pal.sel in NAV — no double border).
        let (mode_label, mode_bg, mode_fg) = match self.focus {
            FocusMode::Term => ("TERM", to_u32(pal.acc), to_u32(pal.acc_fg)),
            FocusMode::Nav => ("NAV", zone_tint_u32(pal.sel, alphas.bar), to_u32(pal.fg)),
        };
        let mode_w = (text.measure(FontFace::MonoBold, xs_px, mode_label) + 18.0 * s)
            .max(52.0 * s);
        dl.rect(0.0, dock_y + bdr, mode_w, bar_h - bdr, R_NONE, mode_bg);
        text.draw_line(
            dl,
            FontFace::MonoBold,
            xs_px,
            9.0 * s,
            baseline,
            mode_w - 10.0 * s,
            mode_fg,
            mode_label,
        );

        // Right cluster: Help (12px), Theme (12px + name), individually colored status counters.
        let help_rect = [w - 28.0 * s, dock_y + 3.0 * s, 22.0 * s, bar_h - 6.0 * s];
        let help_hov = matches!(self.hovered, Some(HitTarget::HelpBtn));
        if help_hov {
            dl.rect(
                help_rect[0],
                help_rect[1],
                help_rect[2],
                help_rect[3],
                R_CTRL * s,
                zone_tint_u32(pal.hov, alphas.bar),
            );
        }
        draw_icon_centered(
            text,
            dl,
            AgIcon::Help,
            help_rect[0] + help_rect[2] * 0.5,
            help_rect[1] + help_rect[3] * 0.5,
            12.0,
            s,
            to_u32(if help_hov { pal.fg } else { pal.mut_fg }),
        );
        self.hits.push(help_rect, HitTarget::HelpBtn);

        let theme_name = self.theme.name();
        let theme_w = text.measure(FontFace::Mono, xs_px, theme_name) + 28.0 * s;
        let theme_x = help_rect[0] - theme_w - 4.0 * s;
        let theme_rect = [theme_x, dock_y + 3.0 * s, theme_w, bar_h - 6.0 * s];
        let theme_hov = matches!(self.hovered, Some(HitTarget::ThemeBtn));
        if theme_hov {
            dl.rect(
                theme_rect[0],
                theme_rect[1],
                theme_rect[2],
                theme_rect[3],
                R_CTRL * s,
                zone_tint_u32(pal.hov, alphas.bar),
            );
        }
        draw_icon_centered(
            text,
            dl,
            AgIcon::Theme,
            theme_x + 11.0 * s,
            dock_y + bar_h * 0.5,
            12.0,
            s,
            to_u32(if theme_hov { pal.fg } else { pal.mut_fg }),
        );
        text.draw_line(
            dl,
            FontFace::Mono,
            xs_px,
            theme_x + 21.0 * s,
            baseline,
            theme_w - 24.0 * s,
            to_u32(if theme_hov { pal.fg } else { pal.mut_fg }),
            theme_name,
        );
        self.hits.push(theme_rect, HitTarget::ThemeBtn);

        let c = self.status.counts();
        let mut stat_segs: Vec<(String, u32)> = Vec::with_capacity(6);
        if !self.connected {
            stat_segs.push(("offline".to_owned(), to_u32(pal.err)));
        } else if c.total == 0 {
            stat_segs.push(("0 sessions".to_owned(), to_u32(pal.mut_fg)));
        } else {
            if c.working > 0 {
                stat_segs.push((
                    format!("{}w", c.working),
                    status_color(SessionStatus::Working, pal),
                ));
            }
            if c.waiting > 0 {
                stat_segs.push((
                    format!("{}!", c.waiting),
                    status_color(SessionStatus::Waiting, pal),
                ));
            }
            if c.finished > 0 {
                stat_segs.push((
                    format!("{}✓", c.finished),
                    status_color(SessionStatus::Finished, pal),
                ));
            }
            if c.errored > 0 {
                stat_segs.push((
                    format!("{}×", c.errored),
                    status_color(SessionStatus::Errored, pal),
                ));
            }
            if c.idle > 0 {
                stat_segs.push((
                    format!("{}i", c.idle),
                    status_color(SessionStatus::Idle, pal),
                ));
            }
            if c.dead > 0 {
                stat_segs.push((
                    format!("{}⊘", c.dead),
                    status_color(SessionStatus::Dead, pal),
                ));
            }
        }
        let seg_gap = 6.0 * s;
        let seg_widths: Vec<f32> = stat_segs
            .iter()
            .map(|(txt, _)| text.measure(FontFace::Mono, xs_px, txt))
            .collect();
        let stats_w: f32 = seg_widths.iter().sum::<f32>()
            + seg_gap * (stat_segs.len().saturating_sub(1) as f32);
        let stats_x = theme_x - stats_w - 14.0 * s;
        if stats_x > mode_w + 80.0 * s {
            let mut sx = stats_x;
            for ((txt, col), sw) in stat_segs.iter().zip(seg_widths.iter()) {
                text.draw_line(
                    dl,
                    FontFace::Mono,
                    xs_px,
                    sx,
                    baseline,
                    *sw + 4.0 * s,
                    *col,
                    txt,
                );
                sx += *sw + seg_gap;
            }
            dl.rect(
                theme_x - 6.0 * s,
                dock_y + 6.0 * s,
                bdr,
                bar_h - 12.0 * s,
                R_NONE,
                to_u32(pal.bdr),
            );
        }

        // Left context: optional marked pill, then active tool name, cols×rows, ↑N.
        let right_edge = (stats_x - 12.0 * s).max(mode_w + 40.0 * s);
        let marked_n = self.visible_marked_count();
        let mut lx = mode_w + 10.0 * s;
        if marked_n > 0 {
            let mark_label = format!("{marked_n} MARKED");
            let mw = text.measure(FontFace::MonoBold, xs_px, &mark_label) + 14.0 * s;
            if mode_w + mw < right_edge {
                dl.rect(
                    mode_w,
                    dock_y + bdr,
                    mw,
                    bar_h - bdr,
                    R_NONE,
                    zone_tint_u32(with_alpha(pal.acc, 0.22), alphas.bar),
                );
                text.draw_line(
                    dl,
                    FontFace::MonoBold,
                    xs_px,
                    mode_w + 7.0 * s,
                    baseline,
                    mw - 8.0 * s,
                    to_u32(pal.acc),
                    &mark_label,
                );
                lx = mode_w + mw + 10.0 * s;
            }
        }
        if let Some(sess) = self.active_session() {
            let tool_label = find_tool(&sess.tool)
                .map(|t| t.label)
                .unwrap_or(sess.tool.as_str());
            let tw = text.measure(FontFace::Mono, xs_px, tool_label);
            if lx + tw < right_edge {
                text.draw_line(
                    dl,
                    FontFace::Mono,
                    xs_px,
                    lx,
                    baseline,
                    tw + 4.0 * s,
                    to_u32(pal.mut_fg),
                    tool_label,
                );
                lx += tw + 12.0 * s;
            }
            if let Some(t) = term
                && sess.status.is_alive()
            {
                let grid = format!("{}×{}", t.cols, t.rows);
                let gw = text.measure(FontFace::Mono, xs_px, &grid);
                if lx + gw < right_edge {
                    text.draw_line(
                        dl,
                        FontFace::Mono,
                        xs_px,
                        lx,
                        baseline,
                        gw + 4.0 * s,
                        to_u32(pal.mut_fg),
                        &grid,
                    );
                    lx += gw + 10.0 * s;
                }
                let sb_off = t.scrollback_offset();
                if sb_off > 0 {
                    let sb_txt = format!("↑{sb_off}");
                    let sbw = text.measure(FontFace::MonoBold, xs_px, &sb_txt);
                    if lx + sbw < right_edge {
                        text.draw_line(
                            dl,
                            FontFace::MonoBold,
                            xs_px,
                            lx,
                            baseline,
                            sbw + 4.0 * s,
                            to_u32(pal.fg),
                            &sb_txt,
                        );
                        lx += sbw + 10.0 * s;
                    }
                }
            } else {
                let st_txt = format!("{} {}", sess.status.glyph(), sess.status.as_str());
                let st_w = text.measure(FontFace::Mono, xs_px, &st_txt);
                if lx + st_w < right_edge {
                    text.draw_line(
                        dl,
                        FontFace::Mono,
                        xs_px,
                        lx,
                        baseline,
                        st_w + 4.0 * s,
                        status_color(sess.status, pal),
                        &st_txt,
                    );
                    lx += st_w + 10.0 * s;
                }
            }
        }

        // Middle echo slot: active toast OR hover hint, else quiet (or ": command · ? help" when empty).
        let now = Instant::now();
        if let Some(t) = &self.toast
            && t.is_expired(now)
        {
            self.toast = None;
        }
        let mid_x = lx + if self.active_session().is_some() { 4.0 * s } else { 0.0 };
        let mid_w = (right_edge - mid_x).max(0.0);
        if mid_w > 32.0 * s {
            if let Some(toast) = &self.toast {
                let tag_col = if toast.is_error {
                    to_u32(pal.err)
                } else {
                    to_u32(pal.fg)
                };
                let body_col = if toast.is_error {
                    to_u32(pal.err)
                } else {
                    to_u32(pal.mut_fg)
                };
                let bracket = format!("[{}]", toast.tag);
                let tw = text.draw_line(
                    dl,
                    FontFace::MonoBold,
                    xs_px,
                    mid_x,
                    baseline,
                    mid_w.min(110.0 * s),
                    tag_col,
                    &bracket,
                );
                let rem = (mid_w - tw - 6.0 * s).max(0.0);
                if rem > 16.0 * s {
                    text.draw_elided(
                        dl,
                        FontFace::Mono,
                        xs_px,
                        mid_x + tw + 6.0 * s,
                        baseline,
                        rem,
                        body_col,
                        &toast.detail,
                    );
                }
            } else if let Some(hh) = self.hover_hint() {
                text.draw_elided(
                    dl,
                    FontFace::Mono,
                    xs_px,
                    mid_x,
                    baseline,
                    mid_w,
                    to_u32(pal.mut_fg),
                    &hh,
                );
            } else if marked_n > 0 {
                text.draw_elided(
                    dl,
                    FontFace::Mono,
                    xs_px,
                    mid_x,
                    baseline,
                    mid_w,
                    to_u32(pal.mut_fg),
                    ": command · > prompt · Esc clear",
                );
            } else if self.active_session().is_none() {
                text.draw_elided(
                    dl,
                    FontFace::Mono,
                    xs_px,
                    mid_x,
                    baseline,
                    mid_w,
                    to_u32(pal.ph),
                    ": command · ? help",
                );
            }
        }

        // Clicking the status/echo bar opens command mode cleanly.
        if right_edge > mode_w {
            self.hits
                .push([mode_w, dock_y, right_edge - mode_w, bar_h], HitTarget::CmdBarOpen);
        }
    }

    fn draw_rail(&mut self, ctx: &mut RenderCtx<'_>, rail_w: f32, h: f32, header_h: f32) {
        let RenderCtx {
            text,
            dl,
            pal,
            s,
            alphas,
        } = ctx;
        let s = *s;
        let rail_a = alphas.rail;
        let bdr = (1.0 * s).max(1.0);
        dl.rect(0.0, 0.0, rail_w, h, R_NONE, to_u32(with_alpha(pal.sec, rail_a)));
        dl.rect(0.0, header_h - bdr, rail_w, bdr, R_NONE, to_u32(pal.bdr));

        draw_icon_centered(
            text,
            dl,
            AgIcon::BrandMark,
            18.0 * s,
            header_h * 0.5,
            16.0,
            s,
            to_u32(pal.fg),
        );
        let brand_px = TEXT_LG * s;
        text.draw_line(
            dl,
            FontFace::MonoBold,
            brand_px,
            32.0 * s,
            baseline_center(0.0, header_h, brand_px),
            (rail_w - 154.0 * s).max(20.0 * s),
            to_u32(pal.fg),
            "velterm",
        );

        let btn_sz = 24.0 * s;
        let btn_y = (header_h - btn_sz) * 0.5;
        let mut bx = rail_w - 8.0 * s - btn_sz;

        // Rail header icon buttons: Import (Shift+I), New Group (g), New Session (n).
        // Theme switcher lives exclusively in the bottom statusline.
        for (icon, target) in [
            (AgIcon::Import, HitTarget::RailImportBtn),
            (AgIcon::Folder, HitTarget::RailNewGroupBtn),
            (AgIcon::Plus, HitTarget::RailNewSessionBtn),
        ] {
            let rect = [bx, btn_y, btn_sz, btn_sz];
            let hov = self.hovered.as_ref() == Some(&target);
            if hov {
                dl.rect(
                    rect[0],
                    rect[1],
                    rect[2],
                    rect[3],
                    R_CTRL * s,
                    zone_tint_u32(pal.hov, rail_a),
                );
            }
            draw_icon_centered(
                text,
                dl,
                icon,
                bx + btn_sz * 0.5,
                btn_y + btn_sz * 0.5,
                14.0,
                s,
                to_u32(if hov { pal.fg } else { pal.mut_fg }),
            );
            self.hits.push(rect, target);
            bx -= btn_sz + 2.0 * s;
        }

        // Compact REC / MAN sort toggle pill in the rail header.
        let sort_xs = TEXT_XS * s;
        let sort_label = self.sort_mode.short_label();
        let sort_w = (text.measure(FontFace::MonoBold, sort_xs, sort_label) + 10.0 * s).round();
        let sort_h = (20.0 * s).round();
        let sort_x = bx + btn_sz - sort_w - 2.0 * s;
        let sort_y = ((header_h - sort_h) * 0.5).round();
        let sort_rect = [sort_x, sort_y, sort_w, sort_h];
        let sort_hov = matches!(self.hovered, Some(HitTarget::RailSortBtn));
        let is_recency = self.sort_mode == SessionSortMode::Recency;
        let sort_fill = zone_tint_u32(if sort_hov { pal.hov } else { pal.bg }, rail_a);
        let sort_border = if is_recency {
            to_u32(with_alpha(pal.acc, 0.55))
        } else {
            to_u32(pal.bdr)
        };
        let sort_fg = if sort_hov {
            to_u32(pal.fg)
        } else if is_recency {
            to_u32(pal.acc)
        } else {
            to_u32(pal.mut_fg)
        };
        dl.rect_bordered(
            sort_rect[0],
            sort_rect[1],
            sort_rect[2],
            sort_rect[3],
            R_CTRL * s,
            sort_fill,
            bdr,
            sort_border,
        );
        text.draw_line(
            dl,
            FontFace::MonoBold,
            sort_xs,
            sort_x + 5.0 * s,
            baseline_center(sort_y, sort_h, sort_xs),
            sort_w - 8.0 * s,
            sort_fg,
            sort_label,
        );
        self.hits.push(sort_rect, HitTarget::RailSortBtn);

        // Machine Filter Bar at top of left rail (hidden / 0px when single-machine).
        let mut filter_h = 0.0f32;
        if self.status.is_multi_host() {
            let xs_px = TEXT_XS * s;
            let pad_x = 8.0 * s;
            let pad_y = 6.0 * s;
            let chip_h = 20.0 * s;
            let gap_x = 4.0 * s;
            let gap_y = 4.0 * s;
            let max_x = (rail_w - pad_x - bdr).max(pad_x + 40.0 * s);

            // First pass: measure wrapped chips to compute total filter_h cleanly.
            struct ChipLayout {
                x: f32,
                y: f32,
                w: f32,
                label: String,
                host_idx: Option<usize>,
            }
            let mut chips: Vec<ChipLayout> = Vec::with_capacity(self.status.hosts.len() + 1);
            let mut cx = pad_x;
            let mut cy = header_h + pad_y;
            for (idx, h) in self.status.hosts.iter().enumerate() {
                let count = self
                    .status
                    .sessions
                    .iter()
                    .filter(|sess| {
                        !sess.archived && sess.effective_host().eq_ignore_ascii_case(&h.id)
                    })
                    .count();
                let label = if h.state == HostConnectionState::AuthRequired {
                    format!("{} !", h.id)
                } else if count > 0 {
                    format!("{} {count}", h.id)
                } else {
                    h.id.clone()
                };
                let cw = (text.measure(FontFace::MonoBold, xs_px, &label) + 21.0 * s)
                    .min(max_x - pad_x);
                if cx + cw > max_x && cx > pad_x {
                    cx = pad_x;
                    cy += chip_h + gap_y;
                }
                chips.push(ChipLayout {
                    x: cx,
                    y: cy,
                    w: cw,
                    label,
                    host_idx: Some(idx),
                });
                cx += cw + gap_x;
            }
            let add_w = 20.0 * s;
            if cx + add_w > max_x && cx > pad_x {
                cx = pad_x;
                cy += chip_h + gap_y;
            }
            chips.push(ChipLayout {
                x: cx,
                y: cy,
                w: add_w,
                label: "+".to_owned(),
                host_idx: None,
            });

            filter_h = (cy + chip_h + pad_y - header_h).round();
            dl.rect(
                0.0,
                header_h + filter_h - bdr,
                rail_w,
                bdr,
                R_NONE,
                to_u32(pal.bdr),
            );

            for chip in chips {
                if let Some(hidx) = chip.host_idx {
                    let host = &self.status.hosts[hidx];
                    let visible = self.is_host_visible(&host.id);
                    let is_solo = self
                        .solo_host
                        .as_deref()
                        .is_some_and(|sh| sh.eq_ignore_ascii_case(&host.id));
                    let target = HitTarget::HostChip(hidx);
                    let hov = self.hovered.as_ref() == Some(&target);
                    let chip_dim = if visible { 1.0 } else { 0.52 };
                    let dot_rgba = host_accent_rgba(Some(host), pal);
                    let fill = if visible {
                        zone_tint_u32(
                            if is_solo || hov { pal.sel } else { pal.bg },
                            rail_a,
                        )
                    } else if hov {
                        zone_tint_u32(pal.hov, rail_a)
                    } else {
                        zone_tint_u32(pal.sec, rail_a)
                    };
                    let border_col = if host.state == HostConnectionState::AuthRequired {
                        to_u32(warn_rgba(pal))
                    } else if host.state == HostConnectionState::VersionMismatch {
                        to_u32(pal.err)
                    } else if is_solo {
                        to_u32(dot_rgba)
                    } else if visible {
                        to_u32(pal.bdr)
                    } else {
                        to_u32(with_alpha(pal.bdr, 0.55))
                    };
                    dl.rect_bordered(
                        chip.x,
                        chip.y,
                        chip.w,
                        chip_h,
                        R_CTRL * s,
                        fill,
                        bdr,
                        border_col,
                    );

                    // Status dot / spinner on left side of chip.
                    let dot_cx = chip.x + 8.0 * s;
                    let dot_cy = chip.y + chip_h * 0.5;
                    if host.state.is_connecting() {
                        self.any_visible_throbber = true;
                        draw_throbber(
                            dl,
                            dot_cx,
                            dot_cy,
                            8.0 * s,
                            self.anim_tick,
                            modulate_alpha(to_u32(dot_rgba), chip_dim),
                        );
                    } else if host.state == HostConnectionState::Offline {
                        let dsz = 5.5 * s;
                        dl.rect_bordered(
                            dot_cx - dsz * 0.5,
                            dot_cy - dsz * 0.5,
                            dsz,
                            dsz,
                            dsz * 0.5,
                            0,
                            bdr,
                            modulate_alpha(to_u32(pal.mut_fg), chip_dim),
                        );
                    } else {
                        let dsz = 5.5 * s;
                        dl.rect(
                            dot_cx - dsz * 0.5,
                            dot_cy - dsz * 0.5,
                            dsz,
                            dsz,
                            dsz * 0.5,
                            modulate_alpha(to_u32(dot_rgba), chip_dim),
                        );
                    }

                    let txt_col = if host.state == HostConnectionState::AuthRequired {
                        to_u32(warn_rgba(pal))
                    } else if host.state == HostConnectionState::VersionMismatch {
                        to_u32(pal.err)
                    } else if visible {
                        if host.state == HostConnectionState::Offline {
                            to_u32(pal.mut_fg)
                        } else {
                            to_u32(pal.fg)
                        }
                    } else {
                        modulate_alpha(to_u32(pal.mut_fg), 0.78)
                    };
                    let face = if visible && (is_solo || hov) {
                        FontFace::MonoBold
                    } else {
                        FontFace::Mono
                    };
                    text.draw_elided(
                        dl,
                        face,
                        xs_px,
                        chip.x + 14.5 * s,
                        baseline_center(chip.y, chip_h, xs_px),
                        (chip.w - 19.0 * s).max(12.0 * s),
                        txt_col,
                        &chip.label,
                    );

                    // Attention pip on filtered-OFF chip when a hidden agent is Waiting/Errored.
                    if !visible && self.host_has_hidden_attention(&host.id) {
                        let has_err = self.status.sessions.iter().any(|sess| {
                            !sess.archived
                                && sess.effective_host().eq_ignore_ascii_case(&host.id)
                                && sess.status == SessionStatus::Errored
                        });
                        let pip_col = to_u32(if has_err { pal.err } else { warn_rgba(pal) });
                        let psz = 5.5 * s;
                        dl.rect(
                            chip.x + chip.w - psz * 0.65,
                            chip.y - psz * 0.35,
                            psz,
                            psz,
                            psz * 0.5,
                            pip_col,
                        );
                    }
                    self.hits
                        .push([chip.x, chip.y, chip.w, chip_h], target);
                } else {
                    let target = HitTarget::HostAddBtn;
                    let hov = self.hovered.as_ref() == Some(&target);
                    dl.rect_bordered(
                        chip.x,
                        chip.y,
                        chip.w,
                        chip_h,
                        R_CTRL * s,
                        zone_tint_u32(if hov { pal.hov } else { pal.bg }, rail_a),
                        bdr,
                        to_u32(pal.bdr),
                    );
                    draw_icon_centered(
                        text,
                        dl,
                        AgIcon::Plus,
                        chip.x + chip.w * 0.5,
                        chip.y + chip_h * 0.5,
                        10.5,
                        s,
                        to_u32(if hov { pal.fg } else { pal.mut_fg }),
                    );
                    self.hits
                        .push([chip.x, chip.y, chip.w, chip_h], target);
                }
            }
        }

        let list_y = header_h + filter_h;
        let list_h = (h - list_y).max(1.0);
        self.rail_viewport = [0.0, list_y, rail_w, list_h];

        let group_h = (GROUP_ROW_H * s).round();
        let sess_h = (SESS_ROW_H * s).round();
        let mut total_h = RAIL_TOP_PAD * s;
        for &item in &self.rail_items {
            total_h += match item {
                RailItem::GroupHeader { .. } => group_h,
                RailItem::SessionRow { .. } => sess_h,
            };
        }
        total_h += 8.0 * s;
        self.rail_content_h = total_h;
        let max_scroll = (total_h - list_h).max(0.0);
        self.rail_scroll = self.rail_scroll.clamp(0.0, max_scroll);

        dl.push_clip(0.0, list_y, rail_w - bdr, list_h);

        let active_drag = self.rail_drag.as_ref().filter(|d| d.active).cloned();
        let drop_marker_idx = active_drag
            .as_ref()
            .filter(|d| !d.drop_to_root)
            .map(|d| d.drop_rail_idx);

        if self.rail_items.is_empty() {
            let btn_w = (rail_w - 28.0 * s).max(80.0 * s);
            let btn_h = 32.0 * s;
            let bx = 14.0 * s;
            let by = list_y + 18.0 * s;
            let hov = matches!(self.hovered, Some(HitTarget::RailEmptyNewSessionBtn));
            dl.rect_bordered(
                bx,
                by,
                btn_w,
                btn_h,
                R_CTRL * s,
                zone_tint_u32(if hov { pal.sel } else { pal.bg }, rail_a),
                bdr,
                to_u32(pal.bdr),
            );
            let sm_px = TEXT_SM * s;
            text.draw_elided(
                dl,
                FontFace::Mono,
                sm_px,
                bx + 12.0 * s,
                baseline_center(by, btn_h, sm_px),
                btn_w - 24.0 * s,
                to_u32(if hov { pal.fg } else { pal.mut_fg }),
                "+ New session (n)",
            );
            self.hits.push_clipped(
                [bx, by, btn_w, btn_h],
                self.rail_viewport,
                HitTarget::RailEmptyNewSessionBtn,
            );
        } else {
            let now = now_secs();
            let xs_px = TEXT_XS * s;
            let md_px = TEXT_MD * s;
            let mut cy = list_y + RAIL_TOP_PAD * s - self.rail_scroll;

            for idx in 0..self.rail_items.len() {
                if drop_marker_idx == Some(idx) {
                    dl.rect(
                        8.0 * s,
                        cy - bdr,
                        rail_w - 16.0 * s,
                        (ACCENT_BAR_W * s).max(2.0),
                        1.0 * s,
                        to_u32(pal.acc),
                    );
                }
                let item = self.rail_items[idx];
                match item {
                    RailItem::GroupHeader { merged_idx } => {
                        if cy + group_h >= list_y
                            && cy <= list_y + list_h
                            && let Some(mg) = self.merged_groups.get(merged_idx)
                        {
                            let is_sel =
                                idx == self.selected_idx && self.focus == FocusMode::Nav;
                            let target = HitTarget::GroupRow(merged_idx);
                            let is_hov = self.hovered.as_ref() == Some(&target);
                            if is_sel || is_hov {
                                dl.rect(
                                    6.0 * s,
                                    cy + 1.0 * s,
                                    rail_w - 13.0 * s,
                                    group_h - 2.0 * s,
                                    R_CTRL * s,
                                    zone_tint_u32(if is_sel { pal.sel } else { pal.hov }, rail_a),
                                );
                            }
                            if is_sel {
                                dl.rect(
                                    6.0 * s,
                                    cy + 4.0 * s,
                                    (ACCENT_BAR_W * s).max(2.0),
                                    group_h - 8.0 * s,
                                    1.0 * s,
                                    to_u32(pal.acc),
                                );
                            }
                            let (g_marked, count) = self.group_marked_counts(mg);
                            if !is_sel && mg.collapsed && g_marked > 0 {
                                dl.rect(
                                    6.0 * s,
                                    cy + 5.0 * s,
                                    (ACCENT_BAR_W * s).max(2.0),
                                    group_h - 10.0 * s,
                                    1.0 * s,
                                    to_u32(pal.acc),
                                );
                            }
                            let chev = if mg.collapsed {
                                AgIcon::ChevronRight
                            } else {
                                AgIcon::ChevronDown
                            };
                            draw_icon_centered(
                                text,
                                dl,
                                chev,
                                15.0 * s,
                                cy + group_h * 0.5,
                                11.0,
                                s,
                                to_u32(pal.mut_fg),
                            );
                            let count_str = format!("({count})");
                            let count_w = text.measure(FontFace::Mono, xs_px, &count_str) + 6.0 * s;
                            let mark_str = (g_marked > 0).then(|| format!("· {g_marked}●"));
                            let mark_w = mark_str
                                .as_deref()
                                .map(|m| text.measure(FontFace::MonoBold, xs_px, m) + 6.0 * s)
                                .unwrap_or(0.0);
                            let add_rect = [
                                rail_w - 28.0 * s,
                                cy + 4.0 * s,
                                20.0 * s,
                                group_h - 8.0 * s,
                            ];
                            let name_max =
                                (add_rect[0] - count_w - mark_w - 28.0 * s).max(20.0 * s);
                            let upper = mg.name.to_ascii_uppercase();
                            let g_base = baseline_center(cy, group_h, xs_px);
                            let nw = text.draw_elided(
                                dl,
                                FontFace::Mono,
                                xs_px,
                                25.0 * s,
                                g_base,
                                name_max,
                                to_u32(if is_sel { pal.fg } else { pal.mut_fg }),
                                &upper,
                            );
                            let count_x = 25.0 * s + nw + 5.0 * s;
                            text.draw_line(
                                dl,
                                FontFace::Mono,
                                xs_px,
                                count_x,
                                g_base,
                                count_w,
                                to_u32(pal.mut_fg),
                                &count_str,
                            );
                            if let Some(ref ms) = mark_str {
                                text.draw_line(
                                    dl,
                                    FontFace::MonoBold,
                                    xs_px,
                                    count_x + count_w - 1.0 * s,
                                    g_base,
                                    mark_w,
                                    to_u32(pal.acc),
                                    ms,
                                );
                            }
                            let add_target = HitTarget::GroupAddBtn(merged_idx);
                            let add_hov = self.hovered.as_ref() == Some(&add_target);
                            if add_hov {
                                dl.rect(
                                    add_rect[0],
                                    add_rect[1],
                                    add_rect[2],
                                    add_rect[3],
                                    R_CTRL * s,
                                    zone_tint_u32(pal.hov, rail_a),
                                );
                            }
                            draw_icon_centered(
                                text,
                                dl,
                                AgIcon::Plus,
                                add_rect[0] + add_rect[2] * 0.5,
                                add_rect[1] + add_rect[3] * 0.5,
                                11.0,
                                s,
                                to_u32(if add_hov { pal.fg } else { pal.mut_fg }),
                            );
                            self.hits.push_clipped(
                                [0.0, cy, rail_w - 30.0 * s, group_h],
                                self.rail_viewport,
                                target,
                            );
                            self.hits
                                .push_clipped(add_rect, self.rail_viewport, add_target);
                        }
                        cy += group_h;
                    }
                    RailItem::SessionRow { sess_idx, indented } => {
                        if cy + sess_h >= list_y
                            && cy <= list_y + list_h
                            && let Some(sess) = self.status.sessions.get(sess_idx)
                        {
                            let is_active = self.active_session_idx() == Some(sess_idx);
                            let is_sel = idx == self.selected_idx;
                            let is_marked =
                                self.is_session_marked(sess.effective_host(), &sess.id);
                            let target = HitTarget::SessionRow(sess_idx);
                            let is_hov = self.hovered.as_ref() == Some(&target);
                            let is_drag_src = active_drag.as_ref().is_some_and(|d| {
                                d.sess_id == sess.id
                                    && d.sess_host.eq_ignore_ascii_case(sess.effective_host())
                            });
                            let host_online = self.status.host_is_online(sess.effective_host());
                            let dim = if is_drag_src {
                                0.38
                            } else if !host_online {
                                0.52
                            } else {
                                1.0
                            };

                            let row_x = if indented { 10.0 * s } else { 6.0 * s };
                            let row_w = rail_w - row_x - 8.0 * s;

                            if is_marked {
                                let tint_amt = if is_sel && self.focus == FocusMode::Nav {
                                    0.28
                                } else {
                                    0.16
                                };
                                let fill = modulate_alpha(
                                    zone_tint_u32(mix_rgba(pal.sel, pal.acc, tint_amt), rail_a),
                                    dim,
                                );
                                let border = modulate_alpha(to_u32(with_alpha(pal.acc, 0.42)), dim);
                                dl.rect_bordered(
                                    row_x,
                                    cy + 1.0 * s,
                                    row_w,
                                    sess_h - 2.0 * s,
                                    R_CTRL * s,
                                    fill,
                                    bdr,
                                    border,
                                );
                            } else if is_active || is_sel || is_hov {
                                let base = if is_active || (is_sel && self.focus == FocusMode::Nav)
                                {
                                    zone_tint_u32(pal.sel, rail_a)
                                } else {
                                    zone_tint_u32(pal.hov, rail_a)
                                };
                                let fill = modulate_alpha(base, dim);
                                dl.rect(
                                    row_x,
                                    cy + 1.0 * s,
                                    row_w,
                                    sess_h - 2.0 * s,
                                    R_CTRL * s,
                                    fill,
                                );
                            }
                            let show_bar = if self.focus == FocusMode::Nav {
                                is_sel
                            } else {
                                is_active
                            };
                            if is_marked {
                                dl.rect(
                                    row_x,
                                    cy + 3.0 * s,
                                    (ACCENT_BAR_W * s).max(2.0),
                                    sess_h - 6.0 * s,
                                    1.0 * s,
                                    modulate_alpha(to_u32(pal.acc), dim),
                                );
                            } else if show_bar {
                                let bar_col = if self.focus == FocusMode::Nav {
                                    to_u32(pal.acc)
                                } else {
                                    to_u32(with_alpha(pal.mut_fg, 0.72))
                                };
                                dl.rect(
                                    row_x,
                                    cy + 6.0 * s,
                                    (ACCENT_BAR_W * s).max(2.0),
                                    sess_h - 12.0 * s,
                                    1.0 * s,
                                    modulate_alpha(bar_col, dim),
                                );
                            }

                            let st_col = if host_online {
                                modulate_alpha(status_color(sess.status, pal), dim)
                            } else {
                                modulate_alpha(to_u32(pal.mut_fg), dim)
                            };
                            let glyph_cx = row_x + 14.0 * s;
                            let glyph_cy = cy + 15.0 * s;
                            if host_online && sess.status.is_active() {
                                self.any_visible_throbber = true;
                                draw_throbber(
                                    dl,
                                    glyph_cx,
                                    glyph_cy,
                                    11.5 * s,
                                    self.anim_tick,
                                    st_col,
                                );
                            } else {
                                let glyph = if host_online {
                                    sess.status.glyph()
                                } else {
                                    "○"
                                };
                                text.draw_line(
                                    dl,
                                    FontFace::Mono,
                                    TEXT_SM * s,
                                    glyph_cx - 4.0 * s,
                                    glyph_cy + 4.0 * s,
                                    14.0 * s,
                                    st_col,
                                    glyph,
                                );
                            }

                            let badge = find_tool(&sess.tool).map(|t| t.badge).unwrap_or("AG");
                            let age = format_age(sess.updated_at, now);
                            let mut right_cursor = row_x + row_w - 8.0 * s;
                            let line1_base = cy + 18.5 * s;

                            // Quiet unboxed WAIT / ERR / OFFLINE alongside muted {age}.
                            let attn_tag = if !host_online {
                                Some("OFFLINE")
                            } else {
                                match sess.status {
                                    SessionStatus::Waiting => Some("WAIT"),
                                    SessionStatus::Errored => Some("ERR"),
                                    _ => None,
                                }
                            };
                            if let Some(tag) = attn_tag
                                && row_w > 155.0 * s
                            {
                                let age_w = text.measure(FontFace::Mono, xs_px, &age);
                                let age_x = right_cursor - age_w;
                                text.draw_line(
                                    dl,
                                    FontFace::Mono,
                                    xs_px,
                                    age_x,
                                    line1_base,
                                    age_w + 4.0 * s,
                                    modulate_alpha(to_u32(pal.mut_fg), dim),
                                    &age,
                                );
                                let tag_w = text.measure(FontFace::MonoBold, xs_px, tag);
                                let tag_x = age_x - tag_w - 6.0 * s;
                                text.draw_line(
                                    dl,
                                    FontFace::MonoBold,
                                    xs_px,
                                    tag_x,
                                    line1_base,
                                    tag_w + 4.0 * s,
                                    st_col,
                                    tag,
                                );
                                right_cursor = tag_x - 6.0 * s;
                            } else {
                                let meta = format!("{badge} {age}");
                                let meta_w = text.measure(FontFace::Mono, xs_px, &meta);
                                let meta_x = right_cursor - meta_w;
                                text.draw_line(
                                    dl,
                                    FontFace::Mono,
                                    xs_px,
                                    meta_x,
                                    line1_base,
                                    meta_w + 4.0 * s,
                                    modulate_alpha(to_u32(pal.mut_fg), dim),
                                    &meta,
                                );
                                right_cursor = meta_x - 6.0 * s;
                            }

                            let name_col = modulate_alpha(
                                if sess.status == SessionStatus::Dead || !host_online {
                                    to_u32(pal.mut_fg)
                                } else {
                                    to_u32(pal.fg)
                                },
                                dim,
                            );
                            let name_max = (right_cursor - (row_x + 25.0 * s)).max(12.0 * s);
                            text.draw_elided(
                                dl,
                                FontFace::UiSemiBold,
                                md_px,
                                row_x + 25.0 * s,
                                line1_base,
                                name_max,
                                name_col,
                                &sess.name,
                            );

                            // Line 2: optional compact host badge (when multi-host or remote) + `⎇ wt` + summary/dir.
                            let mut sub_x = row_x + 25.0 * s;
                            let mut sub_right = row_x + row_w - 8.0 * s;
                            let sub_col = modulate_alpha(to_u32(pal.mut_fg), dim);
                            let sub_base = cy + 34.5 * s;

                            // Muted image icon + count at the end of the row for sessions with images.
                            if sess.media_count > 0 {
                                let count = sess.media_count.to_string();
                                let count_w = text.measure(FontFace::Mono, xs_px, &count);
                                let icon_w = 12.0 * s;
                                let badge_x = sub_right - count_w - icon_w - 3.0 * s;
                                if badge_x > sub_x + 40.0 * s {
                                    draw_icon_centered(
                                        text,
                                        dl,
                                        AgIcon::Image,
                                        badge_x + icon_w * 0.5,
                                        sub_base - xs_px * 0.36,
                                        11.0,
                                        s,
                                        sub_col,
                                    );
                                    text.draw_line(
                                        dl,
                                        FontFace::Mono,
                                        xs_px,
                                        sub_right - count_w,
                                        sub_base,
                                        count_w + 2.0 * s,
                                        sub_col,
                                        &count,
                                    );
                                    sub_right = badge_x - 6.0 * s;
                                }
                            }

                            if self.status.is_multi_host()
                                && (self.visible_host_count() > 1 || !sess.is_local())
                            {
                                let hname = sess.effective_host();
                                let hinfo = self.status.find_host(hname);
                                let hcol = host_accent_rgba(hinfo, pal);
                                let hw = text.measure(FontFace::MonoBold, xs_px, hname) + 8.0 * s;
                                if sub_x + hw + 14.0 * s < sub_right {
                                    let pill_h = 13.5 * s;
                                    let pill_y = cy + 24.5 * s;
                                    dl.rect(
                                        sub_x,
                                        pill_y,
                                        hw,
                                        pill_h,
                                        (R_CTRL * 0.75) * s,
                                        modulate_alpha(to_u32(with_alpha(hcol, 0.16)), dim),
                                    );
                                    text.draw_line(
                                        dl,
                                        FontFace::MonoBold,
                                        xs_px,
                                        sub_x + 4.0 * s,
                                        baseline_center(pill_y, pill_h, xs_px),
                                        hw - 6.0 * s,
                                        modulate_alpha(to_u32(hcol), dim),
                                        hname,
                                    );
                                    sub_x += hw + 6.0 * s;
                                }
                            }

                            let sub_max = (sub_right - sub_x).max(16.0 * s);
                            let body = if !sess.summary.is_empty() {
                                sess.summary.as_str()
                            } else {
                                ""
                            };
                            let wt_prefix = if sess.worktree_branch.is_some() {
                                if row_w > 210.0 * s { "⎇ wt · " } else { "⎇ " }
                            } else {
                                ""
                            };
                            if !body.is_empty() {
                                if wt_prefix.is_empty() {
                                    text.draw_elided(
                                        dl, FontFace::Mono, xs_px, sub_x, sub_base, sub_max,
                                        sub_col, body,
                                    );
                                } else {
                                    let combined = format!("{wt_prefix}{body}");
                                    text.draw_elided(
                                        dl, FontFace::Mono, xs_px, sub_x, sub_base, sub_max,
                                        sub_col, &combined,
                                    );
                                }
                            } else {
                                let short_dir = self
                                    .status
                                    .shorten_path_for_host(sess.effective_host(), &sess.directory);
                                if wt_prefix.is_empty() {
                                    text.draw_elided(
                                        dl, FontFace::Mono, xs_px, sub_x, sub_base, sub_max,
                                        sub_col, &short_dir,
                                    );
                                } else {
                                    let combined = format!("{wt_prefix}{short_dir}");
                                    text.draw_elided(
                                        dl, FontFace::Mono, xs_px, sub_x, sub_base, sub_max,
                                        sub_col, &combined,
                                    );
                                }
                            }

                            self.hits.push_clipped(
                                [row_x, cy, row_w, sess_h],
                                self.rail_viewport,
                                target,
                            );
                        }
                        cy += sess_h;
                    }
                }
            }
            if drop_marker_idx == Some(self.rail_items.len()) {
                dl.rect(
                    8.0 * s,
                    cy - bdr,
                    rail_w - 16.0 * s,
                    (ACCENT_BAR_W * s).max(2.0),
                    1.0 * s,
                    to_u32(pal.acc),
                );
            }
        }

        // Explicit ungrouped-root drop zone + floating drag pill while dragging a session row.
        if let Some(drag) = active_drag {
            let zone_h = 24.0 * s;
            let zx = 6.0 * s;
            let zy = list_y + 3.0 * s;
            let zw = (rail_w - 14.0 * s).max(40.0 * s);
            let zfill = if drag.drop_to_root {
                to_u32(mix_rgba(pal.sec, pal.acc, 0.25))
            } else {
                to_u32(with_alpha(pal.bg, 0.92))
            };
            dl.rect_bordered(
                zx,
                zy,
                zw,
                zone_h,
                R_CTRL * s,
                zfill,
                bdr,
                to_u32(if drag.drop_to_root { pal.acc } else { pal.bdr }),
            );
            let xs_px = TEXT_XS * s;
            text.draw_elided(
                dl,
                FontFace::MonoBold,
                xs_px,
                zx + 8.0 * s,
                baseline_center(zy, zone_h, xs_px),
                zw - 16.0 * s,
                to_u32(if drag.drop_to_root {
                    pal.fg
                } else {
                    pal.mut_fg
                }),
                "Drop here → Ungrouped root",
            );

            // Floating drag pill tracking pointer Y.
            let pill_h = 26.0 * s;
            let pill_w = (rail_w - 22.0 * s).max(80.0 * s);
            let pill_x = 11.0 * s;
            let pill_y = (self.mouse_y - pill_h * 0.5)
                .clamp(list_y + 2.0 * s, (list_y + list_h - pill_h - 2.0 * s).max(list_y));
            dl.rect(
                pill_x + 2.0 * s,
                pill_y + 3.0 * s,
                pill_w,
                pill_h,
                R_CTRL * s,
                rgba(0, 0, 0, if pal.light { 36 } else { 110 }),
            );
            dl.rect_bordered(
                pill_x,
                pill_y,
                pill_w,
                pill_h,
                R_CTRL * s,
                to_u32(pal.sel),
                (1.5 * s).max(1.0),
                to_u32(pal.acc),
            );
            let sm_px = TEXT_SM * s;
            text.draw_elided(
                dl,
                FontFace::UiSemiBold,
                sm_px,
                pill_x + 10.0 * s,
                baseline_center(pill_y, pill_h, sm_px),
                pill_w - 20.0 * s,
                to_u32(pal.fg),
                &drag.sess_name,
            );
        }

        self.rail_scrollbar = if total_h > list_h + 1.0 {
            ScrollbarGeom::compute(
                rail_w - 6.0 * s,
                list_y + 4.0 * s,
                3.5 * s,
                (list_h - 8.0 * s).max(1.0),
                total_h - 8.0 * s,
                self.rail_scroll,
                24.0 * s,
            )
        } else {
            None
        };
        if let Some(sb) = self.rail_scrollbar {
            let sb_active = self.dragging_rail_scrollbar.is_some()
                || matches!(self.hovered, Some(HitTarget::RailScrollbar));
            dl.rect(
                sb.thumb[0],
                sb.thumb[1],
                sb.thumb[2],
                sb.thumb[3],
                1.75 * s,
                to_u32(if sb_active {
                    with_alpha(pal.fg, 0.72)
                } else {
                    with_alpha(pal.mut_fg, 0.48)
                }),
            );
            self.hits.push(
                [rail_w - 11.0 * s, list_y, 10.0 * s, list_h],
                HitTarget::RailScrollbar,
            );
        }

        dl.pop_clip();
    }

    fn draw_main_header(&mut self, ctx: &mut RenderCtx<'_>, x: f32, w: f32, header_h: f32) {
        let RenderCtx {
            text,
            dl,
            pal,
            s,
            alphas,
        } = ctx;
        let s = *s;
        let header_a = alphas.header;
        let bdr = (1.0 * s).max(1.0);
        dl.rect(x, 0.0, w, header_h, R_NONE, to_u32(with_alpha(pal.bg, header_a)));
        dl.rect(x, header_h - bdr, w, bdr, R_NONE, to_u32(pal.bdr));

        let sb_rect = [x + 8.0 * s, (header_h - 24.0 * s) * 0.5, 24.0 * s, 24.0 * s];
        let sb_hov = matches!(self.hovered, Some(HitTarget::ToggleRail));
        if sb_hov {
            dl.rect(
                sb_rect[0],
                sb_rect[1],
                sb_rect[2],
                sb_rect[3],
                R_CTRL * s,
                zone_tint_u32(pal.hov, header_a),
            );
        }
        draw_icon_centered(
            text,
            dl,
            AgIcon::Sidebar,
            sb_rect[0] + sb_rect[2] * 0.5,
            sb_rect[1] + sb_rect[3] * 0.5,
            14.0,
            s,
            to_u32(if sb_hov { pal.fg } else { pal.mut_fg }),
        );
        self.hits.push(sb_rect, HitTarget::ToggleRail);

        let active_idx = self.active_session_idx();

        let sm_px = TEXT_SM * s;
        let Some(aidx) = active_idx else {
            text.draw_line(
                dl,
                FontFace::Mono,
                sm_px,
                x + 40.0 * s,
                baseline_center(0.0, header_h, sm_px),
                (w - 50.0 * s).max(20.0 * s),
                to_u32(pal.mut_fg),
                "No active session",
            );
            return;
        };

        let sess_alive = self.status.sessions[aidx].status.is_alive();
        let compact_btns = w < 460.0 * s;

        let mut rx = x + w - 10.0 * s;
        let btn_h = 24.0 * s;
        let btn_y = (header_h - btn_h) * 0.5;
        let btns_min_x = x + 40.0 * s;

        // Calm borderless ghost workflow controls: Diff (always) + Revive (only when Dead).
        let mut actions: Vec<(AgIcon, &str, HitTarget)> = Vec::with_capacity(2);
        actions.push((AgIcon::Diff, "Diff", HitTarget::ActionDiff));
        if !sess_alive {
            actions.push((AgIcon::Revive, "Revive", HitTarget::ActionKillOrRevive));
        }

        for (icon, label, target) in actions {
            let bw = if compact_btns {
                24.0 * s
            } else {
                text.measure(FontFace::Mono, sm_px, label) + 28.0 * s
            };
            if rx - bw < btns_min_x {
                break;
            }
            rx -= bw;
            let rect = [rx, btn_y, bw, btn_h];
            let hov = self.hovered.as_ref() == Some(&target);
            if hov {
                dl.rect(
                    rect[0],
                    rect[1],
                    rect[2],
                    rect[3],
                    R_CTRL * s,
                    zone_tint_u32(pal.hov, header_a),
                );
            }
            let fg = to_u32(if hov { pal.fg } else { pal.mut_fg });
            if compact_btns {
                draw_icon_centered(
                    text,
                    dl,
                    icon,
                    rect[0] + bw * 0.5,
                    rect[1] + btn_h * 0.5,
                    12.0,
                    s,
                    fg,
                );
            } else {
                draw_icon_centered(
                    text,
                    dl,
                    icon,
                    rect[0] + 11.0 * s,
                    rect[1] + btn_h * 0.5,
                    12.0,
                    s,
                    fg,
                );
                text.draw_line(
                    dl,
                    FontFace::Mono,
                    sm_px,
                    rect[0] + 21.0 * s,
                    baseline_center(rect[1], btn_h, sm_px),
                    bw - 24.0 * s,
                    fg,
                    label,
                );
            }
            self.hits.push(rect, target);
            rx -= 4.0 * s;
        }

        // Left: [ToggleRail] session_name  [host]  ⎇ branch  ~/dir_short
        let mut lx = x + 38.0 * s;
        let max_lx = (rx - 10.0 * s).max(lx);
        let md_px = TEXT_MD * s;
        let xs_px = TEXT_XS * s;

        if lx + 20.0 * s < max_lx {
            let sess = &self.status.sessions[aidx];
            let nw = text.draw_elided(
                dl,
                FontFace::UiSemiBold,
                md_px,
                lx,
                baseline_center(0.0, header_h, md_px),
                max_lx - lx,
                to_u32(pal.fg),
                &sess.name,
            );
            lx += nw + 10.0 * s;

            if self.status.is_multi_host() && (!sess.is_local() || self.visible_host_count() > 1) {
                let hname = sess.effective_host();
                let hinfo = self.status.find_host(hname);
                let hcol = host_accent_rgba(hinfo, pal);
                let pill_w = text.measure(FontFace::MonoBold, xs_px, hname) + 14.0 * s;
                let pill_h = 18.0 * s;
                let pill_y = (header_h - pill_h) * 0.5;
                if lx + pill_w < max_lx {
                    dl.rect_bordered(
                        lx,
                        pill_y,
                        pill_w,
                        pill_h,
                        R_CTRL * s,
                        to_u32(with_alpha(hcol, 0.14)),
                        bdr,
                        to_u32(with_alpha(hcol, 0.45)),
                    );
                    text.draw_line(
                        dl,
                        FontFace::MonoBold,
                        xs_px,
                        lx + 7.0 * s,
                        baseline_center(pill_y, pill_h, xs_px),
                        pill_w - 10.0 * s,
                        to_u32(hcol),
                        hname,
                    );
                    lx += pill_w + 10.0 * s;
                }
            }

            if lx + 40.0 * s < max_lx {
                let dir_short = self
                    .status
                    .shorten_path_for_host(sess.effective_host(), &sess.directory);
                let meta = match sess.worktree_branch.as_deref() {
                    Some(b) => format!("⎇ {b}  {dir_short}"),
                    None => dir_short,
                };
                text.draw_elided(
                    dl,
                    FontFace::Mono,
                    sm_px,
                    lx,
                    baseline_center(0.0, header_h, sm_px),
                    max_lx - lx,
                    to_u32(pal.mut_fg),
                    &meta,
                );
            }
        }
    }

    fn draw_center_notice(
        &mut self,
        ctx: &mut RenderCtx<'_>,
        rect: [f32; 4],
        heading: &str,
        body: &str,
        show_dead_actions: bool,
    ) {
        let RenderCtx {
            text,
            dl,
            pal,
            s,
            alphas,
        } = ctx;
        let s = *s;
        let ovl_a = alphas.overlays;
        let bdr = (1.0 * s).max(1.0);
        let [x, y, w, h] = rect;
        let cw = (480.0 * s).min(w - 36.0 * s).max(220.0 * s);
        let ch = if show_dead_actions { 132.0 * s } else { 88.0 * s };
        let cx = x + (w - cw) * 0.5;
        let cy = y + (h - ch) * 0.5;
        dl.rect_bordered(
            cx,
            cy,
            cw,
            ch,
            R_SURFACE * s,
            to_u32(with_alpha(pal.sec, ovl_a)),
            bdr,
            to_u32(pal.bdr),
        );
        text.draw_elided(
            dl,
            FontFace::UiSemiBold,
            TEXT_MD * s,
            cx + 20.0 * s,
            cy + 30.0 * s,
            cw - 40.0 * s,
            to_u32(pal.fg),
            heading,
        );
        text.draw_elided(
            dl,
            FontFace::Mono,
            TEXT_SM * s,
            cx + 20.0 * s,
            cy + 56.0 * s,
            cw - 40.0 * s,
            to_u32(pal.mut_fg),
            body,
        );

        if show_dead_actions {
            let mut bx = cx + 20.0 * s;
            let by = cy + 82.0 * s;
            let bh = 28.0 * s;
            let sm_px = TEXT_SM * s;
            for (label, target, accent, danger) in [
                ("Revive (:v)", HitTarget::NoticeRevive, true, false),
                ("Restart (:R)", HitTarget::NoticeRestart, false, false),
                ("Delete (:rm)", HitTarget::NoticeDelete, false, true),
            ] {
                let face = if accent {
                    FontFace::MonoBold
                } else {
                    FontFace::Mono
                };
                let bw = text.measure(face, sm_px, label) + 22.0 * s;
                if bx + bw > cx + cw - 16.0 * s {
                    break;
                }
                let hov = self.hovered.as_ref() == Some(&target);
                let (fill, bc, fg) = if accent {
                    (
                        to_u32(if hov { with_alpha(pal.acc, 0.85) } else { pal.acc }),
                        to_u32(pal.acc),
                        to_u32(pal.acc_fg),
                    )
                } else if danger {
                    (
                        to_u32(if hov { pal.sel } else { pal.bg }),
                        to_u32(if hov { pal.err } else { pal.bdr }),
                        to_u32(pal.err),
                    )
                } else {
                    (
                        to_u32(if hov { pal.sel } else { pal.bg }),
                        to_u32(pal.bdr),
                        to_u32(if hov { pal.fg } else { pal.mut_fg }),
                    )
                };
                dl.rect_bordered(bx, by, bw, bh, R_CTRL * s, fill, bdr, bc);
                text.draw_line(
                    dl,
                    face,
                    sm_px,
                    bx + 11.0 * s,
                    baseline_center(by, bh, sm_px),
                    bw - 16.0 * s,
                    fg,
                    label,
                );
                self.hits.push([bx, by, bw, bh], target);
                bx += bw + 8.0 * s;
            }
        }
    }

    fn draw_welcome_surface(&mut self, ctx: &mut RenderCtx<'_>, rect: [f32; 4]) {
        let RenderCtx {
            text,
            dl,
            pal,
            s,
            alphas,
        } = ctx;
        let s = *s;
        let term_a = alphas.terminal;
        let bdr = (1.0 * s).max(1.0);
        let [x, y, w, h] = rect;
        let max_row_w = (w - 48.0 * s).max(180.0 * s);

        let lg_px = TEXT_LG * s;
        let sm_px = TEXT_SM * s;
        let xs_px = TEXT_XS * s;

        // Build detected tools subtitle (e.g. "claude · agy · shell").
        let installed: Vec<&str> = self
            .status
            .tools
            .iter()
            .filter(|t| t.installed)
            .map(|t| t.id.as_str())
            .collect();
        let tools_line = if installed.is_empty() {
            "shell".to_owned()
        } else {
            installed.join(" · ")
        };

        // Measure inline action buttons and lay out into 1 or 2 centered rows.
        let btn_defs = [
            ("New session", HitTarget::WelcomeNewSessionBtn, true),
            ("Import", HitTarget::WelcomeImportBtn, false),
            ("Shell", HitTarget::WelcomeNewShellBtn, false),
            ("New group", HitTarget::WelcomeNewGroupBtn, false),
        ];
        let gap = 8.0 * s;
        let bh = 28.0 * s;
        let measured: Vec<(&str, HitTarget, bool, f32)> = btn_defs
            .into_iter()
            .map(|(lbl, target, primary)| {
                let face = if primary {
                    FontFace::MonoBold
                } else {
                    FontFace::Mono
                };
                let bw = text.measure(face, sm_px, lbl) + 22.0 * s;
                (lbl, target, primary, bw)
            })
            .collect();

        let mut rows: Vec<Vec<usize>> = Vec::new();
        let mut cur_row: Vec<usize> = Vec::new();
        let mut cur_w = 0.0f32;
        for (i, (_, _, _, bw)) in measured.iter().enumerate() {
            let add_w = if cur_row.is_empty() { *bw } else { gap + *bw };
            if !cur_row.is_empty() && cur_w + add_w > max_row_w {
                rows.push(std::mem::take(&mut cur_row));
                cur_w = *bw;
                cur_row.push(i);
            } else {
                cur_w += add_w;
                cur_row.push(i);
            }
        }
        if !cur_row.is_empty() {
            rows.push(cur_row);
        }

        let btns_block_h = rows.len() as f32 * bh + (rows.len().saturating_sub(1) as f32) * gap;
        let total_h = 22.0 * s + 10.0 * s + 18.0 * s + 22.0 * s + btns_block_h + 22.0 * s + 16.0 * s;
        let top_y = y + (h - total_h) * 0.5;
        let center_x = x + w * 0.5;

        // 1. Quiet borderless brand wordmark directly on pal.bg
        let brand = "velterm";
        let brand_w = text.measure(FontFace::MonoBold, lg_px, brand);
        text.draw_line(
            dl,
            FontFace::MonoBold,
            lg_px,
            center_x - brand_w * 0.5,
            top_y + 16.0 * s,
            max_row_w,
            to_u32(pal.fg),
            brand,
        );

        // 2. Muted detected tools subtitle
        let tools_w = text.measure(FontFace::Mono, sm_px, &tools_line).min(max_row_w);
        text.draw_elided(
            dl,
            FontFace::Mono,
            sm_px,
            center_x - tools_w * 0.5,
            top_y + 42.0 * s,
            max_row_w,
            to_u32(pal.mut_fg),
            &tools_line,
        );

        // 3. Clean inline action buttons (wrapping cleanly on narrow windows)
        let mut ry = top_y + 66.0 * s;
        for row in rows {
            let row_w: f32 = row.iter().map(|&i| measured[i].3).sum::<f32>()
                + gap * (row.len().saturating_sub(1) as f32);
            let mut bx = center_x - row_w * 0.5;
            for idx in row {
                let (label, target, primary, bw) = measured[idx].clone();
                let hov = self.hovered.as_ref() == Some(&target);
                let face = if primary {
                    FontFace::MonoBold
                } else {
                    FontFace::Mono
                };
                if primary {
                    let fill = to_u32(if hov {
                        with_alpha(pal.acc, 0.85)
                    } else {
                        pal.acc
                    });
                    dl.rect_bordered(bx, ry, bw, bh, R_CTRL * s, fill, bdr, to_u32(pal.acc));
                } else {
                    dl.rect_bordered(
                        bx,
                        ry,
                        bw,
                        bh,
                        R_CTRL * s,
                        zone_tint_u32(if hov { pal.hov } else { pal.bg }, term_a),
                        bdr,
                        to_u32(pal.bdr),
                    );
                }
                let fg = if primary {
                    to_u32(pal.acc_fg)
                } else if hov {
                    to_u32(pal.fg)
                } else {
                    to_u32(pal.mut_fg)
                };
                text.draw_line(
                    dl,
                    face,
                    sm_px,
                    bx + 11.0 * s,
                    baseline_center(ry, bh, sm_px),
                    bw - 16.0 * s,
                    fg,
                    label,
                );
                self.hits.push([bx, ry, bw, bh], target);
                bx += bw + gap;
            }
            ry += bh + gap;
        }

        // 4. Single quiet hint line
        let hint = ": command · ? keys";
        let hint_w = text.measure(FontFace::Mono, xs_px, hint).min(max_row_w);
        text.draw_elided(
            dl,
            FontFace::Mono,
            xs_px,
            center_x - hint_w * 0.5,
            ry + 18.0 * s,
            max_row_w,
            to_u32(pal.ph),
            hint,
        );
    }

    fn draw_overlay(&mut self, ctx: &mut RenderCtx<'_>, w: f32, h: f32) {
        let s = ctx.s;
        let ovl_a = ctx.alphas.overlays;
        let base_scrim = if ctx.pal.light {
            rgba(18, 16, 14, 90)
        } else {
            rgba(0, 0, 0, 150)
        };
        let scrim = modulate_alpha(base_scrim, ctx.alphas.scrim);
        if (scrim & 0xFF) > 0 {
            ctx.dl.rect(0.0, 0.0, w, h, 0.0, scrim);
        }
        self.hits.push([0.0, 0.0, w, h], HitTarget::ModalBackdrop);

        let mut ov = std::mem::replace(&mut self.overlay, Overlay::None);
        match &mut ov {
            Overlay::DiffReview(dv) => {
                let (vis_rows, file_pane_rect) = self.draw_diff_review_modal(ctx, w, h, dv);
                dv.diff_visible_rows = vis_rows;
                dv.file_pane_rect = file_pane_rect;
            }
            Overlay::Media(gv) => {
                let (vis_rows, list_rect) = self.draw_media_gallery_modal(ctx, w, h, gv);
                gv.list_visible_rows = vis_rows;
                gv.list_rect = list_rect;
            }
            Overlay::ImportSessions(iv) => {
                iv.visible_rows = self.draw_import_modal(ctx, w, h, iv);
            }
            Overlay::CommandBar { .. } | Overlay::None => {}
            Overlay::NewSession {
                host_id,
                tool_idx,
                name,
                directory,
                group_idx,
                prompt,
                worktree,
                saved_idx,
                field,
                scroll_y,
                ..
            } => {
                let host_id = host_id.clone();
                let tool_idx = *tool_idx;
                let group_idx = *group_idx;
                let worktree = *worktree;
                let saved_idx = *saved_idx;
                let field = *field;
                let bdr = (1.0 * s).max(1.0);
                let mw = (560.0 * s).min(w - 36.0 * s).max(260.0 * s);
                let chip_start_x = (w - mw) * 0.5 + 96.0 * s;
                let chip_max_x = (w - mw) * 0.5 + mw - 20.0 * s;
                let sm_px = TEXT_SM * s;
                let multi_host = self.status.is_multi_host();
                let host_rows = if multi_host {
                    let mut rows = 1usize;
                    let mut px = chip_start_x;
                    for h in &self.status.hosts {
                        let cw = ctx.text.measure(FontFace::MonoBold, sm_px, &h.id) + 16.0 * s;
                        if px + cw > chip_max_x && px > chip_start_x {
                            rows += 1;
                            px = chip_start_x;
                        }
                        px += cw + 6.0 * s;
                    }
                    rows
                } else {
                    0
                };
                let host_section_h = if host_rows > 0 {
                    host_rows as f32 * 28.0 * s + 8.0 * s
                } else {
                    0.0
                };
                let host_tools = self.tools_for_host(&host_id).to_vec();
                let mut chip_rows = 1usize;
                let mut probe_x = chip_start_x;
                for t in &host_tools {
                    if !t.installed {
                        continue;
                    }
                    let cw = ctx.text.measure(FontFace::MonoBold, sm_px, &t.id) + 16.0 * s;
                    if probe_x + cw > chip_max_x && probe_x > chip_start_x {
                        chip_rows += 1;
                        probe_x = chip_start_x;
                    }
                    probe_x += cw + 6.0 * s;
                }
                let extra_chip_h = (chip_rows.saturating_sub(1) as f32) * 28.0 * s;
                let header_h = 44.0 * s;
                let footer_h = MODAL_FOOTER_H * s;
                let natural_mh = 418.0 * s + extra_chip_h + host_section_h;
                let mh = natural_mh.min((h - 32.0 * s).max(180.0 * s));
                let mx = (w - mw) * 0.5;
                let my = (h - mh) * 0.5;
                let body_top = my + header_h;
                let body_h = (mh - header_h - footer_h).max(40.0 * s);
                let content_h = (natural_mh - header_h - footer_h).max(body_h);
                let max_scroll = (content_h - body_h).max(0.0);
                let clamped_scroll = scroll_y.clamp(0.0, max_scroll);
                *scroll_y = clamped_scroll;

                ctx.dl.rect_bordered(
                    mx,
                    my,
                    mw,
                    mh,
                    R_SURFACE * s,
                    to_u32(with_alpha(ctx.pal.sec, ovl_a)),
                    bdr,
                    to_u32(ctx.pal.bdr),
                );
                self.hits.push([mx, my, mw, mh], HitTarget::ModalBody);
                let lg_px = TEXT_LG * s;
                ctx.text.draw_line(
                    ctx.dl,
                    FontFace::UiSemiBold,
                    lg_px,
                    mx + 20.0 * s,
                    baseline_center(my, header_h, lg_px),
                    mw - 40.0 * s,
                    to_u32(ctx.pal.fg),
                    "New session",
                );

                let clip = [mx + 2.0 * s, body_top, mw - 4.0 * s, body_h];
                ctx.dl.push_clip(clip[0], clip[1], clip[2], clip[3]);

                let chip_h = 24.0 * s;
                let mut cur_y = body_top + 4.0 * s - clamped_scroll;
                let xs_px = TEXT_XS * s;

                if multi_host {
                    ctx.text.draw_line(
                        ctx.dl,
                        FontFace::Mono,
                        xs_px,
                        mx + 20.0 * s,
                        baseline_center(cur_y, chip_h, xs_px),
                        72.0 * s,
                        to_u32(ctx.pal.mut_fg),
                        "HOST",
                    );
                    let mut hx = mx + 96.0 * s;
                    let mut hy = cur_y;
                    for (hi, hinfo) in self.status.hosts.iter().enumerate() {
                        let sel = hinfo.id.eq_ignore_ascii_case(&host_id);
                        let face = if sel {
                            FontFace::MonoBold
                        } else {
                            FontFace::Mono
                        };
                        let cw = ctx.text.measure(FontFace::MonoBold, sm_px, &hinfo.id) + 16.0 * s;
                        if hx + cw > mx + mw - 20.0 * s && hx > mx + 96.0 * s {
                            hx = mx + 96.0 * s;
                            hy += 28.0 * s;
                        }
                        let target = HitTarget::ModalHost(hi);
                        let hov = self.hovered.as_ref() == Some(&target);
                        let rect = [hx, hy, cw, chip_h];
                        let hdim = if hinfo.state.is_online() { 1.0 } else { 0.55 };
                        ctx.dl.rect_bordered(
                            rect[0],
                            rect[1],
                            rect[2],
                            rect[3],
                            R_CTRL * s,
                            modulate_alpha(
                                to_u32(if sel {
                                    ctx.pal.sel
                                } else if hov {
                                    ctx.pal.hov
                                } else {
                                    ctx.pal.bg
                                }),
                                hdim,
                            ),
                            bdr,
                            to_u32(if sel { ctx.pal.acc } else { ctx.pal.bdr }),
                        );
                        ctx.text.draw_line(
                            ctx.dl,
                            face,
                            sm_px,
                            hx + 8.0 * s,
                            baseline_center(hy, chip_h, sm_px),
                            cw - 12.0 * s,
                            modulate_alpha(
                                to_u32(if sel || hov {
                                    ctx.pal.fg
                                } else {
                                    ctx.pal.mut_fg
                                }),
                                hdim,
                            ),
                            &hinfo.id,
                        );
                        self.hits.push_clipped(rect, clip, target);
                        hx += cw + 6.0 * s;
                    }
                    cur_y = hy + chip_h + 12.0 * s;
                }

                let chip_top = cur_y;
                ctx.text.draw_line(
                    ctx.dl,
                    FontFace::Mono,
                    xs_px,
                    mx + 20.0 * s,
                    baseline_center(chip_top, chip_h, xs_px),
                    72.0 * s,
                    to_u32(if field == 0 { ctx.pal.fg } else { ctx.pal.mut_fg }),
                    "TOOL",
                );
                let mut tx = mx + 96.0 * s;
                let mut ty = chip_top;
                for (i, t) in host_tools.iter().enumerate() {
                    if !t.installed {
                        continue;
                    }
                    let sel = i == tool_idx;
                    let face = if sel {
                        FontFace::MonoBold
                    } else {
                        FontFace::Mono
                    };
                    let cw = ctx.text.measure(FontFace::MonoBold, sm_px, &t.id) + 16.0 * s;
                    if tx + cw > mx + mw - 20.0 * s && tx > mx + 96.0 * s {
                        tx = mx + 96.0 * s;
                        ty += 28.0 * s;
                    }
                    let target = HitTarget::ModalTool(i);
                    let hov = self.hovered.as_ref() == Some(&target);
                    let rect = [tx, ty, cw, chip_h];
                    ctx.dl.rect_bordered(
                        rect[0],
                        rect[1],
                        rect[2],
                        rect[3],
                        R_CTRL * s,
                        to_u32(if sel {
                            ctx.pal.sel
                        } else if hov {
                            ctx.pal.hov
                        } else {
                            ctx.pal.bg
                        }),
                        bdr,
                        to_u32(if sel { ctx.pal.acc } else { ctx.pal.bdr }),
                    );
                    ctx.text.draw_line(
                        ctx.dl,
                        face,
                        sm_px,
                        tx + 8.0 * s,
                        baseline_center(ty, chip_h, sm_px),
                        cw - 12.0 * s,
                        to_u32(if sel || hov {
                            ctx.pal.fg
                        } else {
                            ctx.pal.mut_fg
                        }),
                        &t.id,
                    );
                    self.hits.push_clipped(rect, clip, target);
                    tx += cw + 6.0 * s;
                }

                let host_groups = self.groups_for_host(&host_id);
                let group_label: String = if group_idx == 0 {
                    "Ungrouped".to_owned()
                } else {
                    host_groups
                        .get(group_idx - 1)
                        .map(|g| g.name.clone())
                        .unwrap_or_else(|| "Ungrouped".to_owned())
                };
                let wt_label = if worktree { "On (ag/<name>)" } else { "Off" };
                let saved_label = if saved_idx == 0 {
                    "None".to_owned()
                } else {
                    self.status
                        .saved_prompts
                        .get(saved_idx - 1)
                        .map(|p| {
                            let first = p.body.lines().next().unwrap_or("");
                            if first.is_empty() {
                                p.name.clone()
                            } else {
                                format!("{} — {first}", p.name)
                            }
                        })
                        .unwrap_or_else(|| "None".to_owned())
                };

                let mut ry = ty + chip_h + 14.0 * s;
                let rows: [(usize, &str, ModalFieldValue<'_>, &str); 6] = [
                    (
                        1,
                        "NAME",
                        ModalFieldValue::Editable(name),
                        "auto from directory",
                    ),
                    (2, "DIR", ModalFieldValue::Editable(directory), "~/project"),
                    (3, "GROUP", ModalFieldValue::Picker(&group_label), ""),
                    (
                        4,
                        "WORKTREE",
                        ModalFieldValue::Toggle {
                            checked: worktree,
                            label: wt_label,
                        },
                        "",
                    ),
                    (5, "SAVED", ModalFieldValue::Picker(&saved_label), ""),
                    (
                        6,
                        "PROMPT",
                        ModalFieldValue::Editable(prompt),
                        "optional starting prompt",
                    ),
                ];
                for (fidx, lbl, val, ph) in rows {
                    draw_modal_input(
                        &mut self.hits,
                        ctx,
                        [mx + 20.0 * s, ry, mw - 40.0 * s],
                        ModalInput {
                            label: lbl,
                            value: val,
                            placeholder: ph,
                            focused: field == fidx,
                            field_idx: fidx,
                        },
                        Some(clip),
                    );
                    ry += 44.0 * s;
                }
                if max_scroll > 1.0
                    && let Some(sb) = ScrollbarGeom::compute(
                        mx + mw - 6.0 * s,
                        body_top + 4.0 * s,
                        3.0 * s,
                        (body_h - 8.0 * s).max(1.0),
                        content_h,
                        clamped_scroll,
                        20.0 * s,
                    )
                {
                    ctx.dl.rect(
                        sb.thumb[0],
                        sb.thumb[1],
                        sb.thumb[2],
                        sb.thumb[3],
                        1.5 * s,
                        to_u32(with_alpha(ctx.pal.mut_fg, 0.5)),
                    );
                }
                ctx.dl.pop_clip();

                self.draw_modal_footer(
                    ctx,
                    [mx, my + mh - footer_h, mw],
                    "Spawn",
                    "Tab next · Space/←/→ cycle · Enter spawn",
                    false,
                );
            }
            Overlay::NewGroup {
                host_id,
                name,
                directory,
                field,
            } => {
                let host_id = host_id.clone();
                let field = *field;
                let bdr = (1.0 * s).max(1.0);
                let header_h = 44.0 * s;
                let footer_h = MODAL_FOOTER_H * s;
                let mw = (460.0 * s).min(w - 36.0 * s).max(240.0 * s);
                let sm_px = TEXT_SM * s;
                let xs_px = TEXT_XS * s;
                let multi_host = self.status.is_multi_host();
                let host_rows = if multi_host {
                    let mut rows = 1usize;
                    let mut px = 96.0 * s;
                    let max_x = mw - 20.0 * s;
                    for h in &self.status.hosts {
                        let cw = ctx.text.measure(FontFace::MonoBold, sm_px, &h.id) + 16.0 * s;
                        if px + cw > max_x && px > 96.0 * s {
                            rows += 1;
                            px = 96.0 * s;
                        }
                        px += cw + 6.0 * s;
                    }
                    rows
                } else {
                    0
                };
                let host_h = if host_rows > 0 {
                    host_rows as f32 * 28.0 * s + 10.0 * s
                } else {
                    0.0
                };
                let mh = 212.0 * s + host_h;
                let mx = (w - mw) * 0.5;
                let my = (h - mh) * 0.5;
                ctx.dl.rect_bordered(
                    mx,
                    my,
                    mw,
                    mh,
                    R_SURFACE * s,
                    to_u32(with_alpha(ctx.pal.sec, ovl_a)),
                    bdr,
                    to_u32(ctx.pal.bdr),
                );
                self.hits.push([mx, my, mw, mh], HitTarget::ModalBody);
                let lg_px = TEXT_LG * s;
                ctx.text.draw_line(
                    ctx.dl,
                    FontFace::UiSemiBold,
                    lg_px,
                    mx + 20.0 * s,
                    baseline_center(my, header_h, lg_px),
                    mw - 40.0 * s,
                    to_u32(ctx.pal.fg),
                    "New group",
                );
                let mut cur_y = my + 54.0 * s;
                if multi_host {
                    let chip_h = 24.0 * s;
                    ctx.text.draw_line(
                        ctx.dl,
                        FontFace::Mono,
                        xs_px,
                        mx + 20.0 * s,
                        baseline_center(cur_y, chip_h, xs_px),
                        72.0 * s,
                        to_u32(ctx.pal.mut_fg),
                        "HOST",
                    );
                    let mut hx = mx + 96.0 * s;
                    let mut hy = cur_y;
                    for (hi, hinfo) in self.status.hosts.iter().enumerate() {
                        let sel = hinfo.id.eq_ignore_ascii_case(&host_id);
                        let face = if sel {
                            FontFace::MonoBold
                        } else {
                            FontFace::Mono
                        };
                        let cw = ctx.text.measure(FontFace::MonoBold, sm_px, &hinfo.id) + 16.0 * s;
                        if hx + cw > mx + mw - 20.0 * s && hx > mx + 96.0 * s {
                            hx = mx + 96.0 * s;
                            hy += 28.0 * s;
                        }
                        let target = HitTarget::ModalHost(hi);
                        let hov = self.hovered.as_ref() == Some(&target);
                        let rect = [hx, hy, cw, chip_h];
                        ctx.dl.rect_bordered(
                            rect[0],
                            rect[1],
                            rect[2],
                            rect[3],
                            R_CTRL * s,
                            to_u32(if sel {
                                ctx.pal.sel
                            } else if hov {
                                ctx.pal.hov
                            } else {
                                ctx.pal.bg
                            }),
                            bdr,
                            to_u32(if sel { ctx.pal.acc } else { ctx.pal.bdr }),
                        );
                        ctx.text.draw_line(
                            ctx.dl,
                            face,
                            sm_px,
                            hx + 8.0 * s,
                            baseline_center(hy, chip_h, sm_px),
                            cw - 12.0 * s,
                            to_u32(if sel || hov {
                                ctx.pal.fg
                            } else {
                                ctx.pal.mut_fg
                            }),
                            &hinfo.id,
                        );
                        self.hits.push(rect, target);
                        hx += cw + 6.0 * s;
                    }
                    cur_y = hy + chip_h + 14.0 * s;
                }
                draw_modal_input(
                    &mut self.hits,
                    ctx,
                    [mx + 20.0 * s, cur_y, mw - 40.0 * s],
                    ModalInput {
                        label: "NAME",
                        value: ModalFieldValue::Editable(name),
                        placeholder: "e.g. mysway",
                        focused: field == 0,
                        field_idx: 0,
                    },
                    None,
                );
                draw_modal_input(
                    &mut self.hits,
                    ctx,
                    [mx + 20.0 * s, cur_y + 48.0 * s, mw - 40.0 * s],
                    ModalInput {
                        label: "DIR",
                        value: ModalFieldValue::Editable(directory),
                        placeholder: "default project directory",
                        focused: field == 1,
                        field_idx: 1,
                    },
                    None,
                );
                self.draw_modal_footer(
                    ctx,
                    [mx, my + mh - footer_h, mw],
                    "Create",
                    "Tab next · Enter create · Esc cancel",
                    false,
                );
            }
            Overlay::Rename {
                is_group, input, ..
            } => {
                let is_group = *is_group;
                let bdr = (1.0 * s).max(1.0);
                let header_h = 44.0 * s;
                let footer_h = MODAL_FOOTER_H * s;
                let mw = (420.0 * s).min(w - 36.0 * s).max(240.0 * s);
                let mh = 160.0 * s;
                let mx = (w - mw) * 0.5;
                let my = (h - mh) * 0.5;
                ctx.dl.rect_bordered(
                    mx,
                    my,
                    mw,
                    mh,
                    R_SURFACE * s,
                    to_u32(with_alpha(ctx.pal.sec, ovl_a)),
                    bdr,
                    to_u32(ctx.pal.bdr),
                );
                self.hits.push([mx, my, mw, mh], HitTarget::ModalBody);
                let lg_px = TEXT_LG * s;
                ctx.text.draw_line(
                    ctx.dl,
                    FontFace::UiSemiBold,
                    lg_px,
                    mx + 20.0 * s,
                    baseline_center(my, header_h, lg_px),
                    mw - 40.0 * s,
                    to_u32(ctx.pal.fg),
                    if is_group {
                        "Rename group"
                    } else {
                        "Rename session"
                    },
                );
                draw_modal_input(
                    &mut self.hits,
                    ctx,
                    [mx + 20.0 * s, my + 54.0 * s, mw - 40.0 * s],
                    ModalInput {
                        label: "NAME",
                        value: ModalFieldValue::Editable(input),
                        placeholder: "new name",
                        focused: true,
                        field_idx: 0,
                    },
                    None,
                );
                self.draw_modal_footer(
                    ctx,
                    [mx, my + mh - footer_h, mw],
                    "Rename",
                    "Enter rename · Ctrl+U clear · Esc cancel",
                    false,
                );
            }
            Overlay::ConfirmAction {
                title,
                body,
                submit_label,
                destructive,
                ..
            } => {
                let destructive = *destructive;
                let bdr = (1.0 * s).max(1.0);
                let footer_h = MODAL_FOOTER_H * s;
                let mw = (440.0 * s).min(w - 36.0 * s).max(240.0 * s);
                let body_max_w = (mw - 40.0 * s).max(80.0 * s);
                let sm_px = TEXT_SM * s;
                let (line1, line2) =
                    wrap_two_lines(ctx.text, FontFace::Mono, sm_px, body, body_max_w);
                let mh = if line2.is_some() { 156.0 * s } else { 138.0 * s };
                let mx = (w - mw) * 0.5;
                let my = (h - mh) * 0.5;
                ctx.dl.rect_bordered(
                    mx,
                    my,
                    mw,
                    mh,
                    R_SURFACE * s,
                    to_u32(with_alpha(ctx.pal.sec, ovl_a)),
                    bdr,
                    to_u32(ctx.pal.bdr),
                );
                self.hits.push([mx, my, mw, mh], HitTarget::ModalBody);
                ctx.text.draw_elided(
                    ctx.dl,
                    FontFace::UiSemiBold,
                    TEXT_LG * s,
                    mx + 20.0 * s,
                    my + 32.0 * s,
                    body_max_w,
                    to_u32(ctx.pal.fg),
                    title,
                );
                ctx.text.draw_elided(
                    ctx.dl,
                    FontFace::Mono,
                    sm_px,
                    mx + 20.0 * s,
                    my + 60.0 * s,
                    body_max_w,
                    to_u32(ctx.pal.mut_fg),
                    &line1,
                );
                if let Some(l2) = &line2 {
                    ctx.text.draw_elided(
                        ctx.dl,
                        FontFace::Mono,
                        sm_px,
                        mx + 20.0 * s,
                        my + 78.0 * s,
                        body_max_w,
                        to_u32(ctx.pal.mut_fg),
                        l2,
                    );
                }
                self.draw_modal_footer(
                    ctx,
                    [mx, my + mh - footer_h, mw],
                    submit_label,
                    "Enter / y confirm · Esc / n cancel",
                    destructive,
                );
            }
            Overlay::Help { scroll_y } => {
                let rows = [
                    ("Ctrl+Shift+H/J/K/L", "Focus rail/terminal or step sessions"),
                    ("Ctrl+Shift+: / :", "Command bar with fuzzy autocomplete"),
                    ("Ctrl+Shift+/ / /", "Fuzzy jump to session or group"),
                    ("Ctrl+Shift+D", "Git diff review (c/e/d comment · Shift+C send)"),
                    ("Ctrl+Shift+I / :images", "Images view (j/k h/l · c compare · y/o)"),
                    ("Ctrl+Shift+B", "Toggle session rail"),
                    ("j / k / ↑ / ↓", "Move in rail (1–9 jump, Home/End/Shift+G, Tab)"),
                    ("h / l / Enter / i", "Fold group / enter terminal"),
                    ("Space / Ctrl+A / Esc", "Mark session or group / mark all / clear marks"),
                    ("Ctrl+Click rail row", "Toggle mark on session or group"),
                    (">", "Send prompt to marked or active session"),
                    ("n / Shift+T / g / Shift+I", "New session / shell / group / import"),
                    ("o / :sort", "Toggle recency / manual session sort"),
                    ("Shift+A / :rename-ai", "AI-rename active, marked, or all sessions"),
                    ("Drag rail row", "Reorder sessions or move across groups"),
                    (":x / :v / :R / :rm / :mv / :rn", "Kill / revive / restart / delete / move / rename"),
                    ("Drag / Ctrl+Shift+C", "Select terminal text / copy selection"),
                    ("Ctrl+Shift+V", "Paste clipboard into terminal"),
                    ("Shift+PgUp / PgDn", "Scroll terminal scrollback"),
                    (":host connect|solo|all", "SSH hosts (Click toggle · Shift/Right-click solo)"),
                    (":opacity / :op", "Per-region transparency (solid|frosted|glass|zone val)"),
                    ("t / q / :qa", "Cycle theme / close window / stop daemon"),
                ];
                let bdr = (1.0 * s).max(1.0);
                let mw = (600.0 * s).min(w - 36.0 * s).max(260.0 * s);
                let header_h = 44.0 * s;
                let footer_h = 30.0 * s;
                let row_h = 24.0 * s;
                let content_h = rows.len() as f32 * row_h + 12.0 * s;
                let natural_mh = header_h + content_h + footer_h;
                let mh = natural_mh.min((h - 32.0 * s).max(180.0 * s));
                let mx = (w - mw) * 0.5;
                let my = (h - mh) * 0.5;
                let body_top = my + header_h;
                let body_h = (mh - header_h - footer_h).max(40.0 * s);
                let max_scroll = (content_h - body_h).max(0.0);
                let clamped_scroll = scroll_y.clamp(0.0, max_scroll);
                *scroll_y = clamped_scroll;

                ctx.dl.rect_bordered(
                    mx,
                    my,
                    mw,
                    mh,
                    R_SURFACE * s,
                    to_u32(with_alpha(ctx.pal.sec, ovl_a)),
                    bdr,
                    to_u32(ctx.pal.bdr),
                );
                self.hits.push([mx, my, mw, mh], HitTarget::ModalBody);
                let lg_px = TEXT_LG * s;
                ctx.text.draw_line(
                    ctx.dl,
                    FontFace::UiSemiBold,
                    lg_px,
                    mx + 20.0 * s,
                    baseline_center(my, header_h, lg_px),
                    mw - 70.0 * s,
                    to_u32(ctx.pal.fg),
                    "Keybindings",
                );
                let close_rect = [mx + mw - 36.0 * s, my + 10.0 * s, 24.0 * s, 24.0 * s];
                let close_hov = matches!(self.hovered, Some(HitTarget::ModalCloseBtn));
                if close_hov {
                    ctx.dl.rect(
                        close_rect[0],
                        close_rect[1],
                        close_rect[2],
                        close_rect[3],
                        R_CTRL * s,
                        to_u32(ctx.pal.hov),
                    );
                }
                draw_icon_centered(
                    ctx.text,
                    ctx.dl,
                    AgIcon::Close,
                    close_rect[0] + close_rect[2] * 0.5,
                    close_rect[1] + close_rect[3] * 0.5,
                    12.0,
                    s,
                    to_u32(if close_hov { ctx.pal.fg } else { ctx.pal.mut_fg }),
                );
                self.hits.push(close_rect, HitTarget::ModalCloseBtn);

                ctx.dl.push_clip(mx + 2.0 * s, body_top, mw - 4.0 * s, body_h);
                let mut ry = body_top + 4.0 * s - clamped_scroll;
                let xs_px = TEXT_XS * s;
                let sm_px = TEXT_SM * s;
                for (k, desc) in rows {
                    if ry + row_h >= body_top && ry <= body_top + body_h {
                        ctx.text.draw_line(
                            ctx.dl,
                            FontFace::MonoBold,
                            xs_px,
                            mx + 20.0 * s,
                            baseline_center(ry, row_h, xs_px),
                            172.0 * s,
                            to_u32(ctx.pal.fg),
                            k,
                        );
                        ctx.text.draw_elided(
                            ctx.dl,
                            FontFace::UiRegular,
                            sm_px,
                            mx + 198.0 * s,
                            baseline_center(ry, row_h, sm_px),
                            (mw - 218.0 * s).max(40.0 * s),
                            to_u32(ctx.pal.mut_fg),
                            desc,
                        );
                    }
                    ry += row_h;
                }
                if max_scroll > 1.0
                    && let Some(sb) = ScrollbarGeom::compute(
                        mx + mw - 6.0 * s,
                        body_top + 4.0 * s,
                        3.0 * s,
                        (body_h - 8.0 * s).max(1.0),
                        content_h,
                        clamped_scroll,
                        20.0 * s,
                    )
                {
                    ctx.dl.rect(
                        sb.thumb[0],
                        sb.thumb[1],
                        sb.thumb[2],
                        sb.thumb[3],
                        1.5 * s,
                        to_u32(with_alpha(ctx.pal.mut_fg, 0.5)),
                    );
                }
                ctx.dl.pop_clip();

                ctx.dl
                    .rect(mx, my + mh - footer_h, mw, bdr, R_NONE, to_u32(ctx.pal.bdr));
                ctx.text.draw_line(
                    ctx.dl,
                    FontFace::Mono,
                    xs_px,
                    mx + 20.0 * s,
                    baseline_center(my + mh - footer_h, footer_h, xs_px),
                    mw - 40.0 * s,
                    to_u32(ctx.pal.mut_fg),
                    "Esc / q / ? close · j/k scroll",
                );
            }
        }
        self.overlay = ov;
    }

    fn draw_diff_review_modal(
        &mut self,
        ctx: &mut RenderCtx<'_>,
        w: f32,
        h: f32,
        dv: &DiffViewState,
    ) -> (usize, [f32; 4]) {
        let RenderCtx {
            text,
            dl,
            pal,
            s,
            alphas,
        } = ctx;
        let s = *s;
        let alphas = *alphas;
        let ovl_a = alphas.overlays;
        let bdr = (1.0 * s).max(1.0);
        let margin = (24.0 * s).round();
        let mw = (w - margin * 2.0).max(320.0 * s);
        let mh = (h - margin * 2.0).max(240.0 * s);
        let mx = margin;
        let my = margin;
        let top_h = (42.0 * s).round();
        let bot_h = if dv.composing.is_some() {
            (72.0 * s).round()
        } else if dv.confirm_discard {
            (MODAL_FOOTER_H * s).round()
        } else {
            (32.0 * s).round()
        };

        self.hits.push([mx, my, mw, mh], HitTarget::ModalBody);

        // Clip all inner bars & panes inside the modal interior so rounded corners stay crisp.
        dl.push_clip(mx + bdr, my + bdr, mw - bdr * 2.0, mh - bdr * 2.0);

        // Top bar (disjoint from file list, diff viewport, and bottom bar — zero double-blending).
        dl.rect(
            mx + bdr,
            my + bdr,
            mw - bdr * 2.0,
            top_h - bdr,
            R_NONE,
            to_u32(with_alpha(pal.sec, ovl_a)),
        );
        dl.rect(mx, my + top_h - bdr, mw, bdr, R_NONE, to_u32(pal.bdr));

        let branch = dv
            .diff
            .as_ref()
            .map(|d| d.branch.as_str())
            .unwrap_or("...");
        let file_count = dv.diff.as_ref().map_or(0, |d| d.files.len());
        let sess_disp = if is_local_host(&dv.host_id) {
            dv.session_name.clone()
        } else {
            format!("{}:{}", dv.host_id, dv.session_name)
        };
        let title = format!(
            "Diff review · {sess_disp} ({branch}) · {}",
            plural(file_count, "file", "files")
        );

        // Top-right buttons: [Close], [Refresh], [Send review (N)] with hover states.
        let mut rx = mx + mw - 12.0 * s;
        let bh = 26.0 * s;
        let by = my + (top_h - bh) * 0.5;

        let close_rect = [rx - 26.0 * s, by, 26.0 * s, bh];
        let close_hov = matches!(self.hovered, Some(HitTarget::ModalCloseBtn));
        if close_hov {
            dl.rect(
                close_rect[0],
                close_rect[1],
                close_rect[2],
                close_rect[3],
                R_CTRL * s,
                to_u32(pal.hov),
            );
        }
        draw_icon_centered(
            text,
            dl,
            AgIcon::Close,
            close_rect[0] + 13.0 * s,
            close_rect[1] + bh * 0.5,
            12.0,
            s,
            to_u32(if close_hov { pal.fg } else { pal.mut_fg }),
        );
        self.hits.push(close_rect, HitTarget::ModalCloseBtn);
        rx -= 32.0 * s;

        let ref_rect = [rx - 26.0 * s, by, 26.0 * s, bh];
        let ref_hov = matches!(self.hovered, Some(HitTarget::DiffRefresh));
        if ref_hov {
            dl.rect(
                ref_rect[0],
                ref_rect[1],
                ref_rect[2],
                ref_rect[3],
                R_CTRL * s,
                to_u32(pal.hov),
            );
        }
        draw_icon_centered(
            text,
            dl,
            AgIcon::Restart,
            ref_rect[0] + 13.0 * s,
            ref_rect[1] + bh * 0.5,
            12.0,
            s,
            to_u32(if ref_hov { pal.fg } else { pal.mut_fg }),
        );
        self.hits.push(ref_rect, HitTarget::DiffRefresh);
        rx -= 34.0 * s;

        let send_lbl = format!("Send review ({})", dv.comments.len());
        let sm_px = TEXT_SM * s;
        let has_comments = !dv.comments.is_empty();
        let send_face = if has_comments {
            FontFace::MonoBold
        } else {
            FontFace::Mono
        };
        let sw = text.measure(send_face, sm_px, &send_lbl) + 20.0 * s;
        let send_rect = [rx - sw, by, sw, bh];
        let send_hov = matches!(self.hovered, Some(HitTarget::DiffSendReview));
        let send_fill = if has_comments {
            to_u32(if send_hov {
                with_alpha(pal.acc, 0.85)
            } else {
                pal.acc
            })
        } else if send_hov {
            to_u32(pal.sel)
        } else {
            to_u32(pal.bg)
        };
        dl.rect_bordered(
            send_rect[0],
            send_rect[1],
            send_rect[2],
            send_rect[3],
            R_CTRL * s,
            send_fill,
            bdr,
            to_u32(if has_comments { pal.acc } else { pal.bdr }),
        );
        text.draw_line(
            dl,
            send_face,
            sm_px,
            send_rect[0] + 10.0 * s,
            baseline_center(send_rect[1], bh, sm_px),
            sw - 14.0 * s,
            to_u32(if has_comments {
                pal.acc_fg
            } else if send_hov {
                pal.fg
            } else {
                pal.mut_fg
            }),
            &send_lbl,
        );
        self.hits.push(send_rect, HitTarget::DiffSendReview);

        let lg_px = TEXT_LG * s;
        text.draw_elided(
            dl,
            FontFace::UiSemiBold,
            lg_px,
            mx + 14.0 * s,
            baseline_center(my, top_h, lg_px),
            (send_rect[0] - mx - 24.0 * s).max(40.0 * s),
            to_u32(pal.fg),
            &title,
        );

        // Content area: scrollable file list (left) + unified diff lines (right), strictly disjoint.
        let body_y = my + top_h;
        let body_h = (mh - top_h - bot_h).max(40.0 * s);
        let files_w = (240.0 * s).min(mw * 0.32).round();
        let file_pane_rect = [mx, body_y, files_w, body_h];

        dl.rect(
            mx + bdr,
            body_y,
            files_w - bdr,
            body_h,
            0.0,
            to_u32(with_alpha(pal.sec, ovl_a)),
        );
        dl.rect(mx + files_w - bdr, body_y, bdr, body_h, 0.0, to_u32(pal.bdr));

        let diff_x = mx + files_w;
        let diff_w = (mw - files_w - bdr).max(80.0 * s);
        dl.rect(
            diff_x,
            body_y,
            diff_w,
            body_h,
            R_NONE,
            to_u32(with_alpha(pal.bg, ovl_a)),
        );

        let lpx = (12.0 * s).round().max(10.0);
        let lrow_h = (lpx * 1.48).round();
        let measured_vis_rows = ((body_h - 8.0 * s) / lrow_h).floor().max(1.0) as usize;

        if dv.loading {
            draw_throbber(
                dl,
                diff_x + 26.0 * s,
                body_y + 28.0 * s,
                14.0 * s,
                self.anim_tick,
                to_u32(pal.fg),
            );
            text.draw_line(
                dl,
                FontFace::Mono,
                sm_px,
                diff_x + 42.0 * s,
                body_y + 32.0 * s,
                diff_w - 56.0 * s,
                to_u32(pal.mut_fg),
                "Loading git diff…",
            );
        } else if let Some(diff) = &dv.diff {
            if diff.files.is_empty() {
                text.draw_line(
                    dl,
                    FontFace::Mono,
                    sm_px,
                    diff_x + 24.0 * s,
                    body_y + 38.0 * s,
                    diff_w - 48.0 * s,
                    to_u32(pal.mut_fg),
                    "Working tree clean — no uncommitted changes to review.",
                );
            } else {
                // Scrollable left file list with left-elided paths, colored +N/-M, and [N] comment counts.
                let frow_h = (30.0 * s).round();
                let vis_files = ((body_h - 8.0 * s) / frow_h).floor().max(1.0) as usize;
                let f_start = dv.file_scroll.min(diff.files.len().saturating_sub(vis_files));
                let f_clip = [mx + bdr, body_y, files_w - bdr * 2.0, body_h];
                let xs_px = TEXT_XS * s;
                dl.push_clip(f_clip[0], f_clip[1], f_clip[2], f_clip[3]);

                for (slot, fi) in (f_start..diff.files.len()).enumerate() {
                    let f = &diff.files[fi];
                    let fy = body_y + 4.0 * s + slot as f32 * frow_h;
                    if fy > body_y + body_h {
                        break;
                    }
                    let sel = fi == dv.file_idx;
                    let target = HitTarget::DiffFileRow(fi);
                    let hov = self.hovered.as_ref() == Some(&target);
                    if sel || hov {
                        dl.rect(
                            mx + 5.0 * s,
                            fy,
                            files_w - 11.0 * s,
                            frow_h - 2.0 * s,
                            R_CTRL * s,
                            to_u32(if sel { pal.sel } else { pal.hov }),
                        );
                    }
                    if sel {
                        dl.rect(
                            mx + 5.0 * s,
                            fy + 5.0 * s,
                            (ACCENT_BAR_W * s).max(2.0),
                            frow_h - 12.0 * s,
                            1.0 * s,
                            to_u32(pal.acc),
                        );
                    }

                    let f_base_xs = baseline_center(fy, frow_h - 2.0 * s, xs_px);
                    let f_base_sm = baseline_center(fy, frow_h - 2.0 * s, sm_px);
                    let mut rx_f = mx + files_w - 10.0 * s;
                    let del_s = format!("-{}", f.deletions);
                    let del_w = text.measure(FontFace::Mono, xs_px, &del_s);
                    rx_f -= del_w;
                    text.draw_line(
                        dl,
                        FontFace::Mono,
                        xs_px,
                        rx_f,
                        f_base_xs,
                        del_w + 2.0 * s,
                        to_u32(pal.err),
                        &del_s,
                    );
                    rx_f -= 4.0 * s;

                    let add_s = format!("+{}", f.additions);
                    let add_w = text.measure(FontFace::Mono, xs_px, &add_s);
                    rx_f -= add_w;
                    text.draw_line(
                        dl,
                        FontFace::Mono,
                        xs_px,
                        rx_f,
                        f_base_xs,
                        add_w + 2.0 * s,
                        to_u32(pal.ok),
                        &add_s,
                    );
                    rx_f -= 6.0 * s;

                    let file_comments = dv
                        .comments
                        .iter()
                        .filter(|c| c.file_path == f.path)
                        .count();
                    if file_comments > 0 {
                        let cbadge = format!("[{file_comments}]");
                        let cbw = text.measure(FontFace::MonoBold, xs_px, &cbadge);
                        rx_f -= cbw;
                        text.draw_line(
                            dl,
                            FontFace::MonoBold,
                            xs_px,
                            rx_f,
                            f_base_xs,
                            cbw + 2.0 * s,
                            to_u32(pal.fg),
                            &cbadge,
                        );
                        rx_f -= 6.0 * s;
                    }

                    let path_max = (rx_f - (mx + 12.0 * s)).max(24.0 * s);
                    let elided = elide_left_path(text, FontFace::Mono, sm_px, &f.path, path_max);
                    text.draw_line(
                        dl,
                        FontFace::Mono,
                        sm_px,
                        mx + 12.0 * s,
                        f_base_sm,
                        path_max,
                        to_u32(if sel { pal.fg } else { pal.mut_fg }),
                        &elided,
                    );
                    self.hits.push_clipped([mx, fy, files_w, frow_h], f_clip, target);
                }

                draw_row_scrollbar(
                    &mut RenderCtx {
                        text,
                        dl,
                        pal,
                        s,
                        alphas,
                    },
                    [mx + files_w - 5.0 * s, body_y + 4.0 * s, 2.5 * s, (body_h - 8.0 * s).max(1.0)],
                    diff.files.len(),
                    vis_files,
                    f_start,
                    0.5,
                );
                dl.pop_clip();

                // Draw active file's diff lines.
                if let Some(file) = diff.files.get(dv.file_idx) {
                    let add_bg = if pal.light {
                        rgba(0x28, 0x73, 0x48, 32)
                    } else {
                        rgba(0x4a, 0xde, 0x80, 26)
                    };
                    let del_bg = if pal.light {
                        rgba(0xc4, 0x45, 0x36, 32)
                    } else {
                        rgba(0xe5, 0x6b, 0x5f, 28)
                    };
                    let hunk_bg = to_u32(pal.sec);
                    let d_clip = [diff_x, body_y, diff_w, body_h];
                    dl.push_clip(d_clip[0], d_clip[1], d_clip[2], d_clip[3]);

                    let mut ly = body_y + 4.0 * s;
                    for (li, line) in file.lines.iter().enumerate().skip(dv.scroll_lines) {
                        if ly > body_y + body_h {
                            break;
                        }
                        let is_cur = li == dv.line_idx;
                        let row_target = HitTarget::DiffLineRow(li);
                        let is_hov = self.hovered.as_ref() == Some(&row_target);
                        let bg = match line.kind {
                            DiffLineKind::Add => Some(add_bg),
                            DiffLineKind::Del => Some(del_bg),
                            DiffLineKind::Hunk => Some(hunk_bg),
                            DiffLineKind::Context => None,
                        };
                        if let Some(c) = bg {
                            dl.rect(diff_x, ly, diff_w, lrow_h, R_NONE, c);
                        }
                        if is_cur || is_hov {
                            dl.rect(
                                diff_x,
                                ly,
                                diff_w,
                                lrow_h,
                                R_NONE,
                                to_u32(with_alpha(pal.hov, if is_cur { 0.85 } else { 0.55 })),
                            );
                        }
                        if is_cur {
                            dl.rect(
                                diff_x,
                                ly,
                                (ACCENT_BAR_W * s).max(2.0),
                                lrow_h,
                                R_NONE,
                                to_u32(pal.acc),
                            );
                        }

                        let gutter = match (line.old_line, line.new_line) {
                            (Some(o), Some(n)) => format!("{o:>4} {n:>4} "),
                            (Some(o), None) => format!("{o:>4}      "),
                            (None, Some(n)) => format!("     {n:>4} "),
                            (None, None) => "          ".to_owned(),
                        };
                        let gw = text.draw_line(
                            dl,
                            FontFace::Mono,
                            lpx,
                            diff_x + 8.0 * s,
                            ly + lrow_h * 0.76,
                            96.0 * s,
                            to_u32(pal.mut_fg),
                            &gutter,
                        );
                        let (pfx, lcol) = match line.kind {
                            DiffLineKind::Add => ("+", to_u32(pal.ok)),
                            DiffLineKind::Del => ("-", to_u32(pal.err)),
                            DiffLineKind::Hunk => ("", to_u32(pal.acc)),
                            DiffLineKind::Context => (" ", to_u32(pal.fg)),
                        };
                        let raw_disp = if pfx.is_empty() {
                            line.text.clone()
                        } else {
                            format!("{pfx}{}", line.text)
                        };
                        let disp = if dv.h_scroll > 0 {
                            let tail: String = raw_disp.chars().skip(dv.h_scroll).collect();
                            format!("«{tail}")
                        } else {
                            raw_disp
                        };
                        text.draw_elided(
                            dl,
                            FontFace::Mono,
                            lpx,
                            diff_x + 12.0 * s + gw,
                            ly + lrow_h * 0.76,
                            (diff_w - gw - 24.0 * s).max(20.0 * s),
                            lcol,
                            &disp,
                        );
                        self.hits.push_clipped([diff_x, ly, diff_w, lrow_h], d_clip, row_target);
                        ly += lrow_h;

                        // Inline rendered review comments keyed strictly by (file_path, line_idx).
                        // Quiet pal.sec fill + 2px left pal.acc stripe + pal.fg text + AgIcon::Close.
                        for (ci, c) in dv.comments.iter().enumerate() {
                            if c.file_path == file.path && c.line_idx == li {
                                let c_h = (28.0 * s).round();
                                let card_x = diff_x + 16.0 * s;
                                let card_y = ly + 1.0 * s;
                                let card_w = (diff_w - 32.0 * s).max(100.0 * s);
                                let card_h = c_h - 2.0 * s;
                                dl.rect(
                                    card_x,
                                    card_y,
                                    card_w,
                                    card_h,
                                    R_CTRL * s,
                                    to_u32(pal.sec),
                                );
                                dl.rect(
                                    card_x,
                                    card_y,
                                    (ACCENT_BAR_W * s).max(2.0),
                                    card_h,
                                    1.0 * s,
                                    to_u32(pal.acc),
                                );

                                // Inline Delete (AgIcon::Close) & Edit buttons on right of comment card.
                                let del_rect = [
                                    card_x + card_w - 24.0 * s,
                                    card_y + 3.0 * s,
                                    20.0 * s,
                                    card_h - 6.0 * s,
                                ];
                                let del_hov =
                                    self.hovered.as_ref() == Some(&HitTarget::DiffCommentDelete(ci));
                                if del_hov {
                                    dl.rect(
                                        del_rect[0],
                                        del_rect[1],
                                        del_rect[2],
                                        del_rect[3],
                                        R_CTRL * s,
                                        to_u32(pal.hov),
                                    );
                                }
                                draw_icon_centered(
                                    text,
                                    dl,
                                    AgIcon::Close,
                                    del_rect[0] + del_rect[2] * 0.5,
                                    del_rect[1] + del_rect[3] * 0.5,
                                    10.5,
                                    s,
                                    to_u32(if del_hov { pal.err } else { pal.mut_fg }),
                                );
                                self.hits.push_clipped(
                                    del_rect,
                                    d_clip,
                                    HitTarget::DiffCommentDelete(ci),
                                );

                                let xs_px = TEXT_XS * s;
                                let edit_w = text.measure(FontFace::Mono, xs_px, "Edit") + 12.0 * s;
                                let edit_rect = [
                                    del_rect[0] - edit_w - 4.0 * s,
                                    card_y + 3.0 * s,
                                    edit_w,
                                    card_h - 6.0 * s,
                                ];
                                let edit_hov =
                                    self.hovered.as_ref() == Some(&HitTarget::DiffCommentEdit(ci));
                                if edit_hov {
                                    dl.rect(
                                        edit_rect[0],
                                        edit_rect[1],
                                        edit_rect[2],
                                        edit_rect[3],
                                        R_CTRL * s,
                                        to_u32(pal.hov),
                                    );
                                }
                                text.draw_line(
                                    dl,
                                    FontFace::Mono,
                                    xs_px,
                                    edit_rect[0] + 6.0 * s,
                                    baseline_center(edit_rect[1], edit_rect[3], xs_px),
                                    edit_w - 8.0 * s,
                                    to_u32(if edit_hov { pal.fg } else { pal.mut_fg }),
                                    "Edit",
                                );
                                self.hits.push_clipped(
                                    edit_rect,
                                    d_clip,
                                    HitTarget::DiffCommentEdit(ci),
                                );

                                let ctag = format!("#{} ", ci + 1);
                                let cbase = baseline_center(card_y, card_h, sm_px);
                                let tag_w = text.draw_line(
                                    dl,
                                    FontFace::Mono,
                                    sm_px,
                                    card_x + 10.0 * s,
                                    cbase,
                                    40.0 * s,
                                    to_u32(pal.mut_fg),
                                    &ctag,
                                );
                                text.draw_elided(
                                    dl,
                                    FontFace::Mono,
                                    sm_px,
                                    card_x + 10.0 * s + tag_w,
                                    cbase,
                                    (edit_rect[0] - (card_x + 10.0 * s + tag_w) - 8.0 * s)
                                        .max(40.0 * s),
                                    to_u32(pal.fg),
                                    &c.body,
                                );
                                ly += c_h;
                            }
                        }
                    }

                    draw_row_scrollbar(
                        &mut RenderCtx {
                            text,
                            dl,
                            pal,
                            s,
                            alphas,
                        },
                        [
                            diff_x + diff_w - 5.0 * s,
                            body_y + 4.0 * s,
                            2.5 * s,
                            (body_h - 8.0 * s).max(1.0),
                        ],
                        file.lines.len(),
                        measured_vis_rows,
                        dv.scroll_lines,
                        0.5,
                    );
                    dl.pop_clip();
                }
            }
        }

        // Bottom bar: discard confirmation, comment composer, or diff keymap legend.
        let bot_y = my + mh - bot_h;
        dl.rect(
            mx + bdr,
            bot_y,
            mw - bdr * 2.0,
            bot_h - bdr,
            R_NONE,
            to_u32(with_alpha(pal.sec, ovl_a)),
        );
        dl.rect(mx, bot_y, mw, bdr, R_NONE, to_u32(pal.bdr));

        if dv.confirm_discard {
            let btn_h = 28.0 * s;
            let btn_y = bot_y + 10.0 * s;
            let discard_lbl = "Discard";
            let dw = text.measure(FontFace::MonoBold, sm_px, discard_lbl) + 22.0 * s;
            let dr = [mx + mw - dw - 14.0 * s, btn_y, dw, btn_h];
            let dhov = matches!(self.hovered, Some(HitTarget::DiffConfirmDiscard));
            let dfg = if pal.light {
                rgba(0xff, 0xff, 0xff, 255)
            } else {
                to_u32(pal.acc_fg)
            };
            dl.rect_bordered(
                dr[0],
                dr[1],
                dr[2],
                dr[3],
                R_CTRL * s,
                to_u32(if dhov {
                    with_alpha(pal.err, 0.85)
                } else {
                    pal.err
                }),
                bdr,
                to_u32(pal.err),
            );
            text.draw_line(
                dl,
                FontFace::MonoBold,
                sm_px,
                dr[0] + 11.0 * s,
                baseline_center(dr[1], btn_h, sm_px),
                dw - 14.0 * s,
                dfg,
                discard_lbl,
            );
            self.hits.push(dr, HitTarget::DiffConfirmDiscard);

            let keep_lbl = "Keep editing";
            let kw = text.measure(FontFace::Mono, sm_px, keep_lbl) + 20.0 * s;
            let kr = [dr[0] - kw - 8.0 * s, btn_y, kw, btn_h];
            let khov = matches!(self.hovered, Some(HitTarget::DiffCancelDiscard));
            dl.rect_bordered(
                kr[0],
                kr[1],
                kr[2],
                kr[3],
                R_CTRL * s,
                to_u32(if khov { pal.sel } else { pal.bg }),
                bdr,
                to_u32(pal.bdr),
            );
            text.draw_line(
                dl,
                FontFace::Mono,
                sm_px,
                kr[0] + 10.0 * s,
                baseline_center(kr[1], btn_h, sm_px),
                kw - 12.0 * s,
                to_u32(if khov { pal.fg } else { pal.mut_fg }),
                keep_lbl,
            );
            self.hits.push(kr, HitTarget::DiffCancelDiscard);

            let msg = format!(
                "Discard {} unsent? (Enter/y discard · Esc/n keep)",
                plural(dv.comments.len(), "comment", "comments")
            );
            text.draw_elided(
                dl,
                FontFace::Mono,
                sm_px,
                mx + 14.0 * s,
                baseline_center(bot_y, bot_h, sm_px),
                (kr[0] - mx - 24.0 * s).max(60.0 * s),
                to_u32(pal.fg),
                &msg,
            );
        } else if let Some(comp) = &dv.composing {
            let lnum = dv
                .diff
                .as_ref()
                .and_then(|d| d.files.get(dv.file_idx))
                .and_then(|f| f.lines.get(comp.line_idx))
                .and_then(|l| l.new_line.or(l.old_line))
                .unwrap_or(1);
            let action_word = if comp.editing_comment_idx.is_some() {
                "Edit comment"
            } else {
                "Comment"
            };
            let hdr = format!("{action_word} on line {lnum} · Enter save · Esc cancel");
            text.draw_line(
                dl,
                FontFace::Mono,
                TEXT_XS * s,
                mx + 14.0 * s,
                bot_y + 18.0 * s,
                mw - 28.0 * s,
                to_u32(pal.mut_fg),
                &hdr,
            );
            let input_rect = [mx + 14.0 * s, bot_y + 28.0 * s, mw - 28.0 * s, 32.0 * s];
            dl.rect_bordered(
                input_rect[0],
                input_rect[1],
                input_rect[2],
                input_rect[3],
                R_CTRL * s,
                to_u32(pal.bg),
                bdr,
                to_u32(pal.acc),
            );
            draw_text_input_field(
                &mut RenderCtx {
                    text,
                    dl,
                    pal,
                    s,
                    alphas,
                },
                input_rect,
                TEXT_MD * s,
                ModalFieldValue::Editable(&comp.input),
                "Type review comment…",
                true,
            );
            self.hits.push(input_rect, HitTarget::DiffCommentInput);
        } else {
            let h_hint = if dv.h_scroll > 0 {
                format!("h/l pan ({}) · ", dv.h_scroll)
            } else {
                "h/l pan · ".to_owned()
            };
            let legend = format!(
                "j/k scroll · {h_hint}Tab/[ ] file · c comment · e edit · d del · Shift+C send · r refresh · Esc close"
            );
            let xs_px = TEXT_XS * s;
            text.draw_elided(
                dl,
                FontFace::Mono,
                xs_px,
                mx + 14.0 * s,
                baseline_center(bot_y, bot_h, xs_px),
                mw - 28.0 * s,
                to_u32(pal.mut_fg),
                &legend,
            );
        }

        dl.pop_clip();

        // Draw crisp rounded outer border on top so corners are never overwritten by inner bars.
        dl.rect_bordered(mx, my, mw, mh, R_SURFACE * s, 0, bdr, to_u32(pal.bdr));

        (measured_vis_rows, file_pane_rect)
    }

    /// Images view: header, files/screenshots list, fitted image (or two versions side by
    /// side in compare mode), version strip and key legend. Returns the list's visible row
    /// count and rect (for scrolling).
    fn draw_media_gallery_modal(
        &mut self,
        ctx: &mut RenderCtx<'_>,
        w: f32,
        h: f32,
        gv: &GalleryView,
    ) -> (usize, [f32; 4]) {
        let RenderCtx {
            text,
            dl,
            pal,
            s,
            alphas,
        } = ctx;
        let s = *s;
        let alphas = *alphas;
        let ovl_a = alphas.overlays;
        let bdr = (1.0 * s).max(1.0);
        let margin = (24.0 * s).round();
        let mw = (w - margin * 2.0).max(320.0 * s);
        let mh = (h - margin * 2.0).max(240.0 * s);
        let mx = margin;
        let my = margin;
        let top_h = (42.0 * s).round();
        let bot_h = (32.0 * s).round();
        let xs_px = TEXT_XS * s;
        let sm_px = TEXT_SM * s;
        let md_px = TEXT_MD * s;
        let lg_px = TEXT_LG * s;
        let white = rgba(255, 255, 255, 255);
        let now = now_secs();
        let home = home_dir_str();

        self.hits.push([mx, my, mw, mh], HitTarget::ModalBody);
        dl.push_clip(mx + bdr, my + bdr, mw - bdr * 2.0, mh - bdr * 2.0);

        // Header: "Images  <session>, N images" with "Esc close" on the right.
        dl.rect(
            mx + bdr,
            my + bdr,
            mw - bdr * 2.0,
            top_h - bdr,
            R_NONE,
            to_u32(with_alpha(pal.sec, ovl_a)),
        );
        dl.rect(mx, my + top_h - bdr, mw, bdr, R_NONE, to_u32(pal.bdr));
        let close_lbl = "Esc close";
        let close_w = text.measure(FontFace::Mono, sm_px, close_lbl) + 16.0 * s;
        let bh = 26.0 * s;
        let close_rect = [
            mx + mw - close_w - 10.0 * s,
            my + (top_h - bh) * 0.5,
            close_w,
            bh,
        ];
        let close_hov = matches!(self.hovered, Some(HitTarget::ModalCloseBtn));
        if close_hov {
            dl.rect(
                close_rect[0],
                close_rect[1],
                close_rect[2],
                close_rect[3],
                R_CTRL * s,
                to_u32(pal.hov),
            );
        }
        text.draw_line(
            dl,
            FontFace::Mono,
            sm_px,
            close_rect[0] + 8.0 * s,
            baseline_center(close_rect[1], bh, sm_px),
            close_w,
            to_u32(if close_hov { pal.fg } else { pal.mut_fg }),
            close_lbl,
        );
        self.hits.push(close_rect, HitTarget::ModalCloseBtn);

        let title_x = mx + 16.0 * s;
        let title_w = text.draw_line(
            dl,
            FontFace::UiSemiBold,
            lg_px,
            title_x,
            baseline_center(my, top_h, lg_px),
            160.0 * s,
            to_u32(pal.fg),
            "Images",
        );
        let sess_disp = if is_local_host(&gv.host_id) {
            gv.session_name.clone()
        } else {
            format!("{}:{}", gv.host_id, gv.session_name)
        };
        let subtitle = if gv.loading || gv.error.is_some() {
            sess_disp
        } else {
            format!("{sess_disp}, {}", plural(gv.item_count, "image", "images"))
        };
        let sub_x = title_x + title_w + 12.0 * s;
        text.draw_elided(
            dl,
            FontFace::Mono,
            sm_px,
            sub_x,
            baseline_center(my, top_h, sm_px),
            (close_rect[0] - sub_x - 12.0 * s).max(20.0 * s),
            to_u32(pal.mut_fg),
            &subtitle,
        );

        // Body: list (left) + image pane (right), strictly disjoint.
        let body_y = my + top_h;
        let body_h = (mh - top_h - bot_h).max(40.0 * s);
        let list_w = (280.0 * s).min(mw * 0.34).round();
        let list_rect = [mx, body_y, list_w, body_h];
        dl.rect(
            mx + bdr,
            body_y,
            list_w - bdr,
            body_h,
            0.0,
            to_u32(with_alpha(pal.sec, ovl_a)),
        );
        dl.rect(mx + list_w - bdr, body_y, bdr, body_h, 0.0, to_u32(pal.bdr));
        let main_x = mx + list_w;
        let main_w = (mw - list_w - bdr).max(80.0 * s);
        dl.rect(
            main_x,
            body_y,
            main_w,
            body_h,
            R_NONE,
            to_u32(with_alpha(pal.bg, ovl_a)),
        );

        let row_h = (28.0 * s).round();
        let vis_rows = ((body_h - 16.0 * s) / row_h).floor().max(1.0) as usize;
        let rows = list_rows(&gv.entries);
        let start = gv.list_scroll.min(rows.len().saturating_sub(vis_rows));
        let l_clip = [mx + bdr, body_y, list_w - bdr * 2.0, body_h];
        dl.push_clip(l_clip[0], l_clip[1], l_clip[2], l_clip[3]);
        for (slot, row) in rows.iter().enumerate().skip(start).take(vis_rows + 1) {
            let ry = body_y + 8.0 * s + (slot - start) as f32 * row_h;
            match *row {
                ListRow::Header(kind) => {
                    text.draw_line(
                        dl,
                        FontFace::Mono,
                        sm_px,
                        mx + 14.0 * s,
                        baseline_center(ry, row_h, sm_px) + 2.0 * s,
                        list_w - 28.0 * s,
                        to_u32(pal.mut_fg),
                        group_title(kind),
                    );
                }
                ListRow::Entry(ei) => {
                    let Some(entry) = gv.entries.get(ei) else {
                        continue;
                    };
                    let sel = ei == gv.entry_idx;
                    let target = HitTarget::MediaEntryRow(ei);
                    let hov = self.hovered.as_ref() == Some(&target);
                    if sel || hov {
                        dl.rect(
                            mx + 5.0 * s,
                            ry,
                            list_w - 11.0 * s,
                            row_h - 2.0 * s,
                            R_CTRL * s,
                            to_u32(if sel { pal.sel } else { pal.hov }),
                        );
                    }
                    if sel {
                        dl.rect(
                            mx + 5.0 * s,
                            ry + 5.0 * s,
                            (ACCENT_BAR_W * s).max(2.0),
                            row_h - 12.0 * s,
                            1.0 * s,
                            to_u32(pal.acc),
                        );
                    }
                    let newest = entry.versions.last();
                    let (name, meta) = match entry.kind {
                        EntryKind::File => (
                            display_path(&entry.key, &gv.session_dir, home),
                            if entry.versions.len() == 1 {
                                "1".to_owned()
                            } else {
                                plural(entry.versions.len(), "version", "versions")
                            },
                        ),
                        EntryKind::Screenshot => (
                            format!(
                                "screenshot {}",
                                local_hhmm(newest.map_or(0, |v| v.first_seen))
                            ),
                            newest
                                .and_then(|v| v.tool.clone())
                                .unwrap_or_else(|| "Claude".to_owned()),
                        ),
                    };
                    let base = baseline_center(ry, row_h - 2.0 * s, sm_px);
                    let meta_w = text.measure(FontFace::Mono, xs_px, &meta);
                    let meta_x = mx + list_w - 14.0 * s - meta_w;
                    text.draw_line(
                        dl,
                        FontFace::Mono,
                        xs_px,
                        meta_x,
                        base,
                        meta_w + 2.0 * s,
                        to_u32(pal.mut_fg),
                        &meta,
                    );
                    let name_max = (meta_x - 8.0 * s - (mx + 14.0 * s)).max(24.0 * s);
                    let shown = if entry.kind == EntryKind::File {
                        elide_left_path(text, FontFace::Mono, sm_px, &name, name_max)
                    } else {
                        name
                    };
                    text.draw_elided(
                        dl,
                        FontFace::Mono,
                        sm_px,
                        mx + 14.0 * s,
                        base,
                        name_max,
                        to_u32(if sel {
                            pal.fg
                        } else {
                            mix_rgba(pal.fg, pal.mut_fg, 0.25)
                        }),
                        &shown,
                    );
                    self.hits
                        .push_clipped([mx, ry, list_w, row_h], l_clip, target);
                }
            }
        }
        draw_row_scrollbar(
            &mut RenderCtx {
                text,
                dl,
                pal,
                s,
                alphas,
            },
            [
                mx + list_w - 5.0 * s,
                body_y + 4.0 * s,
                2.5 * s,
                (body_h - 8.0 * s).max(1.0),
            ],
            rows.len(),
            vis_rows,
            start,
            0.5,
        );
        dl.pop_clip();

        // Image pane.
        let pad = 16.0 * s;
        let cx = main_x + pad;
        let cw = (main_w - pad * 2.0).max(40.0 * s);
        let m_clip = [main_x, body_y, main_w, body_h];
        dl.push_clip(m_clip[0], m_clip[1], m_clip[2], m_clip[3]);
        let notice = |text: &mut TextEngine, dl: &mut DrawList, title: &str, detail: &str| {
            text.draw_line(
                dl,
                FontFace::UiSemiBold,
                md_px,
                cx,
                body_y + 40.0 * s,
                cw,
                to_u32(pal.fg),
                title,
            );
            let (l1, l2) = wrap_two_lines(text, FontFace::Mono, sm_px, detail, cw);
            text.draw_line(
                dl,
                FontFace::Mono,
                sm_px,
                cx,
                body_y + 64.0 * s,
                cw,
                to_u32(pal.mut_fg),
                &l1,
            );
            if let Some(l2) = l2 {
                text.draw_elided(
                    dl,
                    FontFace::Mono,
                    sm_px,
                    cx,
                    body_y + 84.0 * s,
                    cw,
                    to_u32(pal.mut_fg),
                    &l2,
                );
            }
        };
        if gv.loading {
            draw_throbber(
                dl,
                cx + 10.0 * s,
                body_y + 30.0 * s,
                14.0 * s,
                self.anim_tick,
                to_u32(pal.fg),
            );
            text.draw_line(
                dl,
                FontFace::Mono,
                sm_px,
                cx + 26.0 * s,
                body_y + 34.0 * s,
                cw - 26.0 * s,
                to_u32(pal.mut_fg),
                "Loading images…",
            );
        } else if let Some(err) = &gv.error {
            notice(text, dl, "Images unavailable", err);
        } else if gv.entries.is_empty() {
            notice(
                text,
                dl,
                "No images yet",
                "Image paths printed in the terminal, and images Claude reads or receives, show up here.",
            );
        } else if let Some(entry) = gv.selected_entry() {
            let shown = gv.shown_items();
            let pair = if gv.compare { gv.compare_pair() } else { None };

            // Info line: path + version detail on the left, dimensions and type on the right.
            let info_base = body_y + pad + sm_px;
            let title = match entry.kind {
                EntryKind::File => display_path(&entry.key, &gv.session_dir, home),
                EntryKind::Screenshot => format!(
                    "screenshot {}",
                    local_hhmm(entry.versions.last().map_or(0, |v| v.first_seen))
                ),
            };
            let n = entry.versions.len();
            let detail = match pair {
                Some((older, newer)) => format!("comparing v{} and v{}", older + 1, newer + 1),
                None if n > 1 => format!("v{} of {n}", gv.version_idx + 1),
                None => match entry.kind {
                    EntryKind::File => String::new(),
                    EntryKind::Screenshot => entry
                        .versions
                        .last()
                        .and_then(|v| v.tool.as_deref())
                        .map_or_else(|| "from Claude".to_owned(), |t| format!("from {t}")),
                },
            };
            let dims = gv
                .selected_item()
                .map(|it| {
                    format!(
                        "{}×{} {}, {}",
                        it.width,
                        it.height,
                        mime_label(&it.mime),
                        format_bytes(it.bytes)
                    )
                })
                .unwrap_or_default();
            let dims_w = text.measure(FontFace::Mono, sm_px, &dims);
            text.draw_line(
                dl,
                FontFace::Mono,
                sm_px,
                cx + cw - dims_w,
                info_base,
                dims_w + 2.0 * s,
                to_u32(pal.mut_fg),
                &dims,
            );
            let left_max = (cw - dims_w - 16.0 * s).max(40.0 * s);
            let detail_w = if detail.is_empty() {
                0.0
            } else {
                text.measure(FontFace::Mono, sm_px, &detail) + 14.0 * s
            };
            let title_max = (left_max - detail_w).max(left_max * 0.5);
            let title_shown = elide_left_path(text, FontFace::Mono, sm_px, &title, title_max);
            let tw = text.draw_line(
                dl,
                FontFace::Mono,
                sm_px,
                cx,
                info_base,
                title_max,
                to_u32(pal.fg),
                &title_shown,
            );
            if !detail.is_empty() {
                text.draw_elided(
                    dl,
                    FontFace::Mono,
                    sm_px,
                    cx + tw + 14.0 * s,
                    info_base,
                    (left_max - tw - 14.0 * s).max(10.0 * s),
                    to_u32(pal.mut_fg),
                    &detail,
                );
            }

            // Version strip along the bottom (files only).
            let thumb_w = (96.0 * s).round();
            let thumb_h = (54.0 * s).round();
            let thumb_gap = 8.0 * s;
            let has_strip = entry.kind == EntryKind::File;
            let strip_y = body_y + body_h - pad - thumb_h;
            let stage_y = info_base + 12.0 * s;
            let stage_bottom = if has_strip {
                strip_y - 12.0 * s
            } else {
                body_y + body_h - pad
            };
            let stage_h = (stage_bottom - stage_y).max(40.0 * s);

            // Stage: one fitted image, or two panes with captions in compare mode.
            let caption_h = if pair.is_some() { 24.0 * s } else { 0.0 };
            let pane_gap = 12.0 * s;
            let panes = shown.len().max(1);
            let pane_w = (cw - pane_gap * (panes as f32 - 1.0)) / panes as f32;
            for (k, it) in shown.iter().enumerate() {
                let px = cx + k as f32 * (pane_w + pane_gap);
                let pane = [px, stage_y, pane_w, stage_h - caption_h];
                let is_newer = pair.is_some() && k == 1;
                let frame_col = if is_newer { pal.acc } else { pal.bdr };
                dl.rect_bordered(
                    pane[0],
                    pane[1],
                    pane[2],
                    pane[3],
                    R_CTRL * s,
                    to_u32(with_alpha(pal.sec, ovl_a)),
                    bdr,
                    to_u32(frame_col),
                );
                let inner = [
                    pane[0] + 2.0 * s,
                    pane[1] + 2.0 * s,
                    pane[2] - 4.0 * s,
                    pane[3] - 4.0 * s,
                ];
                if let Some(uv) = gv.stage_uvs.as_ref().and_then(|u| u.get(k)) {
                    let [fx, fy, fw, fh] = aspect_fit(inner, it.width, it.height);
                    dl.stage(fx, fy, fw, fh, 0.0, *uv, white, 0.0, 0);
                } else if let Some(err) = &gv.stage_error {
                    let (l1, l2) =
                        wrap_two_lines(text, FontFace::Mono, sm_px, err, inner[2] - 24.0 * s);
                    let mid = inner[1] + inner[3] * 0.5;
                    text.draw_line(
                        dl,
                        FontFace::Mono,
                        sm_px,
                        inner[0] + 12.0 * s,
                        mid,
                        inner[2] - 24.0 * s,
                        to_u32(pal.err),
                        &l1,
                    );
                    if let Some(l2) = l2 {
                        text.draw_elided(
                            dl,
                            FontFace::Mono,
                            sm_px,
                            inner[0] + 12.0 * s,
                            mid + 20.0 * s,
                            inner[2] - 24.0 * s,
                            to_u32(pal.err),
                            &l2,
                        );
                    }
                } else {
                    draw_throbber(
                        dl,
                        inner[0] + inner[2] * 0.5,
                        inner[1] + inner[3] * 0.5,
                        16.0 * s,
                        self.anim_tick,
                        to_u32(pal.mut_fg),
                    );
                }
                if let Some((older, newer)) = pair {
                    let vi = if k == 0 { older } else { newer };
                    let cap_base = baseline_center(stage_y + stage_h - caption_h, caption_h, sm_px);
                    text.draw_line(
                        dl,
                        FontFace::MonoBold,
                        sm_px,
                        px,
                        cap_base,
                        pane_w * 0.5,
                        to_u32(pal.fg),
                        &format!("v{}", vi + 1),
                    );
                    let when = format!("{} ago", format_age(it.first_seen, now));
                    let when_w = text.measure(FontFace::Mono, sm_px, &when);
                    text.draw_line(
                        dl,
                        FontFace::Mono,
                        sm_px,
                        px + pane_w - when_w,
                        cap_base,
                        when_w + 2.0 * s,
                        to_u32(pal.mut_fg),
                        &when,
                    );
                }
            }

            if has_strip {
                let fit = (((cw + thumb_gap) / (thumb_w + thumb_gap)).floor() as usize).max(1);
                let first = if n <= fit {
                    0
                } else {
                    gv.version_idx.saturating_sub(fit - 1).min(n - fit)
                };
                for (slot, vi) in (first..n).take(fit).enumerate() {
                    let v = &entry.versions[vi];
                    let tx = cx + slot as f32 * (thumb_w + thumb_gap);
                    let target = HitTarget::MediaVersionThumb(vi);
                    let hov = self.hovered.as_ref() == Some(&target);
                    let in_pair = pair.is_some_and(|(o, nw)| vi == o || vi == nw);
                    let border = if vi == gv.version_idx {
                        pal.acc
                    } else if in_pair || hov {
                        pal.mut_fg
                    } else {
                        pal.bdr
                    };
                    let bw = (2.0 * s).max(2.0);
                    dl.rect_bordered(
                        tx,
                        strip_y,
                        thumb_w,
                        thumb_h,
                        R_CTRL * s,
                        to_u32(with_alpha(pal.sec, ovl_a)),
                        bw,
                        to_u32(border),
                    );
                    if let Some(tile) = self.media_tiles.get(&v.id) {
                        let inner = [
                            tx + bw,
                            strip_y + bw,
                            thumb_w - bw * 2.0,
                            thumb_h - bw * 2.0,
                        ];
                        let [fx, fy, fw, fh] = aspect_fit(inner, tile.width, tile.height);
                        dl.image(fx, fy, fw, fh, 0.0, tile.uv, white, 0.0, 0);
                    }
                    let tag = format!("v{}", vi + 1);
                    let tag_w = text.measure(FontFace::Mono, xs_px, &tag);
                    let tag_x = tx + thumb_w - tag_w - 6.0 * s;
                    let tag_y = strip_y + thumb_h - xs_px - 6.0 * s;
                    dl.rect(
                        tag_x - 3.0 * s,
                        tag_y,
                        tag_w + 6.0 * s,
                        xs_px + 4.0 * s,
                        R_CTRL * 0.5 * s,
                        to_u32(with_alpha(pal.bg, 0.78)),
                    );
                    text.draw_line(
                        dl,
                        FontFace::Mono,
                        xs_px,
                        tag_x,
                        baseline_center(tag_y, xs_px + 4.0 * s, xs_px),
                        tag_w + 2.0 * s,
                        to_u32(pal.fg),
                        &tag,
                    );
                    self.hits
                        .push_clipped([tx, strip_y, thumb_w, thumb_h], m_clip, target);
                }
            }
        }
        dl.pop_clip();

        // Footer: key legend.
        let bot_y = my + mh - bot_h;
        dl.rect(
            mx + bdr,
            bot_y,
            mw - bdr * 2.0,
            bot_h - bdr,
            R_NONE,
            to_u32(with_alpha(pal.sec, ovl_a)),
        );
        dl.rect(mx, bot_y, mw, bdr, R_NONE, to_u32(pal.bdr));
        text.draw_elided(
            dl,
            FontFace::Mono,
            xs_px,
            mx + 16.0 * s,
            baseline_center(bot_y, bot_h, xs_px),
            mw - 32.0 * s,
            to_u32(pal.mut_fg),
            "j/k image   h/l version   c compare   y copy path   o open in viewer   Esc close",
        );

        dl.pop_clip();
        dl.rect_bordered(mx, my, mw, mh, R_SURFACE * s, 0, bdr, to_u32(pal.bdr));
        (vis_rows, list_rect)
    }

    fn draw_import_modal(
        &mut self,
        ctx: &mut RenderCtx<'_>,
        w: f32,
        h: f32,
        iv: &ImportViewState,
    ) -> usize {
        let RenderCtx {
            text,
            dl,
            pal,
            s,
            alphas,
        } = ctx;
        let s = *s;
        let alphas = *alphas;
        let ovl_a = alphas.overlays;
        let mw = (w - 64.0 * s).clamp(380.0 * s, 860.0 * s);
        let mh = (h - 68.0 * s).clamp(300.0 * s, 640.0 * s);
        let mx = (w - mw) * 0.5;
        let my = (h - mh) * 0.5;
        let bdr = (1.0 * s).max(1.0);
        let xs_px = TEXT_XS * s;
        let sm_px = TEXT_SM * s;
        let md_px = TEXT_MD * s;
        let lg_px = TEXT_LG * s;

        dl.rect_bordered(
            mx,
            my,
            mw,
            mh,
            R_SURFACE * s,
            to_u32(with_alpha(pal.sec, ovl_a)),
            bdr,
            to_u32(pal.bdr),
        );
        self.hits.push([mx, my, mw, mh], HitTarget::ModalBody);

        // Two-tier header:
        // Row 1: Title + Refresh + Close
        let top_h = 42.0 * s;
        dl.rect(mx, my + top_h, mw, bdr, R_NONE, to_u32(pal.bdr));

        let close_rect = [mx + mw - 36.0 * s, my + (top_h - 24.0 * s) * 0.5, 24.0 * s, 24.0 * s];
        let close_hov = matches!(self.hovered, Some(HitTarget::ModalCloseBtn));
        if close_hov {
            dl.rect(
                close_rect[0],
                close_rect[1],
                close_rect[2],
                close_rect[3],
                R_CTRL * s,
                to_u32(pal.hov),
            );
        }
        draw_icon_centered(
            text,
            dl,
            AgIcon::Close,
            close_rect[0] + close_rect[2] * 0.5,
            close_rect[1] + close_rect[3] * 0.5,
            12.0,
            s,
            to_u32(if close_hov { pal.fg } else { pal.mut_fg }),
        );
        self.hits.push(close_rect, HitTarget::ModalCloseBtn);

        let ref_label = "Refresh";
        let ref_w = text.measure(FontFace::Mono, xs_px, ref_label) + 16.0 * s;
        let ref_rect = [
            close_rect[0] - ref_w - 8.0 * s,
            my + (top_h - 24.0 * s) * 0.5,
            ref_w,
            24.0 * s,
        ];
        let ref_hov = matches!(self.hovered, Some(HitTarget::ImportRefresh));
        dl.rect_bordered(
            ref_rect[0],
            ref_rect[1],
            ref_rect[2],
            ref_rect[3],
            R_CTRL * s,
            to_u32(if ref_hov { pal.sel } else { pal.bg }),
            bdr,
            to_u32(pal.bdr),
        );
        text.draw_line(
            dl,
            FontFace::Mono,
            xs_px,
            ref_rect[0] + 8.0 * s,
            baseline_center(ref_rect[1], ref_rect[3], xs_px),
            ref_rect[2] - 12.0 * s,
            to_u32(if ref_hov { pal.fg } else { pal.mut_fg }),
            ref_label,
        );
        self.hits.push(ref_rect, HitTarget::ImportRefresh);

        text.draw_elided(
            dl,
            FontFace::UiSemiBold,
            lg_px,
            mx + 16.0 * s,
            baseline_center(my, top_h, lg_px),
            (ref_rect[0] - mx - 24.0 * s).max(80.0 * s),
            to_u32(pal.fg),
            "Import sessions",
        );

        // Optional host selector row when multi-host is active (0px on single-machine setups).
        let mut row2_y = my + top_h + 8.0 * s;
        if self.status.is_multi_host() {
            let hchip_h = 22.0 * s;
            let mut hx = mx + 14.0 * s;
            text.draw_line(
                dl,
                FontFace::Mono,
                xs_px,
                hx,
                baseline_center(row2_y, hchip_h, xs_px),
                42.0 * s,
                to_u32(pal.mut_fg),
                "HOST",
            );
            hx += 42.0 * s;
            for (hi, hinfo) in self.status.hosts.iter().enumerate() {
                let active = hinfo.id.eq_ignore_ascii_case(&iv.host_id);
                let face = if active {
                    FontFace::MonoBold
                } else {
                    FontFace::Mono
                };
                let hw = text.measure(FontFace::MonoBold, xs_px, &hinfo.id) + 14.0 * s;
                if hx + hw > mx + mw - 14.0 * s {
                    break;
                }
                let target = HitTarget::ImportHost(hi);
                let hov = self.hovered.as_ref() == Some(&target);
                let fill = if active {
                    to_u32(pal.sel)
                } else if hov {
                    to_u32(pal.hov)
                } else {
                    to_u32(pal.bg)
                };
                dl.rect_bordered(
                    hx,
                    row2_y,
                    hw,
                    hchip_h,
                    R_CTRL * s,
                    fill,
                    bdr,
                    to_u32(if active { pal.acc } else { pal.bdr }),
                );
                text.draw_line(
                    dl,
                    face,
                    xs_px,
                    hx + 7.0 * s,
                    baseline_center(row2_y, hchip_h, xs_px),
                    hw - 10.0 * s,
                    to_u32(if active || hov { pal.fg } else { pal.mut_fg }),
                    &hinfo.id,
                );
                self.hits.push([hx, row2_y, hw, hchip_h], target);
                hx += hw + 6.0 * s;
            }
            row2_y += hchip_h + 6.0 * s;
        }

        // Row 2: Filter tabs (All / Claude / Agy) + Search input side-by-side.
        let row2_h = 28.0 * s;
        let mut px = mx + 14.0 * s;
        for (label, f) in [
            ("All", ImportToolFilter::All),
            ("Claude", ImportToolFilter::Claude),
            ("Agy", ImportToolFilter::Agy),
        ] {
            let active = iv.filter == f;
            let face = if active {
                FontFace::MonoBold
            } else {
                FontFace::Mono
            };
            let pw = text.measure(FontFace::MonoBold, xs_px, label) + 16.0 * s;
            let target = HitTarget::ImportFilter(f);
            let hov = self.hovered.as_ref() == Some(&target);
            let fill = if active {
                to_u32(pal.sel)
            } else if hov {
                to_u32(pal.hov)
            } else {
                to_u32(pal.bg)
            };
            let fg = if active || hov {
                to_u32(pal.fg)
            } else {
                to_u32(pal.mut_fg)
            };
            dl.rect_bordered(
                px,
                row2_y + 1.0 * s,
                pw,
                row2_h - 2.0 * s,
                R_CTRL * s,
                fill,
                bdr,
                to_u32(if active { pal.acc } else { pal.bdr }),
            );
            text.draw_line(
                dl,
                face,
                xs_px,
                px + 8.0 * s,
                baseline_center(row2_y + 1.0 * s, row2_h - 2.0 * s, xs_px),
                pw - 10.0 * s,
                fg,
                label,
            );
            self.hits.push([px, row2_y + 1.0 * s, pw, row2_h - 2.0 * s], target);
            px += pw + 6.0 * s;
        }

        let search_x = px + 6.0 * s;
        let search_w = (mx + mw - 14.0 * s - search_x).max(80.0 * s);
        let search_rect = [search_x, row2_y, search_w, row2_h];
        dl.rect_bordered(
            search_rect[0],
            search_rect[1],
            search_rect[2],
            search_rect[3],
            R_CTRL * s,
            to_u32(pal.bg),
            bdr,
            to_u32(pal.bdr),
        );
        draw_text_input_field(
            &mut RenderCtx {
                text,
                dl,
                pal,
                s,
                alphas,
            },
            search_rect,
            sm_px,
            ModalFieldValue::Editable(&iv.query),
            "Filter by title, project, or ID…",
            true,
        );
        self.hits.push(search_rect, HitTarget::ImportSearchInput);

        // Session list area
        let list_y = row2_y + row2_h + 10.0 * s;
        let bot_h = MODAL_FOOTER_H * s;
        let list_h = (mh - (list_y - my) - bot_h).max(80.0 * s);
        let row_h = 42.0 * s;
        let vis_count = ((list_h / row_h).floor() as usize).max(1);

        let filtered = iv.filtered_indices();
        let now = now_secs();
        let list_clip = [mx + 8.0 * s, list_y, mw - 16.0 * s, list_h];
        let mono_pal = is_monochrome_palette(pal);

        dl.push_clip(list_clip[0], list_clip[1], list_clip[2], list_clip[3]);
        if iv.loading {
            draw_throbber(
                dl,
                mx + 26.0 * s,
                list_y + 24.0 * s,
                14.0 * s,
                self.anim_tick,
                to_u32(pal.fg),
            );
            text.draw_line(
                dl,
                FontFace::Mono,
                sm_px,
                mx + 42.0 * s,
                list_y + 28.0 * s,
                mw - 56.0 * s,
                to_u32(pal.mut_fg),
                "Scanning ~/.claude and ~/.gemini/antigravity-cli…",
            );
        } else if filtered.is_empty() {
            text.draw_line(
                dl,
                FontFace::Mono,
                sm_px,
                mx + 20.0 * s,
                list_y + 28.0 * s,
                mw - 40.0 * s,
                to_u32(pal.mut_fg),
                "No matching Claude or Agy sessions found.",
            );
        } else {
            let has_sb = filtered.len() > vis_count;
            let sb_reserve = if has_sb { 8.0 * s } else { 0.0 };
            let start = iv.scroll.min(filtered.len().saturating_sub(1));
            let end = (start + vis_count + 1).min(filtered.len());

            for (slot, vis_idx) in (start..end).enumerate() {
                let item_idx = filtered[vis_idx];
                let Some(item) = iv.items.get(item_idx) else {
                    continue;
                };
                let ry = list_y + slot as f32 * row_h;
                if ry + row_h < list_y || ry > list_y + list_h {
                    continue;
                }
                let row_rect = [
                    mx + 12.0 * s,
                    ry + 2.0 * s,
                    mw - 24.0 * s - sb_reserve,
                    row_h - 4.0 * s,
                ];
                let is_cur = vis_idx == iv.cursor;
                let is_checked = iv.selected.iter().any(|id| id == &item.external_id);
                let target = HitTarget::ImportRow(item_idx);
                let hov = self.hovered.as_ref() == Some(&target);

                // Universal list selection idiom: borderless pal.sel + 2px left pal.acc bar.
                if is_cur || hov {
                    dl.rect(
                        row_rect[0],
                        row_rect[1],
                        row_rect[2],
                        row_rect[3],
                        R_CTRL * s,
                        to_u32(if is_cur { pal.sel } else { pal.hov }),
                    );
                }
                if is_cur {
                    dl.rect(
                        row_rect[0],
                        row_rect[1] + 5.0 * s,
                        (ACCENT_BAR_W * s).max(2.0),
                        row_rect[3] - 10.0 * s,
                        1.0 * s,
                        to_u32(pal.acc),
                    );
                }

                // Checkbox / imported mark
                let box_str = if item.already_imported {
                    "✓"
                } else if is_checked {
                    "[x]"
                } else {
                    "[ ]"
                };
                let box_col = if item.already_imported {
                    to_u32(pal.mut_fg)
                } else if is_checked {
                    to_u32(pal.acc)
                } else {
                    to_u32(pal.mut_fg)
                };
                text.draw_line(
                    dl,
                    FontFace::Mono,
                    sm_px,
                    row_rect[0] + 10.0 * s,
                    baseline_center(row_rect[1], row_rect[3], sm_px),
                    28.0 * s,
                    box_col,
                    box_str,
                );

                // Plain unboxed tool tag (`CL` / `AG`), harmonized for Monolith and Paper.
                let badge = if item.tool == "claude" { "CL" } else { "AG" };
                let badge_x = row_rect[0] + 40.0 * s;
                let badge_col = if mono_pal {
                    if item.tool == "claude" {
                        to_u32(pal.fg)
                    } else {
                        to_u32(pal.mut_fg)
                    }
                } else if pal.light {
                    // Harmonize Paper's CL & AG tags with terracotta pal.acc (slate + plum).
                    if item.tool == "claude" {
                        rgba(0x3b, 0x52, 0x6b, 255)
                    } else {
                        rgba(0x6e, 0x3a, 0x87, 255)
                    }
                } else if item.tool == "claude" {
                    rgba(0x8a, 0xb0, 0xd0, 255)
                } else {
                    rgba(0xb7, 0x94, 0xe8, 255)
                };
                text.draw_line(
                    dl,
                    FontFace::MonoBold,
                    xs_px,
                    badge_x,
                    row_rect[1] + 16.5 * s,
                    24.0 * s,
                    badge_col,
                    badge,
                );

                // Age on right
                let age = if item.updated_at > 0 {
                    format_age(item.updated_at, now)
                } else {
                    "-".to_owned()
                };
                let age_w = text.measure(FontFace::Mono, xs_px, &age);
                let status_tag = if item.already_imported {
                    "imported"
                } else {
                    ""
                };
                let tag_w = if status_tag.is_empty() {
                    0.0
                } else {
                    text.measure(FontFace::Mono, xs_px, status_tag) + 12.0 * s
                };
                text.draw_line(
                    dl,
                    FontFace::Mono,
                    xs_px,
                    row_rect[0] + row_rect[2] - age_w - 10.0 * s,
                    row_rect[1] + 16.5 * s,
                    age_w + 4.0 * s,
                    to_u32(pal.mut_fg),
                    &age,
                );
                if !status_tag.is_empty() {
                    text.draw_line(
                        dl,
                        FontFace::Mono,
                        xs_px,
                        row_rect[0] + row_rect[2] - age_w - tag_w - 8.0 * s,
                        row_rect[1] + 16.5 * s,
                        tag_w,
                        to_u32(pal.ok),
                        status_tag,
                    );
                }

                // Title (line 1) & shortened dir + UTF-8 safe short id (line 2)
                let text_x = badge_x + 26.0 * s;
                let text_w = (row_rect[2] - (text_x - row_rect[0]) - age_w - tag_w - 22.0 * s)
                    .max(80.0 * s);
                text.draw_elided(
                    dl,
                    FontFace::UiSemiBold,
                    md_px,
                    text_x,
                    row_rect[1] + 16.5 * s,
                    text_w,
                    to_u32(if item.already_imported {
                        pal.mut_fg
                    } else {
                        pal.fg
                    }),
                    &item.title,
                );
                let short_id: String = item.external_id.chars().take(8).collect();
                let sub = format!(
                    "{}  ·  {}",
                    self.status
                        .shorten_path_for_host(&iv.host_id, &item.directory),
                    short_id
                );
                text.draw_elided(
                    dl,
                    FontFace::Mono,
                    xs_px,
                    text_x,
                    row_rect[1] + 32.0 * s,
                    (row_rect[2] - (text_x - row_rect[0]) - 16.0 * s).max(80.0 * s),
                    to_u32(pal.mut_fg),
                    &sub,
                );

                self.hits.push_clipped(row_rect, list_clip, target);
            }

            if has_sb {
                draw_row_scrollbar(
                    &mut RenderCtx {
                        text,
                        dl,
                        pal,
                        s,
                        alphas,
                    },
                    [mx + mw - 12.0 * s, list_y + 4.0 * s, 3.0 * s, (list_h - 8.0 * s).max(1.0)],
                    filtered.len(),
                    vis_count,
                    start,
                    0.55,
                );
            }
        }
        dl.pop_clip();

        // Unified 48px modal footer (10px top/bottom padding around 28px buttons).
        let bot_y = my + mh - bot_h;
        dl.rect(mx, bot_y, mw, bdr, R_NONE, to_u32(pal.bdr));
        let btn_h = 28.0 * s;
        let btn_y = bot_y + 10.0 * s;

        let n_sel = iv.selected.len();
        let primary_label = if n_sel > 0 {
            format!("Import {n_sel} (dormant)")
        } else {
            "Import & resume".to_owned()
        };
        let primary_launch = n_sel == 0;
        let pw = text.measure(FontFace::MonoBold, sm_px, &primary_label) + 22.0 * s;
        let pr = [mx + mw - pw - 14.0 * s, btn_y, pw, btn_h];
        let phov = self.hovered.as_ref() == Some(&HitTarget::ImportSubmit(primary_launch));
        dl.rect_bordered(
            pr[0],
            pr[1],
            pr[2],
            pr[3],
            R_CTRL * s,
            to_u32(if phov {
                with_alpha(pal.acc, 0.85)
            } else {
                pal.acc
            }),
            bdr,
            to_u32(pal.acc),
        );
        text.draw_line(
            dl,
            FontFace::MonoBold,
            sm_px,
            pr[0] + 11.0 * s,
            baseline_center(pr[1], btn_h, sm_px),
            pr[2] - 14.0 * s,
            to_u32(pal.acc_fg),
            &primary_label,
        );
        self.hits.push(pr, HitTarget::ImportSubmit(primary_launch));

        let sec_label = if n_sel > 0 {
            format!("Resume {n_sel}")
        } else {
            "Import dormant".to_owned()
        };
        let sec_launch = n_sel > 0;
        let sw = text.measure(FontFace::Mono, sm_px, &sec_label) + 20.0 * s;
        let sr = [pr[0] - sw - 8.0 * s, btn_y, sw, btn_h];
        let shov = self.hovered.as_ref() == Some(&HitTarget::ImportSubmit(sec_launch));
        dl.rect_bordered(
            sr[0],
            sr[1],
            sr[2],
            sr[3],
            R_CTRL * s,
            to_u32(if shov { pal.sel } else { pal.bg }),
            bdr,
            to_u32(pal.bdr),
        );
        text.draw_line(
            dl,
            FontFace::Mono,
            sm_px,
            sr[0] + 10.0 * s,
            baseline_center(sr[1], btn_h, sm_px),
            sr[2] - 12.0 * s,
            to_u32(if shov { pal.fg } else { pal.mut_fg }),
            &sec_label,
        );
        self.hits.push(sr, HitTarget::ImportSubmit(sec_launch));

        let hint_w = (sr[0] - mx - 24.0 * s).max(80.0 * s);
        text.draw_elided(
            dl,
            FontFace::Mono,
            xs_px,
            mx + 14.0 * s,
            baseline_center(bot_y, bot_h, xs_px),
            hint_w,
            to_u32(pal.mut_fg),
            "Tab filter · Ctrl+Space check · Ctrl+A all · Enter import · Esc close",
        );

        vis_count
    }

    fn draw_modal_footer(
        &mut self,
        ctx: &mut RenderCtx<'_>,
        bounds: [f32; 3],
        submit_label: &str,
        hint: &str,
        destructive: bool,
    ) {
        let RenderCtx {
            text, dl, pal, s, ..
        } = ctx;
        let s = *s;
        let bdr = (1.0 * s).max(1.0);
        let [mx, footer_y, mw] = bounds;
        let footer_h = MODAL_FOOTER_H * s;
        let btn_h = 28.0 * s;
        let btn_y = footer_y + 10.0 * s;
        let sm_px = TEXT_SM * s;
        let xs_px = TEXT_XS * s;

        dl.rect(mx, footer_y, mw, bdr, R_NONE, to_u32(pal.bdr));

        let sub_w = text.measure(FontFace::MonoBold, sm_px, submit_label) + 24.0 * s;
        let sub_rect = [mx + mw - 20.0 * s - sub_w, btn_y, sub_w, btn_h];
        let sub_hov = matches!(self.hovered, Some(HitTarget::ModalSubmit));
        let sub_base = if destructive { pal.err } else { pal.acc };
        let sub_fill = to_u32(if sub_hov {
            with_alpha(sub_base, 0.85)
        } else {
            sub_base
        });
        let sub_fg = if destructive {
            if pal.light {
                rgba(0xff, 0xff, 0xff, 255)
            } else {
                to_u32(pal.acc_fg)
            }
        } else {
            to_u32(pal.acc_fg)
        };
        dl.rect_bordered(
            sub_rect[0],
            sub_rect[1],
            sub_rect[2],
            sub_rect[3],
            R_CTRL * s,
            sub_fill,
            bdr,
            to_u32(sub_base),
        );
        text.draw_line(
            dl,
            FontFace::MonoBold,
            sm_px,
            sub_rect[0] + 12.0 * s,
            baseline_center(sub_rect[1], btn_h, sm_px),
            sub_w - 16.0 * s,
            sub_fg,
            submit_label,
        );
        self.hits.push(sub_rect, HitTarget::ModalSubmit);

        let can_w = text.measure(FontFace::Mono, sm_px, "Cancel") + 22.0 * s;
        let can_rect = [sub_rect[0] - can_w - 8.0 * s, btn_y, can_w, btn_h];
        let can_hov = matches!(self.hovered, Some(HitTarget::ModalCancel));
        dl.rect_bordered(
            can_rect[0],
            can_rect[1],
            can_rect[2],
            can_rect[3],
            R_CTRL * s,
            to_u32(if can_hov { pal.sel } else { pal.bg }),
            bdr,
            to_u32(pal.bdr),
        );
        text.draw_line(
            dl,
            FontFace::Mono,
            sm_px,
            can_rect[0] + 11.0 * s,
            baseline_center(can_rect[1], btn_h, sm_px),
            can_w - 16.0 * s,
            to_u32(if can_hov { pal.fg } else { pal.mut_fg }),
            "Cancel",
        );
        self.hits.push(can_rect, HitTarget::ModalCancel);

        let hint_max = (can_rect[0] - (mx + 28.0 * s)).max(0.0);
        if hint_max > 24.0 * s {
            text.draw_elided(
                dl,
                FontFace::Mono,
                xs_px,
                mx + 20.0 * s,
                baseline_center(footer_y, footer_h, xs_px),
                hint_max,
                to_u32(pal.mut_fg),
                hint,
            );
        }
    }
}

fn draw_modal_input(
    hits: &mut HitList<HitTarget>,
    ctx: &mut RenderCtx<'_>,
    bounds: [f32; 3],
    spec: ModalInput<'_>,
    clip: Option<[f32; 4]>,
) {
    let [x, y, w] = bounds;
    let s = ctx.s;
    let bdr = (1.0 * s).max(1.0);
    let xs_px = TEXT_XS * s;
    let sm_px = TEXT_SM * s;
    let md_px = TEXT_MD * s;
    let bh = 30.0 * s;

    ctx.text.draw_line(
        ctx.dl,
        FontFace::Mono,
        xs_px,
        x,
        baseline_center(y, bh, xs_px),
        72.0 * s,
        to_u32(if spec.focused {
            ctx.pal.fg
        } else {
            ctx.pal.mut_fg
        }),
        spec.label,
    );
    let bx = x + 76.0 * s;
    let bw = (w - 76.0 * s).max(60.0 * s);
    let rect = [bx, y, bw, bh];

    match spec.value {
        ModalFieldValue::Editable(_) => {
            ctx.dl.rect_bordered(
                bx,
                y,
                bw,
                bh,
                R_CTRL * s,
                to_u32(ctx.pal.bg),
                bdr,
                to_u32(if spec.focused { ctx.pal.acc } else { ctx.pal.bdr }),
            );
            draw_text_input_field(ctx, rect, md_px, spec.value, spec.placeholder, spec.focused);
        }
        ModalFieldValue::Picker(label) => {
            ctx.dl.rect_bordered(
                bx,
                y,
                bw,
                bh,
                R_CTRL * s,
                to_u32(if spec.focused { ctx.pal.sel } else { ctx.pal.bg }),
                bdr,
                to_u32(if spec.focused { ctx.pal.acc } else { ctx.pal.bdr }),
            );
            let chev = "‹ ›";
            let chev_w = ctx.text.measure(FontFace::Mono, sm_px, chev);
            ctx.text.draw_line(
                ctx.dl,
                FontFace::Mono,
                sm_px,
                bx + bw - chev_w - 10.0 * s,
                baseline_center(y, bh, sm_px),
                chev_w + 4.0 * s,
                to_u32(ctx.pal.mut_fg),
                chev,
            );
            ctx.text.draw_elided(
                ctx.dl,
                FontFace::Mono,
                sm_px,
                bx + 10.0 * s,
                baseline_center(y, bh, sm_px),
                (bw - chev_w - 28.0 * s).max(20.0 * s),
                to_u32(ctx.pal.fg),
                label,
            );
        }
        ModalFieldValue::Toggle { checked, label } => {
            // Borderless inline toggle/checkbox row (never masquerades as a text input).
            if spec.focused {
                ctx.dl.rect(bx, y, bw, bh, R_CTRL * s, to_u32(ctx.pal.sel));
            }
            let box_sz = 14.0 * s;
            let box_x = bx + 4.0 * s;
            let box_y = y + (bh - box_sz) * 0.5;
            ctx.dl.rect_bordered(
                box_x,
                box_y,
                box_sz,
                box_sz,
                (R_CTRL * 0.5) * s,
                to_u32(if checked { ctx.pal.acc } else { ctx.pal.bg }),
                bdr,
                to_u32(if checked || spec.focused {
                    ctx.pal.acc
                } else {
                    ctx.pal.bdr
                }),
            );
            if checked {
                let mark_px = TEXT_XS * s;
                let mw = ctx.text.measure(FontFace::MonoBold, mark_px, "✓");
                ctx.text.draw_line(
                    ctx.dl,
                    FontFace::MonoBold,
                    mark_px,
                    box_x + (box_sz - mw) * 0.5,
                    baseline_center(box_y, box_sz, mark_px),
                    box_sz,
                    to_u32(ctx.pal.acc_fg),
                    "✓",
                );
            }
            ctx.text.draw_elided(
                ctx.dl,
                FontFace::Mono,
                sm_px,
                box_x + box_sz + 8.0 * s,
                baseline_center(y, bh, sm_px),
                (bw - box_sz - 16.0 * s).max(20.0 * s),
                to_u32(if checked || spec.focused {
                    ctx.pal.fg
                } else {
                    ctx.pal.mut_fg
                }),
                label,
            );
        }
    }

    if let Some(c) = clip {
        hits.push_clipped(rect, c, HitTarget::ModalField(spec.field_idx));
    } else {
        hits.push(rect, HitTarget::ModalField(spec.field_idx));
    }
}

fn draw_text_input_field(
    ctx: &mut RenderCtx<'_>,
    rect: [f32; 4],
    font_px: f32,
    value: ModalFieldValue<'_>,
    placeholder: &str,
    focused: bool,
) {
    let RenderCtx {
        text, dl, pal, s, ..
    } = ctx;
    let s = *s;
    let [bx, by, bw, bh] = rect;
    let inner_x = bx + 10.0 * s;
    let inner_w = (bw - 20.0 * s).max(20.0 * s);
    let baseline = baseline_center(by, bh, font_px);
    let caret_pad = (bh * 0.2).max(4.0 * s);

    let (raw_text, editable_cursor) = match value {
        ModalFieldValue::Editable(inp) => (inp.as_str(), Some(inp.cursor_byte())),
        ModalFieldValue::Picker(s_val) | ModalFieldValue::Toggle { label: s_val, .. } => {
            (s_val, None)
        }
    };
    let show_caret = editable_cursor.is_some();

    dl.push_clip(
        inner_x - 2.0 * s,
        by + 1.0 * s,
        inner_w + 4.0 * s,
        bh - 2.0 * s,
    );
    if raw_text.is_empty() {
        if focused && show_caret {
            dl.rect(
                inner_x,
                by + caret_pad,
                (1.8 * s).max(1.5),
                (bh - caret_pad * 2.0).max(8.0 * s),
                1.0 * s,
                to_u32(pal.acc),
            );
            if !placeholder.is_empty() {
                text.draw_elided(
                    dl,
                    FontFace::Mono,
                    font_px,
                    inner_x + 4.0 * s,
                    baseline,
                    (inner_w - 6.0 * s).max(10.0 * s),
                    to_u32(pal.ph),
                    placeholder,
                );
            }
        } else if !placeholder.is_empty() {
            text.draw_elided(
                dl,
                FontFace::Mono,
                font_px,
                inner_x,
                baseline,
                inner_w,
                to_u32(pal.ph),
                placeholder,
            );
        }
    } else if focused
        && let Some(cursor_byte) = editable_cursor
    {
        let before = &raw_text[..cursor_byte];
        let before_w = text.measure(FontFace::Mono, font_px, before);
        let scroll_x = (before_w - (inner_w - 16.0 * s)).max(0.0);
        let draw_x = inner_x - scroll_x;
        text.draw_line(
            dl,
            FontFace::Mono,
            font_px,
            draw_x,
            baseline,
            inner_w + scroll_x,
            to_u32(pal.fg),
            raw_text,
        );
        let caret_x = (draw_x + before_w).clamp(inner_x, inner_x + inner_w - 2.0 * s);
        dl.rect(
            caret_x,
            by + caret_pad,
            (1.8 * s).max(1.5),
            (bh - caret_pad * 2.0).max(8.0 * s),
            1.0 * s,
            to_u32(pal.acc),
        );
    } else {
        text.draw_elided(
            dl,
            FontFace::Mono,
            font_px,
            inner_x,
            baseline,
            inner_w,
            to_u32(pal.fg),
            raw_text,
        );
    }
    dl.pop_clip();
}

/// Left-elides a file path so the basename stays visible (`…/app.rs`), UTF-8 char-boundary safe.
fn elide_left_path(
    text: &mut TextEngine,
    face: FontFace,
    px: f32,
    path: &str,
    max_w: f32,
) -> String {
    if text.measure(face, px, path) <= max_w {
        return path.to_owned();
    }
    let ell_w = text.measure(face, px, "…");
    let budget = max_w - ell_w;
    if budget <= 0.0 {
        return "…".to_owned();
    }
    for (byte_idx, _) in path.char_indices().skip(1) {
        let tail = &path[byte_idx..];
        if text.measure(face, px, tail) <= budget {
            let mut out = String::with_capacity('…'.len_utf8() + tail.len());
            out.push('…');
            out.push_str(tail);
            return out;
        }
    }
    "…".to_owned()
}

fn digit_key_index(keycode: u32) -> Option<usize> {
    match keycode {
        KEY_1 => Some(0),
        KEY_2 => Some(1),
        KEY_3 => Some(2),
        KEY_4 => Some(3),
        KEY_5 => Some(4),
        KEY_6 => Some(5),
        KEY_7 => Some(6),
        KEY_8 => Some(7),
        KEY_9 => Some(8),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use velterm_core::model::{DiffFile, DiffLine};

    #[test]
    fn text_input_state_caret_utf8_and_readline_chords() {
        let mut inp = TextInputState::new("héllo/wörld");
        assert_eq!(inp.cursor, 11);

        // Move left across multi-byte UTF-8 chars and insert in middle.
        assert!(inp.move_left()); // before 'd'
        assert!(inp.move_left()); // before 'l'
        assert!(inp.move_left()); // before 'r'
        assert!(inp.move_left()); // before 'ö'
        assert!(inp.insert_char('!'));
        assert_eq!(inp.as_str(), "héllo/w!örld");
        assert_eq!(inp.cursor, 8);

        // Delete forward removes 'ö' safely.
        assert!(inp.delete_forward());
        assert_eq!(inp.as_str(), "héllo/w!rld");

        // Ctrl+W deletes previous word up to '/'.
        assert!(inp.delete_prev_word());
        assert_eq!(inp.as_str(), "héllo/rld");
        assert_eq!(inp.cursor, 6);

        // Ctrl+U deletes to start of line.
        assert!(inp.delete_to_start());
        assert_eq!(inp.as_str(), "rld");
        assert_eq!(inp.cursor, 0);

        // Ctrl+E moves to end, Ctrl+A moves to start.
        assert!(inp.move_end());
        assert_eq!(inp.cursor, 3);
        assert!(inp.move_home());
        assert_eq!(inp.cursor, 0);

        // Ctrl+V paste collapses newlines and inserts at caret.
        let out = inp.handle_key(
            KEY_V,
            Modifiers {
                ctrl: true,
                ..Default::default()
            },
            None,
            || Some("foo\nbar".to_owned()),
        );
        assert_eq!(out, TextInputOutcome::Edited);
        assert_eq!(inp.as_str(), "foo barrld");
    }

    #[test]
    fn diff_review_comments_keyed_by_line_idx_and_exclude_hunk_headers() {
        let mut app = AppState::new(ThemeKind::Monolith, 1200, 800, 1.0, None);
        app.connected = true;
        app.overlay = Overlay::DiffReview(Box::new(DiffViewState {
            host_id: LOCAL_HOST_ID.into(),
            session_id: "s1".into(),
            session_name: "demo".into(),
            loading: false,
            diff: Some(SessionDiff {
                host_id: String::new(),
                session_id: "s1".into(),
                repo_root: "/tmp".into(),
                branch: "main".into(),
                truncated: false,
                files: vec![DiffFile {
                    path: "src/app.rs".into(),
                    status: "M".into(),
                    additions: 1,
                    deletions: 1,
                    lines: vec![
                        DiffLine {
                            kind: DiffLineKind::Hunk,
                            old_line: None,
                            new_line: None,
                            text: "@@ -10,1 +10,1 @@".into(),
                        },
                        DiffLine {
                            kind: DiffLineKind::Del,
                            old_line: Some(10),
                            new_line: None,
                            text: "let old = 1;".into(),
                        },
                        DiffLine {
                            kind: DiffLineKind::Add,
                            old_line: None,
                            new_line: Some(10),
                            text: "let new = 2;".into(),
                        },
                    ],
                }],
            }),
            file_idx: 0,
            file_scroll: 0,
            file_pane_rect: [0.0; 4],
            line_idx: 0, // Hunk header
            scroll_lines: 0,
            h_scroll: 0,
            diff_visible_rows: 20,
            comments: Vec::new(),
            composing: None,
            confirm_discard: false,
        }));

        // Pressing 'c' on Hunk header (line_idx=0) must NOT open composer.
        app.handle_key(KEY_C, Modifiers::default(), Some('c'));
        if let Overlay::DiffReview(dv) = &app.overlay {
            assert!(dv.composing.is_none());
        } else {
            panic!("expected DiffReview");
        }

        // Move down to Del line (line_idx=1, old_line=10) and add comment.
        app.handle_key(KEY_J, Modifiers::default(), Some('j'));
        app.handle_key(KEY_C, Modifiers::default(), Some('c'));
        app.handle_key(0, Modifiers::default(), Some('x'));
        app.handle_key(KEY_ENTER, Modifiers::default(), None);

        if let Overlay::DiffReview(dv) = &app.overlay {
            assert_eq!(dv.comments.len(), 1);
            assert_eq!(dv.comments[0].line_idx, 1);
            assert_eq!(dv.comments[0].line_num, 10);
            // Add line (line_idx=2) also has line_num=10, but must NOT match line_idx=1!
            let on_del = dv
                .comments
                .iter()
                .filter(|c| c.file_path == "src/app.rs" && c.line_idx == 1)
                .count();
            let on_add = dv
                .comments
                .iter()
                .filter(|c| c.file_path == "src/app.rs" && c.line_idx == 2)
                .count();
            assert_eq!(on_del, 1);
            assert_eq!(on_add, 0);
        } else {
            panic!("expected DiffReview");
        }

        // Pressing Esc with unsent comments asks for confirmation instead of closing immediately.
        app.handle_key(KEY_ESC, Modifiers::default(), None);
        assert!(matches!(&app.overlay, Overlay::DiffReview(dv) if dv.confirm_discard));
    }

    #[test]
    fn qa_opens_confirmation_and_emits_quit_request_on_confirm() {
        let mut app = AppState::new(ThemeKind::Monolith, 1200, 800, 1.0, None);
        app.connected = true;
        app.execute_command_bar(CmdMode::Ex, "qa");
        assert!(!app.quit);
        assert!(matches!(
            app.overlay,
            Overlay::ConfirmAction {
                kind: ConfirmKind::QuitDaemon,
                ..
            }
        ));
        // Confirm with Enter -> emits Request::Quit and sets app.quit = true.
        app.handle_key(KEY_ENTER, Modifiers::default(), None);
        assert!(app.quit);
        let actions = app.take_actions();
        assert!(actions
            .iter()
            .any(|a| matches!(a, UiAction::Rpc(Request::Quit))));
    }

    #[test]
    fn command_bar_history_isolated_per_mode_and_fuzzy_go_resolves() {
        let mut app = AppState::new(ThemeKind::Monolith, 1200, 800, 1.0, None);
        app.populate_bench_data();

        // Fuzzy `:go` resolves `vlvk` -> `velterm-vk` (id "s1").
        assert_eq!(
            app.resolve_session_ref("vlvk").map(|(_, id)| id).as_deref(),
            Some("s1")
        );

        // Ex history stays isolated from Jump history, and internal tokens are never saved.
        app.open_command_bar(CmdMode::Ex, "theme Paper");
        app.handle_key(KEY_ENTER, Modifiers::default(), None);

        app.open_command_bar(CmdMode::Jump, "velterm");
        app.handle_key(KEY_ENTER, Modifiers::default(), None);

        app.open_command_bar(CmdMode::Ex, "");
        assert!(app.cmdbar.history().iter().any(|h| h == "theme Paper"));
        assert!(!app.cmdbar.history().iter().any(|h| h.starts_with("__")));
    }

    #[test]
    fn term_key_does_not_force_immediate_dirty_render() {
        let mut app = AppState::new(ThemeKind::Monolith, 1200, 800, 1.0, None);
        app.populate_bench_data();
        app.focus = FocusMode::Term;
        app.dirty = false;
        let _ = app.take_actions();

        app.handle_key(KEY_A, Modifiers::default(), Some('a'));
        assert!(
            !app.dirty,
            "TermKey must not force an immediate mid-redraw Vulkan render before PTY echoes"
        );
        let actions = app.take_actions();
        assert!(matches!(actions.as_slice(), [UiAction::TermKey { .. }]));
    }

    #[test]
    fn diff_comment_delete_shifts_editing_index_and_closes_when_deleted() {
        let mut app = AppState::new(ThemeKind::Monolith, 1200, 800, 1.0, None);
        app.overlay = Overlay::DiffReview(Box::new(DiffViewState {
            host_id: LOCAL_HOST_ID.into(),
            session_id: "s1".into(),
            session_name: "demo".into(),
            loading: false,
            diff: None,
            file_idx: 0,
            file_scroll: 0,
            file_pane_rect: [0.0; 4],
            line_idx: 0,
            scroll_lines: 0,
            h_scroll: 0,
            diff_visible_rows: 20,
            comments: vec![
                ReviewComment {
                    file_path: "a.rs".into(),
                    line_idx: 1,
                    line_num: 1,
                    body: "c0".into(),
                },
                ReviewComment {
                    file_path: "a.rs".into(),
                    line_idx: 2,
                    line_num: 2,
                    body: "c1".into(),
                },
                ReviewComment {
                    file_path: "a.rs".into(),
                    line_idx: 3,
                    line_num: 3,
                    body: "c2".into(),
                },
            ],
            composing: Some(DiffCommentCompose {
                line_idx: 3,
                editing_comment_idx: Some(2),
                input: TextInputState::new("c2-edited"),
            }),
            confirm_discard: false,
        }));

        // Delete comment 0 while editing comment 2 -> editing_comment_idx shifts to 1.
        app.hits
            .push([0.0, 0.0, 20.0, 20.0], HitTarget::DiffCommentDelete(0));
        app.handle_left_click(10.0, 10.0);
        if let Overlay::DiffReview(dv) = &app.overlay {
            assert_eq!(dv.comments.len(), 2);
            assert_eq!(
                dv.composing.as_ref().and_then(|c| c.editing_comment_idx),
                Some(1)
            );
        } else {
            panic!("expected DiffReview");
        }

        // Delete the currently edited comment (now at index 1) -> composer closes.
        app.hits.clear();
        app.hits
            .push([0.0, 0.0, 20.0, 20.0], HitTarget::DiffCommentDelete(1));
        app.handle_left_click(10.0, 10.0);
        if let Overlay::DiffReview(dv) = &app.overlay {
            assert_eq!(dv.comments.len(), 1);
            assert!(dv.composing.is_none());
        } else {
            panic!("expected DiffReview");
        }
    }

    #[test]
    fn diff_reload_clamps_out_of_bounds_indices_and_clears_composing() {
        let mut app = AppState::new(ThemeKind::Monolith, 1200, 800, 1.0, None);
        app.overlay = Overlay::DiffReview(Box::new(DiffViewState {
            host_id: LOCAL_HOST_ID.into(),
            session_id: "s1".into(),
            session_name: "demo".into(),
            loading: true,
            diff: None,
            file_idx: 0,
            file_scroll: 9,
            file_pane_rect: [0.0; 4],
            line_idx: 42,
            scroll_lines: 35,
            h_scroll: 0,
            diff_visible_rows: 10,
            comments: Vec::new(),
            composing: Some(DiffCommentCompose {
                line_idx: 42,
                editing_comment_idx: None,
                input: TextInputState::new("draft"),
            }),
            confirm_discard: false,
        }));

        app.handle_response(Response::Diff(Box::new(SessionDiff {
            host_id: String::new(),
            session_id: "s1".into(),
            repo_root: "/tmp".into(),
            branch: "main".into(),
            truncated: false,
            files: vec![DiffFile {
                path: "src/lib.rs".into(),
                status: "M".into(),
                additions: 1,
                deletions: 0,
                lines: vec![
                    DiffLine {
                        kind: DiffLineKind::Hunk,
                        old_line: None,
                        new_line: None,
                        text: "@@ -1,1 +1,2 @@".into(),
                    },
                    DiffLine {
                        kind: DiffLineKind::Add,
                        old_line: None,
                        new_line: Some(2),
                        text: "+ok".into(),
                    },
                ],
            }],
        })));

        if let Overlay::DiffReview(dv) = &app.overlay {
            assert!(!dv.loading);
            assert_eq!(dv.file_idx, 0);
            assert_eq!(dv.file_scroll, 0);
            assert_eq!(dv.line_idx, 1);
            assert_eq!(dv.scroll_lines, 0);
            assert!(dv.composing.is_none());
        } else {
            panic!("expected DiffReview");
        }
    }

    #[test]
    fn intentional_switch_to_dead_session_does_not_arm_auto_detach_guard() {
        let mut app = AppState::new(ThemeKind::Monolith, 1200, 800, 1.0, None);
        let mk_sess = |id: &str, name: &str, status: SessionStatus| Session {
            id: id.into(),
            name: name.into(),
            tool: "claude".into(),
            group_id: String::new(),
            directory: "/tmp".into(),
            agent_session_id: None,
            worktree_branch: None,
            worktree_repo: None,
            status,
            summary: String::new(),
            archived: false,
            created_at: 0,
            updated_at: 0,
            host_id: String::new(),
            media_count: 0,
            media_revision: 0,
        };
        app.status = DaemonStatus {
            sessions: vec![
                mk_sess("live", "live-sess", SessionStatus::Idle),
                mk_sess("dead", "dead-sess", SessionStatus::Dead),
            ],
            ..Default::default()
        };
        app.rebuild_rail();
        app.active_session_id = Some("live".into());
        app.active_session_host = Some(LOCAL_HOST_ID.into());
        app.attached_session = Some((LOCAL_HOST_ID.into(), "live".into()));
        app.selected_idx = 0;
        app.focus = FocusMode::Term;
        app.auto_detached_at = None;

        // Intentional Ctrl+Shift+J onto dead session drops focus to NAV without arming auto_detached_at.
        app.handle_key(
            KEY_J,
            Modifiers {
                ctrl: true,
                shift: true,
                alt: false,
            },
            None,
        );
        assert_eq!(app.active_session_id.as_deref(), Some("dead"));
        assert_eq!(app.focus, FocusMode::Nav);
        assert!(
            app.auto_detached_at.is_none(),
            "intentional switch to dead session must not trigger false-positive exit guard"
        );

        // Pressing q closes immediately instead of showing a spurious exit-guard toast.
        app.handle_key(KEY_Q, Modifiers::default(), Some('q'));
        assert!(app.quit);
    }

    #[test]
    fn pointer_leave_emits_mouse_release_when_term_mouse_button_held() {
        let mut app = AppState::new(ThemeKind::Monolith, 1200, 800, 1.0, None);
        app.recompute_layout_metrics();
        app.cell_w = 8.0;
        app.cell_h = 16.0;
        app.mouse_x = app.term_rect[0] + 24.0;
        app.mouse_y = app.term_rect[1] + 32.0;
        app.term_mouse_button = Some(0);

        app.handle_event(WindowEvent::PointerLeave);
        assert!(app.term_mouse_button.is_none());
        let actions = app.take_actions();
        assert!(actions.iter().any(|a| matches!(
            a,
            UiAction::TermMouseButton {
                button_code: 0,
                pressed: false,
                col: 3,
                row: 2,
                ..
            }
        )));
        assert!(actions.iter().any(|a| matches!(a, UiAction::TermPointerLeave)));
    }

    #[test]
    fn term_pointer_motion_and_ctrl_click_hyperlink_emit_expected_actions() {
        let mut app = AppState::new(ThemeKind::Monolith, 1200, 800, 1.0, None);
        app.populate_bench_data();
        app.recompute_layout_metrics();
        app.cell_w = 8.0;
        app.cell_h = 16.0;
        app.focus = FocusMode::Term;
        app.term_mouse_reporting = true;
        let _ = app.take_actions();

        let ctrl = Modifiers {
            ctrl: true,
            ..Default::default()
        };
        app.modifiers = ctrl;
        app.term_mouse_button = Some(0);
        let px = app.term_rect[0] + 16.0; // col 2
        let py = app.term_rect[1] + 32.0; // row 2

        app.handle_event(WindowEvent::PointerMove { x: px, y: py });
        let actions = app.take_actions();
        assert!(actions.iter().any(|a| matches!(
            a,
            UiAction::TermMouseMotion {
                col: 2,
                row: 2,
                held_button: Some(0),
                modifiers,
            } if modifiers.ctrl
        )));
        assert!(actions.iter().any(|a| matches!(
            a,
            UiAction::TermHoverUpdate {
                cell: Some((2, 2)),
                ctrl: true,
            }
        )));

        // Ctrl+LeftClick inside TermArea emits TermOpenHyperlink.
        app.hits.clear();
        app.hits.push(app.term_rect, HitTarget::TermArea);
        app.handle_event(WindowEvent::PointerButton {
            button: BTN_LEFT,
            pressed: true,
            x: px,
            y: py,
        });
        let click_actions = app.take_actions();
        assert!(click_actions.iter().any(|a| matches!(
            a,
            UiAction::TermOpenHyperlink { row: 2, col: 2 }
        )));
    }

    #[test]
    fn rail_drag_and_drop_reorders_session_and_moves_between_groups() {
        let mut app = AppState::new(ThemeKind::Monolith, 1200, 800, 1.0, None);
        let mk_sess = |id: &str, name: &str, group_id: &str| Session {
            id: id.into(),
            name: name.into(),
            tool: "claude".into(),
            group_id: group_id.into(),
            directory: "/tmp".into(),
            agent_session_id: None,
            worktree_branch: None,
            worktree_repo: None,
            status: SessionStatus::Idle,
            summary: String::new(),
            archived: false,
            created_at: 0,
            updated_at: 0,
            host_id: String::new(),
            media_count: 0,
            media_revision: 0,
        };
        app.status = DaemonStatus {
            groups: vec![
                Group {
                    id: "g1".into(),
                    name: "backend".into(),
                    directory: "/tmp/be".into(),
                    collapsed: false,
                    host_id: String::new(),
                },
                Group {
                    id: "g2".into(),
                    name: "frontend".into(),
                    directory: "/tmp/fe".into(),
                    collapsed: false,
                    host_id: String::new(),
                },
            ],
            sessions: vec![
                mk_sess("s1", "root-one", ""),
                mk_sess("s2", "be-one", "g1"),
                mk_sess("s3", "fe-one", "g2"),
            ],
            ..Default::default()
        };
        app.rebuild_rail();
        // Rail order: [0]=s1(root), [1]=g1(hdr), [2]=s2(g1), [3]=g2(hdr), [4]=s3(g2)
        app.rail_viewport = [0.0, 40.0, 258.0, 600.0];
        app.rail_scroll = 0.0;

        // 1) Drag s3 onto g1 header (rail_idx=1) -> moves s3 to top of g1 before s2.
        let (s3_y, s3_h) = app.rail_item_bounds(4);
        let s3_click_y = app.rail_viewport[1] + s3_y + s3_h * 0.5;
        let (g1_y, _g1_h) = app.rail_item_bounds(1);
        let g1_drop_y = app.rail_viewport[1] + g1_y + 4.0;
        app.hits.clear();
        app.hits
            .push([0.0, s3_click_y - 10.0, 250.0, 20.0], HitTarget::SessionRow(2));
        let _ = app.take_actions();

        app.handle_event(WindowEvent::PointerButton {
            button: BTN_LEFT,
            pressed: true,
            x: 80.0,
            y: s3_click_y,
        });
        app.handle_event(WindowEvent::PointerMove {
            x: 80.0,
            y: g1_drop_y,
        });
        assert!(app.rail_drag.as_ref().is_some_and(|d| d.active && !d.drop_to_root));
        app.handle_event(WindowEvent::PointerButton {
            button: BTN_LEFT,
            pressed: false,
            x: 80.0,
            y: g1_drop_y,
        });
        let actions = app.take_actions();
        assert!(actions.iter().any(|a| matches!(
            a,
            UiAction::Rpc(Request::ReorderSession {
                session_id,
                target_group_id,
                before_session_id,
                ..
            }) if session_id == "s3"
                && target_group_id == "g1"
                && before_session_id.as_deref() == Some("s2")
        )));

        // 2) Drag s2 into the top root drop zone -> moves s2 to root before s1.
        let (s2_y, s2_h) = app.rail_item_bounds(2);
        let s2_click_y = app.rail_viewport[1] + s2_y + s2_h * 0.5;
        let root_drop_y = app.rail_viewport[1] + 8.0;
        app.hits.clear();
        app.hits
            .push([0.0, s2_click_y - 10.0, 250.0, 20.0], HitTarget::SessionRow(1));
        app.handle_event(WindowEvent::PointerButton {
            button: BTN_LEFT,
            pressed: true,
            x: 80.0,
            y: s2_click_y,
        });
        app.handle_event(WindowEvent::PointerMove {
            x: 80.0,
            y: root_drop_y,
        });
        assert!(app.rail_drag.as_ref().is_some_and(|d| d.active && d.drop_to_root));
        app.handle_event(WindowEvent::PointerButton {
            button: BTN_LEFT,
            pressed: false,
            x: 80.0,
            y: root_drop_y,
        });
        let actions = app.take_actions();
        assert!(actions.iter().any(|a| matches!(
            a,
            UiAction::Rpc(Request::ReorderSession {
                session_id,
                target_group_id,
                before_session_id,
                ..
            }) if session_id == "s2"
                && target_group_id.is_empty()
                && before_session_id.as_deref() == Some("s1")
        )));

        // 3) Drag s1 onto s3 row (rail_idx=4) -> reorders s1 into g2 before s3.
        let (s1_y, s1_h) = app.rail_item_bounds(0);
        let s1_click_y = app.rail_viewport[1] + s1_y + s1_h * 0.5;
        let s3_drop_y = app.rail_viewport[1] + s3_y + 4.0;
        app.hits.clear();
        app.hits
            .push([0.0, s1_click_y - 10.0, 250.0, 20.0], HitTarget::SessionRow(0));
        app.handle_event(WindowEvent::PointerButton {
            button: BTN_LEFT,
            pressed: true,
            x: 80.0,
            y: s1_click_y,
        });
        app.handle_event(WindowEvent::PointerMove {
            x: 80.0,
            y: s3_drop_y,
        });
        app.handle_event(WindowEvent::PointerButton {
            button: BTN_LEFT,
            pressed: false,
            x: 80.0,
            y: s3_drop_y,
        });
        let actions = app.take_actions();
        assert!(actions.iter().any(|a| matches!(
            a,
            UiAction::Rpc(Request::ReorderSession {
                session_id,
                target_group_id,
                before_session_id,
                ..
            }) if session_id == "s1"
                && target_group_id == "g2"
                && before_session_id.as_deref() == Some("s3")
        )));
    }

    #[test]
    fn new_session_modal_interaction_and_submit_emits_create_session_rpc() {
        use velterm_core::config::SavedPrompt;

        let mut app = AppState::new(ThemeKind::Monolith, 1200, 800, 1.0, None);
        app.status = DaemonStatus {
            tools: vec![
                ToolInfo {
                    id: "claude".into(),
                    label: "Claude".into(),
                    badge: "CL".into(),
                    command: "claude".into(),
                    installed: true,
                    is_shell: false,
                },
                ToolInfo {
                    id: "codex".into(),
                    label: "Codex".into(),
                    badge: "CX".into(),
                    command: "codex".into(),
                    installed: true,
                    is_shell: false,
                },
            ],
            groups: vec![Group {
                id: "g1".into(),
                name: "infra".into(),
                directory: "/tmp/infra".into(),
                collapsed: false,
                host_id: String::new(),
            }],
            saved_prompts: vec![SavedPrompt {
                name: "review".into(),
                body: "Review recent diff".into(),
            }],
            default_tool: "claude".into(),
            ..Default::default()
        };

        app.open_new_session_modal(None);
        // Starts on field 1 (name). Type "api".
        for ch in ['a', 'p', 'i'] {
            app.handle_key(0, Modifiers::default(), Some(ch));
        }
        // Shift+Tab back to field 0 (tool), press Right to select "codex".
        app.handle_key(
            KEY_TAB,
            Modifiers {
                shift: true,
                ..Default::default()
            },
            None,
        );
        app.handle_key(KEY_RIGHT, Modifiers::default(), None);

        // Tab to field 1 (name) -> field 2 (dir) -> field 3 (group), press Right to select g1.
        // Because dir_edited is false, directory should auto-populate with g1's directory.
        app.handle_key(KEY_TAB, Modifiers::default(), None);
        app.handle_key(KEY_TAB, Modifiers::default(), None);
        app.handle_key(KEY_TAB, Modifiers::default(), None);
        app.handle_key(KEY_RIGHT, Modifiers::default(), None);

        // Tab to field 4 (worktree), press Space to enable worktree.
        app.handle_key(KEY_TAB, Modifiers::default(), None);
        app.handle_key(KEY_SPACE, Modifiers::default(), Some(' '));

        // Tab to field 5 (saved prompt), press Right to select "review".
        app.handle_key(KEY_TAB, Modifiers::default(), None);
        app.handle_key(KEY_RIGHT, Modifiers::default(), None);

        // Tab to field 6 (prompt), type "go".
        app.handle_key(KEY_TAB, Modifiers::default(), None);
        app.handle_key(0, Modifiers::default(), Some('g'));
        app.handle_key(0, Modifiers::default(), Some('o'));

        // Submit with Enter.
        app.handle_key(KEY_ENTER, Modifiers::default(), None);
        assert!(matches!(app.overlay, Overlay::None));

        let actions = app.take_actions();
        assert!(actions.iter().any(|a| matches!(
            a,
            UiAction::Rpc(Request::CreateSession {
                name,
                tool,
                directory,
                group_id,
                prompt,
                saved_prompt,
                worktree,
                ..
            }) if name.as_deref() == Some("api")
                && tool.as_deref() == Some("codex")
                && directory.as_deref() == Some("/tmp/infra")
                && group_id.as_deref() == Some("g1")
                && prompt.as_deref() == Some("go")
                && saved_prompt.as_deref() == Some("review")
                && *worktree
        )));
    }

    #[test]
    fn import_sessions_modal_toggle_filter_and_submit_emits_import_rpc() {
        let mut app = AppState::new(ThemeKind::Monolith, 1200, 800, 1.0, None);
        app.open_import_modal();

        // Opening modal immediately requests DiscoverExternal.
        let init_actions = app.take_actions();
        assert!(init_actions
            .iter()
            .any(|a| matches!(a, UiAction::Rpc(Request::DiscoverExternal { .. }))));

        app.handle_response(Response::ExternalSessions {
            host_id: String::new(),
            sessions: vec![
                ExternalSession {
                    tool: "claude".into(),
                    external_id: "ext-1".into(),
                    title: "Fix Vulkan sync".into(),
                    preview: String::new(),
                    directory: "/tmp/velterm".into(),
                    updated_at: 100,
                    already_imported: false,
                    host_id: String::new(),
                },
                ExternalSession {
                    tool: "agy".into(),
                    external_id: "ext-2".into(),
                    title: "Refactor parser".into(),
                    preview: String::new(),
                    directory: "/tmp/parser".into(),
                    updated_at: 200,
                    already_imported: false,
                    host_id: String::new(),
                },
                ExternalSession {
                    tool: "claude".into(),
                    external_id: "ext-3".into(),
                    title: "Old session".into(),
                    preview: String::new(),
                    directory: "/tmp/old".into(),
                    updated_at: 50,
                    already_imported: true,
                    host_id: String::new(),
                },
            ],
        });

        // Toggle row 0 (ext-1) via click, attempt to toggle already_imported row 2 (ignored).
        app.hits.clear();
        app.hits.push([0.0, 0.0, 400.0, 30.0], HitTarget::ImportRow(0));
        app.hits.push([0.0, 30.0, 400.0, 30.0], HitTarget::ImportRow(2));
        app.handle_left_click(20.0, 15.0);
        app.handle_left_click(20.0, 45.0);

        if let Overlay::ImportSessions(iv) = &app.overlay {
            assert_eq!(iv.selected, vec!["ext-1".to_owned()]);
        } else {
            panic!("expected ImportSessions overlay");
        }

        // Filter to Agy, then toggle the visible agy item (ext-2) via Ctrl+Space.
        app.hits.clear();
        app.hits.push(
            [0.0, 0.0, 100.0, 24.0],
            HitTarget::ImportFilter(ImportToolFilter::Agy),
        );
        app.handle_left_click(10.0, 10.0);
        if let Overlay::ImportSessions(iv) = &app.overlay {
            assert_eq!(iv.filtered_indices(), vec![1]);
        } else {
            panic!("expected ImportSessions overlay");
        }
        app.handle_key(
            KEY_SPACE,
            Modifiers {
                ctrl: true,
                ..Default::default()
            },
            None,
        );
        if let Overlay::ImportSessions(iv) = &app.overlay {
            assert_eq!(iv.selected, vec!["ext-1".to_owned(), "ext-2".to_owned()]);
        } else {
            panic!("expected ImportSessions overlay");
        }

        // Submit with Enter (selected non-empty + no Ctrl => launch = false).
        app.handle_key(KEY_ENTER, Modifiers::default(), None);
        assert!(matches!(app.overlay, Overlay::None));

        let actions = app.take_actions();
        let import_req = actions.iter().find_map(|a| match a {
            UiAction::Rpc(Request::ImportSessions {
                items,
                group_id,
                launch,
                ..
            }) => Some((items, group_id, *launch)),
            _ => None,
        });
        let (items, group_id, launch) = import_req.expect("expected ImportSessions RPC");
        assert!(group_id.is_none());
        assert!(!launch);
        let ids: Vec<&str> = items.iter().map(|i| i.external_id.as_str()).collect();
        assert_eq!(ids, vec!["ext-1", "ext-2"]);
    }

    #[test]
    fn unified_bottom_bar_layout_and_editorial_surfaces_render_cleanly() {
        let mut text = TextEngine::new();
        let mut dl = DrawList::new(16384);

        // Verify unified 26px bottom bar gives term_rect full vertical height.
        let mut app = AppState::new(ThemeKind::Monolith, 1200, 800, 1.0, None);
        app.connected = true;
        app.recompute_layout_metrics();
        // height(800) - HEADER_H(38) - BAR_H(26) - 2*pad_y(16) = 720
        assert_eq!(app.term_rect[3], 720.0);

        // Render empty welcome state across all 4 themes.
        for theme in ThemeKind::ALL {
            app.theme = theme;
            app.build_draw_list(&mut text, &mut dl, None);
            assert!(!dl.prims.is_empty());
        }

        // Populate bench data and render active workspace, command bar, and modals.
        app.populate_bench_data();
        app.build_draw_list(&mut text, &mut dl, None);
        assert!(!dl.prims.is_empty());

        app.open_command_bar(CmdMode::Ex, "sp");
        app.build_draw_list(&mut text, &mut dl, None);
        assert!(!dl.prims.is_empty());
        app.close_overlay();

        app.open_new_session_modal(None);
        app.build_draw_list(&mut text, &mut dl, None);
        app.close_overlay();

        app.open_confirm_delete_session(None, "s1".into(), "velterm-vk".into());
        app.width = 360;
        app.build_draw_list(&mut text, &mut dl, None);
        app.close_overlay();

        app.width = 1200;
        app.open_import_modal();
        app.theme = ThemeKind::Paper;
        app.build_draw_list(&mut text, &mut dl, None);
        app.close_overlay();

        app.overlay = Overlay::Help { scroll_y: 0.0 };
        app.build_draw_list(&mut text, &mut dl, None);
        app.close_overlay();

        assert_eq!(plural(1, "file", "files"), "1 file");
        assert_eq!(plural(2, "file", "files"), "2 files");
        assert_eq!(plural(0, "comment", "comments"), "0 comments");
    }

    #[test]
    fn opacity_ex_commands_update_state_and_emit_save_action() {
        let mut app = AppState::new(ThemeKind::Monolith, 1200, 800, 1.0, None);
        app.opacity = OpacityConfig::solid();
        let _ = app.take_actions();

        app.execute_command_bar(CmdMode::Ex, "op frosted");
        let frosted = OpacityConfig::preset("frosted").unwrap();
        assert_eq!(app.opacity, frosted);
        assert!(
            app.take_actions()
                .iter()
                .any(|a| matches!(a, UiAction::SaveOpacity(cfg) if *cfg == frosted))
        );
        assert!(app.toast.as_ref().is_some_and(|t| t.tag == "OPACITY" && !t.is_error));

        app.execute_command_bar(CmdMode::Ex, "op terminal 0.75");
        assert!((app.opacity.content - 0.75).abs() < 1e-5);
        assert!((app.opacity.rail - 0.90).abs() < 1e-5);
        assert!(
            app.take_actions()
                .iter()
                .any(|a| matches!(a, UiAction::SaveOpacity(cfg) if (cfg.content - 0.75).abs() < 1e-5))
        );

        app.execute_command_bar(CmdMode::Ex, "alpha rail 80%");
        assert!((app.opacity.rail - 0.80).abs() < 1e-5);
        let _ = app.take_actions();

        // `:op` (show) prints summary without emitting SaveOpacity.
        app.execute_command_bar(CmdMode::Ex, "op");
        assert!(app.take_actions().is_empty());
        assert!(
            app.toast
                .as_ref()
                .is_some_and(|t| t.tag == "OPACITY" && t.detail.contains("terminal=0.75"))
        );

        app.execute_command_bar(CmdMode::Ex, "op solid");
        assert_eq!(app.opacity, OpacityConfig::solid());
        assert!(
            app.take_actions()
                .iter()
                .any(|a| matches!(a, UiAction::SaveOpacity(cfg) if *cfg == OpacityConfig::solid()))
        );
    }

    #[test]
    fn build_draw_list_emits_disjoint_per_zone_opacity_rects_without_root_overdraw() {
        let mut text = TextEngine::new();
        let mut dl = DrawList::new(16384);
        let mut app = AppState::new(ThemeKind::Monolith, 1200, 800, 1.0, None);
        app.connected = true;
        app.window_focused = true;
        app.opacity = OpacityConfig::preset("frosted").unwrap();
        let pal = app.theme.palette();

        app.build_draw_list(&mut text, &mut dl, None);

        // Must NOT paint a full-window root background rect (which would double-blend every zone).
        assert!(
            !dl.prims
                .iter()
                .any(|p| p.rect == [0.0, 0.0, 1200.0, 800.0]),
            "unexpected full-window root rect would cause double-blending"
        );

        let rail_w = DEFAULT_RAIL_W;
        let main_w = 1200.0 - rail_w;
        let dock_y = 800.0 - BAR_H;
        let pane_h = dock_y - HEADER_H;

        let expected_rail = to_u32(with_alpha(pal.sec, 0.90));
        let expected_hdr = to_u32(with_alpha(pal.bg, 0.92));
        let expected_term = to_u32(with_alpha(pal.bg, 0.82));
        let expected_bar = to_u32(with_alpha(pal.sec, 0.94));

        assert!(
            dl.prims
                .iter()
                .any(|p| p.rect == [0.0, 0.0, rail_w, dock_y] && p.color0 == expected_rail),
            "expected disjoint rail backdrop with frosted rail alpha (0.90)"
        );
        assert!(
            dl.prims
                .iter()
                .any(|p| p.rect == [rail_w, 0.0, main_w, HEADER_H] && p.color0 == expected_hdr),
            "expected disjoint header backdrop with frosted header alpha (0.92)"
        );
        assert!(
            dl.prims
                .iter()
                .any(|p| p.rect == [rail_w, HEADER_H, main_w, pane_h] && p.color0 == expected_term),
            "expected disjoint terminal pane backdrop with frosted terminal alpha (0.82)"
        );
        assert!(
            dl.prims
                .iter()
                .any(|p| p.rect == [0.0, dock_y, 1200.0, BAR_H] && p.color0 == expected_bar),
            "expected disjoint bottom dock backdrop with frosted bar alpha (0.94)"
        );

        // Unfocused window applies `unfocused` multiplier cleanly.
        app.opacity = OpacityConfig::preset("glass").unwrap();
        app.set_window_focused(false);
        assert!(app.dirty);
        app.build_draw_list(&mut text, &mut dl, None);
        let expected_unfoc_term = to_u32(with_alpha(pal.bg, 0.72 * 0.95));
        assert!(
            dl.prims.iter().any(|p| {
                p.rect == [rail_w, HEADER_H, main_w, pane_h] && p.color0 == expected_unfoc_term
            }),
            "expected unfocused multiplier on terminal pane backdrop"
        );

        // DiffReview modal uses disjoint sub-surfaces with `overlays` alpha and no full-card base overdraw.
        app.set_window_focused(true);
        app.opacity = OpacityConfig::preset("frosted").unwrap();
        app.overlay = Overlay::DiffReview(Box::new(DiffViewState {
            host_id: LOCAL_HOST_ID.into(),
            session_id: "s1".into(),
            session_name: "demo".into(),
            loading: false,
            diff: None,
            file_idx: 0,
            file_scroll: 0,
            file_pane_rect: [0.0; 4],
            line_idx: 0,
            scroll_lines: 0,
            h_scroll: 0,
            diff_visible_rows: 10,
            comments: Vec::new(),
            composing: None,
            confirm_discard: false,
        }));
        app.build_draw_list(&mut text, &mut dl, None);
        let modal_rect = [24.0, 24.0, 1200.0 - 48.0, 800.0 - 48.0];
        // Only the unfilled border (`color0 == 0`) should have `modal_rect`, never a filled base!
        assert!(
            !dl.prims
                .iter()
                .any(|p| p.rect == modal_rect && p.color0 != 0),
            "DiffReview must not paint a filled base rect underneath pal.sec sub-bars"
        );
        let expected_ovl_bg = to_u32(with_alpha(pal.bg, 0.95));
        assert!(
            dl.prims.iter().any(|p| p.color0 == expected_ovl_bg),
            "expected DiffReview viewport rect with overlays alpha (0.95)"
        );
    }

    fn make_multi_host_status() -> DaemonStatus {
        DaemonStatus {
            groups: vec![
                Group {
                    id: "g-loc".into(),
                    name: "backend".into(),
                    directory: "/home/me/backend".into(),
                    collapsed: false,
                    host_id: LOCAL_HOST_ID.into(),
                },
                Group {
                    id: "g-gpu".into(),
                    name: "Backend".into(), // case-insensitive merge with g-loc
                    directory: "/home/gpu/backend".into(),
                    collapsed: false,
                    host_id: "gpu".into(),
                },
                Group {
                    id: "g-gpu-only".into(),
                    name: "ml-only".into(),
                    directory: "/home/gpu/ml".into(),
                    collapsed: false,
                    host_id: "gpu".into(),
                },
            ],
            sessions: vec![
                Session {
                    id: "s-loc".into(),
                    name: "api-local".into(),
                    tool: "claude".into(),
                    group_id: "g-loc".into(),
                    directory: "/home/me/backend".into(),
                    agent_session_id: None,
                    worktree_branch: None,
                    worktree_repo: None,
                    status: SessionStatus::Working,
                    summary: String::new(),
                    archived: false,
                    created_at: 10,
                    updated_at: 20,
                    host_id: LOCAL_HOST_ID.into(),
                    media_count: 0,
                    media_revision: 0,
                },
                Session {
                    id: "s-gpu".into(),
                    name: "train-gpu".into(),
                    tool: "claude".into(),
                    group_id: "g-gpu".into(),
                    directory: "/home/gpu/backend".into(),
                    agent_session_id: None,
                    worktree_branch: None,
                    worktree_repo: None,
                    status: SessionStatus::Waiting,
                    summary: "Approve checkpoint?".into(),
                    archived: false,
                    created_at: 11,
                    updated_at: 21,
                    host_id: "gpu".into(),
                    media_count: 0,
                    media_revision: 0,
                },
            ],
            hosts: vec![
                HostInfo {
                    id: LOCAL_HOST_ID.into(),
                    ssh: String::new(),
                    state: HostConnectionState::Local,
                    error: None,
                    color: None,
                    home_dir: "/home/me".into(),
                    default_tool: "claude".into(),
                    tools: Vec::new(),
                    auto_connect: true,
                    config_managed: false,
                },
                HostInfo {
                    id: "gpu".into(),
                    ssh: "gpu.lan".into(),
                    state: HostConnectionState::Connected,
                    error: None,
                    color: Some("#7aa2f7".into()),
                    home_dir: "/home/gpu".into(),
                    default_tool: "claude".into(),
                    tools: Vec::new(),
                    auto_connect: true,
                    config_managed: false,
                },
            ],
            home_dir: "/home/me".into(),
            default_tool: "claude".into(),
            ..Default::default()
        }
    }

    #[test]
    fn multi_host_merged_groups_filter_solo_attention_and_keep_attached() {
        let mut app = AppState::new(ThemeKind::Monolith, 1200, 800, 1.0, None);
        app.connected = true;
        app.status = make_multi_host_status();
        app.rebuild_rail();

        // "backend" + "Backend" merged into 1 group, plus "ml-only" = 2 merged groups.
        assert_eq!(app.merged_groups.len(), 2);
        assert_eq!(app.merged_groups[0].backing.len(), 2);
        // Rail: [0]=backend hdr, [1]=s-loc, [2]=s-gpu, [3]=ml-only hdr
        assert_eq!(app.rail_items.len(), 4);

        // Attach to remote session s-gpu.
        app.select_session_by_idx(1);
        assert_eq!(app.active_session_id.as_deref(), Some("s-gpu"));
        assert_eq!(app.active_session_host.as_deref(), Some("gpu"));

        // Toggle gpu host chip OFF -> s-gpu disappears from rail, attention pip is true,
        // AND active attached terminal stays open!
        app.toggle_host_filter("gpu");
        assert!(!app.is_host_visible("gpu"));
        assert!(app.host_has_hidden_attention("gpu"));
        assert_eq!(app.active_session_id.as_deref(), Some("s-gpu"));
        assert_eq!(app.rail_items.len(), 2); // backend hdr + s-loc only

        // Shift/Right-click solo "gpu" -> only gpu is visible; repeat to un-solo all.
        app.solo_host_filter("gpu");
        assert!(app.is_host_visible("gpu"));
        assert!(!app.is_host_visible(LOCAL_HOST_ID));
        app.solo_host_filter("gpu");
        assert!(app.is_host_visible("gpu"));
        assert!(app.is_host_visible(LOCAL_HOST_ID));

        // Render multi-host rail, header, and modals cleanly without panics.
        let mut text = TextEngine::new();
        let mut dl = DrawList::new(16384);
        app.build_draw_list(&mut text, &mut dl, None);
        // Machine filter bar lives directly below HEADER_H and registers HostChip(0) at top-left.
        assert!(matches!(
            app.hits.hit_at(20.0, HEADER_H + 14.0),
            Some(HitTarget::HostChip(0))
        ));
        app.open_new_session_modal(None);
        app.build_draw_list(&mut text, &mut dl, None);
        app.close_overlay();
        app.open_new_group_modal();
        app.build_draw_list(&mut text, &mut dl, None);
        app.close_overlay();
        app.open_import_modal();
        app.build_draw_list(&mut text, &mut dl, None);
        app.close_overlay();
    }

    #[test]
    fn cross_host_drag_into_merged_group_emits_target_group_name_auto_create() {
        let mut app = AppState::new(ThemeKind::Monolith, 1200, 800, 1.0, None);
        app.connected = true;
        app.status = make_multi_host_status();
        app.rebuild_rail();
        // Rail: [0]=backend hdr, [1]=s-loc (local), [2]=s-gpu (gpu), [3]=ml-only hdr (gpu only)
        app.rail_viewport = [0.0, 70.0, 258.0, 600.0];
        app.rail_scroll = 0.0;

        let (sloc_y, sloc_h) = app.rail_item_bounds(1);
        let sloc_click_y = app.rail_viewport[1] + sloc_y + sloc_h * 0.5;
        let (ml_y, _) = app.rail_item_bounds(3);
        let ml_drop_y = app.rail_viewport[1] + ml_y + 4.0;

        app.hits.clear();
        app.hits
            .push([0.0, sloc_click_y - 10.0, 250.0, 20.0], HitTarget::SessionRow(0));
        let _ = app.take_actions();

        app.handle_event(WindowEvent::PointerButton {
            button: BTN_LEFT,
            pressed: true,
            x: 80.0,
            y: sloc_click_y,
        });
        app.handle_event(WindowEvent::PointerMove {
            x: 80.0,
            y: ml_drop_y,
        });
        app.handle_event(WindowEvent::PointerButton {
            button: BTN_LEFT,
            pressed: false,
            x: 80.0,
            y: ml_drop_y,
        });
        let actions = app.take_actions();
        assert!(actions.iter().any(|a| matches!(
            a,
            UiAction::Rpc(Request::ReorderSession {
                host_id,
                session_id,
                target_group_id,
                target_group_name,
                ..
            }) if host_id.is_none()
                && session_id == "s-loc"
                && target_group_id.is_empty()
                && target_group_name.as_deref() == Some("ml-only")
        )));
    }

    #[test]
    fn remote_auto_reattach_and_remote_dir_completion_flow() {
        let mut app = AppState::new(ThemeKind::Monolith, 1200, 800, 1.0, None);
        app.connected = true;
        app.status = make_multi_host_status();
        app.rebuild_rail();
        app.select_session_by_idx(1); // gpu:s-gpu
        let _ = app.take_actions();

        // Simulate SSH drop -> host becomes Reconnecting & terminal detaches.
        app.status.hosts[1].state = HostConnectionState::Reconnecting;
        app.on_term_detached(Some("stream closed".into()));
        assert_eq!(
            app.pending_reattach,
            Some(("gpu".to_owned(), "s-gpu".to_owned()))
        );

        // Host recovers to Connected -> Status triggers seamless AttachTerm reattach.
        let mut recovered = make_multi_host_status();
        recovered.revision = 2;
        app.handle_response(Response::Status(Box::new(recovered)));
        assert!(app.pending_reattach.is_none());
        let actions = app.take_actions();
        assert!(actions.iter().any(|a| matches!(
            a,
            UiAction::AttachTerm {
                host_id: Some(h),
                session_id: sid,
            } if h == "gpu" && sid == "s-gpu"
        )));

        // Typing `:spawn @gpu claude ~/pr` dispatches Request::CompleteDir for parent `~/` to host "gpu".
        app.open_command_bar(CmdMode::Ex, "spawn @gpu claude ~/pr");
        let dir_actions = app.take_actions();
        assert!(dir_actions.iter().any(|a| matches!(
            a,
            UiAction::Rpc(Request::CompleteDir {
                host_id: Some(h),
                prefix,
                ..
            }) if h == "gpu" && prefix == "~/"
        )));

        // Delivering DirCompletions populates cache cleanly.
        app.handle_response(Response::DirCompletions {
            host_id: "gpu".into(),
            prefix: "~/".into(),
            entries: vec!["~/projects/".into(), "~/proto/".into()],
        });
        assert!(
            app.remote_dir_cache
                .as_ref()
                .is_some_and(|c| c.host_id == "gpu" && c.prefix == "~/" && c.entries.len() == 2)
        );
    }

    fn make_marking_status() -> DaemonStatus {
        let mut st = DaemonStatus::default();
        st.hosts.push(HostInfo {
            id: LOCAL_HOST_ID.into(),
            ssh: String::new(),
            state: HostConnectionState::Local,
            error: None,
            color: None,
            home_dir: "/tmp".into(),
            default_tool: "claude".into(),
            tools: Vec::new(),
            auto_connect: true,
            config_managed: false,
        });
        st.groups.push(Group {
            id: "g1".into(),
            name: "backend".into(),
            directory: "/tmp/backend".into(),
            collapsed: false,
            host_id: String::new(),
        });
        st.groups.push(Group {
            id: "g2".into(),
            name: "frontend".into(),
            directory: "/tmp/frontend".into(),
            collapsed: true,
            host_id: String::new(),
        });
        let mk_sess = |id: &str, name: &str, gid: &str, status: SessionStatus| Session {
            id: id.into(),
            name: name.into(),
            tool: "claude".into(),
            group_id: gid.into(),
            directory: "/tmp".into(),
            agent_session_id: None,
            worktree_branch: None,
            worktree_repo: None,
            status,
            summary: String::new(),
            archived: false,
            created_at: 1,
            updated_at: 2,
            host_id: String::new(),
            media_count: 0,
            media_revision: 0,
        };
        st.sessions.push(mk_sess("s1", "root-live", "", SessionStatus::Idle));
        st.sessions
            .push(mk_sess("s2", "api-live", "g1", SessionStatus::Working));
        st.sessions
            .push(mk_sess("s3", "api-dead", "g1", SessionStatus::Dead));
        st.sessions
            .push(mk_sess("s4", "web-dead", "g2", SessionStatus::Dead));
        st
    }

    #[test]
    fn marking_space_group_ctrl_a_esc_and_removed_single_key_actions() {
        let mut app = AppState::new(ThemeKind::Monolith, 1200, 800, 1.0, None);
        app.connected = true;
        app.status = make_marking_status();
        app.rebuild_rail();
        // Rail: [0]=s1 (root-live), [1]=backend hdr (expanded), [2]=s2, [3]=s3, [4]=frontend hdr (collapsed, has s4)
        assert_eq!(app.rail_items.len(), 5);
        app.selected_idx = 0;
        let _ = app.take_actions();

        // Removed 1-key mutation shortcuts do nothing in Nav.
        for (key, shift) in [
            (KEY_X, false),
            (KEY_V, false),
            (KEY_R, false),
            (KEY_R, true),
            (KEY_D, true),
        ] {
            app.handle_key(
                key,
                Modifiers {
                    shift,
                    ..Default::default()
                },
                None,
            );
        }
        assert!(app.take_actions().is_empty());
        assert!(matches!(app.overlay, Overlay::None));

        // Space on session marks it and steps cursor down to row 1 (backend header).
        app.handle_key(KEY_SPACE, Modifiers::default(), Some(' '));
        assert!(app.is_session_marked(LOCAL_HOST_ID, "s1"));
        assert_eq!(app.selected_idx, 1);
        assert_eq!(app.visible_marked_count(), 1);

        // Space on expanded group header marks all sessions inside it (s2 + s3) and stays on header.
        app.handle_key(KEY_SPACE, Modifiers::default(), Some(' '));
        assert!(app.is_session_marked(LOCAL_HOST_ID, "s2"));
        assert!(app.is_session_marked(LOCAL_HOST_ID, "s3"));
        assert_eq!(app.selected_idx, 1);
        assert_eq!(app.visible_marked_count(), 3);

        // Space again on that group header unmarks s2 + s3 (s1 remains marked).
        app.handle_key(KEY_SPACE, Modifiers::default(), Some(' '));
        assert!(!app.is_session_marked(LOCAL_HOST_ID, "s2"));
        assert!(!app.is_session_marked(LOCAL_HOST_ID, "s3"));
        assert_eq!(app.visible_marked_count(), 1);

        // Space on collapsed group header (row 4: frontend) marks its hidden child s4.
        app.selected_idx = 4;
        app.handle_key(KEY_SPACE, Modifiers::default(), Some(' '));
        assert!(app.is_session_marked(LOCAL_HOST_ID, "s4"));
        assert_eq!(app.visible_marked_count(), 2);

        // Ctrl+A marks all visible sessions (s1..s4); pressing again unmarks all.
        let ctrl = Modifiers {
            ctrl: true,
            ..Default::default()
        };
        app.handle_key(KEY_A, ctrl, None);
        assert_eq!(app.visible_marked_count(), 4);
        app.handle_key(KEY_A, ctrl, None);
        assert_eq!(app.visible_marked_count(), 0);

        // Ctrl+Click on SessionRow toggles mark without entering Term.
        app.modifiers = ctrl;
        app.hits.clear();
        app.hits
            .push([0.0, 100.0, 200.0, 40.0], HitTarget::SessionRow(0));
        app.handle_event(WindowEvent::PointerButton {
            button: BTN_LEFT,
            pressed: true,
            x: 50.0,
            y: 120.0,
        });
        assert!(app.is_session_marked(LOCAL_HOST_ID, "s1"));
        assert_eq!(app.focus, FocusMode::Nav);

        // Esc clears all marks.
        app.modifiers = Modifiers::default();
        app.handle_key(KEY_ESC, Modifiers::default(), None);
        assert_eq!(app.visible_marked_count(), 0);
    }

    #[test]
    fn bulk_ex_commands_kill_revive_prompt_move_and_batch_aggregation() {
        let mut app = AppState::new(ThemeKind::Monolith, 1200, 800, 1.0, None);
        app.connected = true;
        app.status = make_marking_status();
        app.rebuild_rail();
        let _ = app.take_actions();

        // Mark s1 (live), s2 (live), s3 (dead).
        app.toggle_mark_session(LOCAL_HOST_ID, "s1");
        app.toggle_mark_session(LOCAL_HOST_ID, "s2");
        app.toggle_mark_session(LOCAL_HOST_ID, "s3");

        // CommandBar displays marked count context for Ex and Prompt modes.
        app.open_command_bar(CmdMode::Ex, "");
        assert_eq!(app.cmdbar.mode_label, "CMD · 3 marked");
        app.close_overlay();
        app.open_command_bar(CmdMode::Prompt, "");
        assert_eq!(app.cmdbar.mode_label, "SEND · 3 marked");
        app.close_overlay();

        // Explicit session arg (:kill s1) overrides marks and preserves them.
        app.execute_command_bar(CmdMode::Ex, "kill s1");
        let explicit = app.take_actions();
        assert_eq!(explicit.len(), 1);
        assert!(matches!(
            &explicit[0],
            UiAction::Rpc(Request::KillSession { session_id, .. }) if session_id == "s1"
        ));
        assert_eq!(app.visible_marked_count(), 3);

        // Single-target commands reject >1 marked and preserve marks.
        app.execute_command_bar(CmdMode::Ex, "rename nope");
        assert!(app.take_actions().is_empty());
        assert_eq!(app.visible_marked_count(), 3);
        app.execute_command_bar(CmdMode::Ex, "diff");
        assert!(app.take_actions().is_empty());
        assert_eq!(app.visible_marked_count(), 3);

        // Bulk :kill acts only on live targets (s1, s2), skips s3, clears marks, aggregates toast.
        app.execute_command_bar(CmdMode::Ex, "kill");
        let kill_rpcs = app.take_actions();
        assert_eq!(kill_rpcs.len(), 2);
        assert_eq!(app.visible_marked_count(), 0);
        app.handle_response(Response::Ok {
            message: "killed".into(),
        });
        app.handle_response(Response::Ok {
            message: "killed".into(),
        });
        let toast = app.toast.as_ref().expect("summary toast");
        assert_eq!(toast.tag, "KILL");
        assert_eq!(toast.detail, "killed 2 sessions (1 already stopped)");

        // 0-applicable :revive on all-live marks keeps marks intact.
        app.toggle_mark_session(LOCAL_HOST_ID, "s1");
        app.toggle_mark_session(LOCAL_HOST_ID, "s2");
        app.execute_command_bar(CmdMode::Ex, "revive");
        assert!(app.take_actions().is_empty());
        assert_eq!(app.visible_marked_count(), 2);

        // Bulk :revive on mixed (s1 live, s3 dead, s4 dead) suppresses focus switch to Term.
        app.clear_marks();
        app.toggle_mark_session(LOCAL_HOST_ID, "s1");
        app.toggle_mark_session(LOCAL_HOST_ID, "s3");
        app.toggle_mark_session(LOCAL_HOST_ID, "s4");
        app.focus = FocusMode::Nav;
        app.execute_command_bar(CmdMode::Ex, "revive");
        let revive_rpcs = app.take_actions();
        assert_eq!(revive_rpcs.len(), 2);
        assert_eq!(app.visible_marked_count(), 0);
        let mut s3_alive = app.status.sessions[2].clone();
        s3_alive.status = SessionStatus::Idle;
        let mut s4_alive = app.status.sessions[3].clone();
        s4_alive.status = SessionStatus::Idle;
        app.handle_response(Response::Session(Box::new(s3_alive)));
        app.handle_response(Response::Session(Box::new(s4_alive)));
        assert_eq!(app.focus, FocusMode::Nav);
        let toast = app.toast.as_ref().expect("revive summary");
        assert_eq!(toast.tag, "REVIVE");
        assert_eq!(toast.detail, "revived 2 sessions (1 already running)");
        let _ = app.take_actions();

        // Bulk > Prompt sends only to alive marked targets.
        app.status.sessions[3].status = SessionStatus::Dead;
        app.toggle_mark_session(LOCAL_HOST_ID, "s1");
        app.toggle_mark_session(LOCAL_HOST_ID, "s4");
        app.execute_command_bar(CmdMode::Prompt, "run tests");
        let prompt_rpcs = app.take_actions();
        assert_eq!(prompt_rpcs.len(), 1);
        assert!(matches!(
            &prompt_rpcs[0],
            UiAction::Rpc(Request::SendPrompt { session_id, prompt, .. })
                if session_id == "s1" && prompt == "run tests"
        ));
        assert_eq!(app.visible_marked_count(), 0);
        app.handle_response(Response::Ok {
            message: "sent".into(),
        });
        assert_eq!(
            app.toast.as_ref().map(|t| t.detail.as_str()),
            Some("sent prompt to 1 session (1 not running)")
        );

        // Bulk :move moves all marked sessions and aggregates responses.
        app.toggle_mark_session(LOCAL_HOST_ID, "s1");
        app.toggle_mark_session(LOCAL_HOST_ID, "s4");
        app.execute_command_bar(CmdMode::Ex, "move backend");
        let move_rpcs = app.take_actions();
        assert_eq!(move_rpcs.len(), 2);
        assert!(move_rpcs.iter().all(|a| matches!(
            a,
            UiAction::Rpc(Request::MoveSession { group_id, .. }) if group_id == "g1"
        )));
        assert_eq!(app.visible_marked_count(), 0);

        // Bare :rn with 1 marked session opens the Rename modal for that session.
        app.toggle_mark_session(LOCAL_HOST_ID, "s2");
        app.execute_command_bar(CmdMode::Ex, "rn");
        assert!(matches!(
            &app.overlay,
            Overlay::Rename { target_id, is_group: false, .. } if target_id == "s2"
        ));
    }

    #[test]
    fn bulk_rm_restart_confirmations_visibility_and_render_smoke() {
        let mut app = AppState::new(ThemeKind::Monolith, 1200, 800, 1.0, None);
        app.connected = true;
        app.status = make_multi_host_status();
        app.rebuild_rail();
        let _ = app.take_actions();

        // Mark local s-loc and remote gpu s-gpu, then hide gpu host -> only s-loc visible.
        app.toggle_mark_session(LOCAL_HOST_ID, "s-loc");
        app.toggle_mark_session("gpu", "s-gpu");
        assert_eq!(app.visible_marked_count(), 2);
        app.hidden_hosts.insert("gpu".into());
        app.rebuild_rail();
        assert_eq!(app.visible_marked_count(), 1);

        // Restore visibility and test :rm confirm cancel vs confirm execute.
        app.hidden_hosts.clear();
        app.rebuild_rail();
        assert_eq!(app.visible_marked_count(), 2);
        app.execute_command_bar(CmdMode::Ex, "rm");
        assert!(matches!(
            &app.overlay,
            Overlay::ConfirmAction {
                kind: ConfirmKind::DeleteSessions { targets, clear_marks: true },
                ..
            } if targets.len() == 2
        ));
        // Cancel keeps marks.
        app.handle_key(KEY_ESC, Modifiers::default(), None);
        assert!(matches!(app.overlay, Overlay::None));
        assert_eq!(app.visible_marked_count(), 2);

        // Confirm emits 2 DeleteSession RPCs and clears marks.
        app.execute_command_bar(CmdMode::Ex, "rm");
        app.handle_key(KEY_Y, Modifiers::default(), Some('y'));
        let del_rpcs = app.take_actions();
        assert_eq!(del_rpcs.len(), 2);
        assert!(
            del_rpcs
                .iter()
                .all(|a| matches!(a, UiAction::Rpc(Request::DeleteSession { .. })))
        );
        assert_eq!(app.visible_marked_count(), 0);

        // :restart on all-dead marked sessions runs immediately without confirmation.
        app.status.sessions[0].status = SessionStatus::Dead;
        app.status.sessions[1].status = SessionStatus::Dead;
        app.toggle_mark_session(LOCAL_HOST_ID, "s-loc");
        app.toggle_mark_session("gpu", "s-gpu");
        app.execute_command_bar(CmdMode::Ex, "restart");
        assert!(matches!(app.overlay, Overlay::None));
        let restart_rpcs = app.take_actions();
        assert_eq!(restart_rpcs.len(), 2);
        assert_eq!(app.visible_marked_count(), 0);

        // :restart when any marked session is live opens confirmation modal.
        app.status.sessions[0].status = SessionStatus::Idle;
        app.toggle_mark_session(LOCAL_HOST_ID, "s-loc");
        app.toggle_mark_session("gpu", "s-gpu");
        app.execute_command_bar(CmdMode::Ex, "restart");
        assert!(matches!(
            &app.overlay,
            Overlay::ConfirmAction {
                kind: ConfirmKind::RestartSessions { targets, clear_marks: true },
                ..
            } if targets.len() == 2
        ));
        app.handle_key(KEY_ESC, Modifiers::default(), None);

        // Render smoke test with marked sessions + collapsed group mark badge + bottom dock pill.
        app.status.groups[0].collapsed = true;
        app.rebuild_rail();
        let mut text = TextEngine::new();
        let mut dl = DrawList::new(16384);
        app.build_draw_list(&mut text, &mut dl, None);
        assert!(dl.prims.len() > 10);

        // Deleted sessions are auto-pruned from marked_sessions on Status update.
        let mut pruned_status = app.status.clone();
        pruned_status.sessions.retain(|s| s.id != "s-loc");
        app.handle_response(Response::Status(Box::new(pruned_status)));
        assert!(!app.is_session_marked(LOCAL_HOST_ID, "s-loc"));
        assert!(app.is_session_marked("gpu", "s-gpu"));
    }

    fn media_item(id: &str, path: &str, seq: u64) -> velterm_core::model::MediaItem {
        velterm_core::model::MediaItem {
            id: id.into(),
            path: path.into(),
            source: if path.is_empty() {
                velterm_core::model::MediaSource::Transcript
            } else {
                velterm_core::model::MediaSource::Output
            },
            tool: None,
            mime: "image/png".into(),
            bytes: 2048,
            width: 1600,
            height: 900,
            first_seen: 100 + seq,
            seq,
        }
    }

    fn gallery_app() -> AppState {
        let mut app = AppState::new(ThemeKind::Monolith, 1200, 800, 1.0, None);
        app.connected = true;
        let mut st = make_marking_status();
        st.sessions[0].media_count = 3;
        st.sessions[0].media_revision = 3;
        app.status = st;
        app.rebuild_rail();
        app.active_session_id = Some("s1".into());
        let _ = app.take_actions();
        app
    }

    fn fetch_ids(actions: &[UiAction]) -> Vec<String> {
        actions
            .iter()
            .filter_map(|a| match a {
                UiAction::MediaFetch(job) => Some(job.id.clone()),
                _ => None,
            })
            .collect()
    }

    fn stage_request(actions: &[UiAction]) -> Option<(u64, Vec<PathBuf>)> {
        actions.iter().find_map(|a| match a {
            UiAction::MediaStage { token, paths } => Some((*token, paths.clone())),
            _ => None,
        })
    }

    #[test]
    fn media_gallery_opens_fetches_stages_and_handles_keys() {
        let mut app = gallery_app();
        let ctrl_shift = Modifiers {
            ctrl: true,
            shift: true,
            ..Default::default()
        };
        // Ctrl+Shift+I is claimed by the host layer even while the terminal has focus.
        app.focus = FocusMode::Term;
        app.handle_key(KEY_I, ctrl_shift, None);
        assert!(matches!(&app.overlay, Overlay::Media(gv) if gv.loading && gv.session_id == "s1"));
        let acts = app.take_actions();
        assert!(matches!(
            acts.as_slice(),
            [UiAction::Rpc(Request::ListMedia { host_id: None, session_id })] if session_id == "s1"
        ));
        assert!(app.has_active_throbber());

        app.handle_response(Response::Media {
            session_id: "s1".into(),
            items: vec![
                media_item("c", "/tmp/out/render.png", 3),
                media_item("shot", "", 2),
                media_item("a", "/tmp/out/render.png", 1),
            ],
        });
        // The newest version of the first file is shown; the strip's other version follows.
        let acts = app.take_actions();
        assert_eq!(fetch_ids(&acts), vec!["c", "a"]);
        assert!(stage_request(&acts).is_none(), "stage waits for the fetch");

        app.on_media_fetched("a".into(), PathBuf::from("/cache/a.png"));
        assert!(stage_request(&app.take_actions()).is_none());
        app.on_media_fetched("c".into(), PathBuf::from("/cache/c.png"));
        let (t1, paths) = stage_request(&app.take_actions()).unwrap();
        assert_eq!(paths, vec![PathBuf::from("/cache/c.png")]);
        assert!(app.gallery_wants_stage(t1));
        app.on_gallery_stage_ready(t1, vec![[0.0, 0.0, 0.5, 0.5]]);
        assert!(matches!(&app.overlay, Overlay::Media(gv) if gv.stage_uvs.is_some()));

        // c: compare v1 | v2, both already fetched -> one stage request with two paths.
        app.handle_key(KEY_C, Modifiers::default(), Some('c'));
        let (t2, paths) = stage_request(&app.take_actions()).unwrap();
        assert!(t2 > t1);
        assert_eq!(
            paths,
            vec![PathBuf::from("/cache/a.png"), PathBuf::from("/cache/c.png")]
        );
        assert!(!app.gallery_wants_stage(t1), "stale uploads are refused");

        // y copies the file's path, o opens the fetched copy.
        app.handle_key(KEY_Y, Modifiers::default(), Some('y'));
        let acts = app.take_actions();
        assert!(matches!(
            acts.as_slice(),
            [UiAction::CopyText(p)] if p == "/tmp/out/render.png"
        ));
        app.handle_key(vellum::event::KEY_O, Modifiers::default(), Some('o'));
        assert!(matches!(
            app.take_actions().as_slice(),
            [UiAction::OpenPath(p)] if p == &PathBuf::from("/cache/c.png")
        ));

        // j: the screenshot (no strip beyond itself); a failed fetch shows in place.
        app.handle_key(KEY_J, Modifiers::default(), Some('j'));
        assert_eq!(fetch_ids(&app.take_actions()), vec!["shot"]);
        app.on_media_fetch_failed("shot".into(), "no media shot in session s1".into());
        assert!(matches!(
            &app.overlay,
            Overlay::Media(gv) if gv.stage_error.as_deref() == Some("no media shot in session s1")
        ));
        // y on a screenshot with no file on disk has nothing fetched to copy.
        app.handle_key(KEY_Y, Modifiers::default(), Some('y'));
        assert!(app.take_actions().is_empty());

        // j/k/h/l repeat; Esc closes and stops stage work.
        assert!(app.is_key_repeatable(KEY_J, Modifiers::default(), Some('j')));
        assert!(!app.is_key_repeatable(KEY_C, Modifiers::default(), Some('c')));
        app.handle_key(KEY_ESC, Modifiers::default(), None);
        assert!(matches!(app.overlay, Overlay::None));
        assert!(matches!(
            app.take_actions().as_slice(),
            [UiAction::MediaStop]
        ));
        assert!(matches!(
            app.media_files.get("shot"),
            Some(MediaFile::Failed(_))
        ));

        // Reopening retries failed fetches.
        app.execute_command_bar(CmdMode::Ex, "img");
        assert!(matches!(&app.overlay, Overlay::Media(_)));
        assert!(!app.media_files.contains_key("shot"));
    }

    #[test]
    fn media_gallery_shows_list_errors_in_place_and_refreshes_on_revision() {
        let mut app = gallery_app();
        app.execute_command_bar(CmdMode::Ex, "images");
        let _ = app.take_actions();
        app.handle_response(Response::Error {
            message: "media from remote hosts isn't supported yet".into(),
        });
        assert!(matches!(
            &app.overlay,
            Overlay::Media(gv) if !gv.loading
                && gv.error.as_deref() == Some("media from remote hosts isn't supported yet")
        ));
        assert!(
            app.toast.is_none(),
            "the error shows in the view, not as a toast"
        );

        // An unchanged revision does not refetch; a new one does.
        let list_requests = |acts: Vec<UiAction>| -> Vec<String> {
            acts.into_iter()
                .filter_map(|a| match a {
                    UiAction::Rpc(Request::ListMedia { session_id, .. }) => Some(session_id),
                    _ => None,
                })
                .collect()
        };
        let st = app.status.clone();
        app.handle_response(Response::Status(Box::new(st.clone())));
        assert!(list_requests(app.take_actions()).is_empty());
        let mut bumped = st;
        bumped.sessions[0].media_revision = 4;
        bumped.sessions[0].media_count = 4;
        app.handle_response(Response::Status(Box::new(bumped.clone())));
        assert_eq!(list_requests(app.take_actions()), vec!["s1"]);
        app.handle_response(Response::Status(Box::new(bumped)));
        assert!(
            list_requests(app.take_actions()).is_empty(),
            "one refetch per revision"
        );

        // A list for another session is ignored.
        app.handle_response(Response::Media {
            session_id: "s2".into(),
            items: vec![media_item("z", "/tmp/z.png", 1)],
        });
        assert!(matches!(&app.overlay, Overlay::Media(gv) if gv.entries.is_empty()));
    }

    #[test]
    fn media_gallery_draws_compare_stage_and_rail_count() {
        let mut text = TextEngine::new();
        let mut dl = DrawList::new(16384);
        let mut app = gallery_app();

        // Rail: a session with images gets an icon + count at the end of its row.
        app.status.sessions[0].media_count = 0;
        app.build_draw_list(&mut text, &mut dl, None);
        let without = dl.prims.len();
        app.status.sessions[0].media_count = 3;
        app.build_draw_list(&mut text, &mut dl, None);
        assert_eq!(dl.prims.len(), without + 2, "icon + one digit");

        app.execute_command_bar(CmdMode::Ex, "images");
        app.handle_response(Response::Media {
            session_id: "s1".into(),
            items: vec![
                media_item("c", "/tmp/out/render.png", 2),
                media_item("a", "/tmp/out/render.png", 1),
            ],
        });
        app.handle_key(KEY_C, Modifiers::default(), Some('c'));
        app.on_media_fetched("a".into(), PathBuf::from("/cache/a.png"));
        app.on_media_fetched("c".into(), PathBuf::from("/cache/c.png"));
        let (token, _) = stage_request(&app.take_actions()).unwrap();
        app.on_gallery_stage_ready(token, vec![[0.0, 0.0, 0.2, 0.2], [0.3, 0.0, 0.5, 0.2]]);
        app.build_draw_list(&mut text, &mut dl, None);

        let stages: Vec<[f32; 4]> = dl
            .prims
            .iter()
            .filter(|p| (p.rbk >> 16) & 0xFF == vellum::prim::KIND_STAGE)
            .map(|p| p.rect)
            .collect();
        assert_eq!(stages.len(), 2, "compare mode draws both versions");
        assert!(
            stages[0][0] + stages[0][2] <= stages[1][0],
            "older left, newer right"
        );
        // 1600x900 keeps its aspect ratio in each pane.
        assert!((stages[0][2] / stages[0][3] - 16.0 / 9.0).abs() < 0.01);
    }

    #[test]
    fn rail_sorts_by_recency_within_root_and_groups_and_toggles_manual() {
        let mut app = AppState::new(ThemeKind::Monolith, 1200, 800, 1.0, None);
        let mk = |id: &str, name: &str, gid: &str, updated_at: u64| Session {
            id: id.into(),
            name: name.into(),
            tool: "claude".into(),
            group_id: gid.into(),
            directory: "/tmp/repo".into(),
            agent_session_id: None,
            worktree_branch: None,
            worktree_repo: None,
            status: SessionStatus::Idle,
            summary: String::new(),
            archived: false,
            created_at: updated_at,
            updated_at,
            host_id: String::new(),
            media_count: 0,
            media_revision: 0,
        };
        app.status.groups = vec![Group {
            id: "g1".into(),
            name: "work".into(),
            directory: "/tmp/repo".into(),
            collapsed: false,
            host_id: String::new(),
        }];
        app.status.sessions = vec![
            mk("r1", "root-old", "", 10),
            mk("r2", "root-new", "", 50),
            mk("g_old", "grp-old", "g1", 20),
            mk("g_new", "grp-new", "g1", 90),
        ];
        app.rebuild_rail();

        let ids_in_rail = |app: &AppState| -> Vec<String> {
            app.rail_items
                .iter()
                .filter_map(|it| match *it {
                    RailItem::SessionRow { sess_idx, .. } => {
                        Some(app.status.sessions[sess_idx].id.clone())
                    }
                    RailItem::GroupHeader { .. } => None,
                })
                .collect()
        };

        // Default is Recency: newest first within root and within g1.
        assert_eq!(app.sort_mode, SessionSortMode::Recency);
        assert_eq!(ids_in_rail(&app), vec!["r2", "r1", "g_new", "g_old"]);

        // Pressing `o` toggles to Manual: insertion order restored.
        app.handle_key(KEY_O, Modifiers::default(), Some('o'));
        assert_eq!(app.sort_mode, SessionSortMode::Manual);
        assert_eq!(ids_in_rail(&app), vec!["r1", "r2", "g_old", "g_new"]);

        // Marking two sessions and pressing Shift+A emits a single batched AiRenameSessions RPC.
        app.take_actions();
        app.toggle_mark_session(LOCAL_HOST_ID, "r1");
        app.toggle_mark_session(LOCAL_HOST_ID, "g_new");
        app.handle_key(
            KEY_A,
            Modifiers {
                shift: true,
                ..Modifiers::default()
            },
            Some('A'),
        );
        let actions = app.take_actions();
        let req = actions.iter().find_map(|a| match a {
            UiAction::Rpc(Request::AiRenameSessions { session_ids, force, .. }) => {
                Some((session_ids.clone(), *force))
            }
            _ => None,
        });
        assert_eq!(req, Some((vec!["r1".into(), "g_new".into()], true)));
    }
}
