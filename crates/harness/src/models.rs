//! Live per-account model catalog discovery across all native harnesses.
//!
//! - Agy ACP: parses real `agy models` tab-separated `<id>\t<label>` output.
//! - OpenCode: parses real `opencode models` `<provider>/<model>` output.
//! - Codex: reads `<config_dir>/models_cache*.json` if present, with curated fallback.
//! - Claude Code: standard Anthropic aliases (`opus`, `sonnet`, `haiku`) + latest full IDs.

use crate::accounts::IsolatedAccount;
use crate::{DriverKind, ModelOption};
use serde_json::Value;
use std::process::Stdio;
use std::time::Duration;
use tokio::process::Command;

/// Discovers live selectable models for `account` inside its isolated environment.
pub async fn discover_account_models(account: &IsolatedAccount) -> Vec<ModelOption> {
    match account.descriptor.driver {
        DriverKind::Acp if account.descriptor.binary.ends_with("agy") => {
            probe_agy_models(account).await
        }
        DriverKind::Acp => Vec::new(),
        DriverKind::OpenCode => probe_opencode_models(account).await,
        DriverKind::Claude => claude_model_catalog(),
        DriverKind::Codex => probe_codex_models(account),
    }
}

pub fn claude_model_catalog() -> Vec<ModelOption> {
    vec![
        ModelOption {
            id: "opus".to_owned(),
            label: "Claude Opus (Latest)".to_owned(),
        },
        ModelOption {
            id: "sonnet".to_owned(),
            label: "Claude Sonnet (Latest)".to_owned(),
        },
        ModelOption {
            id: "haiku".to_owned(),
            label: "Claude Haiku (Latest)".to_owned(),
        },
        ModelOption {
            id: "claude-opus-4-6".to_owned(),
            label: "Claude Opus 4.6".to_owned(),
        },
        ModelOption {
            id: "claude-sonnet-4-6".to_owned(),
            label: "Claude Sonnet 4.6".to_owned(),
        },
    ]
}

async fn probe_agy_models(account: &IsolatedAccount) -> Vec<ModelOption> {
    let mut cmd = Command::new(&account.descriptor.binary);
    cmd.arg("models")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    account.apply_to_tokio_command(&mut cmd);

    let Ok(Ok(out)) = tokio::time::timeout(Duration::from_secs(6), cmd.output()).await else {
        return Vec::new();
    };
    if !out.status.success() {
        return Vec::new();
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    parse_agy_models_output(&stdout)
}

pub fn parse_agy_models_output(raw: &str) -> Vec<ModelOption> {
    let mut out = Vec::new();
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with("Fetching") {
            continue;
        }
        if let Some((id, label)) = trimmed.split_once('\t') {
            let id = id.trim();
            let label = label.trim();
            if !id.is_empty() {
                out.push(ModelOption {
                    id: id.to_owned(),
                    label: if label.is_empty() {
                        id.to_owned()
                    } else {
                        label.to_owned()
                    },
                });
            }
        }
    }
    out
}

async fn probe_opencode_models(account: &IsolatedAccount) -> Vec<ModelOption> {
    let mut cmd = Command::new(&account.descriptor.binary);
    cmd.arg("models")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    account.apply_to_tokio_command(&mut cmd);

    let Ok(Ok(out)) = tokio::time::timeout(Duration::from_secs(6), cmd.output()).await else {
        return Vec::new();
    };
    if !out.status.success() {
        return Vec::new();
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    parse_opencode_models_output(&stdout)
}

pub fn parse_opencode_models_output(raw: &str) -> Vec<ModelOption> {
    let mut out = Vec::new();
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || !trimmed.contains('/') {
            continue;
        }
        let label = trimmed
            .split_once('/')
            .map(|(prov, m)| format!("{m} ({prov})"))
            .unwrap_or_else(|| trimmed.to_owned());
        out.push(ModelOption {
            id: trimmed.to_owned(),
            label,
        });
    }
    out
}

fn probe_codex_models(account: &IsolatedAccount) -> Vec<ModelOption> {
    if let Ok(entries) = std::fs::read_dir(&account.config_dir) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            let s = name.to_string_lossy();
            if s.starts_with("models_cache")
                && s.ends_with(".json")
                && let Ok(raw) = std::fs::read_to_string(entry.path())
                && let Ok(val) = serde_json::from_str::<Value>(&raw)
            {
                let parsed = parse_codex_models_cache(&val);
                if !parsed.is_empty() {
                    return parsed;
                }
            }
        }
    }
    vec![
        ModelOption {
            id: "gpt-5.4".to_owned(),
            label: "GPT-5.4".to_owned(),
        },
        ModelOption {
            id: "gpt-5.3-codex".to_owned(),
            label: "GPT-5.3 Codex".to_owned(),
        },
        ModelOption {
            id: "o3".to_owned(),
            label: "o3".to_owned(),
        },
    ]
}

pub fn parse_codex_models_cache(val: &Value) -> Vec<ModelOption> {
    let mut out = Vec::new();
    let arr = val
        .get("models")
        .or_else(|| val.get("data"))
        .and_then(Value::as_array);
    if let Some(items) = arr {
        for item in items.iter().take(24) {
            if let Some(id) = item
                .get("slug")
                .or_else(|| item.get("id"))
                .and_then(Value::as_str)
            {
                let label = item
                    .get("display_name")
                    .or_else(|| item.get("name"))
                    .and_then(Value::as_str)
                    .unwrap_or(id);
                out.push(ModelOption {
                    id: id.to_owned(),
                    label: label.to_owned(),
                });
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_real_agy_models_tsv() {
        let sample = "Fetching available models...\ngemini-4-neon-high\tGemini Neon (High)\nclaude-opus-5-5-high\tClaude Opus 5.5 (High)\n";
        let ms = parse_agy_models_output(sample);
        assert_eq!(ms.len(), 2);
        assert_eq!(ms[0].id, "gemini-4-neon-high");
        assert_eq!(ms[0].label, "Gemini Neon (High)");
        assert_eq!(ms[1].id, "claude-opus-5-5-high");
    }

    #[test]
    fn parses_real_opencode_models_list() {
        let sample = "claude-agent/claude-opus-4-6\ngoogle/gemini-4-neon\n";
        let ms = parse_opencode_models_output(sample);
        assert_eq!(ms.len(), 2);
        assert_eq!(ms[0].id, "claude-agent/claude-opus-4-6");
        assert_eq!(ms[0].label, "claude-opus-4-6 (claude-agent)");
    }
}
