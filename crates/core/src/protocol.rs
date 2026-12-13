//! Newline-delimited JSON RPC protocol between `veltermd`, `veltermui`, and `velterm`.

use crate::model::{
    DaemonStatus, ExternalSession, Group, ImportSessionItem, Session, SessionDiff, SessionStatus,
};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

pub const PROTOCOL_VERSION: u32 = 2;
pub const IPC_MAX_LINE_BYTES: usize = 8 * 1024 * 1024;

/// Binary PTY attach stream framing (used after `Request::Attach` upgrades a Unix socket).
/// Wire format: `[tag: u8][len: u32 LE][payload: len bytes]`.
pub const PTY_FRAME_HEADER_LEN: usize = 5;
pub const PTY_FRAME_DATA: u8 = 1;
pub const PTY_FRAME_EXITED: u8 = 2;
pub const PTY_FRAME_ERROR: u8 = 3;
pub const PTY_FRAME_RESIZE: u8 = 4;
pub const PTY_FRAME_MAX_LEN: usize = 4 * 1024 * 1024;

pub fn encode_pty_frame(out: &mut Vec<u8>, tag: u8, payload: &[u8]) {
    let len = payload.len().min(PTY_FRAME_MAX_LEN) as u32;
    out.reserve(PTY_FRAME_HEADER_LEN + len as usize);
    out.push(tag);
    out.extend_from_slice(&len.to_le_bytes());
    out.extend_from_slice(&payload[..len as usize]);
}

pub fn encode_pty_resize(out: &mut Vec<u8>, cols: u16, rows: u16, xpixel: u16, ypixel: u16) {
    let mut payload = [0u8; 8];
    payload[0..2].copy_from_slice(&cols.to_le_bytes());
    payload[2..4].copy_from_slice(&rows.to_le_bytes());
    payload[4..6].copy_from_slice(&xpixel.to_le_bytes());
    payload[6..8].copy_from_slice(&ypixel.to_le_bytes());
    encode_pty_frame(out, PTY_FRAME_RESIZE, &payload);
}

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
    Attach {
        session_id: String,
        cols: u16,
        rows: u16,
        #[serde(default)]
        xpixel: u16,
        #[serde(default)]
        ypixel: u16,
    },
    /// Open or focus `veltermui` (optionally focusing a specific session).
    Show {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session_id: Option<String>,
    },
    /// Close `veltermui` while keeping `veltermd` and all live PTY sessions alive.
    Hide,
    /// Shut down `veltermd` and terminate live PTY sessions.
    Quit,

    /// Spawn a new managed agent or shell session.
    CreateSession {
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
        session_id: String,
        prompt: String,
    },
    /// Send named key events (e.g. `C-c`, `Enter`, `Up`) to a session's PTY.
    SendKeys {
        session_id: String,
        keys: Vec<String>,
    },
    /// Capture recent text from a session's terminal buffer.
    ReadPane {
        session_id: String,
        #[serde(default = "default_read_lines")]
        lines: usize,
        #[serde(default)]
        ansi: bool,
    },
    /// Wait until `session_id` enters one of `until` states (defaults to resting states) or times out.
    WaitSession {
        session_id: String,
        #[serde(default)]
        until: Vec<SessionStatus>,
        #[serde(default = "default_wait_timeout")]
        timeout_secs: u64,
    },
    /// Kill a session's PTY process to free RAM while retaining metadata for revive.
    KillSession { session_id: String },
    /// Revive a dead session onto its conversation.
    ReviveSession { session_id: String },
    /// Kill and relaunch a session on a clean conversation.
    RestartSession { session_id: String },
    /// Rename a session.
    RenameSession { session_id: String, name: String },
    /// Move a session into another group (`""` = root).
    MoveSession { session_id: String, group_id: String },
    /// Reorder a session into `target_group_id` before `before_session_id` (or at end of group).
    ReorderSession {
        session_id: String,
        target_group_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        before_session_id: Option<String>,
    },
    /// Inspect git diff for a session's working directory.
    GetDiff { session_id: String },
    /// Archive or unarchive a session.
    ArchiveSession { session_id: String, archived: bool },
    /// Mark a `Finished` session as `Idle` (acknowledged by operator).
    AcknowledgeSession { session_id: String },
    /// Permanently delete a session (kills PTY process if still running).
    DeleteSession { session_id: String },

    /// Create a project group.
    CreateGroup {
        name: String,
        #[serde(default)]
        directory: String,
    },
    /// Rename a project group.
    RenameGroup { group_id: String, name: String },
    /// Toggle a group's collapsed state in the rail.
    ToggleGroup { group_id: String },
    /// Delete a group (moves its sessions to root).
    DeleteGroup { group_id: String },

    /// Scan local Claude Code / Antigravity (`agy`) session histories for importable sessions.
    DiscoverExternal {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tool: Option<String>,
        #[serde(default = "default_discover_limit")]
        limit: usize,
        #[serde(default)]
        exclude_imported: bool,
    },
    /// Import discovered external sessions into `velterm` (dormant by default, or resumed live if `launch: true`).
    ImportSessions {
        items: Vec<ImportSessionItem>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        group_id: Option<String>,
        #[serde(default)]
        launch: bool,
    },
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
        session_id: String,
        status: SessionStatus,
        content: String,
    },
    WaitResult {
        session_id: String,
        status: SessionStatus,
        timed_out: bool,
        summary: String,
    },
    FocusSession {
        session_id: String,
    },
    Diff(Box<SessionDiff>),
    ExternalSessions {
        sessions: Vec<ExternalSession>,
    },
    Imported {
        sessions: Vec<Session>,
        skipped: usize,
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
