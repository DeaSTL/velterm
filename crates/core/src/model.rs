//! Core domain types shared across `veltermd`, `veltermui`, and `velterm`.

use crate::config::SavedPrompt;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{SystemTime, UNIX_EPOCH};

/// Lifecycle & attention state of an agent session.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionStatus {
    /// Spawned; waiting for the agent CLI to render its first screen.
    Starting,
    /// Actively thinking, streaming, or running tools.
    Working,
    /// Blocked on user confirmation, permission prompt, or question.
    Waiting,
    /// Completed its latest turn; awaits operator glance.
    Finished,
    /// Encountered an error or usage/rate limit banner.
    Errored,
    /// Resting at an empty prompt.
    #[default]
    Idle,
    /// Underlying PTY process exited or was killed; metadata retained for revive.
    Dead,
}

impl SessionStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Starting => "starting",
            Self::Working => "working",
            Self::Waiting => "waiting",
            Self::Finished => "finished",
            Self::Errored => "errored",
            Self::Idle => "idle",
            Self::Dead => "dead",
        }
    }

    pub const fn short_label(self) -> &'static str {
        match self {
            Self::Starting => "BOOT",
            Self::Working => "WORK",
            Self::Waiting => "WAIT",
            Self::Finished => "DONE",
            Self::Errored => "ERR",
            Self::Idle => "IDLE",
            Self::Dead => "DEAD",
        }
    }

    pub const fn glyph(self) -> &'static str {
        match self {
            Self::Starting => "◌",
            Self::Working => "●",
            Self::Waiting => "◆",
            Self::Finished => "✓",
            Self::Errored => "×",
            Self::Idle => "○",
            Self::Dead => "⊘",
        }
    }

    pub const fn is_alive(self) -> bool {
        !matches!(self, Self::Dead)
    }

    pub const fn is_active(self) -> bool {
        matches!(self, Self::Starting | Self::Working)
    }

    pub const fn is_resting(self) -> bool {
        matches!(
            self,
            Self::Finished | Self::Waiting | Self::Idle | Self::Errored | Self::Dead
        )
    }

    pub fn from_name(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "starting" | "boot" => Some(Self::Starting),
            "working" | "work" => Some(Self::Working),
            "waiting" | "wait" => Some(Self::Waiting),
            "finished" | "done" => Some(Self::Finished),
            "errored" | "error" | "err" => Some(Self::Errored),
            "idle" => Some(Self::Idle),
            "dead" => Some(Self::Dead),
            _ => None,
        }
    }
}

pub const LOCAL_HOST_ID: &str = "local";

pub fn is_local_host(host_id: &str) -> bool {
    let t = host_id.trim();
    t.is_empty() || t.eq_ignore_ascii_case(LOCAL_HOST_ID)
}

pub fn normalize_host_id(host_id: &str) -> String {
    let t = host_id.trim();
    if t.is_empty() || t.eq_ignore_ascii_case(LOCAL_HOST_ID) {
        LOCAL_HOST_ID.to_owned()
    } else {
        t.to_owned()
    }
}

/// Lifecycle state of a local or remote `veltermd` host in a federated workspace.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HostConnectionState {
    #[default]
    Local,
    Connecting,
    Connected,
    Reconnecting,
    AuthRequired,
    Offline,
    VersionMismatch,
}

impl HostConnectionState {
    pub const fn is_online(self) -> bool {
        matches!(self, Self::Local | Self::Connected)
    }

    pub const fn is_connecting(self) -> bool {
        matches!(self, Self::Connecting | Self::Reconnecting)
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Local => "local",
            Self::Connecting => "connecting",
            Self::Connected => "connected",
            Self::Reconnecting => "reconnecting",
            Self::AuthRequired => "auth_required",
            Self::Offline => "offline",
            Self::VersionMismatch => "version_mismatch",
        }
    }

    pub const fn short_label(self) -> &'static str {
        match self {
            Self::Local => "LOCAL",
            Self::Connecting => "CONN",
            Self::Connected => "ONLINE",
            Self::Reconnecting => "RETRY",
            Self::AuthRequired => "AUTH",
            Self::Offline => "OFFLINE",
            Self::VersionMismatch => "VER!",
        }
    }
}

fn default_host_info_auto_connect() -> bool {
    true
}

/// Metadata and live connection status for a host participating in the workspace.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostInfo {
    pub id: String,
    #[serde(default)]
    pub ssh: String,
    #[serde(default)]
    pub state: HostConnectionState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default)]
    pub home_dir: String,
    #[serde(default)]
    pub tools: Vec<ToolInfo>,
    #[serde(default)]
    pub default_tool: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub color: Option<String>,
    #[serde(default = "default_host_info_auto_connect")]
    pub auto_connect: bool,
    #[serde(default)]
    pub config_managed: bool,
}

impl HostInfo {
    pub fn is_local(&self) -> bool {
        self.state == HostConnectionState::Local || is_local_host(&self.id)
    }
}

/// Project/workspace folder grouping sessions in the rail.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Group {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub directory: String,
    #[serde(default)]
    pub collapsed: bool,
    /// Owning host ID (`""` or `"local"` = local daemon).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub host_id: String,
}

impl Group {
    pub fn effective_host(&self) -> &str {
        if self.host_id.is_empty() {
            LOCAL_HOST_ID
        } else {
            &self.host_id
        }
    }
}

/// A managed agent or shell session backed by an in-daemon PTY inside `veltermd`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Session {
    pub id: String,
    pub name: String,
    /// Tool identifier (`claude`, `agy`, `opencode`, `codex`, `gemini`, `grok`, `shell`).
    pub tool: String,
    /// Group ID (`""` = root/ungrouped).
    #[serde(default)]
    pub group_id: String,
    /// Working directory on disk.
    pub directory: String,
    /// Optional CLI-specific conversation/session UUID for exact `--resume`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_session_id: Option<String>,
    /// Optional git worktree branch (`ag/<name>`) when spawned in its own worktree.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree_branch: Option<String>,
    /// Parent repository root for worktree cleanup.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree_repo: Option<String>,
    /// Current classified status.
    #[serde(default)]
    pub status: SessionStatus,
    /// Short one-line snippet of the latest meaningful pane output.
    #[serde(default)]
    pub summary: String,
    /// Whether archived out of the active rail.
    #[serde(default)]
    pub archived: bool,
    /// Unix epoch seconds when created.
    #[serde(default)]
    pub created_at: u64,
    /// Unix epoch seconds of the most recent status or output activity.
    #[serde(default)]
    pub updated_at: u64,
    /// Owning host ID (`""` or `"local"` = local daemon).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub host_id: String,
    /// Number of images in this session's media index (see `Request::ListMedia`).
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    pub media_count: u32,
    /// `seq` of the newest media index entry; changes whenever an image is added, so clients
    /// refetch `ListMedia` when it differs from what they last saw. 0 = no media.
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub media_revision: u64,
}

/// Ordering mode for sessions in the rail and CLI listings.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionSortMode {
    /// Most recently active sessions first (within root and within each group).
    #[default]
    Recency,
    /// User-defined drag-and-drop / creation order.
    Manual,
}

impl SessionSortMode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Recency => "recency",
            Self::Manual => "manual",
        }
    }

    pub const fn short_label(self) -> &'static str {
        match self {
            Self::Recency => "REC",
            Self::Manual => "MAN",
        }
    }

    pub const fn toggle(self) -> Self {
        match self {
            Self::Recency => Self::Manual,
            Self::Manual => Self::Recency,
        }
    }

    pub fn from_name(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "recency" | "recent" | "rec" | "activity" | "updated" => Some(Self::Recency),
            "manual" | "man" | "custom" | "fixed" => Some(Self::Manual),
            _ => None,
        }
    }
}

/// Orders sessions most-recent first (`updated_at DESC`, then `created_at DESC`).
/// Pair with a stable sort so ties preserve existing relative order.
pub fn compare_sessions_by_recency(a: &Session, b: &Session) -> std::cmp::Ordering {
    b.updated_at
        .cmp(&a.updated_at)
        .then_with(|| b.created_at.cmp(&a.created_at))
}

/// One renamed session returned by `Request::AiRenameSessions`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AiRenameEntry {
    pub session_id: String,
    pub old_name: String,
    pub new_name: String,
}

fn is_zero_u32(v: &u32) -> bool {
    *v == 0
}

fn is_zero_u64(v: &u64) -> bool {
    *v == 0
}

/// Where `veltermd` saw a media item referenced.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MediaSource {
    /// An image path printed in the session's terminal output.
    Output,
    /// The agent's transcript (Claude Code: an image `Read`, a tool-result screenshot, or a
    /// pasted image).
    Transcript,
}

/// One cached image version in a session's media index. Identical content is cached once;
/// the same path with new content is a new item (that is the version history).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MediaItem {
    /// Lowercase hex SHA-256 of the image bytes; the cache key and the `GetMedia` id.
    pub id: String,
    /// Resolved absolute path the image was read from; empty for transcript-only images.
    #[serde(default)]
    pub path: String,
    pub source: MediaSource,
    /// Tool that produced it (e.g. `Read`), when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool: Option<String>,
    /// `image/png`, `image/jpeg`, `image/gif` or `image/webp`.
    pub mime: String,
    /// Size in bytes.
    pub bytes: u64,
    /// Pixel dimensions from the image header.
    pub width: u32,
    pub height: u32,
    /// Unix epoch seconds when this version was first seen.
    pub first_seen: u64,
    /// Per-session counter, increasing with each new item (starts at 1).
    pub seq: u64,
}

impl Session {
    pub fn effective_host(&self) -> &str {
        if self.host_id.is_empty() {
            LOCAL_HOST_ID
        } else {
            &self.host_id
        }
    }

    pub fn is_local(&self) -> bool {
        is_local_host(&self.host_id)
    }

    /// Returns true if the session still has an auto-generated fallback name
    /// (`<dir-basename>-<id4>` or `<tool>-<ext8>`).
    pub fn has_default_name(&self) -> bool {
        let short4: String = self.id.chars().take(4).collect();
        if !short4.is_empty() {
            let spawn_default = format!("{}-{short4}", basename(&self.directory));
            if self.name == spawn_default {
                return true;
            }
        }
        if let Some(ext) = self.agent_session_id.as_deref() {
            let ext8 = short_id_prefix(ext);
            if !ext8.is_empty() && self.name == format!("{}-{ext8}", self.tool) {
                return true;
            }
        }
        false
    }
}

/// Summary of an available agent CLI reported to the UI/CLI.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolInfo {
    pub id: String,
    pub label: String,
    pub badge: String,
    pub command: String,
    pub installed: bool,
    pub is_shell: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiffLineKind {
    Context,
    Add,
    Del,
    Hunk,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiffLine {
    pub kind: DiffLineKind,
    pub old_line: Option<u32>,
    pub new_line: Option<u32>,
    pub text: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiffFile {
    pub path: String,
    pub status: String,
    pub additions: usize,
    pub deletions: usize,
    pub lines: Vec<DiffLine>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionDiff {
    pub session_id: String,
    pub repo_root: String,
    pub branch: String,
    pub files: Vec<DiffFile>,
    #[serde(default)]
    pub truncated: bool,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub host_id: String,
}

/// An external CLI session discovered from local tool history (`claude`, `agy`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExternalSession {
    pub tool: String,
    pub external_id: String,
    pub title: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub preview: String,
    pub directory: String,
    pub updated_at: u64,
    #[serde(default)]
    pub already_imported: bool,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub host_id: String,
}

/// Payload for importing an external session into `velterm`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImportSessionItem {
    pub tool: String,
    pub external_id: String,
    pub name: String,
    pub directory: String,
    #[serde(default)]
    pub updated_at: u64,
}

/// Authoritative snapshot published by `veltermd` over the `watch` socket.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DaemonStatus {
    pub groups: Vec<Group>,
    pub sessions: Vec<Session>,
    pub tools: Vec<ToolInfo>,
    #[serde(default)]
    pub saved_prompts: Vec<SavedPrompt>,
    pub default_tool: String,
    pub window_open: bool,
    pub revision: u64,
    #[serde(default)]
    pub protocol_version: u32,
    #[serde(default)]
    pub home_dir: String,
    #[serde(default)]
    pub hosts: Vec<HostInfo>,
}

impl DaemonStatus {
    pub fn is_multi_host(&self) -> bool {
        self.hosts.len() > 1
    }

    pub fn find_host(&self, host_id: &str) -> Option<&HostInfo> {
        let norm = normalize_host_id(host_id);
        self.hosts
            .iter()
            .find(|h| normalize_host_id(&h.id).eq_ignore_ascii_case(&norm))
    }

    pub fn host_is_online(&self, host_id: &str) -> bool {
        if is_local_host(host_id) {
            return true;
        }
        self.find_host(host_id)
            .is_some_and(|h| h.state.is_online())
    }

    pub fn host_home_dir(&self, host_id: &str) -> &str {
        if let Some(h) = self.find_host(host_id)
            && !h.home_dir.is_empty()
        {
            return &h.home_dir;
        }
        if is_local_host(host_id) {
            if !self.home_dir.is_empty() {
                return &self.home_dir;
            }
            return home_dir_str();
        }
        ""
    }

    pub fn shorten_path_for_host(&self, host_id: &str, path: &str) -> String {
        let home = self.host_home_dir(host_id);
        if home.is_empty() {
            path.to_owned()
        } else {
            shorten_home_for(path, home)
        }
    }

    /// Splits a `host/target` (or `@host/target`) reference only if `host` matches a known host.
    pub fn split_host_prefix<'a>(&self, raw: &'a str) -> (Option<&'a str>, &'a str) {
        let trimmed = raw.trim();
        let candidate = trimmed.strip_prefix('@').unwrap_or(trimmed);
        if let Some((prefix, rest)) = candidate.split_once('/')
            && !prefix.is_empty()
            && !rest.is_empty()
            && (is_local_host(prefix) || self.find_host(prefix).is_some())
        {
            return (Some(prefix), rest);
        }
        (None, trimmed)
    }

    pub fn find_session_on(&self, host_id: Option<&str>, key: &str) -> Option<&Session> {
        let key = key.trim();
        let (inline_host, target) = self.split_host_prefix(key);
        let eff_host = host_id
            .filter(|h| !h.trim().is_empty())
            .or(inline_host)
            .map(normalize_host_id);

        if let Some(h) = eff_host {
            return self
                .sessions
                .iter()
                .find(|s| s.effective_host().eq_ignore_ascii_case(&h) && s.id == target)
                .or_else(|| {
                    self.sessions
                        .iter()
                        .find(|s| s.effective_host().eq_ignore_ascii_case(&h) && s.name == target)
                });
        }

        // Prefer exact ID match (local first if duplicate), then exact name match (local first).
        self.sessions
            .iter()
            .find(|s| s.is_local() && s.id == target)
            .or_else(|| self.sessions.iter().find(|s| s.id == target))
            .or_else(|| {
                self.sessions
                    .iter()
                    .find(|s| s.is_local() && s.name == target)
            })
            .or_else(|| self.sessions.iter().find(|s| s.name == target))
    }

    pub fn resolve_session_target(
        &self,
        host_hint: Option<&str>,
        key: &str,
    ) -> Result<&Session, String> {
        let key = key.trim();
        let (inline_host, target) = self.split_host_prefix(key);
        let eff_host = host_hint
            .filter(|h| !h.trim().is_empty())
            .or(inline_host);
        if let Some(h) = eff_host {
            return self
                .find_session_on(Some(h), target)
                .ok_or_else(|| format!("session not found on {h}: {target}"));
        }
        let id_matches: Vec<&Session> = self.sessions.iter().filter(|s| s.id == target).collect();
        if id_matches.len() == 1 {
            return Ok(id_matches[0]);
        }
        if id_matches.len() > 1 {
            let hosts: Vec<&str> = id_matches.iter().map(|s| s.effective_host()).collect();
            return Err(format!(
                "ambiguous session id `{target}` exists on hosts [{}]; qualify as <host>/{target}",
                hosts.join(", ")
            ));
        }
        let name_matches: Vec<&Session> =
            self.sessions.iter().filter(|s| s.name == target).collect();
        if name_matches.len() == 1 {
            return Ok(name_matches[0]);
        }
        if name_matches.len() > 1 {
            let hosts: Vec<&str> = name_matches.iter().map(|s| s.effective_host()).collect();
            return Err(format!(
                "ambiguous session `{target}` exists on hosts [{}]; qualify as <host>/{target}",
                hosts.join(", ")
            ));
        }
        Err(format!("session not found: {key}"))
    }

    pub fn find_session(&self, key: &str) -> Option<&Session> {
        self.find_session_on(None, key)
    }

    pub fn counts(&self) -> StatusCounts {
        let mut c = StatusCounts::default();
        for s in &self.sessions {
            if s.archived {
                continue;
            }
            c.total += 1;
            match s.status {
                SessionStatus::Starting | SessionStatus::Working => c.working += 1,
                SessionStatus::Waiting => c.waiting += 1,
                SessionStatus::Finished => c.finished += 1,
                SessionStatus::Errored => c.errored += 1,
                SessionStatus::Idle => c.idle += 1,
                SessionStatus::Dead => c.dead += 1,
            }
        }
        c
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct StatusCounts {
    pub total: usize,
    pub working: usize,
    pub waiting: usize,
    pub finished: usize,
    pub errored: usize,
    pub idle: usize,
    pub dead: usize,
}

pub fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

static HOME_CACHE: OnceLock<String> = OnceLock::new();

pub fn home_dir_str() -> &'static str {
    HOME_CACHE.get_or_init(|| {
        dirs::home_dir()
            .unwrap_or_else(|| PathBuf::from("/"))
            .to_string_lossy()
            .into_owned()
    })
}

pub fn home_dir() -> PathBuf {
    PathBuf::from(home_dir_str())
}

pub fn expand_path(raw: &str) -> PathBuf {
    let trimmed = raw.trim();
    if trimmed == "~" {
        return home_dir();
    }
    if let Some(rest) = trimmed.strip_prefix("~/") {
        return home_dir().join(rest);
    }
    PathBuf::from(trimmed)
}

pub fn shorten_home_for(path: &str, home: &str) -> String {
    if home.is_empty() || home == "/" {
        return path.to_owned();
    }
    if path == home {
        return "~".to_owned();
    }
    if let Some(rest) = path.strip_prefix(home)
        && rest.starts_with('/')
    {
        return format!("~{rest}");
    }
    path.to_owned()
}

pub fn shorten_home(path: &str) -> String {
    shorten_home_for(path, home_dir_str())
}

pub fn basename(path: &str) -> String {
    Path::new(path)
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.to_owned())
}

/// Resolves a sibling binary next to the current executable, falling back to `$PATH`.
pub fn sibling_binary(name: &str) -> PathBuf {
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        let candidate = dir.join(name);
        if candidate.is_file() {
            return candidate;
        }
    }
    PathBuf::from(name)
}

/// Formats a compact relative age (`now`, `12s`, `4m`, `2h`, `3d`).
pub fn format_age(epoch_secs: u64, now: u64) -> String {
    let diff = now.saturating_sub(epoch_secs);
    if diff < 5 {
        "now".to_owned()
    } else if diff < 60 {
        format!("{diff}s")
    } else if diff < 3600 {
        format!("{}m", diff / 60)
    } else if diff < 86_400 {
        format!("{}h", diff / 3600)
    } else {
        format!("{}d", diff / 86_400)
    }
}

/// Returns a UTF-8 safe 8-character prefix of a session or external ID.
pub fn short_id_prefix(id: &str) -> String {
    id.chars().take(8).collect()
}

/// Generates a compact 8-hex-char random-ish ID without pulling in `rand`/`uuid`.
pub fn generate_id() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);

    let mut x = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0x9e37_79b9_7f4a_7c15);
    x ^= (std::process::id() as u64).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
    x ^= seq.wrapping_mul(0x94d0_49bb_1331_11eb);
    x ^= x >> 30;
    x = x.wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x ^= x >> 27;
    x = x.wrapping_mul(0x94d0_49bb_1331_11eb);
    x ^= x >> 31;
    format!("{:08x}", (x as u32))
}

/// Generates a UUID v4 string for CLIs that accept `--session-id <uuid>` (e.g. `claude`, `grok`).
pub fn generate_uuid_v4() -> String {
    let mut bytes = [0u8; 16];
    let filled = std::fs::File::open("/dev/urandom")
        .and_then(|mut f| {
            use std::io::Read;
            f.read_exact(&mut bytes)
        })
        .is_ok();
    if !filled {
        let a = generate_id();
        let b = generate_id();
        for (i, ch) in a.bytes().chain(b.bytes()).take(16).enumerate() {
            bytes[i] = ch;
        }
    }
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        bytes[0],
        bytes[1],
        bytes[2],
        bytes[3],
        bytes[4],
        bytes[5],
        bytes[6],
        bytes[7],
        bytes[8],
        bytes[9],
        bytes[10],
        bytes[11],
        bytes[12],
        bytes[13],
        bytes[14],
        bytes[15],
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_session(id: &str, name: &str, host_id: &str) -> Session {
        Session {
            id: id.into(),
            name: name.into(),
            tool: "claude".into(),
            group_id: String::new(),
            directory: "/home/u/repo".into(),
            agent_session_id: None,
            worktree_branch: None,
            worktree_repo: None,
            status: SessionStatus::Idle,
            summary: String::new(),
            archived: false,
            created_at: 0,
            updated_at: 0,
            host_id: host_id.into(),
            media_count: 0,
            media_revision: 0,
        }
    }

    #[test]
    fn resolve_session_target_handles_host_prefix_and_ambiguity() {
        let st = DaemonStatus {
            hosts: vec![
                HostInfo {
                    id: "local".into(),
                    state: HostConnectionState::Local,
                    home_dir: "/home/deastl".into(),
                    ..HostInfo::default()
                },
                HostInfo {
                    id: "linux-box".into(),
                    ssh: "ubuntu@linux-box".into(),
                    state: HostConnectionState::Connected,
                    home_dir: "/home/ubuntu".into(),
                    ..HostInfo::default()
                },
            ],
            sessions: vec![
                mk_session("aaaa1111", "api", ""),
                mk_session("bbbb2222", "api", "linux-box"),
                mk_session("cccc3333", "train", "linux-box"),
            ],
            ..DaemonStatus::default()
        };

        // Unique name resolves without host prefix.
        assert_eq!(st.resolve_session_target(None, "train").unwrap().id, "cccc3333");
        // Ambiguous bare name returns an actionable error.
        let err = st.resolve_session_target(None, "api").unwrap_err();
        assert!(err.contains("ambiguous"), "{err}");
        // Qualified host/name and explicit host_hint disambiguate cleanly.
        assert_eq!(
            st.resolve_session_target(None, "linux-box/api").unwrap().id,
            "bbbb2222"
        );
        assert_eq!(
            st.resolve_session_target(Some("local"), "api").unwrap().id,
            "aaaa1111"
        );
        // Host-aware home shortening uses remote $HOME.
        assert_eq!(
            st.shorten_path_for_host("linux-box", "/home/ubuntu/work"),
            "~/work"
        );
        assert_eq!(
            st.shorten_path_for_host("linux-box", "/home/deastl/work"),
            "/home/deastl/work"
        );
    }

    #[test]
    fn default_name_detection_and_recency_sorting() {
        let mut s_default = mk_session("abcd9999", "repo-abcd", "");
        s_default.updated_at = 100;
        assert!(s_default.has_default_name());

        let mut s_custom = mk_session("ef019999", "Fix PTY scrollback", "");
        s_custom.updated_at = 300;
        assert!(!s_custom.has_default_name());

        let mut s_imp = mk_session("12349999", "claude-deadbeef", "");
        s_imp.agent_session_id = Some("deadbeef-1111-2222-3333-444455556666".into());
        s_imp.updated_at = 200;
        assert!(s_imp.has_default_name());

        let mut list = [s_default, s_imp, s_custom];
        list.sort_by(compare_sessions_by_recency);
        assert_eq!(
            list.iter().map(|s| s.id.as_str()).collect::<Vec<_>>(),
            vec!["ef019999", "12349999", "abcd9999"]
        );
    }
}
