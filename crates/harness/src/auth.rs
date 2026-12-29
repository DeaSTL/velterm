//! Real per-account auth status inspection and isolated native CLI login/logout flows.
//!
//! Never trusts hardcoded defaults: probes real CLI auth status (`claude auth status`,
//! `agy login --status`, Codex `<shadow>/auth.json`, `opencode auth list`) inside each
//! account's isolated environment (`CLAUDE_CONFIG_DIR`, `CODEX_HOME`, `GEMINI_HOME`).

use crate::accounts::IsolatedAccount;
use crate::{AuthState, DriverKind};
use anyhow::{Context, Result, bail};
use serde_json::Value;
use std::process::Stdio;
use std::time::Duration;
use tokio::process::Command;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthProbeResult {
    pub state: AuthState,
    pub identity_detail: Option<String>,
}

/// Probes real live authentication status for `account` inside its isolated environment.
pub async fn probe_account_auth(account: &IsolatedAccount) -> AuthProbeResult {
    if !std::path::Path::new(&account.descriptor.binary).is_file()
        && crate::accounts::find_binary(&account.descriptor.binary).is_none()
    {
        return AuthProbeResult {
            state: AuthState::Unavailable,
            identity_detail: Some(format!("Binary `{}` not found", account.descriptor.binary)),
        };
    }

    match account.descriptor.driver {
        DriverKind::Claude => probe_claude_auth(account).await,
        DriverKind::Acp if account.descriptor.binary.ends_with("agy") => {
            probe_agy_auth(account).await
        }
        DriverKind::Acp => AuthProbeResult {
            state: AuthState::Ready,
            identity_detail: Some("ACP binary ready".to_owned()),
        },
        DriverKind::Codex => probe_codex_auth(account),
        DriverKind::OpenCode => probe_opencode_auth(account).await,
    }
}

async fn probe_claude_auth(account: &IsolatedAccount) -> AuthProbeResult {
    let mut cmd = Command::new(&account.descriptor.binary);
    cmd.args(["auth", "status"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    account.apply_to_tokio_command(&mut cmd);

    let Ok(Ok(out)) = tokio::time::timeout(Duration::from_secs(5), cmd.output()).await else {
        return AuthProbeResult {
            state: AuthState::Unavailable,
            identity_detail: Some("claude auth status timed out".to_owned()),
        };
    };

    let stdout = String::from_utf8_lossy(&out.stdout);
    parse_claude_auth_json(&stdout)
}

pub fn parse_claude_auth_json(raw: &str) -> AuthProbeResult {
    let Ok(val) = serde_json::from_str::<Value>(raw) else {
        return AuthProbeResult {
            state: AuthState::LoginRequired,
            identity_detail: Some("Not signed in".to_owned()),
        };
    };
    let logged_in = val
        .get("loggedIn")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if !logged_in {
        return AuthProbeResult {
            state: AuthState::LoginRequired,
            identity_detail: Some("Sign in required".to_owned()),
        };
    }

    let email = val.get("email").and_then(Value::as_str);
    let org = val.get("orgName").and_then(Value::as_str);
    let sub = val.get("subscriptionType").and_then(Value::as_str);
    let mut parts = Vec::new();
    if let Some(e) = email {
        parts.push(e.to_owned());
    }
    if let Some(o) = org
        && !o.is_empty()
    {
        parts.push(o.to_owned());
    }
    if let Some(s) = sub
        && !s.is_empty()
    {
        parts.push(format!("({s})"));
    }
    let detail = if parts.is_empty() {
        Some("Signed in".to_owned())
    } else {
        Some(parts.join(" · "))
    };
    AuthProbeResult {
        state: AuthState::Ready,
        identity_detail: detail,
    }
}

async fn probe_agy_auth(account: &IsolatedAccount) -> AuthProbeResult {
    let mut cmd = Command::new(&account.descriptor.binary);
    cmd.args(["login", "--status"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    account.apply_to_tokio_command(&mut cmd);

    let Ok(Ok(out)) = tokio::time::timeout(Duration::from_secs(5), cmd.output()).await else {
        return AuthProbeResult {
            state: AuthState::Unavailable,
            identity_detail: Some("agy login --status timed out".to_owned()),
        };
    };
    let combined = format!(
        "{} {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    parse_agy_login_status(out.status.success(), &combined)
}

pub fn parse_agy_login_status(exit_ok: bool, output: &str) -> AuthProbeResult {
    let trimmed = output.trim();
    if exit_ok {
        let cleaned = trimmed
            .strip_prefix("Signed in as ")
            .unwrap_or(trimmed)
            .trim_end_matches('.')
            .trim();
        AuthProbeResult {
            state: AuthState::Ready,
            identity_detail: Some(if cleaned.is_empty() {
                "Signed in".to_owned()
            } else {
                cleaned.to_owned()
            }),
        }
    } else {
        AuthProbeResult {
            state: AuthState::LoginRequired,
            identity_detail: Some("Sign in required".to_owned()),
        }
    }
}

fn probe_codex_auth(account: &IsolatedAccount) -> AuthProbeResult {
    let auth_path = account.config_dir.join("auth.json");
    let Ok(raw) = std::fs::read_to_string(&auth_path) else {
        return AuthProbeResult {
            state: AuthState::LoginRequired,
            identity_detail: Some("No shadow auth.json — sign in required".to_owned()),
        };
    };
    if let Ok(val) = serde_json::from_str::<Value>(&raw) {
        let has_tokens = val.get("tokens").is_some()
            || val.get("OPENAI_API_KEY").and_then(Value::as_str).is_some_and(|s| !s.is_empty())
            || val.get("access_token").and_then(Value::as_str).is_some_and(|s| !s.is_empty());
        if has_tokens {
            let email = val
                .pointer("/tokens/email")
                .or_else(|| val.get("email"))
                .and_then(Value::as_str)
                .map(str::to_owned);
            return AuthProbeResult {
                state: AuthState::Ready,
                identity_detail: email.or_else(|| Some("Shadow auth.json ready".to_owned())),
            };
        }
    }
    AuthProbeResult {
        state: AuthState::LoginRequired,
        identity_detail: Some("Invalid or empty auth.json".to_owned()),
    }
}

async fn probe_opencode_auth(account: &IsolatedAccount) -> AuthProbeResult {
    let mut cmd = Command::new(&account.descriptor.binary);
    cmd.args(["auth", "list"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    account.apply_to_tokio_command(&mut cmd);

    let Ok(Ok(out)) = tokio::time::timeout(Duration::from_secs(5), cmd.output()).await else {
        return AuthProbeResult {
            state: AuthState::Unavailable,
            identity_detail: Some("opencode auth list timed out".to_owned()),
        };
    };
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stored_count = stdout
        .lines()
        .filter(|l| l.contains("stored") || l.contains("environment"))
        .count();
    if out.status.success() && stored_count > 0 {
        AuthProbeResult {
            state: AuthState::Ready,
            identity_detail: Some(format!("{stored_count} provider(s) configured")),
        }
    } else {
        AuthProbeResult {
            state: AuthState::LoginRequired,
            identity_detail: Some("No OpenCode providers configured".to_owned()),
        }
    }
}

/// Launches the real native CLI sign-in flow inside `account`'s isolated environment
/// (e.g., `CLAUDE_CONFIG_DIR=<dir> claude auth login`, `GEMINI_HOME=<dir> agy login`,
/// `CODEX_HOME=<shadow> codex login`).
pub async fn login_account(account: &IsolatedAccount) -> Result<String> {
    std::fs::create_dir_all(&account.config_dir)
        .with_context(|| format!("create isolated dir {}", account.config_dir.display()))?;
    if let Some(ref shared) = account.shared_dir {
        crate::accounts::materialize_codex_shadow_home(shared, &account.config_dir)?;
    }

    let mut cmd = Command::new(&account.descriptor.binary);
    match account.descriptor.driver {
        DriverKind::Claude | DriverKind::OpenCode => {
            cmd.args(["auth", "login"]);
        }
        DriverKind::Acp | DriverKind::Codex => {
            cmd.args(["login"]);
        }
    }
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    account.apply_to_tokio_command(&mut cmd);

    let out = tokio::time::timeout(Duration::from_secs(180), cmd.output())
        .await
        .context("login flow timed out after 3 minutes")?
        .with_context(|| format!("spawn login for {}", account.descriptor.account_id))?;

    let msg = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    if out.status.success() {
        Ok(format!(
            "Signed in `{}` successfully",
            account.descriptor.display_name
        ))
    } else {
        let first_line = msg.lines().find(|l| !l.trim().is_empty()).unwrap_or("login failed");
        bail!("Login failed for `{}`: {first_line}", account.descriptor.display_name);
    }
}

/// Signs out `account` inside its isolated environment without touching any other account.
pub async fn logout_account(account: &IsolatedAccount) -> Result<String> {
    if account.descriptor.driver == DriverKind::Codex {
        let auth_file = account.config_dir.join("auth.json");
        if auth_file.exists() && !auth_file.symlink_metadata()?.file_type().is_symlink() {
            std::fs::remove_file(&auth_file)?;
        }
        return Ok(format!(
            "Cleared isolated Codex shadow auth for `{}`",
            account.descriptor.display_name
        ));
    }

    let mut cmd = Command::new(&account.descriptor.binary);
    match account.descriptor.driver {
        DriverKind::Claude | DriverKind::OpenCode => {
            cmd.args(["auth", "logout"]);
        }
        DriverKind::Acp => {
            cmd.args(["logout"]);
        }
        DriverKind::Codex => unreachable!(),
    }
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    account.apply_to_tokio_command(&mut cmd);

    let out = tokio::time::timeout(Duration::from_secs(15), cmd.output())
        .await
        .context("logout timed out")?
        .with_context(|| format!("spawn logout for {}", account.descriptor.account_id))?;

    if out.status.success() {
        Ok(format!("Signed out `{}`", account.descriptor.display_name))
    } else {
        let err = String::from_utf8_lossy(&out.stderr);
        bail!(
            "Logout failed for `{}`: {}",
            account.descriptor.display_name,
            err.trim()
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_real_claude_auth_status_json() {
        let sample = r#"{
            "loggedIn": true,
            "email": "alice@example.com",
            "orgName": "AcmeCorp",
            "subscriptionType": "team"
        }"#;
        let res = parse_claude_auth_json(sample);
        assert_eq!(res.state, AuthState::Ready);
        assert_eq!(
            res.identity_detail.as_deref(),
            Some("alice@example.com · AcmeCorp · (team)")
        );

        let logged_out = parse_claude_auth_json(r#"{"loggedIn": false}"#);
        assert_eq!(logged_out.state, AuthState::LoginRequired);
    }

    #[test]
    fn parses_real_agy_login_status_output() {
        let res = parse_agy_login_status(true, "Signed in as dev@gmail.com (Google OAuth).\n");
        assert_eq!(res.state, AuthState::Ready);
        assert_eq!(
            res.identity_detail.as_deref(),
            Some("dev@gmail.com (Google OAuth)")
        );

        let out = parse_agy_login_status(false, "Not signed in");
        assert_eq!(out.state, AuthState::LoginRequired);
    }
}
