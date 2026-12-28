// ---
// relationships:
//   implements: ../../docs/design/model-trust.md
// ---
//! What is kept of the sources of scores ([`crate::scores`]).

use anyhow::Result;
use sqlx::FromRow;

use super::Db;

/// The state of a source, without its copy.
#[derive(Debug, Clone, Default, PartialEq, FromRow)]
pub struct SourceRow {
    pub source: String,
    pub fetched_at: Option<i64>,
    pub attempted_at: Option<i64>,
    pub error: Option<String>,
    pub refused: bool,
    pub requests_left: Option<i64>,
    pub resets_at: Option<i64>,
    pub reason: Option<String>,
}

impl Db {
    pub async fn score_sources(&self) -> Result<Vec<(SourceRow, Option<String>)>> {
        let rows: Vec<SourceRow> = sqlx::query_as(
            "SELECT source, fetched_at, attempted_at, error, refused, requests_left, resets_at, reason FROM score_sources ORDER BY source",
        )
        .fetch_all(&self.pool)
        .await?;
        let mut out = Vec::with_capacity(rows.len());
        for row in rows {
            let body =
                sqlx::query_scalar("SELECT body FROM score_sources WHERE source = ?").bind(&row.source).fetch_one(&self.pool).await?;
            out.push((row, body));
        }
        Ok(out)
    }

    /// Everything but the copy and its age.
    pub async fn save_score_source(&self, r: &SourceRow) -> Result<()> {
        sqlx::query(
            "INSERT INTO score_sources (source, attempted_at, error, refused, requests_left, resets_at, reason) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
             ON CONFLICT(source) DO UPDATE SET attempted_at = excluded.attempted_at, error = excluded.error, refused = excluded.refused,
               requests_left = excluded.requests_left, resets_at = excluded.resets_at, reason = excluded.reason",
        )
        .bind(&r.source)
        .bind(r.attempted_at)
        .bind(&r.error)
        .bind(r.refused)
        .bind(r.requests_left)
        .bind(r.resets_at)
        .bind(&r.reason)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Replace a source's copy whole.
    pub async fn save_score_copy(&self, source: &str, body: &str, at: i64) -> Result<()> {
        sqlx::query(
            "INSERT INTO score_sources (source, body, fetched_at) VALUES (?1, ?2, ?3)
             ON CONFLICT(source) DO UPDATE SET body = excluded.body, fetched_at = excluded.fetched_at, error = NULL",
        )
        .bind(source)
        .bind(body)
        .bind(at)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Forget the copy of a source and its matches, and leave `r` of its state.
    pub async fn reset_score_source(&self, r: &SourceRow) -> Result<()> {
        let mut tx = self.pool.begin().await?;
        sqlx::query("DELETE FROM score_sources WHERE source = ?").bind(&r.source).execute(&mut *tx).await?;
        sqlx::query("DELETE FROM score_matches WHERE source = ?").bind(&r.source).execute(&mut *tx).await?;
        if r.requests_left.is_some() {
            sqlx::query("INSERT INTO score_sources (source, requests_left, resets_at) VALUES (?1, ?2, ?3)")
                .bind(&r.source)
                .bind(r.requests_left)
                .bind(r.resets_at)
                .execute(&mut *tx)
                .await?;
        }
        tx.commit().await?;
        Ok(())
    }

    /// `(source, provider, model, identity)` of every match found by name.
    pub async fn score_matches(&self) -> Result<Vec<(String, String, String, String)>> {
        Ok(sqlx::query_as("SELECT source, provider, model, identity FROM score_matches").fetch_all(&self.pool).await?)
    }

    pub async fn save_score_matches(&self, source: &str, matches: &[(String, String, String)]) -> Result<()> {
        let mut tx = self.pool.begin().await?;
        for (provider, model, identity) in matches {
            sqlx::query(
                "INSERT INTO score_matches (source, provider, model, identity) VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT(source, provider, model) DO UPDATE SET identity = excluded.identity",
            )
            .bind(source)
            .bind(provider)
            .bind(model)
            .bind(identity)
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        Ok(())
    }

    /// Note the models an account lists now. The first list of an account has
    /// nothing new in it.
    pub async fn note_account_models(&self, account: &str, models: &[String], at: i64) -> Result<()> {
        let mut tx = self.pool.begin().await?;
        let known: bool =
            sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM account_models WHERE account = ?)").bind(account).fetch_one(&mut *tx).await?;
        for model in models {
            sqlx::query("INSERT INTO account_models (account, model, first_listed) VALUES (?1, ?2, ?3) ON CONFLICT DO NOTHING")
                .bind(account)
                .bind(model)
                .bind(if known { at } else { 0 })
                .execute(&mut *tx)
                .await?;
        }
        tx.commit().await?;
        Ok(())
    }

    /// Forget the models of accounts that are not chosen any more, so that
    /// choosing one again starts afresh.
    pub async fn keep_account_models(&self, chosen: &[String]) -> Result<()> {
        sqlx::query("DELETE FROM account_models WHERE account NOT IN (SELECT value FROM json_each(?))")
            .bind(serde_json::to_string(chosen)?)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// The model that was listed last, and when.
    pub async fn newest_account_model(&self) -> Result<Option<(String, i64)>> {
        Ok(sqlx::query_as(
            "SELECT model, first_listed FROM account_models WHERE first_listed > 0 ORDER BY first_listed DESC, model LIMIT 1",
        )
        .fetch_optional(&self.pool)
        .await?)
    }
}
