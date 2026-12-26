//! Completed usage intervals built from the request log and quota window history.

use anyhow::Result;
use serde::Serialize;
use sqlx::{FromRow, SqliteConnection};

use super::{AccountUsage, Db, UsageWindow, now};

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
            // A slow poll can arrive after a newer provider reading. It was never
            // visible to an older interval and cannot replace the newer reading.
            sqlx::query(
                "INSERT INTO usage_interval_windows (account, name, fetched_at, recorded_at, window)
                 SELECT a.id, json_extract(w.value, '$.name'), ?1, unixepoch(), w.value
                 FROM usage_interval_accounts a JOIN json_each(?2) w
                 WHERE a.account_id = ?3 AND a.removed_at IS NULL AND ?1 >= COALESCE((
                     SELECT fetched_at FROM usage_interval_windows WHERE account = a.id AND name = json_extract(w.value, '$.name')
                     ORDER BY recorded_at DESC, id DESC LIMIT 1
                 ), ?1)",
            )
            .bind(u.fetched_at)
            .bind(serde_json::to_string(&public)?)
            .bind(&u.account_id)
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
                     SELECT id, ROW_NUMBER() OVER (PARTITION BY account, name ORDER BY recorded_at DESC, id DESC) AS rank
                     FROM usage_interval_windows WHERE recorded_at < ?
                 ) WHERE rank > 1
             )",
        )
        .bind(starts_at)
        .execute(conn)
        .await?;
        Ok(())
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
                    COUNT(api_equivalent_cost) AS priced_requests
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
                 WHERE account = a.id AND name = n.name AND recorded_at < b.ends_at
                 ORDER BY recorded_at DESC, id DESC LIMIT 1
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
    use serde_json::json;
    use sqlx::sqlite::SqlitePoolOptions;

    use super::*;

    #[tokio::test]
    async fn upgrade_backfills_retained_requests_and_legacy_readings_then_prunes_whole_intervals() {
        let pool = SqlitePoolOptions::new().max_connections(1).connect("sqlite::memory:").await.unwrap();
        sqlx::migrate!("./migrations").run_to(6, &pool).await.unwrap();
        let daily_cutoff = (now() - 86_400).div_euclid(INTERVAL_SECS) * INTERVAL_SECS;
        let early = daily_cutoff - INTERVAL_SECS;
        let retained = daily_cutoff + 2 * INTERVAL_SECS;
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
             VALUES (?, 'codex', '/v1/responses', 200, 0, 12, 0.25), (?, 'codex', '/v1/responses', 200, 0, 6, NULL)",
        )
        .bind(early + 3)
        .bind(retained)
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
        let before_prune = serde_json::to_value(db.usage_intervals(retained, 1).await.unwrap()).unwrap();
        assert_eq!(db.prune(1).await.unwrap(), 1);
        let after_prune = serde_json::to_value(db.usage_intervals(retained, 1).await.unwrap()).unwrap();
        assert!(after_prune["available_from"].as_i64().unwrap() >= daily_cutoff);
        assert_eq!(after_prune["intervals"], before_prune["intervals"]);
        let old_cursor = serde_json::to_value(db.usage_intervals(early, 1).await.unwrap()).unwrap();
        assert_eq!(old_cursor["intervals"][0]["starts_at"], after_prune["available_from"]);
    }
}
