//! Built-in agent CLI catalog: launch commands, resume/revive commands, and `$PATH` probing.
//!
//! Preserves each CLI's own defaults, subscriptions, and config (Thin Wrapper Principle).

use crate::model::{ToolInfo, generate_uuid_v4};
use std::path::Path;

#[derive(Debug, Clone, Copy)]
pub struct ToolSpec {
    pub id: &'static str,
    pub label: &'static str,
    pub badge: &'static str,
    pub binary: &'static str,
    pub command: &'static str,
    /// Optional flag used to pass an initial prompt (`None` = positional arg).
    pub prompt_flag: Option<&'static str>,
    /// Optional flag to supply a deterministic UUID for later exact `--resume`.
    pub session_id_flag: Option<&'static str>,
    /// Template using `{id}` to resume a specific conversation.
    pub resume_by_id: Option<&'static str>,
    /// Fallback command to revive the most recent conversation in the working dir.
    pub revive_command: &'static str,
    pub is_shell: bool,
}

pub const BUILTIN_TOOLS: &[ToolSpec] = &[
    ToolSpec {
        id: "claude",
        label: "Claude Code",
        badge: "CL",
        binary: "claude",
        command: "claude",
        prompt_flag: None,
        session_id_flag: Some("--session-id"),
        resume_by_id: Some("claude --resume {id}"),
        revive_command: "claude --continue",
        is_shell: false,
    },
    ToolSpec {
        id: "agy",
        label: "Antigravity",
        badge: "AG",
        binary: "agy",
        command: "agy",
        prompt_flag: Some("-i"),
        session_id_flag: None,
        resume_by_id: Some("agy --conversation {id}"),
        revive_command: "agy -c",
        is_shell: false,
    },
    ToolSpec {
        id: "opencode",
        label: "OpenCode",
        badge: "OC",
        binary: "opencode",
        command: "opencode --standalone",
        prompt_flag: Some("--prompt"),
        session_id_flag: None,
        resume_by_id: Some("opencode --standalone --session {id}"),
        revive_command: "opencode --standalone --continue",
        is_shell: false,
    },
    ToolSpec {
        id: "codex",
        label: "Codex",
        badge: "CX",
        binary: "codex",
        command: "codex",
        prompt_flag: None,
        session_id_flag: None,
        resume_by_id: Some("codex resume {id}"),
        revive_command: "codex resume --last",
        is_shell: false,
    },
    ToolSpec {
        id: "gemini",
        label: "Gemini CLI",
        badge: "GM",
        binary: "gemini",
        command: "gemini",
        prompt_flag: Some("-i"),
        session_id_flag: None,
        resume_by_id: Some("gemini --resume {id}"),
        revive_command: "gemini --resume latest",
        is_shell: false,
    },
    ToolSpec {
        id: "grok",
        label: "Grok",
        badge: "GK",
        binary: "grok",
        command: "grok",
        prompt_flag: None,
        session_id_flag: Some("--session-id"),
        resume_by_id: Some("grok --resume {id}"),
        revive_command: "grok --continue",
        is_shell: false,
    },
    ToolSpec {
        id: "shell",
        label: "Shell",
        badge: "SH",
        binary: "sh",
        command: "",
        prompt_flag: None,
        session_id_flag: None,
        resume_by_id: None,
        revive_command: "",
        is_shell: true,
    },
];

pub fn normalize_tool_id(raw: &str) -> &str {
    match raw.trim().to_ascii_lowercase().as_str() {
        "antigravity" | "agy" => "agy",
        "claude" | "claude-code" => "claude",
        "opencode" | "oc" => "opencode",
        "codex" => "codex",
        "gemini" => "gemini",
        "grok" => "grok",
        "shell" | "terminal" | "sh" | "bash" | "zsh" => "shell",
        _ => raw.trim(),
    }
}

pub fn find_tool(id: &str) -> Option<&'static ToolSpec> {
    let norm = normalize_tool_id(id);
    BUILTIN_TOOLS.iter().find(|t| t.id == norm)
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        (meta.permissions().mode() & 0o111) != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

pub fn is_binary_on_path(bin: &str) -> bool {
    if bin.is_empty() {
        return true;
    }
    if bin.contains('/') {
        return is_executable_file(Path::new(bin));
    }
    let Some(paths) = std::env::var_os("PATH") else {
        return false;
    };
    std::env::split_paths(&paths).any(|dir| is_executable_file(&dir.join(bin)))
}

const LOGIN_PATH_MARKER: &str = "__VELTERM_PATH__=";
const LOGIN_SHELL_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(3);

/// Ask the user's login + interactive shell for its `$PATH`.
///
/// GUI launchers (desktop entries, launchd, systemd user units) start processes with
/// a bare system `PATH` that omits `~/.local/bin` and friends, which hides agent CLIs.
/// The output is fenced by a marker so rc-file noise (banners, prompts) is ignored.
fn login_shell_path() -> Option<String> {
    use std::io::Read;
    use std::process::{Command, Stdio};

    let shell = std::env::var("SHELL")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "/bin/sh".to_owned());
    let script = format!("printf '\\n{LOGIN_PATH_MARKER}%s\\n' \"$PATH\"");
    let mut child = Command::new(&shell)
        .args(["-l", "-i", "-c", &script])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;

    let deadline = std::time::Instant::now() + LOGIN_SHELL_TIMEOUT;
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if std::time::Instant::now() < deadline => {
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
    let mut out = String::new();
    child.stdout.take()?.read_to_string(&mut out).ok()?;
    out.lines()
        .rev()
        .find_map(|l| l.strip_prefix(LOGIN_PATH_MARKER))
        .map(str::to_owned)
        .filter(|p| !p.trim().is_empty())
}

/// User-level bin directories agent CLIs commonly install into.
fn well_known_user_bin_dirs(home: &Path) -> Vec<std::path::PathBuf> {
    let mut dirs: Vec<std::path::PathBuf> = [
        ".local/bin",
        "bin",
        ".cargo/bin",
        ".npm-global/bin",
        ".bun/bin",
        ".opencode/bin",
    ]
    .iter()
    .map(|d| home.join(d))
    .collect();
    dirs.extend(
        ["/opt/homebrew/bin", "/usr/local/bin"]
            .iter()
            .map(std::path::PathBuf::from),
    );
    dirs
}

/// Merge PATH sources in priority order, dropping empty and duplicate entries.
/// `fallback` dirs are only added when they exist, so PATH is not padded with junk.
fn merge_paths(
    sources: &[std::ffi::OsString],
    fallback: &[std::path::PathBuf],
) -> std::ffi::OsString {
    let mut seen = std::collections::HashSet::new();
    let mut merged: Vec<std::path::PathBuf> = Vec::new();
    for src in sources {
        for dir in std::env::split_paths(src) {
            if !dir.as_os_str().is_empty() && seen.insert(dir.clone()) {
                merged.push(dir);
            }
        }
    }
    for dir in fallback {
        if dir.is_dir() && seen.insert(dir.clone()) {
            merged.push(dir.clone());
        }
    }
    std::env::join_paths(merged).unwrap_or_else(|_| sources.first().cloned().unwrap_or_default())
}

/// Compute a `PATH` that sees the same CLIs the user's terminal does: the login shell's
/// `PATH` first, then the inherited one, then well-known user bin dirs that exist.
pub fn resolve_user_path() -> std::ffi::OsString {
    let mut sources = Vec::new();
    if let Some(p) = login_shell_path() {
        sources.push(std::ffi::OsString::from(p));
    }
    if let Some(p) = std::env::var_os("PATH") {
        sources.push(p);
    }
    let fallback = dirs::home_dir()
        .map(|h| well_known_user_bin_dirs(&h))
        .unwrap_or_default();
    merge_paths(&sources, &fallback)
}

pub fn discover_tools() -> Vec<ToolInfo> {
    BUILTIN_TOOLS
        .iter()
        .map(|spec| ToolInfo {
            id: spec.id.to_owned(),
            label: spec.label.to_owned(),
            badge: spec.badge.to_owned(),
            command: spec.command.to_owned(),
            installed: spec.is_shell || is_binary_on_path(spec.binary),
            is_shell: spec.is_shell,
        })
        .collect()
}

pub fn preferred_default_tool(tools: &[ToolInfo]) -> String {
    for candidate in ["claude", "agy", "opencode", "codex", "gemini", "grok", "shell"] {
        if tools.iter().any(|t| t.id == candidate && t.installed) {
            return candidate.to_owned();
        }
    }
    "shell".to_owned()
}

/// POSIX single-quote escaping safe for `/bin/sh -c` command strings.
pub fn shell_quote(s: &str) -> String {
    if s.is_empty() {
        return "''".to_owned();
    }
    let mut out = String::with_capacity(s.len() + 2);
    out.push('\'');
    for ch in s.chars() {
        if ch == '\'' {
            out.push_str("'\\''");
        } else {
            out.push(ch);
        }
    }
    out.push('\'');
    out
}

pub struct LaunchPlan {
    pub shell_command: String,
    pub agent_session_id: Option<String>,
    pub deferred_prompt: Option<String>,
}

fn is_simple_flag_token(tok: &str) -> bool {
    tok.starts_with('-')
        && tok.len() > 1
        && tok
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}

fn push_extra_flags(cmd: &mut String, extra_flags: &[String]) {
    for tok in extra_flags {
        cmd.push(' ');
        if is_simple_flag_token(tok) {
            cmd.push_str(tok);
        } else {
            cmd.push_str(&shell_quote(tok));
        }
    }
}

/// Builds the launch shell command for a new session with structured `extra_flags`
/// inserted immediately after the binary name (before subcommands, `--`, and prompts).
/// Returns an empty `shell_command` for `shell` sessions so the PTY spawns `$SHELL` directly.
pub fn build_launch_plan_with_flags(
    tool_id: &str,
    prompt: Option<&str>,
    extra_flags: &[String],
) -> LaunchPlan {
    build_launch_plan_with_session_id_and_flags(tool_id, prompt, None, extra_flags)
}

/// Like [`build_launch_plan_with_flags`], optionally reusing a caller-supplied
/// deterministic `session_id_override` (used when reviving a Claude/Grok session
/// whose `--session-id` was never persisted to disk yet).
pub fn build_launch_plan_with_session_id_and_flags(
    tool_id: &str,
    prompt: Option<&str>,
    session_id_override: Option<&str>,
    extra_flags: &[String],
) -> LaunchPlan {
    let prompt_clean = prompt.map(str::trim).filter(|s| !s.is_empty());
    let Some(spec) = find_tool(tool_id) else {
        let mut cmd = shell_quote(tool_id.trim());
        push_extra_flags(&mut cmd, extra_flags);
        if let Some(p) = prompt_clean {
            cmd.push(' ');
            cmd.push_str(&shell_quote(p));
        }
        return LaunchPlan {
            shell_command: cmd,
            agent_session_id: None,
            deferred_prompt: None,
        };
    };

    if spec.is_shell {
        return LaunchPlan {
            shell_command: String::new(),
            agent_session_id: None,
            deferred_prompt: prompt_clean.map(str::to_owned),
        };
    }

    let mut base_parts = spec.command.split_whitespace();
    let bin = base_parts.next().unwrap_or(spec.binary);
    let mut cmd = bin.to_owned();
    push_extra_flags(&mut cmd, extra_flags);
    for arg in base_parts {
        cmd.push(' ');
        cmd.push_str(arg);
    }

    let mut session_id = None;
    if let Some(flag) = spec.session_id_flag {
        let id = session_id_override
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(generate_uuid_v4);
        cmd.push(' ');
        cmd.push_str(flag);
        cmd.push(' ');
        cmd.push_str(&shell_quote(&id));
        session_id = Some(id);
    }

    if let Some(p) = prompt_clean {
        if let Some(flag) = spec.prompt_flag {
            cmd.push(' ');
            cmd.push_str(flag);
            cmd.push(' ');
            cmd.push_str(&shell_quote(p));
        } else {
            if p.starts_with('-') {
                cmd.push_str(" --");
            }
            cmd.push(' ');
            cmd.push_str(&shell_quote(p));
        }
    }

    LaunchPlan {
        shell_command: cmd,
        agent_session_id: session_id,
        deferred_prompt: None,
    }
}

/// Builds the revive shell command with structured `extra_flags` inserted immediately
/// after the binary name (before subcommands such as `resume` or flags like `--resume`).
/// Returns an empty string for `shell` sessions so the PTY spawns `$SHELL` directly.
pub fn build_revive_command_with_flags(
    tool_id: &str,
    agent_session_id: Option<&str>,
    extra_flags: &[String],
) -> String {
    let Some(spec) = find_tool(tool_id) else {
        let mut cmd = shell_quote(tool_id.trim());
        push_extra_flags(&mut cmd, extra_flags);
        return cmd;
    };
    if spec.is_shell {
        return String::new();
    }
    let clean_id = agent_session_id.map(str::trim).filter(|s| !s.is_empty());
    let template = match (clean_id, spec.resume_by_id) {
        (Some(_), Some(tmpl)) => tmpl,
        _ => spec.revive_command,
    };

    let mut parts = template.split_whitespace();
    let bin = parts.next().unwrap_or(spec.binary);
    let mut cmd = bin.to_owned();
    push_extra_flags(&mut cmd, extra_flags);
    for tok in parts {
        cmd.push(' ');
        if tok == "{id}" {
            if let Some(id) = clean_id {
                cmd.push_str(&shell_quote(id));
            }
        } else if let Some(id) = clean_id {
            cmd.push_str(&tok.replace("{id}", &shell_quote(id)));
        } else {
            cmd.push_str(tok);
        }
    }
    cmd
}

#[cfg(test)]
mod tests {
    #[test]
    fn merge_paths_orders_dedups_and_skips_missing_fallbacks() {
        let tmp = std::env::temp_dir().join(format!("velterm-path-test-{}", std::process::id()));
        std::fs::create_dir_all(&tmp).unwrap();
        let merged = merge_paths(
            &[
                std::ffi::OsString::from("/a:/b::/a"),
                std::ffi::OsString::from("/usr/bin:/b"),
            ],
            &[tmp.clone(), std::path::PathBuf::from("/definitely/not/here"), "/a".into()],
        );
        let got: Vec<_> = std::env::split_paths(&merged).collect();
        let want: Vec<std::path::PathBuf> =
            vec!["/a".into(), "/b".into(), "/usr/bin".into(), tmp.clone()];
        assert_eq!(got, want);
        std::fs::remove_dir_all(&tmp).unwrap();
    }

    use super::*;

    #[test]
    fn shell_quote_handles_single_quotes() {
        assert_eq!(shell_quote("hello"), "'hello'");
        assert_eq!(shell_quote("it's fine"), "'it'\\''s fine'");
        assert_eq!(shell_quote(""), "''");
    }

    #[test]
    fn launch_and_revive_commands_match_cli_conventions() {
        let cl = build_launch_plan_with_flags("claude", Some("fix tests"), &[]);
        assert!(cl.shell_command.starts_with("claude --session-id "));
        assert!(cl.shell_command.ends_with("'fix tests'"));
        assert!(cl.agent_session_id.is_some());

        let dash_prompt = build_launch_plan_with_flags("claude", Some("- check logs"), &[]);
        assert!(dash_prompt.shell_command.ends_with(" -- '- check logs'"));

        let revive = build_revive_command_with_flags("claude", cl.agent_session_id.as_deref(), &[]);
        assert!(revive.starts_with("claude --resume '"));

        let agy = build_launch_plan_with_flags("antigravity", Some("build ui"), &[]);
        assert_eq!(agy.shell_command, "agy -i 'build ui'");
        assert_eq!(build_revive_command_with_flags("agy", None, &[]), "agy -c");

        let gm = build_launch_plan_with_flags("gemini", Some("audit code"), &[]);
        assert_eq!(gm.shell_command, "gemini -i 'audit code'");
        assert!(gm.agent_session_id.is_none());

        let sh = build_launch_plan_with_flags("shell", Some("echo hi"), &[]);
        assert!(sh.shell_command.is_empty());
        assert_eq!(sh.deferred_prompt.as_deref(), Some("echo hi"));
        assert!(build_revive_command_with_flags("shell", None, &[]).is_empty());
    }

    #[test]
    fn mcp_flags_placed_before_subcommands_dash_separator_and_prompts() {
        let claude_flags = vec!["--mcp-config".to_owned(), "/tmp/a b/mcp.json".to_owned()];
        let cl = build_launch_plan_with_flags(
            "claude",
            Some("- check foo || bar"),
            &claude_flags,
        );
        assert!(cl.shell_command.starts_with("claude --mcp-config '/tmp/a b/mcp.json' --session-id "));
        assert!(cl.shell_command.ends_with(" -- '- check foo || bar'"));
        assert_eq!(cl.shell_command.matches("--mcp-config").count(), 1);

        let cl_revive_id = build_revive_command_with_flags("claude", Some("sess-123"), &claude_flags);
        assert_eq!(
            cl_revive_id,
            "claude --mcp-config '/tmp/a b/mcp.json' --resume 'sess-123'"
        );
        assert!(!cl_revive_id.contains(" || "));

        let cl_revive_empty = build_revive_command_with_flags("claude", None, &claude_flags);
        assert_eq!(
            cl_revive_empty,
            "claude --mcp-config '/tmp/a b/mcp.json' --continue"
        );
        assert!(!cl_revive_empty.contains(" || "));

        let cl_override = build_launch_plan_with_session_id_and_flags(
            "claude",
            None,
            Some("11111111-2222-4333-8444-555555555555"),
            &claude_flags,
        );
        assert_eq!(
            cl_override.shell_command,
            "claude --mcp-config '/tmp/a b/mcp.json' --session-id '11111111-2222-4333-8444-555555555555'"
        );
        assert_eq!(
            cl_override.agent_session_id.as_deref(),
            Some("11111111-2222-4333-8444-555555555555")
        );

        let codex_flags = vec![
            "-c".to_owned(),
            "mcp_servers.velterm.command=\"/usr/local/bin/velterm\"".to_owned(),
        ];
        let cx_revive = build_revive_command_with_flags("codex", Some("cx-1"), &codex_flags);
        assert_eq!(
            cx_revive,
            "codex -c 'mcp_servers.velterm.command=\"/usr/local/bin/velterm\"' resume 'cx-1'"
        );
        let cx_prompt = build_launch_plan_with_flags("codex", Some("- fix bug"), &codex_flags);
        assert_eq!(
            cx_prompt.shell_command,
            "codex -c 'mcp_servers.velterm.command=\"/usr/local/bin/velterm\"' -- '- fix bug'"
        );
    }

    #[test]
    fn unknown_tool_id_is_shell_quoted() {
        let plan = build_launch_plan_with_flags("custom; rm -rf /", Some("hello"), &[]);
        assert_eq!(plan.shell_command, "'custom; rm -rf /' 'hello'");
        let revive = build_revive_command_with_flags("my tool's bin", None, &[]);
        assert_eq!(revive, "'my tool'\\''s bin'");
    }
}
