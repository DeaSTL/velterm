//! Durable SQLite WAL event & projection store for Velterm v2.
//!
//! Tracks a per-DB `event_log_id` paired with monotonic `seq` numbers (T3 Code cursor safety)
//! so restored backups or fresh databases cleanly trigger snapshot refresh on remote clients.

use crate::checkpoints::CheckpointRecord;
use crate::usage::{
    AccountUsageRow, DailyUsageBucket, ModelUsageRow, ThreadUsageTotals, UsageDashboardSummary,
    UsageRecord, estimate_cache_savings_usd, format_day_label,
};
use crate::{DriverKind, NormalizedEvent};
use anyhow::{Context, Result};
use rusqlite::{Connection, params};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::Path;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StoredThread {
    pub thread_id: String,
    pub host_id: String,
    pub account_id: String,
    pub driver: DriverKind,
    pub title: String,
    pub cwd: String,
    pub branch: String,
    pub native_session_id: Option<String>,
    pub updated_at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StoredEvent {
    pub seq: i64,
    pub thread_id: String,
    pub event: NormalizedEvent,
    pub created_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueuedPrompt {
    pub id: i64,
    pub thread_id: String,
    pub prompt: String,
    pub created_at: i64,
}

pub struct VeltermStore {
    conn: Connection,
    event_log_id: String,
}

impl VeltermStore {
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("create store directory {}", parent.display()))?;
        }
        let conn = Connection::open(path)
            .with_context(|| format!("open sqlite store {}", path.display()))?;
        Self::init(conn)
    }

    pub fn open_in_memory() -> Result<Self> {
        let conn = Connection::open_in_memory().context("open in-memory sqlite store")?;
        Self::init(conn)
    }

    fn init(conn: Connection) -> Result<Self> {
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA synchronous = NORMAL;
             PRAGMA foreign_keys = ON;
             PRAGMA busy_timeout = 5000;
             PRAGMA auto_vacuum = INCREMENTAL;

             CREATE TABLE IF NOT EXISTS meta (
                 key   TEXT PRIMARY KEY,
                 value TEXT NOT NULL
             );

             CREATE TABLE IF NOT EXISTS threads (
                 thread_id         TEXT PRIMARY KEY,
                 host_id           TEXT NOT NULL,
                 account_id        TEXT NOT NULL,
                 driver            TEXT NOT NULL,
                 title             TEXT NOT NULL,
                 cwd               TEXT NOT NULL,
                 branch            TEXT NOT NULL,
                 native_session_id TEXT,
                 updated_at        INTEGER NOT NULL
             );

             CREATE TABLE IF NOT EXISTS events (
                 seq        INTEGER PRIMARY KEY AUTOINCREMENT,
                 thread_id  TEXT NOT NULL,
                 payload    TEXT NOT NULL,
                 created_at INTEGER NOT NULL
             );
             CREATE INDEX IF NOT EXISTS idx_events_thread_seq ON events(thread_id, seq);

             CREATE TABLE IF NOT EXISTS checkpoints (
                 thread_id     TEXT NOT NULL,
                 turn_number   INTEGER NOT NULL,
                 ref_name      TEXT NOT NULL,
                 tree_oid      TEXT NOT NULL,
                 files_changed INTEGER NOT NULL,
                 additions     INTEGER NOT NULL,
                 deletions     INTEGER NOT NULL,
                 PRIMARY KEY (thread_id, turn_number)
             );

             CREATE TABLE IF NOT EXISTS prompt_queue (
                 id         INTEGER PRIMARY KEY AUTOINCREMENT,
                 thread_id  TEXT NOT NULL,
                 prompt     TEXT NOT NULL,
                 created_at INTEGER NOT NULL
             );

             CREATE TABLE IF NOT EXISTS usage_ledger (
                 id            INTEGER PRIMARY KEY AUTOINCREMENT,
                 thread_id     TEXT NOT NULL,
                 account_id    TEXT NOT NULL,
                 driver        TEXT NOT NULL,
                 model         TEXT NOT NULL,
                 input_tokens  INTEGER NOT NULL,
                 output_tokens INTEGER NOT NULL,
                 cached_tokens INTEGER NOT NULL,
                 cost_usd      REAL NOT NULL,
                 created_at    INTEGER NOT NULL
             );
             CREATE INDEX IF NOT EXISTS idx_usage_created ON usage_ledger(created_at);
             CREATE INDEX IF NOT EXISTS idx_usage_account ON usage_ledger(account_id);",
        )
        .context("initialize sqlite WAL schema")?;

        let existing: Option<String> = conn
            .query_row(
                "SELECT value FROM meta WHERE key = 'event_log_id'",
                [],
                |r| r.get(0),
            )
            .ok();
        let event_log_id = match existing {
            Some(id) => id,
            None => {
                let fresh = format!("velterm-log:{}", crate::next_id("run"));
                conn.execute(
                    "INSERT INTO meta(key, value) VALUES ('event_log_id', ?1)",
                    params![fresh],
                )?;
                fresh
            }
        };

        Ok(Self { conn, event_log_id })
    }

    pub fn event_log_id(&self) -> &str {
        &self.event_log_id
    }

    pub fn upsert_thread(&self, thread: &StoredThread) -> Result<()> {
        let driver = serde_json::to_string(&thread.driver)?;
        self.conn.execute(
            "INSERT INTO threads(thread_id, host_id, account_id, driver, title, cwd, branch, native_session_id, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
             ON CONFLICT(thread_id) DO UPDATE SET
               account_id = excluded.account_id,
               driver = excluded.driver,
               title = excluded.title,
               branch = excluded.branch,
               native_session_id = COALESCE(excluded.native_session_id, threads.native_session_id),
               updated_at = excluded.updated_at",
            params![
                thread.thread_id,
                thread.host_id,
                thread.account_id,
                driver,
                thread.title,
                thread.cwd,
                thread.branch,
                thread.native_session_id,
                thread.updated_at,
            ],
        )?;
        Ok(())
    }

    pub fn delete_thread(&self, thread_id: &str) -> Result<()> {
        self.conn
            .execute("DELETE FROM events WHERE thread_id = ?1", params![thread_id])?;
        self.conn.execute(
            "DELETE FROM checkpoints WHERE thread_id = ?1",
            params![thread_id],
        )?;
        self.conn.execute(
            "DELETE FROM prompt_queue WHERE thread_id = ?1",
            params![thread_id],
        )?;
        self.conn.execute(
            "DELETE FROM threads WHERE thread_id = ?1",
            params![thread_id],
        )?;
        Ok(())
    }

    pub fn rename_thread(&self, thread_id: &str, title: &str) -> Result<()> {
        let now = velterm_core::model::now_secs() as i64;
        self.conn.execute(
            "UPDATE threads SET title = ?1, updated_at = ?2 WHERE thread_id = ?3",
            params![title, now, thread_id],
        )?;
        Ok(())
    }

    pub fn list_threads(&self) -> Result<Vec<StoredThread>> {
        let mut stmt = self.conn.prepare(
            "SELECT thread_id, host_id, account_id, driver, title, cwd, branch, native_session_id, updated_at
             FROM threads ORDER BY updated_at DESC",
        )?;
        let rows = stmt.query_map([], |row| {
            let driver_raw: String = row.get(3)?;
            let driver = serde_json::from_str(&driver_raw).unwrap_or(DriverKind::Claude);
            Ok(StoredThread {
                thread_id: row.get(0)?,
                host_id: row.get(1)?,
                account_id: row.get(2)?,
                driver,
                title: row.get(4)?,
                cwd: row.get(5)?,
                branch: row.get(6)?,
                native_session_id: row.get(7)?,
                updated_at: row.get(8)?,
            })
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    pub fn append_event(&self, thread_id: &str, event: &NormalizedEvent, now: i64) -> Result<i64> {
        let payload = serde_json::to_string(event)?;
        self.conn.execute(
            "INSERT INTO events(thread_id, payload, created_at) VALUES (?1, ?2, ?3)",
            params![thread_id, payload, now],
        )?;
        Ok(self.conn.last_insert_rowid())
    }

    pub fn replay_events(&self, thread_id: &str, after_seq: i64) -> Result<Vec<StoredEvent>> {
        let mut stmt = self.conn.prepare(
            "SELECT seq, thread_id, payload, created_at FROM events
             WHERE thread_id = ?1 AND seq > ?2 ORDER BY seq ASC",
        )?;
        let rows = stmt.query_map(params![thread_id, after_seq], |row| {
            let raw: String = row.get(2)?;
            Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?, raw, row.get::<_, i64>(3)?))
        })?;
        let mut out = Vec::new();
        for r in rows {
            let (seq, tid, raw, created_at) = r?;
            if let Ok(event) = serde_json::from_str::<NormalizedEvent>(&raw) {
                out.push(StoredEvent {
                    seq,
                    thread_id: tid,
                    event,
                    created_at,
                });
            }
        }
        Ok(out)
    }

    pub fn save_checkpoint(&self, cp: &CheckpointRecord) -> Result<()> {
        self.conn.execute(
            "INSERT OR REPLACE INTO checkpoints(thread_id, turn_number, ref_name, tree_oid, files_changed, additions, deletions)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                cp.thread_id,
                cp.turn_number,
                cp.ref_name,
                cp.tree_oid,
                cp.files_changed as i64,
                cp.additions as i64,
                cp.deletions as i64,
            ],
        )?;
        Ok(())
    }

    pub fn list_checkpoints(&self, thread_id: &str) -> Result<Vec<CheckpointRecord>> {
        let mut stmt = self.conn.prepare(
            "SELECT thread_id, turn_number, ref_name, tree_oid, files_changed, additions, deletions
             FROM checkpoints WHERE thread_id = ?1 ORDER BY turn_number ASC",
        )?;
        let rows = stmt.query_map(params![thread_id], |row| {
            Ok(CheckpointRecord {
                thread_id: row.get(0)?,
                turn_number: row.get(1)?,
                ref_name: row.get(2)?,
                tree_oid: row.get(3)?,
                files_changed: row.get::<_, i64>(4)?.max(0) as usize,
                additions: row.get::<_, i64>(5)?.max(0) as usize,
                deletions: row.get::<_, i64>(6)?.max(0) as usize,
            })
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    pub fn enqueue_prompt(&self, thread_id: &str, prompt: &str, now: i64) -> Result<QueuedPrompt> {
        self.conn.execute(
            "INSERT INTO prompt_queue(thread_id, prompt, created_at) VALUES (?1, ?2, ?3)",
            params![thread_id, prompt, now],
        )?;
        let id = self.conn.last_insert_rowid();
        Ok(QueuedPrompt {
            id,
            thread_id: thread_id.to_owned(),
            prompt: prompt.to_owned(),
            created_at: now,
        })
    }

    pub fn list_queued_prompts(&self, thread_id: &str) -> Result<Vec<QueuedPrompt>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, thread_id, prompt, created_at FROM prompt_queue
             WHERE thread_id = ?1 ORDER BY id ASC",
        )?;
        let rows = stmt.query_map(params![thread_id], |row| {
            Ok(QueuedPrompt {
                id: row.get(0)?,
                thread_id: row.get(1)?,
                prompt: row.get(2)?,
                created_at: row.get(3)?,
            })
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    pub fn pop_next_prompt(&self, thread_id: &str) -> Result<Option<QueuedPrompt>> {
        let next: Option<QueuedPrompt> = self
            .conn
            .query_row(
                "SELECT id, thread_id, prompt, created_at FROM prompt_queue
                 WHERE thread_id = ?1 ORDER BY id ASC LIMIT 1",
                params![thread_id],
                |row| {
                    Ok(QueuedPrompt {
                        id: row.get(0)?,
                        thread_id: row.get(1)?,
                        prompt: row.get(2)?,
                        created_at: row.get(3)?,
                    })
                },
            )
            .ok();
        if let Some(ref item) = next {
            self.conn
                .execute("DELETE FROM prompt_queue WHERE id = ?1", params![item.id])?;
        }
        Ok(next)
    }

    pub fn delete_queued_prompt(&self, id: i64) -> Result<()> {
        self.conn
            .execute("DELETE FROM prompt_queue WHERE id = ?1", params![id])?;
        Ok(())
    }

    pub fn clear_prompt_queue(&self, thread_id: &str) -> Result<()> {
        self.conn.execute(
            "DELETE FROM prompt_queue WHERE thread_id = ?1",
            params![thread_id],
        )?;
        Ok(())
    }

    pub fn record_usage(&self, rec: &UsageRecord) -> Result<i64> {
        let driver = serde_json::to_string(&rec.driver)?;
        self.conn.execute(
            "INSERT INTO usage_ledger(thread_id, account_id, driver, model, input_tokens, output_tokens, cached_tokens, cost_usd, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![
                rec.thread_id,
                rec.account_id,
                driver,
                rec.model,
                rec.input_tokens as i64,
                rec.output_tokens as i64,
                rec.cached_tokens as i64,
                rec.cost_usd,
                rec.created_at,
            ],
        )?;
        Ok(self.conn.last_insert_rowid())
    }

    pub fn thread_usage_totals(&self, thread_id: &str) -> Result<ThreadUsageTotals> {
        let row = self.conn.query_row(
            "SELECT COALESCE(SUM(input_tokens), 0),
                    COALESCE(SUM(output_tokens), 0),
                    COALESCE(SUM(cached_tokens), 0),
                    COALESCE(SUM(cost_usd), 0.0)
             FROM usage_ledger WHERE thread_id = ?1",
            params![thread_id],
            |r| {
                Ok(ThreadUsageTotals {
                    input_tokens: r.get::<_, i64>(0)?.max(0) as u64,
                    output_tokens: r.get::<_, i64>(1)?.max(0) as u64,
                    cached_tokens: r.get::<_, i64>(2)?.max(0) as u64,
                    cost_usd: r.get::<_, f64>(3)?.max(0.0),
                })
            },
        )?;
        Ok(row)
    }

    /// Aggregates durable cost & token usage across all accounts, models, and the last `days` calendar days.
    pub fn query_usage_dashboard(
        &self,
        days: u32,
        now_secs: i64,
    ) -> Result<UsageDashboardSummary> {
        let days = days.clamp(1, 90);
        let today_idx = now_secs / 86_400;
        let first_day_idx = today_idx - (days as i64 - 1);

        let mut summary = UsageDashboardSummary::default();
        let mut by_acct: HashMap<String, AccountUsageRow> = HashMap::new();
        let mut by_model: HashMap<(String, DriverKind), ModelUsageRow> = HashMap::new();
        let mut daily: Vec<DailyUsageBucket> = (0..days as i64)
            .map(|off| {
                let d = first_day_idx + off;
                DailyUsageBucket {
                    day_index: d,
                    label: format_day_label(d),
                    input_tokens: 0,
                    output_tokens: 0,
                    cached_tokens: 0,
                    cost_usd: 0.0,
                    turns: 0,
                }
            })
            .collect();

        let mut stmt = self.conn.prepare(
            "SELECT account_id, driver, model, input_tokens, output_tokens, cached_tokens, cost_usd, created_at
             FROM usage_ledger ORDER BY created_at ASC",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, i64>(3)?.max(0) as u64,
                r.get::<_, i64>(4)?.max(0) as u64,
                r.get::<_, i64>(5)?.max(0) as u64,
                r.get::<_, f64>(6)?.max(0.0),
                r.get::<_, i64>(7)?,
            ))
        })?;

        for row in rows {
            let (acct_id, drv_raw, model, inp, out, cached, cost, ts) = row?;
            let driver = serde_json::from_str(&drv_raw).unwrap_or(DriverKind::Claude);
            summary.total_input_tokens += inp;
            summary.total_output_tokens += out;
            summary.total_cached_tokens += cached;
            summary.total_cost_usd += cost;
            summary.estimated_cache_savings_usd +=
                estimate_cache_savings_usd(driver, &model, cached);
            summary.turn_count += 1;

            let a = by_acct.entry(acct_id.clone()).or_insert_with(|| AccountUsageRow {
                account_id: acct_id,
                driver,
                input_tokens: 0,
                output_tokens: 0,
                cached_tokens: 0,
                cost_usd: 0.0,
                turns: 0,
            });
            a.input_tokens += inp;
            a.output_tokens += out;
            a.cached_tokens += cached;
            a.cost_usd += cost;
            a.turns += 1;

            let model_key = if model.trim().is_empty() {
                format!("{} (default)", driver.display_name())
            } else {
                model
            };
            let m = by_model
                .entry((model_key.clone(), driver))
                .or_insert_with(|| ModelUsageRow {
                    model: model_key,
                    driver,
                    input_tokens: 0,
                    output_tokens: 0,
                    cached_tokens: 0,
                    cost_usd: 0.0,
                    turns: 0,
                });
            m.input_tokens += inp;
            m.output_tokens += out;
            m.cached_tokens += cached;
            m.cost_usd += cost;
            m.turns += 1;

            let d_idx = ts / 86_400;
            if d_idx >= first_day_idx && d_idx <= today_idx {
                let slot = (d_idx - first_day_idx) as usize;
                if let Some(b) = daily.get_mut(slot) {
                    b.input_tokens += inp;
                    b.output_tokens += out;
                    b.cached_tokens += cached;
                    b.cost_usd += cost;
                    b.turns += 1;
                }
            }
        }

        let mut acct_vec: Vec<AccountUsageRow> = by_acct.into_values().collect();
        acct_vec.sort_by(|a, b| {
            b.cost_usd
                .total_cmp(&a.cost_usd)
                .then_with(|| (b.input_tokens + b.output_tokens).cmp(&(a.input_tokens + a.output_tokens)))
        });
        let mut model_vec: Vec<ModelUsageRow> = by_model.into_values().collect();
        model_vec.sort_by(|a, b| {
            b.cost_usd
                .total_cmp(&a.cost_usd)
                .then_with(|| (b.input_tokens + b.output_tokens).cmp(&(a.input_tokens + a.output_tokens)))
        });

        summary.by_account = acct_vec;
        summary.by_model = model_vec;
        summary.daily_buckets = daily;
        Ok(summary)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::TurnOutcome;

    #[test]
    fn sqlite_wal_store_roundtrips_threads_events_and_checkpoints() {
        let store = VeltermStore::open_in_memory().unwrap();
        assert!(store.event_log_id().starts_with("velterm-log:"));

        store
            .upsert_thread(&StoredThread {
                thread_id: "thr-1".to_owned(),
                host_id: "local".to_owned(),
                account_id: "claude-personal".to_owned(),
                driver: DriverKind::Claude,
                title: "Test thread".to_owned(),
                cwd: "/tmp".to_owned(),
                branch: "main".to_owned(),
                native_session_id: Some("sess-1".to_owned()),
                updated_at: 100,
            })
            .unwrap();

        let seq1 = store
            .append_event(
                "thr-1",
                &NormalizedEvent::TextDelta {
                    turn_id: "t1".to_owned(),
                    item_id: "i1".to_owned(),
                    chunk: "hello ".to_owned(),
                },
                101,
            )
            .unwrap();
        let seq2 = store
            .append_event(
                "thr-1",
                &NormalizedEvent::TurnCompleted {
                    turn_id: "t1".to_owned(),
                    outcome: TurnOutcome::Completed,
                    error: None,
                },
                102,
            )
            .unwrap();
        assert!(seq2 > seq1);

        let replayed = store.replay_events("thr-1", seq1).unwrap();
        assert_eq!(replayed.len(), 1);
        assert_eq!(replayed[0].seq, seq2);

        store
            .save_checkpoint(&CheckpointRecord {
                thread_id: "thr-1".to_owned(),
                turn_number: 1,
                ref_name: "refs/velterm/checkpoints/thr-1/t1".to_owned(),
                tree_oid: "abc123".to_owned(),
                files_changed: 2,
                additions: 14,
                deletions: 3,
            })
            .unwrap();
        assert_eq!(store.list_checkpoints("thr-1").unwrap().len(), 1);

        store.rename_thread("thr-1", "Renamed Title").unwrap();
        assert_eq!(store.list_threads().unwrap()[0].title, "Renamed Title");

        let q1 = store.enqueue_prompt("thr-1", "follow up 1", 200).unwrap();
        let q2 = store.enqueue_prompt("thr-1", "follow up 2", 201).unwrap();
        assert_eq!(store.list_queued_prompts("thr-1").unwrap().len(), 2);
        let popped = store.pop_next_prompt("thr-1").unwrap().unwrap();
        assert_eq!(popped.id, q1.id);
        assert_eq!(popped.prompt, "follow up 1");
        store.delete_queued_prompt(q2.id).unwrap();
        assert!(store.list_queued_prompts("thr-1").unwrap().is_empty());

        let day_now = 20817 * 86_400 + 3600;
        store
            .record_usage(&UsageRecord {
                thread_id: "thr-1".to_owned(),
                account_id: "claude-personal".to_owned(),
                driver: DriverKind::Claude,
                model: "claude-sonnet-4-5".to_owned(),
                input_tokens: 100_000,
                output_tokens: 20_000,
                cached_tokens: 50_000,
                cost_usd: 0.465,
                created_at: day_now,
            })
            .unwrap();
        store
            .record_usage(&UsageRecord {
                thread_id: "thr-1".to_owned(),
                account_id: "codex-work".to_owned(),
                driver: DriverKind::Codex,
                model: "gpt-5-codex".to_owned(),
                input_tokens: 40_000,
                output_tokens: 10_000,
                cached_tokens: 0,
                cost_usd: 0.20,
                created_at: day_now - 86_400,
            })
            .unwrap();
        let totals = store.thread_usage_totals("thr-1").unwrap();
        assert_eq!(totals.input_tokens, 140_000);
        assert_eq!(totals.output_tokens, 30_000);
        assert!((totals.cost_usd - 0.665).abs() < 1e-6);

        let dash = store.query_usage_dashboard(14, day_now).unwrap();
        assert_eq!(dash.turn_count, 2);
        assert_eq!(dash.by_account.len(), 2);
        assert_eq!(dash.by_account[0].account_id, "claude-personal");
        assert_eq!(dash.by_model.len(), 2);
        assert_eq!(dash.daily_buckets.len(), 14);
        assert_eq!(dash.daily_buckets[13].turns, 1);
        assert_eq!(dash.daily_buckets[12].turns, 1);

        store.delete_thread("thr-1").unwrap();
        assert!(store.list_threads().unwrap().is_empty());
        assert!(store.replay_events("thr-1", 0).unwrap().is_empty());
    }
}
