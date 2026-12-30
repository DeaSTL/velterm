//! Native structured SDK drivers, multi-account isolation, hidden-ref Git checkpoints,
//! and durable SQLite WAL event/projection persistence for Velterm v2.

pub mod accounts;
pub mod acp;
pub mod auth;
pub mod checkpoints;
pub mod claude;
pub mod codex;
pub mod models;
pub mod opencode;
pub mod quota;
pub mod store;
pub mod suggestions;
pub mod usage;
pub mod worktrees;

use anyhow::Result;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::future::Future;
use std::path::Path;
use std::pin::Pin;
use tokio::sync::broadcast;

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Supported native structured coding-agent harnesses (zero PTY scraping).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DriverKind {
    Claude,
    Codex,
    Acp,
    OpenCode,
}

impl DriverKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Codex => "codex",
            Self::Acp => "acp",
            Self::OpenCode => "opencode",
        }
    }

    pub const fn display_name(self) -> &'static str {
        match self {
            Self::Claude => "Claude Code",
            Self::Codex => "Codex",
            Self::Acp => "ACP",
            Self::OpenCode => "OpenCode",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "claude" | "claude-code" => Some(Self::Claude),
            "codex" | "openai" => Some(Self::Codex),
            "acp" | "agy" | "gemini" | "antigravity" => Some(Self::Acp),
            "opencode" => Some(Self::OpenCode),
            _ => None,
        }
    }
}

/// Capability matrix advertised by each harness driver so orchestration and UI
/// never branch on driver names.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DriverCapabilities {
    pub can_steer: bool,
    pub can_rollback: bool,
    pub can_fork: bool,
    pub streams_cmd_output: bool,
    pub supports_approvals: bool,
    pub supports_usage: bool,
    pub multiplexes_threads: bool,
}

/// Quota window reported natively by a harness account (e.g., 5h / 7d rate limits).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct QuotaWindow {
    pub label: String,
    pub used_pct: f32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resets_at: Option<String>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AuthState {
    #[default]
    Checking,
    Ready,
    LoginRequired,
    Expired,
    Unavailable,
}

/// Selectable model advertised by a harness account.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelOption {
    pub id: String,
    pub label: String,
}

/// Client-visible descriptor of an isolated harness account on a host.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AccountDescriptor {
    pub account_id: String,
    pub host_id: String,
    pub driver: DriverKind,
    pub binary: String,
    pub display_name: String,
    /// Packed RGBA8 accent color (e.g., 0x4ade80ff) for rail & composer badges.
    pub accent_rgba: u32,
    /// Two accounts sharing a `continuation_key` (such as Codex Shadow Homes) can swap mid-thread.
    pub continuation_key: String,
    pub isolation_label: String,
    pub auth_state: AuthState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub identity_detail: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config_dir_display: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_model: Option<String>,
    #[serde(default)]
    pub models: Vec<ModelOption>,
    #[serde(default)]
    pub quotas: Vec<QuotaWindow>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PermissionMode {
    #[default]
    Ask,
    AutoEdit,
    FullAccess,
}

impl PermissionMode {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Ask => "Ask",
            Self::AutoEdit => "Auto-Edit",
            Self::FullAccess => "Full Access",
        }
    }

    pub const fn next(self) -> Self {
        match self {
            Self::Ask => Self::AutoEdit,
            Self::AutoEdit => Self::FullAccess,
            Self::FullAccess => Self::Ask,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TurnRequest {
    pub prompt: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default)]
    pub permission_mode: PermissionMode,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolStatus {
    Running,
    Completed,
    Failed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalKind {
    ShellCommand,
    FileEdit,
    Permission,
    UserQuestion,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RuntimeReply {
    ApproveOnce,
    ApproveSession,
    Deny { reason: Option<String> },
    Answer { text: String },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TurnOutcome {
    Completed,
    Interrupted,
    Failed,
}

/// Normalized event stream emitted by every native harness driver.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "event_type", rename_all = "snake_case")]
pub enum NormalizedEvent {
    SessionReady {
        native_session_id: String,
    },
    UserPrompt {
        turn_id: String,
        account_id: String,
        text: String,
    },
    TurnStarted {
        turn_id: String,
        model: Option<String>,
        account_id: String,
    },
    TextDelta {
        turn_id: String,
        item_id: String,
        chunk: String,
    },
    ThinkingDelta {
        turn_id: String,
        item_id: String,
        chunk: String,
    },
    ToolCall {
        turn_id: String,
        item_id: String,
        name: String,
        target: String,
        input: Value,
        status: ToolStatus,
        duration_ms: Option<u64>,
    },
    /// Ephemeral command stdout — routed to in-memory `CommandOutputHub`, never SQLite per chunk.
    CmdOutputDelta {
        item_id: String,
        chunk: String,
    },
    ApprovalRequested {
        req_id: String,
        kind: ApprovalKind,
        summary: String,
        command_or_detail: String,
    },
    UsageUpdated {
        input_tokens: u64,
        output_tokens: u64,
        cached_tokens: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cost_usd: Option<f64>,
    },
    TurnCompleted {
        turn_id: String,
        outcome: TurnOutcome,
        error: Option<String>,
    },
}

/// Strategy selected when switching accounts on an active thread.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum SwitchStrategy {
    /// Same `continuation_key` (e.g., Codex Shadow Home): zero context loss.
    InPlaceAccountSwap { new_account_id: String },
    /// Different harness, isolated account, or remote host: bounded 64 KiB portable handoff.
    PortableHandoff(HandoffBundle),
}

pub const MAX_HANDOFF_SUMMARY_BYTES: usize = 64 * 1024;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HandoffBundle {
    pub target_account_id: String,
    pub target_host_id: String,
    pub summary_markdown: String,
    pub branch: String,
    pub base_commit: String,
    pub uncommitted_patch: String,
}

impl HandoffBundle {
    /// Builds a bounded 64 KiB portable handoff bundle (T3 Code `handoffBudget` invariant).
    pub fn bounded(
        target_account_id: impl Into<String>,
        target_host_id: impl Into<String>,
        mut summary_markdown: String,
        branch: impl Into<String>,
        base_commit: impl Into<String>,
        uncommitted_patch: String,
    ) -> Self {
        if summary_markdown.len() > MAX_HANDOFF_SUMMARY_BYTES {
            let mut cut = MAX_HANDOFF_SUMMARY_BYTES;
            while cut > 0 && !summary_markdown.is_char_boundary(cut) {
                cut -= 1;
            }
            summary_markdown.truncate(cut);
        }
        Self {
            target_account_id: target_account_id.into(),
            target_host_id: target_host_id.into(),
            summary_markdown,
            branch: branch.into(),
            base_commit: base_commit.into(),
            uncommitted_patch,
        }
    }
}

/// Live session handle backed by a native harness SDK subprocess or local server.
pub trait HarnessSession: Send + Sync {
    fn capabilities(&self) -> DriverCapabilities;
    fn subscribe(&self) -> broadcast::Receiver<NormalizedEvent>;
    fn start_turn(&self, req: TurnRequest) -> BoxFuture<'_, Result<String>>;
    fn steer_turn(&self, turn_id: &str, text: String) -> BoxFuture<'_, Result<()>>;
    fn interrupt_turn(&self, turn_id: &str) -> BoxFuture<'_, Result<()>>;
    fn respond_request(&self, req_id: &str, reply: RuntimeReply) -> BoxFuture<'_, Result<()>>;
    fn shutdown(&self) -> BoxFuture<'_, Result<()>>;
}

/// Factory for spawning isolated harness sessions for an `IsolatedAccount`.
pub trait HarnessDriver: Send + Sync {
    fn kind(&self) -> DriverKind;
    fn capabilities(&self) -> DriverCapabilities;
    fn open_session(
        &self,
        account: &accounts::IsolatedAccount,
        cwd: &Path,
        resume_native_id: Option<&str>,
    ) -> BoxFuture<'_, Result<Box<dyn HarnessSession>>>;
}

/// Opens a live session using the appropriate built-in pure-Rust driver for `account.descriptor.driver`.
pub async fn open_session_for_account(
    account: &accounts::IsolatedAccount,
    cwd: &Path,
    resume_native_id: Option<&str>,
) -> Result<Box<dyn HarnessSession>> {
    match account.descriptor.driver {
        DriverKind::Claude => claude::ClaudeDriver.open_session(account, cwd, resume_native_id).await,
        DriverKind::Acp => acp::AcpDriver.open_session(account, cwd, resume_native_id).await,
        DriverKind::Codex => codex::CodexDriver.open_session(account, cwd, resume_native_id).await,
        DriverKind::OpenCode => {
            opencode::OpenCodeDriver
                .open_session(account, cwd, resume_native_id)
                .await
        }
    }
}

/// Decides whether switching from `current` to `target` can happen in-place or via 64 KiB handoff.
pub fn plan_account_switch(
    current: &AccountDescriptor,
    target: &AccountDescriptor,
    summary_markdown: String,
    branch: &str,
    base_commit: &str,
    uncommitted_patch: String,
) -> SwitchStrategy {
    if current.host_id == target.host_id
        && current.driver == target.driver
        && current.continuation_key == target.continuation_key
    {
        SwitchStrategy::InPlaceAccountSwap {
            new_account_id: target.account_id.clone(),
        }
    } else {
        SwitchStrategy::PortableHandoff(HandoffBundle::bounded(
            target.account_id.clone(),
            target.host_id.clone(),
            summary_markdown,
            branch,
            base_commit,
            uncommitted_patch,
        ))
    }
}

/// Simple deterministic turn/item ID generator (zero external UUID bloat).
pub fn next_id(prefix: &str) -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};
    static COUNTER: AtomicU64 = AtomicU64::new(1);
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
    format!("{prefix}_{ts:x}_{seq:x}")
}
