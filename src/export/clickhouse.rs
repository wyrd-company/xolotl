//! The direct ClickHouse destination: rows are inserted in batches through
//! the HTTP interface. A batch ClickHouse refuses waits in the spool and is
//! retried, with the same deduplication token, until ClickHouse stores it.
// ---
// relationships:
//   implements: ../../docs/design/export.md
// ---

use std::time::Duration;

use anyhow::{Context, Result};
use bytes::Bytes;

use sha2::{Digest, Sha256};

use super::{Exchange, Queue, Ready, Sink, count};
use crate::config::ClickHouseConfig;

const SINK: &str = "clickhouse";
/// A batch is inserted once it holds this many bytes, whatever `batch_rows` is.
const MAX_BATCH_BYTES: usize = 32 * 1024 * 1024;
/// Wait before the first retry of a batch; it doubles up to `RETRY_MAX`.
const RETRY_MIN: Duration = Duration::from_secs(1);
const RETRY_MAX: Duration = Duration::from_secs(30);

/// Start inserting into ClickHouse. `user` and `password` come from the
/// vault; the vault's user wins over the configured one.
pub fn start(cfg: ClickHouseConfig, user: Option<String>, password: Option<String>) -> Result<Sink> {
    let mut builder = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(60))
        .redirect(reqwest::redirect::Policy::none());
    if let Some(ca) = &cfg.ca_cert {
        let pem = std::fs::read(ca).with_context(|| format!("reading ClickHouse CA {}", ca.display()))?;
        for cert in reqwest::Certificate::from_pem_bundle(&pem).context("parsing ClickHouse CA bundle")? {
            builder = builder.add_root_certificate(cert);
        }
    }
    let http = builder.build()?;
    let client = Client { http, url: cfg.url.clone(), user: user.or_else(|| cfg.user.clone()), password };
    tracing::info!(url = %cfg.url, database = %cfg.database, table = %cfg.table, bodies = cfg.bodies, "ClickHouse export enabled");
    let worker = Worker { client, table_ready: !cfg.create_table, columns_ready: false, cfg: cfg.clone() };
    Ok(Sink::new(SINK, cfg.bodies, |q| worker.run(q)))
}

/// The ClickHouse HTTP interface.
#[derive(Clone)]
pub(super) struct Client {
    pub(super) http: reqwest::Client,
    pub(super) url: String,
    pub(super) user: Option<String>,
    pub(super) password: Option<String>,
}

impl Client {
    /// Run `query` with `data` as its input. A query without input is sent as
    /// the body: ClickHouse refuses a POST without a `Content-Length`, which
    /// an empty body doesn't get.
    pub(super) async fn query(&self, query: &str, data: Bytes, settings: &[(&str, &str)]) -> Result<()> {
        let mut url = url::Url::parse(&self.url)?;
        let body = if data.is_empty() {
            Bytes::copy_from_slice(query.as_bytes())
        } else {
            url.query_pairs_mut().append_pair("query", query);
            data
        };
        // `wait_end_of_query`: the status says how the query ended, not how it began.
        url.query_pairs_mut()
            .append_pair("input_format_skip_unknown_fields", "1")
            .append_pair("date_time_input_format", "best_effort")
            .append_pair("wait_end_of_query", "1")
            .extend_pairs(settings);
        let mut req = self.http.post(url);
        if let Some(u) = &self.user {
            req = req.header("X-ClickHouse-User", u);
        }
        if let Some(p) = &self.password {
            req = req.header("X-ClickHouse-Key", p);
        }
        let resp = req.body(body).send().await.context("sending to ClickHouse")?;
        let status = resp.status();
        let failed = resp.headers().contains_key("x-clickhouse-exception-code");
        let text = resp.text().await.context("reading ClickHouse's answer")?;
        if !status.is_success() || failed || text.contains("DB::Exception") {
            anyhow::bail!("ClickHouse returned {status}: {}", text.trim().chars().take(500).collect::<String>());
        }
        Ok(())
    }

    /// Run a `SELECT` and return its output.
    pub(super) async fn select(&self, query: &str) -> Result<String> {
        let mut req = self.http.post(&self.url);
        if let Some(u) = &self.user {
            req = req.header("X-ClickHouse-User", u);
        }
        if let Some(p) = &self.password {
            req = req.header("X-ClickHouse-Key", p);
        }
        let resp = req.body(query.to_string()).send().await.context("sending to ClickHouse")?;
        let status = resp.status();
        let text = resp.text().await.context("reading ClickHouse's answer")?;
        anyhow::ensure!(status.is_success(), "ClickHouse returned {status}: {}", text.trim().chars().take(500).collect::<String>());
        Ok(text)
    }
}

/// The table xolotl creates when `create_table` is on.
pub fn create_table_sql(cfg: &ClickHouseConfig) -> String {
    let ttl = if cfg.ttl_days > 0 { format!("\nTTL toDateTime(started_at) + INTERVAL {} DAY", cfg.ttl_days) } else { String::new() };
    format!(
        "CREATE TABLE IF NOT EXISTS {db}.{table} (
    id UUID,
    started_at DateTime64(3, 'UTC'),
    finished_at DateTime64(3, 'UTC'),
    trace_id String,
    client_id LowCardinality(String),
    session_key String,
    session_source LowCardinality(String),
    provider LowCardinality(String),
    account_id LowCardinality(String),
    account_kind LowCardinality(String),
    model LowCardinality(String),
    upstream_model LowCardinality(String),
    client_endpoint LowCardinality(String),
    endpoint LowCardinality(String),
    status UInt16,
    latency_ms UInt64,
    streamed Bool,
    input_tokens Nullable(Int64),
    output_tokens Nullable(Int64),
    cached_tokens Nullable(Int64),
    cache_write_tokens Nullable(Int64),
    context_tokens Nullable(Int64),
    context_window Nullable(Int64),
    cost Nullable(Float64),
    tool_calls Array(LowCardinality(String)),
    stop_reason LowCardinality(String),
    error String,
    request String CODEC(ZSTD(3)),
    request_encoding LowCardinality(String),
    response String CODEC(ZSTD(3)),
    response_encoding LowCardinality(String),
    output String CODEC(ZSTD(3)),
    output_text String CODEC(ZSTD(3))
)
ENGINE = ReplacingMergeTree
PARTITION BY toYYYYMM(started_at)
ORDER BY (client_id, session_key, started_at, id){ttl}
SETTINGS non_replicated_deduplication_window = 1000",
        db = cfg.database,
        table = cfg.table,
    )
}

/// Marks the engine line in the answer of the column check.
const ENGINE: &str = "engine:";

/// Whether a table with this `engine_full` drops an insert repeated with the
/// same `insert_deduplication_token`: a replicated table always does, any
/// other only with `non_replicated_deduplication_window`.
pub(super) fn dedupes(engine: &str) -> bool {
    if engine.starts_with("Replicated") || engine.starts_with("Shared") {
        return true;
    }
    engine.split("non_replicated_deduplication_window").nth(1).is_some_and(|rest| {
        let n: String = rest.trim_start_matches([' ', '=']).chars().take_while(char::is_ascii_digit).collect();
        n.parse::<u64>().is_ok_and(|n| n > 0)
    })
}

struct Worker {
    cfg: ClickHouseConfig,
    client: Client,
    table_ready: bool,
    columns_ready: bool,
}

impl Worker {
    async fn run(mut self, mut q: Queue) {
        let flush = Duration::from_secs(self.cfg.flush_secs.max(1));
        let batch_rows = self.cfg.batch_rows.max(1);
        loop {
            let Some(mut batch) = q.next(batch_rows, MAX_BATCH_BYTES).await else { break };
            let rows: usize = batch.iter().map(|r| r.rows.len()).sum();
            // A small batch waits for more, up to `flush_secs`, unless xolotl is stopping.
            if rows < batch_rows && !q.stopping && !q.pause(flush).await {
                let Some(more) = q.next(batch_rows, MAX_BATCH_BYTES).await else { break };
                batch = more;
            }
            if !self.deliver(&mut q, &batch).await {
                break;
            }
        }
    }

    /// Insert one batch, retrying until ClickHouse stores it. `false` when
    /// the exporter stopped first: the batch stays in the spool.
    async fn deliver(&mut self, q: &mut Queue, batch: &[Ready]) -> bool {
        let rows: Vec<&Exchange> = batch.iter().flat_map(|r| r.rows.iter().map(|r| r.as_ref())).collect();
        let size = batch.iter().map(Ready::size).sum();
        let mut body = Vec::with_capacity(size);
        for row in &rows {
            if let Err(e) = serde_json::to_writer(&mut body, row) {
                tracing::error!(id = %row.id, error = %e, "ClickHouse export: a row can't be serialized");
            }
            body.push(b'\n');
        }
        // Shared by every try, not copied.
        let body = Bytes::from(body);
        let query = format!("INSERT INTO {}.{} FORMAT JSONEachRow", self.cfg.database, self.cfg.table);
        // The same exchanges make the same token, even after a restart: a
        // retry of an insert that landed but wasn't acknowledged is dropped by
        // ClickHouse. A batch pinned before a restart keeps the names it was
        // pinned with, even those released since.
        let names = q
            .pinned
            .take()
            .unwrap_or_else(|| batch.iter().map(|r| r.path.file_name().and_then(|n| n.to_str()).unwrap_or_default().to_string()).collect());
        let mut ids = Sha256::new();
        for name in &names {
            ids.update(name.as_bytes());
            ids.update(b"\n");
        }
        let token = hex::encode(ids.finalize());
        let mut delay = RETRY_MIN;
        let mut failures = 0u32;
        let mut pinned = false;
        loop {
            // Pinned, the batch is tried again whole after a restart, with the same token.
            let tried = match pinned {
                true => self.insert(&query, body.clone(), &token).await,
                false => match q.pin(&names) {
                    Ok(()) => {
                        pinned = true;
                        self.insert(&query, body.clone(), &token).await
                    }
                    Err(e) => Err(anyhow::Error::new(e).context("pinning the batch in the export spool")),
                },
            };
            match tried {
                Ok(()) => {
                    q.done(batch);
                    count(SINK, "inserted", rows.len());
                    if failures > 0 {
                        tracing::info!(failures, "ClickHouse export: inserting again");
                    }
                    return true;
                }
                Err(e) => {
                    failures += 1;
                    count(SINK, "retried", rows.len());
                    tracing::warn!(error = %format!("{e:#}"), rows = rows.len(), failures, "ClickHouse export insert failed; the rows wait in the spool; retrying");
                    if q.pause(delay).await {
                        return false;
                    }
                    delay = (delay * 2).min(RETRY_MAX);
                }
            }
        }
    }

    async fn insert(&mut self, query: &str, body: Bytes, token: &str) -> Result<()> {
        if !self.table_ready {
            self.client.query(&create_table_sql(&self.cfg), Bytes::new(), &[]).await.context("creating the export table")?;
            self.table_ready = true;
        }
        if !self.columns_ready {
            self.check_columns().await?;
            self.columns_ready = true;
        }
        self.client.query(query, body, &[("insert_deduplication_token", token)]).await
    }

    /// The table must have every column whose loss would lose data: inserts
    /// skip a field the table has no column for.
    async fn check_columns(&self) -> Result<()> {
        let (db, table) = (self.cfg.database.replace('\'', "\\'"), self.cfg.table.replace('\'', "\\'"));
        let sql = format!(
            "SELECT name FROM system.columns WHERE database = '{db}' AND table = '{table}' \
             UNION ALL SELECT concat('{ENGINE}', engine_full) FROM system.tables WHERE database = '{db}' AND name = '{table}' FORMAT TSV"
        );
        let text = self.client.select(&sql).await.context("reading the export table's columns")?;
        let (engine, have): (Vec<&str>, Vec<&str>) = text.lines().partition(|l| l.starts_with(ENGINE));
        anyhow::ensure!(
            !have.is_empty(),
            "the export table {}.{} doesn't exist; create it, or set create_table",
            self.cfg.database,
            self.cfg.table
        );
        let needed: &[(&str, &str)] = if self.cfg.bodies { BODY_COLUMNS } else { &[] };
        let missing: Vec<String> = needed
            .iter()
            .filter(|(name, _)| !have.contains(name))
            .map(|(name, ty)| format!("ALTER TABLE {}.{} ADD COLUMN {name} {ty}", self.cfg.database, self.cfg.table))
            .collect();
        anyhow::ensure!(
            missing.is_empty(),
            "the export table lacks columns that hold the bodies, so rows wait in the spool until they are added: {}",
            missing.join("; ")
        );
        let engine = engine.first().map(|e| &e[ENGINE.len()..]).unwrap_or_default();
        anyhow::ensure!(
            dedupes(engine),
            "the export table doesn't drop a repeated insert, so a batch retried after a lost answer would be stored twice; rows wait in the spool until it does: ALTER TABLE {}.{} MODIFY SETTING non_replicated_deduplication_window = 1000",
            self.cfg.database,
            self.cfg.table
        );
        Ok(())
    }
}

/// The columns a table must have when it takes the bodies, and their types.
const BODY_COLUMNS: &[(&str, &str)] = &[
    ("request", "String CODEC(ZSTD(3))"),
    ("request_encoding", "LowCardinality(String)"),
    ("response", "String CODEC(ZSTD(3))"),
    ("response_encoding", "LowCardinality(String)"),
];
