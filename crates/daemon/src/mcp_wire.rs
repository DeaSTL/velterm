//! Automatic per-session MCP registration for spawned agent CLIs (`velterm mcp`).
//!
//! Writes tiny session-scoped MCP config files under `$XDG_STATE_HOME/velterm/hooks/`
//! and attaches non-invasive CLI flags / environment variables without mutating the
//! user's global CLI configs.

use velterm_core::model::sibling_binary;
use velterm_core::store::{atomic_write_private, state_dir};
use velterm_core::tools::normalize_tool_id;
use serde_json::json;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct McpWiring {
    pub extra_flags: Vec<String>,
    pub extra_env: Vec<(String, String)>,
}

fn hooks_dir() -> PathBuf {
    state_dir().join("hooks")
}

fn write_if_changed(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    if let Ok(existing) = std::fs::read(path)
        && existing == bytes
    {
        #[cfg(unix)]
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
        return Ok(());
    }
    atomic_write_private(path, bytes)
}

fn codex_mcp_flags(ctl_bin: &str) -> Vec<String> {
    // JSON basic-string encoding produces valid TOML basic-string syntax (including quotes,
    // backslashes, spaces, and control escapes), unlike Rust's Debug `{:?}` formatting.
    let toml_bin = serde_json::to_string(ctl_bin).unwrap_or_else(|_| "\"velterm\"".to_owned());
    let c1 = format!("mcp_servers.velterm.command={toml_bin}");
    let c2 = "mcp_servers.velterm.args=[\"mcp\"]".to_owned();
    let c3 = "mcp_servers.velterm.env_vars=[\"VELTERM_SESSION_ID\",\"VELTERM_SOCKET\"]".to_owned();
    vec![
        "-c".to_owned(),
        c1,
        "-c".to_owned(),
        c2,
        "-c".to_owned(),
        c3,
    ]
}

/// Computes structured MCP wiring CLI flags and env vars so the spawned agent automatically
/// discovers `velterm mcp` tools (`list_sessions`, `create_session`, `send_session`, `wait_session`, ...).
pub fn prepare_mcp_wiring(tool_id: &str) -> McpWiring {
    let mut wiring = McpWiring::default();
    let tool = normalize_tool_id(tool_id);
    if tool == "shell" {
        return wiring;
    }
    let ctl_bin = sibling_binary("velterm")
        .to_string_lossy()
        .into_owned();
    let dir = hooks_dir();

    match tool {
        "claude" => {
            let path = dir.join("mcp-claude.json");
            let cfg = json!({
                "mcpServers": {
                    "velterm": {
                        "command": ctl_bin,
                        "args": ["mcp"],
                        "env": {
                            "VELTERM_SESSION_ID": "${VELTERM_SESSION_ID}",
                            "VELTERM_SOCKET": "${VELTERM_SOCKET}"
                        }
                    }
                }
            });
            match serde_json::to_vec_pretty(&cfg) {
                Ok(bytes) => match write_if_changed(&path, &bytes) {
                    Ok(()) => {
                        wiring.extra_flags.push("--mcp-config".to_owned());
                        wiring
                            .extra_flags
                            .push(path.to_string_lossy().into_owned());
                    }
                    Err(e) => {
                        eprintln!(
                            "veltermd: failed to write Claude MCP config {}: {e}",
                            path.display()
                        );
                    }
                },
                Err(e) => eprintln!("veltermd: failed to serialize Claude MCP config: {e}"),
            }
        }
        "codex" => {
            wiring.extra_flags = codex_mcp_flags(&ctl_bin);
        }
        "opencode" => {
            // Respect any user-supplied OPENCODE_CONFIG instead of clobbering it.
            let user_has_config = std::env::var_os("OPENCODE_CONFIG")
                .is_some_and(|v| !v.is_empty());
            if !user_has_config {
                let path = dir.join("mcp-opencode.json");
                let cfg = json!({
                    "$schema": "https://opencode.ai/config.json",
                    "mcp": {
                        "velterm": {
                            "type": "local",
                            "command": [ctl_bin, "mcp"],
                            "enabled": true,
                            "environment": {
                                "VELTERM_SESSION_ID": "{env:VELTERM_SESSION_ID}",
                                "VELTERM_SOCKET": "{env:VELTERM_SOCKET}"
                            }
                        }
                    }
                });
                match serde_json::to_vec_pretty(&cfg) {
                    Ok(bytes) => match write_if_changed(&path, &bytes) {
                        Ok(()) => {
                            wiring.extra_env.push((
                                "OPENCODE_CONFIG".to_owned(),
                                path.to_string_lossy().into_owned(),
                            ));
                        }
                        Err(e) => {
                            eprintln!(
                                "veltermd: failed to write OpenCode MCP config {}: {e}",
                                path.display()
                            );
                        }
                    },
                    Err(e) => eprintln!("veltermd: failed to serialize OpenCode MCP config: {e}"),
                }
            }
        }
        _ => {
            wiring
                .extra_env
                .push(("VELTERM_MCP_BIN".to_owned(), ctl_bin));
        }
    }
    wiring
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codex_mcp_flags_uses_valid_toml_basic_string_escaping() {
        let flags = codex_mcp_flags("/opt/my \"bin\"\\velterm\u{0007}");
        assert_eq!(flags.len(), 6);
        assert_eq!(flags[0], "-c");
        // Valid TOML/JSON escape uses `\u0007`, NOT Rust Debug `\u{7}`!
        assert_eq!(
            flags[1],
            "mcp_servers.velterm.command=\"/opt/my \\\"bin\\\"\\\\velterm\\u0007\""
        );
        assert!(!flags[1].contains("\\u{"));
    }

    #[test]
    fn write_if_changed_sets_0600_atomically() {
        let dir = std::env::temp_dir().join(format!("velterm-mcp-wire-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("mcp-claude.json");
        write_if_changed(&path, b"{\"ok\":true}").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"{\"ok\":true}");
        #[cfg(unix)]
        {
            let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
        // Idempotent second call
        write_if_changed(&path, b"{\"ok\":true}").unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
