//! Newline-delimited JSON RPC protocol between `veltermd`, `veltermui`, and `velterm`.

use crate::mesh::{NodeId, PeerEntry, PeerRole, PendingPeer};
use crate::model::{
    AiRenameEntry, DaemonStatus, ExternalSession, Group, ImportSessionItem, MediaItem, Session,
    SessionDiff, SessionStatus,
};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

/// Bumped to 4 for mirror attach (`Request::Attach { mirror: true }`): a v3 daemon accepts
/// the unknown `mirror` field silently and resizes the session, so clients must check
/// `DaemonStatus::protocol_version >= 4` before sending a mirror attach.
///
/// Bumped to 5 for media previews (`Request::ListMedia` / `Request::GetMedia`, and
/// `Session::media_count` / `media_revision`). Older daemons answer both requests with an
/// `invalid request` error.
///
/// Bumped to 6 for in-band multiplexed RPCs on `Watch` connections (`Request::Mux` /
/// `Response::MuxReply` and inline `Response::MediaInline`).
pub const PROTOCOL_VERSION: u32 = 6;
pub const IPC_MAX_LINE_BYTES: usize = 8 * 1024 * 1024;

/// Largest image `veltermd` caches (and so the largest `Response::MediaData` payload).
/// Bigger files are skipped, not reported as errors.
pub const MEDIA_MAX_BYTES: u64 = 25 * 1024 * 1024;

/// True if `id` is a media id: exactly 64 lowercase or uppercase hex digits (a SHA-256).
pub fn is_media_id(id: &str) -> bool {
    id.len() == 64 && id.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Binary PTY attach stream framing (used after `Request::Attach` upgrades a Unix socket).
/// Wire format: `[tag: u8][len: u32 LE][payload: len bytes]`.
pub const PTY_FRAME_HEADER_LEN: usize = 5;
/// Both directions: raw terminal bytes (client -> daemon: PTY input; daemon -> client: output).
pub const PTY_FRAME_DATA: u8 = 1;
/// Daemon -> client: the child exited. Payload: exit code as `i32` LE, or empty if unknown.
pub const PTY_FRAME_EXITED: u8 = 2;
/// Daemon -> client: attach failed or the stream broke. Payload: UTF-8 message.
pub const PTY_FRAME_ERROR: u8 = 3;
/// Session size. Payload: 8 bytes, `[cols: u16 LE][rows: u16 LE][xpixel: u16 LE][ypixel: u16 LE]`
/// (see [`encode_pty_resize`] / [`decode_pty_resize`]).
///
/// - Client -> daemon (normal attach): resize the PTY and the daemon's screen to this size.
///   Mirror clients' resize frames are ignored.
/// - Daemon -> client (mirror attach only): the session's current size. Sent once before the
///   attach replay (which is rendered at that size), again whenever the session's cols/rows
///   change (always before any output produced at the new size), and before a slow-client
///   resync replay. `xpixel`/`ypixel` are the session's current pixel size (0 if unknown) and
///   are informational. Normal (non-mirror) clients never receive this frame.
pub const PTY_FRAME_RESIZE: u8 = 4;
pub const PTY_FRAME_MAX_LEN: usize = 4 * 1024 * 1024;

pub fn encode_pty_frame(out: &mut Vec<u8>, tag: u8, payload: &[u8]) {
    let len = payload.len().min(PTY_FRAME_MAX_LEN) as u32;
    out.reserve(PTY_FRAME_HEADER_LEN + len as usize);
    out.push(tag);
    out.extend_from_slice(&len.to_le_bytes());
    out.extend_from_slice(&payload[..len as usize]);
}

/// Appends a complete `PTY_FRAME_RESIZE` frame (header + 8-byte payload) to `out`.
pub fn encode_pty_resize(out: &mut Vec<u8>, cols: u16, rows: u16, xpixel: u16, ypixel: u16) {
    let mut payload = [0u8; 8];
    payload[0..2].copy_from_slice(&cols.to_le_bytes());
    payload[2..4].copy_from_slice(&rows.to_le_bytes());
    payload[4..6].copy_from_slice(&xpixel.to_le_bytes());
    payload[6..8].copy_from_slice(&ypixel.to_le_bytes());
    encode_pty_frame(out, PTY_FRAME_RESIZE, &payload);
}

/// Decodes a `PTY_FRAME_RESIZE` payload into `(cols, rows, xpixel, ypixel)`; `None` unless
/// the payload is exactly 8 bytes.
pub fn decode_pty_resize(payload: &[u8]) -> Option<(u16, u16, u16, u16)> {
    if payload.len() != 8 {
        return None;
    }
    let cols = u16::from_le_bytes([payload[0], payload[1]]);
    let rows = u16::from_le_bytes([payload[2], payload[3]]);
    let xpixel = u16::from_le_bytes([payload[4], payload[5]]);
    let ypixel = u16::from_le_bytes([payload[6], payload[7]]);
    Some((cols, rows, xpixel, ypixel))
}

/// Result of reading a single bounded newline-delimited UTF-8 line from a `BufRead` stream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BoundedLine {
    Eof,
    Line(String),
    TooLong,
}

/// Reads a single `\n`-terminated UTF-8 line up to `max_bytes` (excluding `\n` / trailing `\r`).
/// If a line exceeds `max_bytes`, drains and discards the remainder through `\n` so persistent
/// streams (`watch`, `mcp`) recover cleanly on the next line.
pub fn read_bounded_line<R: std::io::BufRead>(
    reader: &mut R,
    max_bytes: usize,
) -> std::io::Result<BoundedLine> {
    let mut buf = Vec::new();
    let mut too_long = false;
    loop {
        let available = match reader.fill_buf() {
            Ok(b) => b,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        if available.is_empty() {
            if too_long {
                return Ok(BoundedLine::TooLong);
            }
            if buf.is_empty() {
                return Ok(BoundedLine::Eof);
            }
            break;
        }
        if let Some(nl) = available.iter().position(|&b| b == b'\n') {
            if !too_long {
                if buf.len().saturating_add(nl) > max_bytes {
                    too_long = true;
                } else {
                    buf.extend_from_slice(&available[..nl]);
                }
            }
            reader.consume(nl + 1);
            if too_long {
                return Ok(BoundedLine::TooLong);
            }
            break;
        } else {
            let len = available.len();
            if !too_long {
                if buf.len().saturating_add(len) > max_bytes {
                    too_long = true;
                    buf.clear();
                } else {
                    buf.extend_from_slice(available);
                }
            }
            reader.consume(len);
        }
    }
    if buf.last() == Some(&b'\r') {
        buf.pop();
    }
    match String::from_utf8(buf) {
        Ok(s) => Ok(BoundedLine::Line(s)),
        Err(e) => Err(std::io::Error::new(std::io::ErrorKind::InvalidData, e)),
    }
}

/// Decodes all complete framed packets currently buffered in `buf` in O(N) time
/// (single `drain(..consumed)` at the end instead of per-frame memmove).
/// Stops early if `on_frame` returns `false`, returning `Ok(false)`.
pub fn drain_pty_frames(
    buf: &mut Vec<u8>,
    mut on_frame: impl FnMut(u8, &[u8]) -> bool,
) -> Result<bool, &'static str> {
    let mut offset = 0usize;
    let mut keep_going = true;
    let mut err = None;
    while buf.len() - offset >= PTY_FRAME_HEADER_LEN {
        let tag = buf[offset];
        let len = u32::from_le_bytes([
            buf[offset + 1],
            buf[offset + 2],
            buf[offset + 3],
            buf[offset + 4],
        ]) as usize;
        if len > PTY_FRAME_MAX_LEN {
            err = Some("pty frame exceeds max length");
            break;
        }
        let total = PTY_FRAME_HEADER_LEN + len;
        if buf.len() - offset < total {
            break;
        }
        let payload_start = offset + PTY_FRAME_HEADER_LEN;
        let payload_end = offset + total;
        offset = payload_end;
        if !on_frame(tag, &buf[payload_start..payload_end]) {
            keep_going = false;
            break;
        }
    }
    if offset > 0 {
        buf.drain(..offset);
    }
    if let Some(e) = err {
        return Err(e);
    }
    Ok(keep_going)
}

/// Unix domain socket path for `veltermd`.
pub fn socket_path() -> PathBuf {
    if let Ok(override_path) = std::env::var("VELTERM_SOCKET")
        && !override_path.trim().is_empty()
    {
        return PathBuf::from(override_path);
    }
    if let Some(dir) = dirs::runtime_dir() {
        return dir.join("velterm.sock");
    }
    crate::store::uid_tmp_dir().join("velterm.sock")
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
pub enum Request {
    /// Snapshot of all groups, sessions, tools, and daemon state.
    Status,
    /// Subscribe to live `Status` snapshots and `FocusSession` events.
    Watch,
    /// Upgrade this socket into a bidirectional binary PTY attach stream for `session_id`.
    ///
    /// A normal attach resizes the session to `cols`x`rows` (last attacher wins).
    /// With `mirror: true` (protocol v4+), the client watches and types into the session at
    /// its current size instead: the daemon never resizes the session for it (the requested
    /// `cols`/`rows`/pixels are ignored, as are its `PTY_FRAME_RESIZE` frames) and sends it
    /// daemon -> client `PTY_FRAME_RESIZE` frames with the session's size, first before the
    /// replay and then on every size change. Input `PTY_FRAME_DATA` frames work as usual.
    /// Mirror clients must not answer terminal queries; the daemon answers as if they were not
    /// attached (its headless OSC 10/11 and CSI 14 t / 16 t fallbacks stay on while only
    /// mirror clients are attached, and stay off while any normal client is attached).
    /// `mirror` is omitted from the JSON when false, so older peers see identical requests.
    Attach {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        host_id: Option<String>,
        session_id: String,
        cols: u16,
        rows: u16,
        #[serde(default)]
        xpixel: u16,
        #[serde(default)]
        ypixel: u16,
        #[serde(default, skip_serializing_if = "is_false")]
        mirror: bool,
    },
    /// Open or focus `veltermui` (optionally focusing a specific session).
    Show {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        host_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session_id: Option<String>,
    },
    /// Close `veltermui` while keeping `veltermd` and all live PTY sessions alive.
    Hide,
    /// Shut down local `veltermd` and disconnect remote SSH tunnels (leaving remote daemons running).
    Quit,

    /// Spawn a new managed agent or shell session.
    CreateSession {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        host_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        name: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tool: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        directory: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        group_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        prompt: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        saved_prompt: Option<String>,
        #[serde(default)]
        worktree: bool,
    },
    /// Send a prompt string into a session's pane and submit with Enter.
    SendPrompt {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        host_id: Option<String>,
        session_id: String,
        prompt: String,
    },
    /// Send named key events (e.g. `C-c`, `Enter`, `Up`) to a session's PTY.
    SendKeys {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        host_id: Option<String>,
        session_id: String,
        keys: Vec<String>,
    },
    /// Capture recent text from a session's terminal buffer.
    ReadPane {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        host_id: Option<String>,
        session_id: String,
        #[serde(default = "default_read_lines")]
        lines: usize,
        #[serde(default)]
        ansi: bool,
    },
    /// Wait until `session_id` enters one of `until` states (defaults to resting states) or times out.
    WaitSession {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        host_id: Option<String>,
        session_id: String,
        #[serde(default)]
        until: Vec<SessionStatus>,
        #[serde(default = "default_wait_timeout")]
        timeout_secs: u64,
    },
    /// Kill a session's PTY process to free RAM while retaining metadata for revive.
    KillSession {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        host_id: Option<String>,
        session_id: String,
    },
    /// Revive a dead session onto its conversation.
    ReviveSession {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        host_id: Option<String>,
        session_id: String,
    },
    /// Kill and relaunch a session on a clean conversation.
    RestartSession {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        host_id: Option<String>,
        session_id: String,
    },
    /// Rename a session.
    RenameSession {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        host_id: Option<String>,
        session_id: String,
        name: String,
    },
    /// Generate short human titles for one or more sessions via a token-efficient throwaway CLI call.
    /// Empty `session_ids` targets all non-archived sessions on the host (filtered by `only_default_names`).
    AiRenameSessions {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        host_id: Option<String>,
        #[serde(default)]
        session_ids: Vec<String>,
        #[serde(default)]
        only_default_names: bool,
        #[serde(default)]
        force: bool,
    },
    /// Move a session into another group (`""` = root).
    MoveSession {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        host_id: Option<String>,
        session_id: String,
        group_id: String,
    },
    /// Reorder a session into `target_group_id` before `before_session_id` (or at end of group).
    /// When `target_group_name` is set and `target_group_id` does not exist on the session's host,
    /// the host auto-creates a group with that name and moves the session into it.
    ReorderSession {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        host_id: Option<String>,
        session_id: String,
        target_group_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        target_group_name: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        before_session_id: Option<String>,
    },
    /// Inspect git diff for a session's working directory.
    GetDiff {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        host_id: Option<String>,
        session_id: String,
    },
    /// Archive or unarchive a session.
    ArchiveSession {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        host_id: Option<String>,
        session_id: String,
        archived: bool,
    },
    /// Mark a `Finished` session as `Idle` (acknowledged by operator).
    AcknowledgeSession {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        host_id: Option<String>,
        session_id: String,
    },
    /// Permanently delete a session (kills PTY process if still running).
    DeleteSession {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        host_id: Option<String>,
        session_id: String,
    },

    /// Create a project group.
    CreateGroup {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        host_id: Option<String>,
        name: String,
        #[serde(default)]
        directory: String,
    },
    /// Rename a project group.
    RenameGroup {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        host_id: Option<String>,
        group_id: String,
        name: String,
    },
    /// Toggle a group's collapsed state in the rail.
    ToggleGroup {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        host_id: Option<String>,
        group_id: String,
    },
    /// Delete a group (moves its sessions to root).
    DeleteGroup {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        host_id: Option<String>,
        group_id: String,
    },

    /// Scan local or remote Claude Code / Antigravity (`agy`) session histories for importable sessions.
    DiscoverExternal {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        host_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tool: Option<String>,
        #[serde(default = "default_discover_limit")]
        limit: usize,
        #[serde(default)]
        exclude_imported: bool,
    },
    /// Import discovered external sessions into `velterm` (dormant by default, or resumed live if `launch: true`).
    ImportSessions {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        host_id: Option<String>,
        items: Vec<ImportSessionItem>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        group_id: Option<String>,
        #[serde(default)]
        launch: bool,
    },

    /// Inspect local Node identity, mesh listener, Relay state, trusted Peers/Clients, and pending approvals.
    MeshStatus,
    /// Generate a fresh SPAKE2 pairing code + QR URI for `velterm pair`.
    PeerPairPrepare,
    /// Complete a one-step SPAKE2 pairing exchange over Tier 1 Relay and pin the peer in `peers.toml`.
    PeerPairComplete {
        code: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        relay_url: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        relay_token: Option<String>,
        #[serde(default)]
        initiator: bool,
    },
    /// Approve a verified in-cluster Node from the passive pending queue into `peers.toml`.
    PeerApprove {
        target: String,
        #[serde(default)]
        role: PeerRole,
    },
    /// Manually pin a Peer or Client by `NodeId` and optional direct endpoints.
    PeerTrust {
        name: String,
        node_id: NodeId,
        #[serde(default)]
        role: PeerRole,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        endpoints: Vec<String>,
    },
    /// Immediately revoke a trusted Peer or Client, removing it from `peers.toml` and dropping active streams.
    PeerUntrust { target: String },
    /// Reconnect to a trusted Peer.
    PeerConnect { target: String },
    /// Pause outbound federation to a trusted Peer (keeps it in `peers.toml`).
    PeerDisconnect { target: String },
    /// Manually rotate the client-side `cluster.key` (e.g., after a stolen device).
    ClusterRotateKey,
    /// Autocomplete filesystem directories on a local or remote Node.
    CompleteDir {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        host_id: Option<String>,
        prefix: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        base_dir: Option<String>,
    },

    /// List the images cached for a session (protocol v5+). Answered with `Response::Media`,
    /// newest first. Works on both local and federated Peer sessions.
    ListMedia {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        host_id: Option<String>,
        session_id: String,
    },
    /// Fetch one cached image's bytes (protocol v5+). `id` must be an id from that session's
    /// `ListMedia` items (64 hex digits); anything else, including paths, is refused.
    ///
    /// Wire format (the one request whose answer is not a single JSON line):
    ///
    /// - On failure the daemon writes one ordinary `{"type":"error","message":...}` line and
    ///   nothing else.
    /// - On success it writes one JSON line
    ///   `{"type":"media_data","session_id":S,"id":ID,"mime":M,"bytes":N}\n` and then exactly
    ///   `N` raw bytes: the image file, unencoded. `N <= MEDIA_MAX_BYTES` (25 MiB).
    ///
    /// Either way the connection then continues in JSON-lines mode, so a client may send more
    /// requests on it. A client that reads lines through a buffer must read the `N` payload
    /// bytes through that same buffer. If the daemon can't send all `N` bytes (the cached file
    /// vanished mid-read) it closes the connection rather than send fewer.
    GetMedia {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        host_id: Option<String>,
        session_id: String,
        id: String,
    },
    /// In-band multiplexed RPC sent over an active `Watch` connection (protocol v6+).
    /// The daemon executes `request` concurrently without interrupting status streaming and
    /// answers with `Response::MuxReply { req_id, response }`.
    Mux {
        req_id: String,
        request: Box<Request>,
    },
}

fn is_false(b: &bool) -> bool {
    !*b
}

impl Request {
    /// Returns the explicitly targeted `host_id` on this request, if any.
    pub fn explicit_host_id(&self) -> Option<&str> {
        match self {
            Self::Attach { host_id, .. }
            | Self::Show { host_id, .. }
            | Self::CreateSession { host_id, .. }
            | Self::SendPrompt { host_id, .. }
            | Self::SendKeys { host_id, .. }
            | Self::ReadPane { host_id, .. }
            | Self::WaitSession { host_id, .. }
            | Self::KillSession { host_id, .. }
            | Self::ReviveSession { host_id, .. }
            | Self::RestartSession { host_id, .. }
            | Self::RenameSession { host_id, .. }
            | Self::AiRenameSessions { host_id, .. }
            | Self::MoveSession { host_id, .. }
            | Self::ReorderSession { host_id, .. }
            | Self::GetDiff { host_id, .. }
            | Self::ArchiveSession { host_id, .. }
            | Self::AcknowledgeSession { host_id, .. }
            | Self::DeleteSession { host_id, .. }
            | Self::CreateGroup { host_id, .. }
            | Self::RenameGroup { host_id, .. }
            | Self::ToggleGroup { host_id, .. }
            | Self::DeleteGroup { host_id, .. }
            | Self::DiscoverExternal { host_id, .. }
            | Self::ImportSessions { host_id, .. }
            | Self::CompleteDir { host_id, .. }
            | Self::ListMedia { host_id, .. }
            | Self::GetMedia { host_id, .. } => host_id.as_deref(),
            Self::Mux { request, .. } => request.explicit_host_id(),
            Self::Status
            | Self::Watch
            | Self::Hide
            | Self::Quit
            | Self::MeshStatus
            | Self::PeerPairPrepare
            | Self::PeerPairComplete { .. }
            | Self::PeerApprove { .. }
            | Self::PeerTrust { .. }
            | Self::PeerUntrust { .. }
            | Self::PeerConnect { .. }
            | Self::PeerDisconnect { .. }
            | Self::ClusterRotateKey => None,
        }
    }

    /// Returns a copy of this request with `host_id` cleared (for forwarding to a remote daemon).
    pub fn without_host_id(mut self) -> Self {
        match &mut self {
            Self::Attach { host_id, .. }
            | Self::Show { host_id, .. }
            | Self::CreateSession { host_id, .. }
            | Self::SendPrompt { host_id, .. }
            | Self::SendKeys { host_id, .. }
            | Self::ReadPane { host_id, .. }
            | Self::WaitSession { host_id, .. }
            | Self::KillSession { host_id, .. }
            | Self::ReviveSession { host_id, .. }
            | Self::RestartSession { host_id, .. }
            | Self::RenameSession { host_id, .. }
            | Self::AiRenameSessions { host_id, .. }
            | Self::MoveSession { host_id, .. }
            | Self::ReorderSession { host_id, .. }
            | Self::GetDiff { host_id, .. }
            | Self::ArchiveSession { host_id, .. }
            | Self::AcknowledgeSession { host_id, .. }
            | Self::DeleteSession { host_id, .. }
            | Self::CreateGroup { host_id, .. }
            | Self::RenameGroup { host_id, .. }
            | Self::ToggleGroup { host_id, .. }
            | Self::DeleteGroup { host_id, .. }
            | Self::DiscoverExternal { host_id, .. }
            | Self::ImportSessions { host_id, .. }
            | Self::CompleteDir { host_id, .. }
            | Self::ListMedia { host_id, .. }
            | Self::GetMedia { host_id, .. } => {
                *host_id = None;
            }
            _ => {}
        }
        self
    }
}

fn default_discover_limit() -> usize {
    40
}

fn default_read_lines() -> usize {
    120
}

fn default_wait_timeout() -> u64 {
    60
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Response {
    Ok { message: String },
    Error { message: String },
    Status(Box<DaemonStatus>),
    Session(Box<Session>),
    Group(Box<Group>),
    Pane {
        #[serde(default, skip_serializing_if = "String::is_empty")]
        host_id: String,
        session_id: String,
        status: SessionStatus,
        content: String,
    },
    WaitResult {
        #[serde(default, skip_serializing_if = "String::is_empty")]
        host_id: String,
        session_id: String,
        status: SessionStatus,
        timed_out: bool,
        summary: String,
    },
    FocusSession {
        #[serde(default, skip_serializing_if = "String::is_empty")]
        host_id: String,
        session_id: String,
    },
    Diff(Box<SessionDiff>),
    ExternalSessions {
        #[serde(default, skip_serializing_if = "String::is_empty")]
        host_id: String,
        sessions: Vec<ExternalSession>,
    },
    Imported {
        #[serde(default, skip_serializing_if = "String::is_empty")]
        host_id: String,
        sessions: Vec<Session>,
        skipped: usize,
    },
    DirCompletions {
        #[serde(default, skip_serializing_if = "String::is_empty")]
        host_id: String,
        prefix: String,
        entries: Vec<String>,
    },
    /// Answer to `Request::ListMedia`: the session's cached images, newest first.
    Media {
        session_id: String,
        items: Vec<MediaItem>,
    },
    /// Header of a `Request::GetMedia` answer: exactly `bytes` raw image bytes follow this
    /// line on the wire (see `Request::GetMedia`).
    MediaData {
        session_id: String,
        id: String,
        mime: String,
        bytes: u64,
    },
    /// Base64-encoded image returned for `Request::GetMedia` inside `Request::Mux` (protocol v6+).
    MediaInline {
        session_id: String,
        id: String,
        mime: String,
        data_base64: String,
    },
    /// Reply to `Request::Mux` on a persistent `Watch` connection (protocol v6+).
    MuxReply {
        req_id: String,
        response: Box<Response>,
    },
    /// Mesh status & peer inventory (`Request::MeshStatus`).
    MeshStatus {
        node_id: NodeId,
        name: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        listen_addr: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        relay_url: Option<String>,
        cluster_room_id: String,
        peers: Vec<PeerEntry>,
        pending: Vec<PendingPeer>,
    },
    /// Pairing code & QR URI generated by `Request::PeerPairPrepare`.
    PairInvite {
        code: String,
        qr_uri: String,
        node_id: NodeId,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        relay_url: Option<String>,
    },
    /// Result of completing a SPAKE2 pairing or approving a pending peer.
    PeerPaired {
        peer: PeerEntry,
        sas: String,
    },
    /// Result of `Request::AiRenameSessions`.
    AiRenamed {
        #[serde(default, skip_serializing_if = "String::is_empty")]
        host_id: String,
        renamed: Vec<AiRenameEntry>,
        skipped: usize,
        tool_used: String,
    },
}

impl Response {
    pub fn ok(msg: impl Into<String>) -> Self {
        Self::Ok {
            message: msg.into(),
        }
    }

    pub fn error(msg: impl Into<String>) -> Self {
        Self::Error {
            message: msg.into(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pty_frame_encode_decode_round_trip() {
        let mut wire = Vec::new();
        encode_pty_frame(&mut wire, PTY_FRAME_DATA, b"hello world");
        encode_pty_resize(&mut wire, 132, 43, 1200, 800);
        encode_pty_frame(&mut wire, PTY_FRAME_EXITED, &0i32.to_le_bytes());

        // O(N) batch drain path with trailing partial frame preserved.
        let mut batch_buf = wire;
        batch_buf.extend_from_slice(&[PTY_FRAME_DATA, 10, 0, 0, 0, b'a', b'b']);
        let mut seen = Vec::new();
        let cont = drain_pty_frames(&mut batch_buf, |tag, payload| {
            seen.push((tag, payload.to_vec()));
            true
        })
        .unwrap();
        assert!(cont);
        assert_eq!(seen.len(), 3);
        assert_eq!(seen[0], (PTY_FRAME_DATA, b"hello world".to_vec()));
        assert_eq!(seen[1].0, PTY_FRAME_RESIZE);
        assert_eq!(decode_pty_resize(&seen[1].1), Some((132, 43, 1200, 800)));
        assert_eq!(seen[2], (PTY_FRAME_EXITED, 0i32.to_le_bytes().to_vec()));
        // Trailing partial frame stays intact in buffer.
        assert_eq!(batch_buf, vec![PTY_FRAME_DATA, 10, 0, 0, 0, b'a', b'b']);
    }

    #[test]
    fn pty_resize_frame_wire_format_is_exact() {
        let mut wire = Vec::new();
        encode_pty_resize(&mut wire, 0x0102, 0x0304, 0x0506, 0x0708);
        assert_eq!(
            wire,
            vec![
                PTY_FRAME_RESIZE,
                8,
                0,
                0,
                0,
                0x02,
                0x01,
                0x04,
                0x03,
                0x06,
                0x05,
                0x08,
                0x07
            ]
        );
        assert_eq!(
            decode_pty_resize(&wire[PTY_FRAME_HEADER_LEN..]),
            Some((0x0102, 0x0304, 0x0506, 0x0708))
        );
        assert_eq!(decode_pty_resize(&wire[PTY_FRAME_HEADER_LEN..12]), None);
        assert_eq!(decode_pty_resize(&[0u8; 9]), None);
        assert_eq!(decode_pty_resize(&[]), None);
    }

    #[test]
    fn attach_mirror_flag_is_optional_and_omitted_when_false() {
        // Old-style JSON (no `mirror`) still parses, as a normal attach.
        let old = r#"{"cmd":"attach","session_id":"s1","cols":80,"rows":24}"#;
        let Request::Attach { mirror, cols, .. } = serde_json::from_str(old).unwrap() else {
            panic!("expected Attach");
        };
        assert!(!mirror);
        assert_eq!(cols, 80);

        let normal = Request::Attach {
            host_id: None,
            session_id: "s1".into(),
            cols: 80,
            rows: 24,
            xpixel: 0,
            ypixel: 0,
            mirror: false,
        };
        let json = serde_json::to_string(&normal).unwrap();
        assert!(!json.contains("mirror"), "{json}");

        let mirrored = Request::Attach {
            host_id: None,
            session_id: "s1".into(),
            cols: 80,
            rows: 24,
            xpixel: 0,
            ypixel: 0,
            mirror: true,
        };
        let json = serde_json::to_string(&mirrored).unwrap();
        assert!(json.contains(r#""mirror":true"#), "{json}");
        let Request::Attach { mirror, .. } = serde_json::from_str(&json).unwrap() else {
            panic!("expected Attach");
        };
        assert!(mirror);
    }

    #[test]
    fn media_requests_and_responses_have_stable_json_shapes() {
        use crate::model::{MediaItem, MediaSource};

        let list: Request =
            serde_json::from_str(r#"{"cmd":"list_media","session_id":"s1"}"#).unwrap();
        assert!(matches!(&list, Request::ListMedia { host_id: None, session_id } if session_id == "s1"));
        assert_eq!(
            serde_json::to_string(&list).unwrap(),
            r#"{"cmd":"list_media","session_id":"s1"}"#
        );

        let id = "ab".repeat(32);
        let get = Request::GetMedia {
            host_id: Some("gpu".into()),
            session_id: "s1".into(),
            id: id.clone(),
        };
        assert_eq!(
            serde_json::to_string(&get).unwrap(),
            format!(r#"{{"cmd":"get_media","host_id":"gpu","session_id":"s1","id":"{id}"}}"#)
        );
        assert_eq!(get.explicit_host_id(), Some("gpu"));
        assert!(matches!(get.without_host_id(), Request::GetMedia { host_id: None, .. }));

        let item = MediaItem {
            id: id.clone(),
            path: String::new(),
            source: MediaSource::Transcript,
            tool: None,
            mime: "image/png".into(),
            bytes: 10,
            width: 2,
            height: 3,
            first_seen: 100,
            seq: 1,
        };
        let resp = Response::Media {
            session_id: "s1".into(),
            items: vec![item],
        };
        assert_eq!(
            serde_json::to_string(&resp).unwrap(),
            format!(
                r#"{{"type":"media","session_id":"s1","items":[{{"id":"{id}","path":"","source":"transcript","mime":"image/png","bytes":10,"width":2,"height":3,"first_seen":100,"seq":1}}]}}"#
            )
        );
        let data = Response::MediaData {
            session_id: "s1".into(),
            id: id.clone(),
            mime: "image/gif".into(),
            bytes: 42,
        };
        assert_eq!(
            serde_json::to_string(&data).unwrap(),
            format!(r#"{{"type":"media_data","session_id":"s1","id":"{id}","mime":"image/gif","bytes":42}}"#)
        );
        let output: MediaSource = serde_json::from_str(r#""output""#).unwrap();
        assert_eq!(output, MediaSource::Output);

        assert!(is_media_id(&id));
        assert!(is_media_id(&id.to_ascii_uppercase()));
        assert!(!is_media_id(&"g".repeat(64)));
        assert!(!is_media_id(&"a".repeat(63)));
        assert!(!is_media_id("/etc/passwd"));
    }

    #[test]
    fn session_media_fields_are_omitted_when_zero_and_default_when_missing() {
        let json = r#"{"id":"s1","name":"n","tool":"shell","directory":"/"}"#;
        let mut sess: Session = serde_json::from_str(json).unwrap();
        assert_eq!((sess.media_count, sess.media_revision), (0, 0));
        let out = serde_json::to_string(&sess).unwrap();
        assert!(!out.contains("media_"), "{out}");
        sess.media_count = 3;
        sess.media_revision = 7;
        let out = serde_json::to_string(&sess).unwrap();
        assert!(out.contains(r#""media_count":3"#) && out.contains(r#""media_revision":7"#));
    }

    #[test]
    fn pty_frame_rejects_oversized_length() {
        let mut bad = Vec::new();
        bad.push(PTY_FRAME_DATA);
        bad.extend_from_slice(&((PTY_FRAME_MAX_LEN as u32) + 1).to_le_bytes());
        assert!(drain_pty_frames(&mut bad, |_, _| true).is_err());
    }

    #[test]
    fn read_bounded_line_handles_crlf_oversized_recovery_and_eof() {
        use std::io::Cursor;

        let data = format!("ok\r\n{}\nnext\n", "x".repeat(128));
        let mut cur = Cursor::new(data.as_bytes());
        assert_eq!(
            read_bounded_line(&mut cur, 64).unwrap(),
            BoundedLine::Line("ok".to_owned())
        );
        assert_eq!(read_bounded_line(&mut cur, 64).unwrap(), BoundedLine::TooLong);
        assert_eq!(
            read_bounded_line(&mut cur, 64).unwrap(),
            BoundedLine::Line("next".to_owned())
        );
        assert_eq!(read_bounded_line(&mut cur, 64).unwrap(), BoundedLine::Eof);

        let mut bad_utf8 = Cursor::new(&[0xffu8, 0xfe, b'\n'][..]);
        let err = read_bounded_line(&mut bad_utf8, 64).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
    }
}
