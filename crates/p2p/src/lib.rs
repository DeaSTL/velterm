//! Pure 1:N P2P transport (zero host-to-host mesh), 5-tier route racing, P-256 mTLS 1.3,
//! E2EE Account Vault sync, and remote OAuth callback forwarding for Velterm v2.

pub mod client;
pub mod lan;
pub mod manager;
pub mod oauth_capture;
pub mod pair;
pub mod racer;
pub mod relay;
pub mod tls;
pub mod vault;

use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use velterm_core::model::DiffFile;
use velterm_harness::checkpoints::CheckpointRecord;
use velterm_harness::{
    AccountDescriptor, DriverKind, HandoffBundle, NormalizedEvent, PermissionMode, RuntimeReply,
};

pub const DEFAULT_HOST_PORT: u16 = 7682;

/// Ranked P2P route tiers (lower rank = preferred).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RouteKind {
    Loopback = 0,
    LanMtls = 1,
    TailscaleMtls = 2,
    PublicMtls = 3,
    BlindRelay = 4,
}

impl RouteKind {
    pub const fn short_label(self) -> &'static str {
        match self {
            Self::Loopback => "Local",
            Self::LanMtls => "LAN mTLS",
            Self::TailscaleMtls => "Tailscale mTLS",
            Self::PublicMtls => "Direct mTLS",
            Self::BlindRelay => "Relay mTLS",
        }
    }

    pub const fn is_direct(self) -> bool {
        !matches!(self, Self::BlindRelay)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostRoute {
    pub kind: RouteKind,
    /// `host:port` for direct mTLS routes, or `wss://relay.example.com` for `BlindRelay`.
    pub endpoint: String,
}

/// Pinned standalone host entry stored in `~/.config/velterm-v2/hosts.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostProfile {
    pub host_id: String,
    pub label: String,
    /// Pinned P-256 SPKI SHA-256 fingerprint (`sha256:<hex>`).
    pub node_id: String,
    pub routes: Vec<HostRoute>,
    #[serde(default = "default_accent")]
    pub accent_rgba: u32,
}

const fn default_accent() -> u32 {
    0x4ade_80ff
}

pub fn hosts_config_path() -> PathBuf {
    dirs::config_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("velterm-v2/hosts.json")
}

pub fn load_hosts(path: &Path) -> Vec<HostProfile> {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

pub fn save_hosts(path: &Path, hosts: &[HostProfile]) -> anyhow::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let body = serde_json::to_string_pretty(hosts)?;
    std::fs::write(path, body)?;
    Ok(())
}

/// Framed JSON-lines RPC request from any pinned client (Vellum desktop or iOS Swift) to `velterm-hostd`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum HostRequest {
    Ping,
    ListAccounts,
    CreateAccount {
        driver: DriverKind,
        display_name: String,
        config_dir: Option<String>,
    },
    RemoveAccount {
        account_id: String,
    },
    LoginAccount {
        account_id: String,
    },
    LogoutAccount {
        account_id: String,
    },
    ListThreads,
    Watch {
        thread_id: String,
        after_seq: i64,
        event_log_id: Option<String>,
    },
    SendPrompt {
        thread_id: String,
        account_id: String,
        cwd: String,
        prompt: String,
        #[serde(default)]
        model: Option<String>,
        permission_mode: PermissionMode,
    },
    SteerTurn {
        thread_id: String,
        turn_id: String,
        text: String,
    },
    InterruptTurn {
        thread_id: String,
        turn_id: String,
    },
    RespondApproval {
        thread_id: String,
        req_id: String,
        reply: RuntimeReply,
    },
    GetDiff {
        cwd: String,
        from_ref: Option<String>,
        to_ref: Option<String>,
    },
    Rewind {
        cwd: String,
        target_ref: String,
    },
    PushHandoff {
        bundle: HandoffBundle,
    },
    ForwardOAuthCallback {
        account_id: String,
        code: String,
        state: Option<String>,
    },
    PushVaultBlob {
        ciphertext_b64: String,
    },
    PullVaultBlob,
    PtyOpen {
        thread_id: String,
        cwd: String,
        cols: u16,
        rows: u16,
    },
    PtyInput {
        thread_id: String,
        data_b64: String,
    },
    PtyResize {
        thread_id: String,
        cols: u16,
        rows: u16,
    },
    PtyClose {
        thread_id: String,
    },
}

/// Framed JSON-lines response / delta pushed by `velterm-hostd`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "resp", rename_all = "snake_case")]
pub enum HostResponse {
    Pong {
        host_id: String,
        event_log_id: String,
    },
    Accounts {
        accounts: Vec<AccountDescriptor>,
    },
    Threads {
        event_log_id: String,
        threads: Vec<velterm_harness::store::StoredThread>,
    },
    EventDelta {
        seq: i64,
        event_log_id: String,
        thread_id: String,
        event: NormalizedEvent,
    },
    SnapshotRequired {
        event_log_id: String,
    },
    Checkpoint {
        thread_id: String,
        record: CheckpointRecord,
    },
    Diff {
        files: Vec<DiffFile>,
    },
    VaultBlob {
        ciphertext_b64: Option<String>,
    },
    PtyData {
        thread_id: String,
        data_b64: String,
    },
    PtyExited {
        thread_id: String,
    },
    Ok {
        message: String,
    },
    Error {
        message: String,
    },
}
