//! Per-turn token & cost pricing engine, SQLite usage dashboard aggregation models,
//! and multi-account quota-aware failover planning.

use crate::{AccountDescriptor, AuthState, DriverKind};
use serde::{Deserialize, Serialize};

/// Threshold (%) at which an account triggers a low-quota warning & failover offer.
pub const LOW_QUOTA_WARN_PCT: f32 = 85.0;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UsageRecord {
    pub thread_id: String,
    pub account_id: String,
    pub driver: DriverKind,
    pub model: String,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cached_tokens: u64,
    pub cost_usd: f64,
    pub created_at: i64,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ThreadUsageTotals {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cached_tokens: u64,
    pub cost_usd: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AccountUsageRow {
    pub account_id: String,
    pub driver: DriverKind,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cached_tokens: u64,
    pub cost_usd: f64,
    pub turns: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelUsageRow {
    pub model: String,
    pub driver: DriverKind,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cached_tokens: u64,
    pub cost_usd: f64,
    pub turns: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DailyUsageBucket {
    /// UTC day number (`unix_secs / 86_400`).
    pub day_index: i64,
    /// Compact display label (e.g. `12/30`).
    pub label: String,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cached_tokens: u64,
    pub cost_usd: f64,
    pub turns: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct UsageDashboardSummary {
    pub total_input_tokens: u64,
    pub total_output_tokens: u64,
    pub total_cached_tokens: u64,
    pub total_cost_usd: f64,
    pub estimated_cache_savings_usd: f64,
    pub turn_count: u64,
    pub by_account: Vec<AccountUsageRow>,
    pub by_model: Vec<ModelUsageRow>,
    pub daily_buckets: Vec<DailyUsageBucket>,
}

/// Returns `(input_usd_per_1m, output_usd_per_1m, cached_input_usd_per_1m)` for a driver & model.
pub fn model_pricing_per_million(driver: DriverKind, model: &str) -> (f64, f64, f64) {
    let m = model.trim().to_ascii_lowercase();
    if m.contains("opus") {
        return (15.0, 75.0, 1.50);
    }
    if m.contains("haiku") {
        return (0.80, 4.0, 0.08);
    }
    if m.contains("sonnet") || m.contains("claude") {
        return (3.0, 15.0, 0.30);
    }
    if m.contains("o3-mini") || m.contains("o4-mini") || m.contains("gpt-4o-mini") || m.contains("mini") {
        return (1.10, 4.40, 0.275);
    }
    if m.contains("codex") || m.contains("gpt-5") || m.contains("o3") {
        return (2.50, 10.0, 0.625);
    }
    if m.contains("flash") || m.contains("lite") {
        return (0.15, 0.60, 0.0375);
    }
    if m.contains("gemini") || m.contains("pro") {
        return (1.25, 10.0, 0.3125);
    }
    match driver {
        DriverKind::Claude => (3.0, 15.0, 0.30),
        DriverKind::Codex => (2.50, 10.0, 0.625),
        DriverKind::Acp => (1.25, 10.0, 0.3125),
        DriverKind::OpenCode => (2.0, 8.0, 0.50),
    }
}

/// Estimates turn cost in USD, applying cached-token input discounts.
pub fn estimate_cost_usd(
    driver: DriverKind,
    model: &str,
    input_tokens: u64,
    output_tokens: u64,
    cached_tokens: u64,
) -> f64 {
    let (in_rate, out_rate, cache_rate) = model_pricing_per_million(driver, model);
    let billable_in = input_tokens.saturating_sub(cached_tokens);
    (billable_in as f64 * in_rate
        + cached_tokens as f64 * cache_rate
        + output_tokens as f64 * out_rate)
        / 1_000_000.0
}

/// Estimates USD saved from prompt cache hits relative to uncached input pricing.
pub fn estimate_cache_savings_usd(driver: DriverKind, model: &str, cached_tokens: u64) -> f64 {
    if cached_tokens == 0 {
        return 0.0;
    }
    let (in_rate, _, cache_rate) = model_pricing_per_million(driver, model);
    let delta = (in_rate - cache_rate).max(0.0);
    (cached_tokens as f64 * delta) / 1_000_000.0
}

/// Highest quota utilization percentage across an account's reported windows (0..=100).
pub fn max_quota_used_pct(acct: &AccountDescriptor) -> Option<f32> {
    acct.quotas
        .iter()
        .map(|q| q.used_pct)
        .fold(None, |acc: Option<f32>, v| Some(acc.map_or(v, |a| a.max(v))))
}

/// Returns `true` when any reported quota window meets or exceeds `LOW_QUOTA_WARN_PCT`.
pub fn is_account_low_quota(acct: &AccountDescriptor) -> bool {
    max_quota_used_pct(acct).is_some_and(|pct| pct >= LOW_QUOTA_WARN_PCT)
}

/// Chooses the best failover account when the active account is low on quota or rate-limited.
///
/// Ranking priority (highest to lowest):
/// 1. Same `continuation_key` (zero-loss in-place swap, e.g. Codex Shadow Home)
/// 2. Same `driver` on same host
/// 3. Any ready account on same host
/// 4. Any ready account on another host
///
/// Within each tier, prefers the account with the lowest max quota utilization.
pub fn select_failover_account<'a>(
    current: &AccountDescriptor,
    all: &'a [AccountDescriptor],
) -> Option<&'a AccountDescriptor> {
    let mut candidates: Vec<(u8, u32, &'a AccountDescriptor)> = all
        .iter()
        .filter(|a| a.account_id != current.account_id)
        .filter(|a| matches!(a.auth_state, AuthState::Ready | AuthState::Checking))
        .filter(|a| max_quota_used_pct(a).unwrap_or(0.0) < 98.0)
        .map(|a| {
            let tier = if a.continuation_key == current.continuation_key && a.host_id == current.host_id
            {
                0
            } else if a.driver == current.driver && a.host_id == current.host_id {
                1
            } else if a.host_id == current.host_id {
                2
            } else {
                3
            };
            let used_basis = (max_quota_used_pct(a).unwrap_or(0.0) * 10.0).round() as u32;
            (tier, used_basis, a)
        })
        .collect();
    candidates.sort_by_key(|(tier, used, a)| (*tier, *used, a.account_id.as_str()));
    candidates.first().map(|(_, _, a)| *a)
}

/// Formats a UTC day index (`unix_secs / 86_400`) as `MM/DD` without external date crates.
pub fn format_day_label(day_index: i64) -> String {
    // Howard Hinnant's civil-from-days algorithm (exact Gregorian calendar, zero deps)
    let z = day_index + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    format!("{m:02}/{d:02}")
}

/// Formats token counts compactly (`842`, `14.2k`, `1.35M`).
pub fn format_tokens_compact(tokens: u64) -> String {
    if tokens >= 1_000_000 {
        format!("{:.2}M", tokens as f64 / 1_000_000.0)
    } else if tokens >= 10_000 {
        format!("{:.1}k", tokens as f64 / 1_000.0)
    } else if tokens >= 1_000 {
        format!("{:.2}k", tokens as f64 / 1_000.0)
    } else {
        tokens.to_string()
    }
}

/// Formats USD spend cleanly (`$0.00`, `$0.014`, `$1.42`, `$128.50`).
pub fn format_usd(usd: f64) -> String {
    if usd < 0.0005 {
        "$0.00".to_owned()
    } else if usd < 0.10 {
        format!("${usd:.3}")
    } else {
        format!("${usd:.2}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::QuotaWindow;

    #[test]
    fn estimates_claude_and_cached_token_costs_accurately() {
        let uncached = estimate_cost_usd(DriverKind::Claude, "claude-sonnet-4-5", 1_000_000, 100_000, 0);
        assert!((uncached - 4.50).abs() < 1e-6);

        let cached = estimate_cost_usd(DriverKind::Claude, "claude-sonnet-4-5", 1_000_000, 100_000, 900_000);
        // 100k * $3 + 900k * $0.30 + 100k * $15 = 0.30 + 0.27 + 1.50 = 2.07
        assert!((cached - 2.07).abs() < 1e-6);

        let saved = estimate_cache_savings_usd(DriverKind::Claude, "claude-sonnet-4-5", 900_000);
        assert!((saved - 2.43).abs() < 1e-6);
    }

    #[test]
    fn failover_prefers_same_continuation_key_then_lowest_quota() {
        let mk = |id: &str, drv: DriverKind, ck: &str, used: f32| AccountDescriptor {
            account_id: id.to_owned(),
            host_id: "local".to_owned(),
            driver: drv,
            binary: drv.as_str().to_owned(),
            display_name: id.to_owned(),
            accent_rgba: 0x4ade_80ff,
            continuation_key: ck.to_owned(),
            isolation_label: "test".to_owned(),
            auth_state: AuthState::Ready,
            identity_detail: None,
            config_dir_display: None,
            default_model: None,
            models: Vec::new(),
            quotas: vec![QuotaWindow {
                label: "5h".to_owned(),
                used_pct: used,
                resets_at: None,
            }],
        };

        let cur = mk("codex-a", DriverKind::Codex, "codex:shared", 92.0);
        let shadow = mk("codex-b", DriverKind::Codex, "codex:shared", 35.0);
        let claude = mk("claude-a", DriverKind::Claude, "claude:a", 5.0);
        let all = vec![cur.clone(), claude, shadow];

        assert!(is_account_low_quota(&cur));
        let picked = select_failover_account(&cur, &all);
        assert_eq!(picked.map(|a| a.account_id.as_str()), Some("codex-b"));
    }

    #[test]
    fn formats_utc_day_labels_and_compact_metrics() {
        // 2026-12-30 UTC = day 20817
        assert_eq!(format_day_label(20817), "12/30");
        assert_eq!(format_tokens_compact(950), "950");
        assert_eq!(format_tokens_compact(14_500), "14.5k");
        assert_eq!(format_tokens_compact(1_250_000), "1.25M");
        assert_eq!(format_usd(0.0), "$0.00");
        assert_eq!(format_usd(0.024), "$0.024");
        assert_eq!(format_usd(12.345), "$12.35");
    }
}
