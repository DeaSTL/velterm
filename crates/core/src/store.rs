//! Minimal atomic JSON persistence at `$XDG_STATE_HOME/velterm/state.json`.

use crate::config::HostConfig;
use crate::model::{Group, Session, now_secs};
use serde::{Deserialize, Serialize};
use std::io::{self, Write};
#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PersistedState {
    #[serde(default = "default_version")]
    pub version: u32,
    #[serde(default)]
    pub groups: Vec<Group>,
    #[serde(default)]
    pub sessions: Vec<Session>,
    #[serde(default)]
    pub default_tool: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub hosts: Vec<HostConfig>,
}

fn default_version() -> u32 {
    1
}

pub fn uid_tmp_dir() -> PathBuf {
    let uid = current_uid_string();
    PathBuf::from(format!("/tmp/velterm-{uid}"))
}

fn current_uid_string() -> String {
    #[cfg(unix)]
    {
        unsafe extern "C" {
            fn geteuid() -> u32;
        }
        unsafe { geteuid() }.to_string()
    }
    #[cfg(not(unix))]
    {
        std::env::var("UID").unwrap_or_else(|_| "1000".to_owned())
    }
}

pub fn state_dir() -> PathBuf {
    dirs::state_dir()
        .or_else(dirs::data_local_dir)
        .map(|d| d.join("velterm"))
        .unwrap_or_else(uid_tmp_dir)
}

pub fn state_path() -> PathBuf {
    state_dir().join("state.json")
}

pub fn load_state() -> io::Result<PersistedState> {
    load_state_from(&state_path())
}

pub fn load_state_from(path: &Path) -> io::Result<PersistedState> {
    let bytes = match std::fs::read(path) {
        Ok(b) => b,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(PersistedState::default()),
        Err(e) => {
            eprintln!("velterm: failed to read state file at {}: {e}", path.display());
            return Err(e);
        }
    };
    match serde_json::from_slice(&bytes) {
        Ok(st) => Ok(st),
        Err(e) => {
            eprintln!("velterm: corrupt state file at {}: {e}", path.display());
            let backup = path.with_extension(format!("json.corrupt.{}", now_secs()));
            if std::fs::copy(path, &backup).is_ok() {
                #[cfg(unix)]
                let _ = std::fs::set_permissions(&backup, std::fs::Permissions::from_mode(0o600));
            }
            Ok(PersistedState::default())
        }
    }
}

pub fn save_state(state: &PersistedState) -> io::Result<()> {
    save_state_to(&state_path(), state)
}

/// Atomically writes `bytes` to `path` with private `0600` file permissions and `0700` parent dirs.
pub fn atomic_write_private(path: &Path, bytes: &[u8]) -> io::Result<()> {
    static TMP_SEQ: AtomicU64 = AtomicU64::new(0);
    if let Some(parent) = path.parent() {
        let mut builder = std::fs::DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        builder.mode(0o700);
        builder.create(parent)?;
    }
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = path.with_extension(format!("tmp.{}.{seq}", std::process::id()));
    let write_res = (|| -> io::Result<()> {
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        opts.mode(0o600);
        let mut file = opts.open(&tmp)?;
        #[cfg(unix)]
        file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
        file.write_all(bytes)?;
        file.sync_all()?;
        Ok(())
    })();
    if let Err(e) = write_res {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    if let Err(e) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    Ok(())
}

pub fn save_state_to(path: &Path, state: &PersistedState) -> io::Result<()> {
    let data = serde_json::to_vec_pretty(state)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    atomic_write_private(path, &data)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::SessionStatus;

    #[test]
    fn round_trips_state_atomically_and_preserves_corrupt_backup() {
        let dir = std::env::temp_dir().join(format!("velterm-store-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("state.json");

        let st = PersistedState {
            version: 1,
            groups: vec![Group {
                id: "g1".into(),
                name: "mysway".into(),
                directory: "/tmp".into(),
                collapsed: false,
                host_id: String::new(),
            }],
            sessions: vec![Session {
                id: "s1".into(),
                name: "build-core".into(),
                tool: "claude".into(),
                group_id: "g1".into(),
                directory: "/tmp".into(),
                agent_session_id: Some("uuid-1".into()),
                worktree_branch: None,
                worktree_repo: None,
                status: SessionStatus::Idle,
                summary: "ready".into(),
                archived: false,
                created_at: 100,
                updated_at: 100,
                host_id: String::new(),
                media_count: 0,
                media_revision: 0,
            }],
            default_tool: Some("claude".into()),
            hosts: Vec::new(),
        };

        save_state_to(&path, &st).unwrap();
        #[cfg(unix)]
        {
            let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
        let loaded = load_state_from(&path).unwrap();
        assert_eq!(loaded.groups.len(), 1);
        assert_eq!(loaded.sessions.len(), 1);
        assert_eq!(loaded.sessions[0].name, "build-core");

        // Legacy state.json containing removed `tmux_name` field must still load cleanly.
        let legacy = r#"{"version":1,"groups":[],"sessions":[{"id":"s2","name":"legacy","tool":"claude","group_id":"","directory":"/tmp","tmux_name":"ag_s2","status":"dead"}]}"#;
        std::fs::write(&path, legacy).unwrap();
        let migrated = load_state_from(&path).unwrap();
        assert_eq!(migrated.sessions.len(), 1);
        assert_eq!(migrated.sessions[0].name, "legacy");

        // Corrupt file should back up to .json.corrupt.<epoch> instead of silently vanishing.
        std::fs::write(&path, b"{not json").unwrap();
        let fallback = load_state_from(&path).unwrap();
        assert!(fallback.sessions.is_empty());
        let has_corrupt_backup = std::fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .any(|e| {
                e.file_name()
                    .to_string_lossy()
                    .starts_with("state.json.corrupt.")
            });
        assert!(has_corrupt_backup);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_state_returns_error_on_non_not_found_io_failure() {
        let dir = std::env::temp_dir().join(format!("velterm-store-err-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        // Missing file -> Ok(default).
        let missing = dir.join("does-not-exist.json");
        assert!(load_state_from(&missing).unwrap().sessions.is_empty());

        // Passing a directory as state file yields EISDIR (non-NotFound error), NOT Ok(default).
        let err = load_state_from(&dir).unwrap_err();
        assert_ne!(err.kind(), io::ErrorKind::NotFound);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
