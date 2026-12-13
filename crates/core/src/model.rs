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

/// Project/workspace folder grouping sessions in the rail.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Group {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub directory: String,
    #[serde(default)]
    pub collapsed: bool,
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
}

impl DaemonStatus {
    pub fn find_session(&self, key: &str) -> Option<&Session> {
        let key = key.trim();
        self.sessions
            .iter()
            .find(|s| s.id == key)
            .or_else(|| self.sessions.iter().find(|s| s.name == key))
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

pub fn shorten_home(path: &str) -> String {
    let home = home_dir_str();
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
