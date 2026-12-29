//! Native live quota polling per isolated harness account (`agy usage --json`, etc.).
//! Zero hardcoded fallback percentages: if a driver doesn't expose a CLI usage probe, returns `None`.

use crate::accounts::IsolatedAccount;
use crate::{DriverKind, QuotaWindow};
use serde_json::Value;
use std::process::Stdio;
use std::time::Duration;
use tokio::process::Command;

/// Polls native rate-limit / quota buckets for `account` with a strict timeout.
pub async fn poll_account_quotas(account: &IsolatedAccount) -> Option<Vec<QuotaWindow>> {
    match account.descriptor.driver {
        DriverKind::Acp if account.descriptor.binary.ends_with("agy") => {
            poll_agy_usage(account).await
        }
        _ => None,
    }
}

async fn poll_agy_usage(account: &IsolatedAccount) -> Option<Vec<QuotaWindow>> {
    let mut cmd = Command::new(&account.descriptor.binary);
    cmd.args(["usage", "--json"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    account.apply_to_tokio_command(&mut cmd);

    let out = tokio::time::timeout(Duration::from_secs(6), cmd.output())
        .await
        .ok()?
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let val: Value = serde_json::from_slice(&out.stdout).ok()?;
    parse_quota_json(&val)
}

/// Parses real `agy usage --json` (`command.data.groups[].buckets[]`) and flat `windows`/`buckets`
/// JSON structures into normalized `QuotaWindow` rows.
pub fn parse_quota_json(val: &Value) -> Option<Vec<QuotaWindow>> {
    let mut windows = Vec::new();

    // 1. Real `agy usage --json` nested schema: command.data.groups[].buckets[]
    if let Some(groups) = val
        .pointer("/command/data/groups")
        .or_else(|| val.get("groups"))
        .and_then(Value::as_array)
    {
        for group in groups {
            let group_name = group
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("")
                .split_whitespace()
                .next()
                .unwrap_or("");
            if let Some(buckets) = group.get("buckets").and_then(Value::as_array) {
                for b in buckets {
                    if let Some(qw) = parse_bucket(b, group_name) {
                        windows.push(qw);
                    }
                }
            } else if let Some(qw) = parse_bucket(group, "") {
                windows.push(qw);
            }
        }
    }

    // 2. Flat `windows` or `buckets` array
    if windows.is_empty()
        && let Some(arr) = val
            .get("windows")
            .or_else(|| val.get("buckets"))
            .and_then(Value::as_array)
    {
        for item in arr {
            if let Some(qw) = parse_bucket(item, "") {
                windows.push(qw);
            }
        }
    }

    if windows.is_empty() {
        None
    } else {
        Some(windows)
    }
}

fn parse_bucket(item: &Value, group_prefix: &str) -> Option<QuotaWindow> {
    let win_raw = item
        .get("window")
        .or_else(|| item.get("label"))
        .or_else(|| item.get("name"))
        .and_then(Value::as_str)
        .unwrap_or("quota");
    let short_win = match win_raw {
        "weekly" => "7d",
        other => other,
    };
    let label = if group_prefix.is_empty() {
        short_win.to_owned()
    } else {
        format!("{group_prefix} {short_win}")
    };

    let used_pct = item
        .get("remaining_fraction")
        .and_then(Value::as_f64)
        .map(|rem| ((1.0 - rem) * 100.0).clamp(0.0, 100.0))
        .or_else(|| {
            item.get("usedPercent")
                .or_else(|| item.get("used_pct"))
                .or_else(|| item.get("percentUsed"))
                .and_then(Value::as_f64)
        })
        .or_else(|| {
            item.get("remainingPercent")
                .and_then(Value::as_f64)
                .map(|rem| (100.0 - rem).clamp(0.0, 100.0))
        })?;

    let resets_at = item
        .get("reset_time")
        .or_else(|| item.get("resetsAt"))
        .or_else(|| item.get("resets_at"))
        .and_then(Value::as_str)
        .map(str::to_owned);

    Some(QuotaWindow {
        label,
        used_pct: used_pct.clamp(0.0, 100.0) as f32,
        resets_at,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parses_real_agy_nested_usage_json() {
        let sample = json!({
            "status": "SUCCESS",
            "command": {
                "name": "usage",
                "data": {
                    "groups": [
                        {
                            "name": "Gemini Models",
                            "buckets": [
                                { "id": "gemini-weekly", "window": "weekly", "remaining_fraction": 0.98, "reset_time": "2027-01-04T17:29:16Z" },
                                { "id": "gemini-5h", "window": "5h", "remaining_fraction": 0.97, "reset_time": "2026-12-29T06:26:52Z" }
                            ]
                        },
                        {
                            "name": "Claude and GPT models",
                            "buckets": [
                                { "id": "3p-5h", "window": "5h", "remaining_fraction": 1.0 }
                            ]
                        }
                    ]
                }
            }
        });
        let qs = parse_quota_json(&sample).unwrap();
        assert_eq!(qs.len(), 3);
        assert_eq!(qs[0].label, "Gemini 7d");
        assert!((qs[0].used_pct - 2.0).abs() < 0.1);
        assert_eq!(qs[1].label, "Gemini 5h");
        assert!((qs[1].used_pct - 3.0).abs() < 0.1);
        assert_eq!(qs[2].label, "Claude 5h");
        assert!((qs[2].used_pct - 0.0).abs() < 0.01);
    }

    #[test]
    fn parses_flat_quota_windows_from_json() {
        let sample = json!({
            "windows": [
                { "label": "5h", "usedPercent": 41.5, "resetsAt": "2026-12-28T23:00:00Z" },
                { "label": "7d", "remainingPercent": 72.0 }
            ]
        });
        let qs = parse_quota_json(&sample).unwrap();
        assert_eq!(qs.len(), 2);
        assert_eq!(qs[0].label, "5h");
        assert!((qs[0].used_pct - 41.5).abs() < 0.01);
        assert_eq!(qs[1].label, "7d");
        assert!((qs[1].used_pct - 28.0).abs() < 0.01);
    }
}
