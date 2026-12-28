//! Completed usage intervals built from the request log and quota window history.

use anyhow::Result;
use serde::Serialize;
use sqlx::{FromRow, SqliteConnection};

use super::{AccountUsage, Db, HeldReset, UsageWindow, now};

pub(crate) const INTERVAL_SECS: i64 = 300;
pub(crate) const MAX_INTERVALS: u16 = 288;

#[derive(Debug, Serialize)]
pub(crate) struct UsageIntervalPage {
    available_from: i64,
    next_since: i64,
    intervals: Vec<UsageInterval>,
}

#[derive(Debug, Serialize)]
struct UsageInterval {
    starts_at: i64,
    ends_at: i64,
    usage: Vec<IntervalUsage>,
    accounts: Vec<IntervalAccount>,
}

#[derive(Debug, FromRow, Serialize)]
struct IntervalUsage {
    #[serde(skip)]
    starts_at: i64,
    client_id: Option<String>,
    session_key: Option<String>,
    provider: String,
    account_id: Option<String>,
    model: Option<String>,
    requests: i64,
    input_tokens: i64,
    output_tokens: i64,
    cached_tokens: i64,
    cache_write_tokens: Option<i64>,
    api_equivalent_cost: Option<f64>,
    priced_requests: i64,
    unpriced_requests: i64,
}

#[derive(Debug, Serialize)]
struct IntervalAccount {
    account_id: String,
    provider: String,
    /// Null means no window was observed for this account by the end of the interval.
    windows: Option<Vec<IntervalWindow>>,
}

#[derive(Debug, Serialize)]
struct IntervalWindow {
    #[serde(flatten)]
    window: UsageWindow,
    fetched_at: i64,
}

/// The latest readings of an account.
#[derive(Debug, Serialize)]
pub(crate) struct AccountReadings {
    #[serde(flatten)]
    account: IntervalAccount,
    /// Null means the provider reports none, or the last read of them failed.
    held_resets: Option<Vec<HeldReset>>,
}

#[derive(FromRow)]
struct ReadingRow {
    account_id: String,
    provider: String,
    window: Option<String>,
    fetched_at: Option<i64>,
    held_resets: Option<String>,
}

#[derive(FromRow)]
struct WindowRow {
    ends_at: i64,
    account_id: String,
    provider: String,
    window: Option<String>,
    fetched_at: Option<i64>,
}

impl Db {
    pub(crate) async fn log_usage_windows(conn: &mut SqliteConnection, u: &AccountUsage, observed: &[UsageWindow]) -> Result<()> {
        let public: Vec<_> = observed.iter().filter(|w| w.is_public()).collect();
        if !public.is_empty() {
            // Coalesce the open interval inside the write transaction. A slow
            // poll cannot replace a newer observation, even across intervals.
            sqlx::query(
                "INSERT INTO usage_interval_windows (account, name, fetched_at, starts_at, window)
                 SELECT a.id, json_extract(w.value, '$.name'), ?1, unixepoch() / ?4 * ?4, w.value
                 FROM usage_interval_accounts a JOIN json_each(?2) w
                 WHERE a.account_id = ?3 AND a.removed_at IS NULL AND ?1 >= COALESCE((
                     SELECT fetched_at FROM usage_interval_windows WHERE account = a.id AND name = json_extract(w.value, '$.name')
                     ORDER BY starts_at DESC LIMIT 1
                 ), ?1)
                 ON CONFLICT (account, name, starts_at) DO UPDATE SET
                     fetched_at = excluded.fetched_at, window = excluded.window",
            )
            .bind(u.fetched_at)
            .bind(serde_json::to_string(&public)?)
            .bind(&u.account_id)
            .bind(INTERVAL_SECS)
            .execute(conn)
            .await?;
        }
        Ok(())
    }

    pub(crate) async fn prune_usage_intervals(conn: &mut SqliteConnection, cutoff: i64) -> Result<()> {
        let starts_at = cutoff + (-cutoff).rem_euclid(INTERVAL_SECS);
        sqlx::query("UPDATE usage_interval_retention SET starts_at = MAX(starts_at, ?)").bind(starts_at).execute(&mut *conn).await?;
        sqlx::query("DELETE FROM usage_interval_accounts WHERE removed_at <= ?").bind(starts_at).execute(&mut *conn).await?;
        // Keep the most recent reading before the cutoff for each remaining window.
        sqlx::query(
            "DELETE FROM usage_interval_windows WHERE id IN (
                 SELECT id FROM (
                     SELECT id, ROW_NUMBER() OVER (PARTITION BY account, name ORDER BY starts_at DESC) AS rank
                     FROM usage_interval_windows WHERE starts_at < ?
                 ) WHERE rank > 1
             )",
        )
        .bind(starts_at)
        .execute(conn)
        .await?;
        Ok(())
    }

    /// The latest reading of every account's windows, and its held resets.
    pub(crate) async fn account_readings(&self) -> Result<Vec<AccountReadings>> {
        let rows: Vec<ReadingRow> = sqlx::query_as(
            "SELECT a.account_id, a.provider, w.window, w.fetched_at, json_extract(u.raw, '$.held_resets') AS held_resets
             FROM usage_interval_accounts a
             LEFT JOIN usage_interval_window_names n ON n.account = a.id
             LEFT JOIN usage_interval_windows w ON w.id = (
                 SELECT id FROM usage_interval_windows WHERE account = a.id AND name = n.name ORDER BY starts_at DESC LIMIT 1
             )
             LEFT JOIN account_usage u ON u.account_id = a.account_id
             WHERE a.removed_at IS NULL ORDER BY a.account_id, n.name",
        )
        .fetch_all(&self.pool)
        .await?;
        let mut accounts: Vec<AccountReadings> = Vec::new();
        for row in rows {
            if accounts.last().is_none_or(|a| a.account.account_id != row.account_id) {
                // A reset that has expired since the last poll is gone.
                let mut held_resets: Option<Vec<HeldReset>> = row.held_resets.as_deref().map(serde_json::from_str).transpose()?;
                held_resets.iter_mut().for_each(|resets| resets.retain(|r| r.expires_at.is_none_or(|at| at > now())));
                let account = IntervalAccount { account_id: row.account_id, provider: row.provider, windows: None };
                accounts.push(AccountReadings { account, held_resets });
            }
            if let (Some(window), Some(fetched_at)) = (row.window, row.fetched_at) {
                let reading = IntervalWindow { window: serde_json::from_str(&window)?, fetched_at };
                accounts.last_mut().expect("account added above").account.windows.get_or_insert_default().push(reading);
            }
        }
        Ok(accounts)
    }

    /// A page of UTC-aligned five-minute intervals from an inclusive Unix timestamp.
    pub(crate) async fn usage_intervals(&self, since: i64, limit: u16) -> Result<UsageIntervalPage> {
        // Wait for any writer already timestamping rows before deciding what has closed.
        // Writers that run after this snapshot take their timestamps inside SQLite.
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let at = now();
        let available_from: i64 = sqlx::query_scalar("SELECT starts_at FROM usage_interval_retention").fetch_one(&mut *tx).await?;
        let from = since.max(available_from);
        let closed_through = at - at.rem_euclid(INTERVAL_SECS);
        let through = closed_through.min(from.saturating_add(i64::from(limit) * INTERVAL_SECS));
        if from >= through {
            tx.commit().await?;
            return Ok(UsageIntervalPage { available_from, next_since: from, intervals: Vec::new() });
        }
        let usage: Vec<IntervalUsage> = sqlx::query_as(
            "SELECT ts / ?1 * ?1 AS starts_at, client_id, session_key, provider, account_id, model,
                    COUNT(*) AS requests, COALESCE(SUM(input_tokens), 0) AS input_tokens,
                    COALESCE(SUM(output_tokens), 0) AS output_tokens, COALESCE(SUM(cached_tokens), 0) AS cached_tokens,
                    SUM(cache_write_tokens) AS cache_write_tokens, SUM(api_equivalent_cost ORDER BY id) AS api_equivalent_cost,
                    COUNT(api_equivalent_cost) AS priced_requests,
                    COUNT(*) FILTER (WHERE status >= 200 AND status < 300 AND api_equivalent_cost IS NULL
                        AND COALESCE(input_tokens, output_tokens, cached_tokens, cache_write_tokens) IS NOT NULL) AS unpriced_requests
             FROM request_log WHERE ts >= ?2 AND ts < ?3
             GROUP BY starts_at, client_id, session_key, provider, account_id, model
             ORDER BY starts_at, client_id, session_key, provider, account_id, model",
        )
        .bind(INTERVAL_SECS)
        .bind(from)
        .bind(through)
        .fetch_all(&mut *tx)
        .await?;
        let windows: Vec<WindowRow> = sqlx::query_as(
            "WITH RECURSIVE boundaries(ends_at) AS (
                 SELECT ?1 + ?2 UNION ALL SELECT ends_at + ?2 FROM boundaries WHERE ends_at < ?3
             )
             SELECT b.ends_at, a.account_id, a.provider, w.window, w.fetched_at
             FROM boundaries b JOIN usage_interval_accounts a
                 ON a.created_at < b.ends_at AND (a.removed_at IS NULL OR a.removed_at >= b.ends_at)
             LEFT JOIN usage_interval_window_names n ON n.account = a.id AND n.first_seen < b.ends_at
             LEFT JOIN usage_interval_windows w ON w.id = (
                 SELECT id FROM usage_interval_windows
                 WHERE account = a.id AND name = n.name AND starts_at < b.ends_at
                 ORDER BY starts_at DESC LIMIT 1
             )
             ORDER BY b.ends_at, a.account_id, n.name",
        )
        .bind(from)
        .bind(INTERVAL_SECS)
        .bind(through)
        .fetch_all(&mut *tx)
        .await?;
        tx.commit().await?;

        let mut usage = usage.into_iter().peekable();
        let mut windows = windows.into_iter().peekable();
        let mut intervals = Vec::new();
        for starts_at in (from..through).step_by(INTERVAL_SECS as usize) {
            let ends_at = starts_at + INTERVAL_SECS;
            let mut interval = UsageInterval { starts_at, ends_at, usage: Vec::new(), accounts: Vec::new() };
            while let Some(row) = usage.next_if(|u| u.starts_at == starts_at) {
                interval.usage.push(row);
            }
            while let Some(row) = windows.next_if(|w| w.ends_at == ends_at) {
                if interval.accounts.last().is_none_or(|a| a.account_id != row.account_id) {
                    interval.accounts.push(IntervalAccount { account_id: row.account_id, provider: row.provider, windows: None });
                }
                if let (Some(window), Some(fetched_at)) = (row.window, row.fetched_at) {
                    let reading = IntervalWindow { window: serde_json::from_str(&window)?, fetched_at };
                    interval.accounts.last_mut().expect("account added above").windows.get_or_insert_with(Vec::new).push(reading);
                }
            }
            intervals.push(interval);
        }
        Ok(UsageIntervalPage { available_from, next_since: through, intervals })
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use serde_json::json;
    use sqlx::sqlite::SqlitePoolOptions;

    use super::*;
    use crate::db::{RequestRecord, tests::account};

    #[tokio::test]
    async fn usage_intervals_waits_for_a_writer_that_already_timestamped_a_row() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(&dir.path().join("state.db")).await.unwrap();
        let starts_at = now().div_euclid(INTERVAL_SECS) * INTERVAL_SECS - INTERVAL_SECS;
        let mut writer = db.pool.begin_with("BEGIN IMMEDIATE").await.unwrap();
        sqlx::query("UPDATE usage_interval_retention SET starts_at = ?").bind(starts_at).execute(&mut *writer).await.unwrap();
        sqlx::query("INSERT INTO request_log (ts, provider, endpoint, status, latency_ms) VALUES (?, 'codex', '/v1/responses', 200, 0)")
            .bind(starts_at + 1)
            .execute(&mut *writer)
            .await
            .unwrap();

        // Poll the report on a separate pooled connection while the row is uncommitted.
        let report = db.usage_intervals(starts_at, 1);
        tokio::pin!(report);
        assert!(tokio::time::timeout(Duration::from_millis(200), &mut report).await.is_err(), "the report must wait for the writer");
        writer.commit().await.unwrap();
        let first = serde_json::to_value(report.await.unwrap()).unwrap();
        assert_eq!(first["intervals"][0]["usage"][0]["requests"], 1);
        assert_eq!(serde_json::to_value(db.usage_intervals(starts_at, 1).await.unwrap()).unwrap(), first);
    }

    #[tokio::test]
    async fn usage_intervals_request_timestamp_is_taken_after_the_write_lock() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(&dir.path().join("state.db")).await.unwrap();
        let writer = db.pool.begin_with("BEGIN IMMEDIATE").await.unwrap();
        let request = RequestRecord { provider: "codex".into(), endpoint: "/v1/responses".into(), status: 200, ..Default::default() };
        let insert = db.log_request(&request);
        tokio::pin!(insert);
        assert!(tokio::time::timeout(Duration::from_millis(100), &mut insert).await.is_err());
        // Crossing a second is enough to expose a timestamp bound before a wait.
        let blocked_at = now();
        tokio::time::timeout(Duration::from_secs(3), async {
            while now() <= blocked_at {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        writer.commit().await.unwrap();
        insert.await.unwrap();
        let recorded_at: i64 = sqlx::query_scalar("SELECT ts FROM request_log").fetch_one(&db.pool).await.unwrap();
        assert!(recorded_at > blocked_at);
    }

    #[tokio::test]
    async fn usage_intervals_count_unpriced_usage_separately_from_failures() {
        let db = Db::in_memory().await.unwrap();
        let starts_at = now().div_euclid(INTERVAL_SECS) * INTERVAL_SECS - INTERVAL_SECS;
        sqlx::query("UPDATE usage_interval_retention SET starts_at = ?").bind(starts_at).execute(&db.pool).await.unwrap();
        sqlx::query(
            "INSERT INTO request_log (ts, model, provider, endpoint, status, latency_ms, input_tokens, api_equivalent_cost)
             VALUES (?1, 'known', 'codex', '/v1/responses', 200, 0, 5, 0),
                    (?1, 'known', 'codex', '/v1/responses', 429, 0, NULL, NULL),
                    (?1, 'unknown', 'codex', '/v1/responses', 200, 0, 5, NULL),
                    (?1, 'unknown', 'codex', '/v1/responses', 502, 0, 3, NULL),
                    (?1, 'no-usage', 'codex', '/v1/responses', 200, 0, NULL, NULL)",
        )
        .bind(starts_at + 1)
        .execute(&db.pool)
        .await
        .unwrap();
        let page = db.usage_intervals(starts_at, 1).await.unwrap();
        let totals: Vec<_> = page.intervals[0]
            .usage
            .iter()
            .map(|row| (row.model.as_deref().unwrap(), row.requests, row.priced_requests, row.unpriced_requests, row.api_equivalent_cost))
            .collect();
        assert_eq!(totals, [("known", 2, 1, 0, Some(0.0)), ("no-usage", 1, 0, 0, None), ("unknown", 2, 0, 1, None)]);
    }

    #[tokio::test]
    async fn usage_intervals_keeps_at_most_one_reading_per_window_per_interval() {
        let db = Db::in_memory().await.unwrap();
        db.upsert_account(&account("example", "codex")).await.unwrap();
        let fetched_at = now() - INTERVAL_SECS;
        let observe = |offset: i64, percent: f64| AccountUsage {
            account_id: "example".into(),
            fetched_at: fetched_at + offset,
            windows: vec![UsageWindow { name: "weekly".into(), used_percent: percent, resets_at: None, window_secs: None }],
            raw: None,
        };
        let before = now().div_euclid(INTERVAL_SECS) * INTERVAL_SECS;
        for offset in 0..24 {
            db.put_usage(&observe(offset, offset as f64)).await.unwrap();
        }
        db.put_usage(&observe(4, 99.0)).await.unwrap();
        let after = now().div_euclid(INTERVAL_SECS) * INTERVAL_SECS;
        let rows: Vec<(i64, i64, String)> =
            sqlx::query_as("SELECT starts_at, fetched_at, window FROM usage_interval_windows ORDER BY starts_at")
                .fetch_all(&db.pool)
                .await
                .unwrap();
        assert!(rows.iter().all(|row| row.0 % INTERVAL_SECS == 0));
        assert!(rows.first().unwrap().0 >= before);
        assert!(rows.len() <= ((after - before) / INTERVAL_SECS + 1) as usize);
        let (_, latest_at, latest) = rows.last().unwrap();
        assert_eq!(*latest_at, fetched_at + 23);
        assert_eq!(serde_json::from_str::<UsageWindow>(latest).unwrap().used_percent, 23.0);
    }

    #[tokio::test]
    async fn usage_intervals_upgrade_backfills_legacy_readings_and_prunes_whole_intervals() {
        let pool = SqlitePoolOptions::new().max_connections(1).connect("sqlite::memory:").await.unwrap();
        sqlx::migrate!("./migrations").run_to(6, &pool).await.unwrap();
        let daily_cutoff = (now() - 86_400).div_euclid(INTERVAL_SECS) * INTERVAL_SECS;
        let early = daily_cutoff - INTERVAL_SECS;
        let cutoff = daily_cutoff + 150;
        let retained = daily_cutoff + INTERVAL_SECS;
        sqlx::query("INSERT INTO accounts (id, provider, created_at) VALUES ('test', 'codex', ?)")
            .bind(early)
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO account_usage (account_id, fetched_at, windows, raw) VALUES ('test', ?, ?, '{}')")
            .bind(early + 1)
            .bind(
                json!([
                    {"name": "weekly", "used_percent": 30.0, "window_secs": 604800, "resets_at": retained + 3600},
                    {"name": "iguana_necktie", "used_percent": 50.0}
                ])
                .to_string(),
            )
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO request_log (ts, provider, endpoint, status, latency_ms, input_tokens, api_equivalent_cost)
             VALUES (?, 'codex', '/v1/responses', 200, 0, 12, 0.25), (?, 'codex', '/v1/responses', 200, 0, 6, NULL),
                    (?, 'codex', '/v1/responses', 200, 0, 9, NULL), (?, 'codex', '/v1/responses', 200, 0, 3, NULL)",
        )
        .bind(early + 3)
        .bind(retained)
        .bind(cutoff - 1)
        .bind(cutoff + 1)
        .execute(&pool)
        .await
        .unwrap();

        let db = Db::from_pool(pool).await.unwrap();
        let backfill = serde_json::to_value(db.usage_intervals(0, 1).await.unwrap()).unwrap();
        assert_eq!(backfill["available_from"], early);
        assert_eq!(backfill["intervals"][0]["usage"][0]["input_tokens"], 12);
        assert_eq!(backfill["intervals"][0]["usage"][0]["api_equivalent_cost"], 0.25);
        assert_eq!(backfill["intervals"][0]["usage"][0]["cache_write_tokens"], serde_json::Value::Null);
        assert_eq!(
            backfill["intervals"][0]["accounts"][0]["windows"],
            json!([
                {"name": "weekly", "used_percent": 30.0, "window_secs": 604800, "resets_at": retained + 3600, "fetched_at": early + 1}
            ])
        );
        // Two more readings straddle the cutoff. The first retained interval
        // needs the nearer predecessor, even though the account is now removed.
        sqlx::query(
            "INSERT INTO usage_interval_windows (account, name, fetched_at, starts_at, window)
             SELECT id, 'weekly', ?1, ?2, ?3 FROM usage_interval_accounts
             UNION ALL SELECT id, 'weekly', ?4, ?5, ?6 FROM usage_interval_accounts",
        )
        .bind(cutoff - 1)
        .bind(daily_cutoff)
        .bind(json!({"name":"weekly", "used_percent":31.0}).to_string())
        .bind(retained + INTERVAL_SECS + 1)
        .bind(retained + INTERVAL_SECS)
        .bind(json!({"name":"weekly", "used_percent":32.0}).to_string())
        .execute(&db.pool)
        .await
        .unwrap();
        sqlx::query("UPDATE usage_interval_accounts SET removed_at = ?")
            .bind(retained + 2 * INTERVAL_SECS)
            .execute(&db.pool)
            .await
            .unwrap();
        let before_prune = serde_json::to_value(db.usage_intervals(daily_cutoff, 3).await.unwrap()).unwrap();
        assert_eq!(before_prune["intervals"][0]["usage"][0]["requests"], 2);
        assert_eq!(before_prune["intervals"][1]["accounts"][0]["windows"][0]["fetched_at"], cutoff - 1);
        assert_eq!(before_prune["intervals"][2]["accounts"][0]["windows"][0]["used_percent"], 32.0);

        assert_eq!(db.prune_at(cutoff).await.unwrap(), 2);
        let after_prune = serde_json::to_value(db.usage_intervals(early, 3).await.unwrap()).unwrap();
        assert_eq!(after_prune["available_from"], retained);
        assert_eq!(&after_prune["intervals"].as_array().unwrap()[..2], &before_prune["intervals"].as_array().unwrap()[1..]);
        let remaining_in_partial: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM request_log WHERE ts >= ? AND ts < ?")
            .bind(daily_cutoff)
            .bind(retained)
            .fetch_one(&db.pool)
            .await
            .unwrap();
        assert_eq!(remaining_in_partial, 1);
    }
}
