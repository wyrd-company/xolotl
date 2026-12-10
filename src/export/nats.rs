//! The NATS JetStream destination: each row is published as one message, or
//! as numbered parts when it is larger than a message may be, and counts as
//! sent once the stream has stored every message. ClickHouse loads the stream
//! with its NATS table engine, so rows published while ClickHouse is down wait
//! in the stream. While NATS itself is unreachable, rows wait in the spool,
//! and the oldest is retried until NATS takes it.
// ---
// relationships:
//   implements: ../../docs/design/export.md
// ---

use std::time::Duration;

use anyhow::{Context, Result};
use async_nats::jetstream::{self, ErrorCode, context::PublishErrorKind, message::PublishMessage};
use async_nats::{ConnectOptions, Event, ServerAddr};
use bytes::Bytes;
use opentelemetry::KeyValue;
use serde::Serialize;
use serde_json::{Map, Value};

use super::{Exchange, Queue, Sink, count};
use crate::config::NatsConfig;
use crate::telemetry::metrics;

const SINK: &str = "nats";
/// Rows are published to `<SUBJECT_PREFIX>.<client_id>`.
pub const SUBJECT_PREFIX: &str = "xolotl.exchanges";
/// What the stream's subjects must cover.
pub const SUBJECTS: &str = "xolotl.exchanges.>";
/// Room kept in each message for its headers (`Nats-Msg-Id`).
const HEADER_ROOM: usize = 128;
/// Wait before the first retry of a publish; it doubles up to `RETRY_MAX`.
const RETRY_MIN: Duration = Duration::from_millis(500);
const RETRY_MAX: Duration = Duration::from_secs(10);

/// Validate local configuration and start the destination. Network connection
/// and stream validation happen in the worker, while rows wait in its queue.
/// `secret` is the vault secret `nats`: `user` and `password`, or `creds`.
pub async fn start(cfg: NatsConfig, secret: Option<Map<String, Value>>) -> Result<Sink> {
    let (opts, servers) = options(&cfg, secret)?;
    connected(false);
    Ok(Sink::new(SINK, cfg.bodies, |mut q| async move {
        let connection = connect(&cfg, opts, servers);
        tokio::pin!(connection);
        let publisher = tokio::select! {
            publisher = &mut connection => publisher,
            // Rows wait in the spool for the next start.
            _ = &mut q.stop => return,
        };
        publisher.run(q).await;
    }))
}

fn connected(value: bool) {
    metrics().export_connected.record(u64::from(value), &[KeyValue::new("sink", SINK)]);
}

/// Parse and read local inputs before handing any network work to the worker.
fn options(cfg: &NatsConfig, secret: Option<Map<String, Value>>) -> Result<(ConnectOptions, Vec<ServerAddr>)> {
    let servers: Vec<ServerAddr> = cfg
        .url
        .split(',')
        .map(|s| s.trim().parse::<ServerAddr>().with_context(|| format!("export.nats.url: invalid server {s:?}")))
        .collect::<Result<_>>()?;
    let mut opts = ConnectOptions::new()
        .name("xolotl")
        // Keep reconnecting for as long as xolotl runs: rows wait in the spool meanwhile.
        .max_reconnects(None)
        .event_callback(|event| async move {
            match event {
                Event::Connected => {
                    connected(true);
                    tracing::info!("NATS export connected");
                }
                Event::Disconnected | Event::Closed => {
                    connected(false);
                    tracing::warn!("NATS export disconnected; rows wait in the spool");
                }
                Event::SlowConsumer(_) => {}
                other => tracing::warn!(event = %other, "NATS export"),
            }
        });
    let field = |k: &str| secret.as_ref().and_then(|s| s.get(k)).and_then(Value::as_str).filter(|v| !v.is_empty());
    if let Some(creds) = field("creds") {
        opts = opts.credentials(creds).context("parsing the creds of the vault secret `nats`")?;
    } else if let Some(user) = field("user") {
        opts = opts.user_and_password(user.to_string(), field("password").unwrap_or_default().to_string());
    }
    if let Some(ca) = &cfg.ca_cert {
        // Read here so that a missing file is reported as such, not as a failed connection.
        std::fs::metadata(ca).with_context(|| format!("reading NATS CA {}", ca.display()))?;
        opts = opts.add_root_certificates(ca.clone());
    }
    if cfg.url.split(',').any(|s| s.trim().starts_with("tls://")) {
        opts = opts.require_tls(true);
    }
    Ok((opts, servers))
}

/// Retry the initial connection as part of the sink, never gateway startup.
/// Once connected, async-nats owns reconnection with no attempt limit.
async fn connect(cfg: &NatsConfig, opts: ConnectOptions, servers: Vec<ServerAddr>) -> Publisher {
    let mut delay = RETRY_MIN;
    let client = loop {
        match opts.clone().connect(servers.clone()).await {
            Ok(client) => break client,
            Err(error) => {
                tracing::warn!(error = %error, "NATS export unreachable; rows wait in the spool; retrying");
                tokio::time::sleep(delay).await;
                delay = (delay * 2).min(RETRY_MAX);
            }
        }
    };
    delay = RETRY_MIN;
    loop {
        match check_stream(cfg, client.clone()).await {
            Ok(publisher) => return publisher,
            Err(error) => {
                tracing::error!(error = %format!("{error:#}"), "NATS export stream check failed; rows wait in the spool; retrying");
                tokio::time::sleep(delay).await;
                delay = (delay * 2).min(RETRY_MAX);
            }
        }
    }
}

/// Check before consuming any rows, including when the queue is empty. A
/// repaired stream can then resume this sink without restarting the gateway.
async fn check_stream(cfg: &NatsConfig, client: async_nats::Client) -> Result<Publisher> {
    let js = jetstream::new(client.clone());
    let stream = js.get_stream(&cfg.stream).await.with_context(|| {
        format!("NATS stream {:?} not found: create it with subjects '{SUBJECTS}' (see the NATS export docs)", cfg.stream)
    })?;
    let info = stream.cached_info();
    anyhow::ensure!(
        info.config.subjects.iter().any(|p| covers(p, SUBJECTS)),
        "NATS stream {:?} takes subjects {:?}, which don't cover '{SUBJECTS}'",
        cfg.stream,
        info.config.subjects
    );
    if info.config.duplicate_window.is_zero() {
        tracing::warn!(stream = %cfg.stream, "NATS stream has no duplicate window; a retried publish can store a row twice");
    }
    let stream_max = usize::try_from(info.config.max_message_size).ok().filter(|&m| m > 0);
    tracing::info!(
        url = %cfg.url,
        stream = %cfg.stream,
        max_payload = client.max_payload(),
        stream_max_message = ?stream_max,
        bodies = cfg.bodies,
        "NATS export enabled"
    );
    Ok(Publisher { client, js, stream_max, shrunk: Default::default(), schema: cfg.schema })
}

/// Whether the stream subject `pattern` takes every subject that `subject` matches.
fn covers(pattern: &str, subject: &str) -> bool {
    let p: Vec<&str> = pattern.split('.').collect();
    let s: Vec<&str> = subject.split('.').collect();
    for (i, token) in p.iter().enumerate() {
        if *token == ">" {
            return s.len() > i;
        }
        match s.get(i) {
            None | Some(&">") => return false,
            Some(t) if *token != "*" && token != t => return false,
            _ => {}
        }
    }
    p.len() == s.len()
}

/// The subject of a client's rows. A client id is a policy and key name,
/// which never hold the characters NATS reserves; they are replaced in case.
pub fn subject(client_id: &str) -> String {
    let token: String =
        client_id.chars().map(|c| if c == '.' || c == '*' || c == '>' || c.is_whitespace() || c.is_control() { '_' } else { c }).collect();
    let token = if token.is_empty() { "_".to_string() } else { token };
    format!("{SUBJECT_PREFIX}.{token}")
}

/// Bytes `s` takes as a JSON string, without its quotes, as `serde_json` writes it.
fn escaped_len(s: &str) -> usize {
    s.bytes()
        .map(|b| match b {
            b'"' | b'\\' | b'\n' | b'\r' | b'\t' | 0x08 | 0x0c => 2,
            0..=0x1f => 6,
            _ => 1,
        })
        .sum()
}

/// The longest prefix of `s` that takes at most `room` bytes as a JSON string.
fn escaped_prefix(s: &str, room: usize) -> &str {
    let mut used = 0;
    for (i, c) in s.char_indices() {
        let mut buf = [0; 4];
        used += escaped_len(c.encode_utf8(&mut buf));
        if used > room {
            return &s[..i];
        }
    }
    s
}

/// A message of a row: its message ID and payload.
type Message = (String, Bytes);

/// A row as messages of at most `limit` bytes each. A row that fits is one
/// message, with the row's `id` as its message ID. A larger row is split into
/// parts: each carries the row's fields with a slice of its large strings
/// (`request`, `response`, `output`, `output_text`, in that order), `part`
/// from 1 and `parts`, and the message ID `<id>.<parts>.<part>`. Joined in
/// part order, the slices are the strings. The slices are a function of the
/// row and the number of parts alone, so a message ID always names the same
/// bytes, even when the limit changed between tries. `Err` holds the size of
/// a row whose other fields alone don't fit.
fn encode(row: &Exchange, limit: usize) -> Result<Vec<Message>, usize> {
    let whole = serde_json::to_vec(row).map_err(|_| 0usize)?;
    if whole.len() <= limit {
        return Ok(vec![(row.id.clone(), Bytes::from(whole))]);
    }
    let bare = Part {
        row: Exchange { request: String::new(), response: String::new(), output: String::new(), output_text: String::new(), ..row.clone() },
        part: u32::MAX,
        parts: u32::MAX,
    };
    let fixed = serde_json::to_vec(&bare).map_err(|_| 0usize)?.len();
    // Leave room for a few characters' escapes past the cut.
    let room = limit.checked_sub(fixed + 16).filter(|r| *r >= 64).ok_or(fixed)?;
    let fields = [&row.request, &row.response, &row.output, &row.output_text];
    let total: usize = fields.iter().map(|f| escaped_len(f)).sum();
    // The fewest parts that could hold the strings. Each takes an even share,
    // plus room for one escaped character (at most 6 bytes) at the cut, so
    // `parts` slices always hold the strings; a short split ends with empty parts.
    let mut parts = total.div_ceil(room).max(1);
    loop {
        let mut slices = slice(&fields, total.div_ceil(parts) + 6);
        slices.resize(parts.max(slices.len()), [""; 4]);
        if slices.len() == parts {
            let mut out = Vec::with_capacity(parts);
            for (i, [request, response, output, output_text]) in slices.into_iter().enumerate() {
                let part = Part {
                    row: Exchange {
                        request: request.to_string(),
                        response: response.to_string(),
                        output: output.to_string(),
                        output_text: output_text.to_string(),
                        ..bare.row.clone()
                    },
                    part: i as u32 + 1,
                    parts: parts as u32,
                };
                let payload = serde_json::to_vec(&part).map_err(|_| 0usize)?;
                if payload.len() > limit {
                    break;
                }
                out.push((format!("{}.{parts}.{}", row.id, i + 1), Bytes::from(payload)));
            }
            if out.len() == parts {
                return Ok(out);
            }
        }
        parts += 1;
        if parts > total {
            return Err(fixed);
        }
    }
}

/// `fields`, in order, cut into slices of at most `room` escaped bytes each.
fn slice<'a>(fields: &[&'a String; 4], room: usize) -> Vec<[&'a str; 4]> {
    let mut slices: Vec<[&str; 4]> = Vec::new();
    let (mut field, mut at) = (0, 0);
    while field < fields.len() {
        let mut part = [""; 4];
        let mut left = room;
        while field < fields.len() && left > 0 {
            let rest = &fields[field][at..];
            let taken = escaped_prefix(rest, left);
            if taken.is_empty() && !rest.is_empty() {
                break;
            }
            part[field] = taken;
            left -= escaped_len(taken);
            at += taken.len();
            if at == fields[field].len() {
                field += 1;
                at = 0;
            }
        }
        if part.iter().all(|p| p.is_empty()) && field < fields.len() {
            break;
        }
        slices.push(part);
    }
    slices
}

/// One part of a row too large for one message.
#[derive(Serialize)]
#[cfg_attr(test, derive(serde::Deserialize))]
struct Part {
    #[serde(flatten)]
    row: Exchange,
    part: u32,
    parts: u32,
}

/// Whether the stream will never take this message, however often it is sent.
fn too_large(e: &jetstream::context::PublishError) -> bool {
    if e.kind() == PublishErrorKind::MaxPayloadExceeded {
        return true;
    }
    std::error::Error::source(e)
        .and_then(|s| s.downcast_ref::<jetstream::Error>())
        .is_some_and(|e| matches!(e.error_code(), ErrorCode::STREAM_MESSAGE_EXCEEDS_MAXIMUM | ErrorCode::STREAM_HEADER_EXCEEDS_MAXIMUM))
}

struct Publisher {
    client: async_nats::Client,
    js: jetstream::Context,
    /// The stream's own limit on a message, when it has one.
    stream_max: Option<usize>,
    /// A lower limit learned from a refused message; 0 when none.
    shrunk: std::sync::atomic::AtomicUsize,
    /// `export.nats.schema`: 2 when ClickHouse has the encoding columns and
    /// the part table that joins parts back.
    schema: u32,
}

impl Publisher {
    async fn run(self, mut q: Queue) {
        while let Some(batch) = q.next(1, usize::MAX).await {
            for ready in &batch {
                for row in &ready.rows {
                    if !self.send(&mut q, row).await {
                        // Stopped: the exchange waits in the spool for the next start.
                        let _ = self.client.flush().await;
                        return;
                    }
                }
            }
            q.done(&batch);
        }
        let _ = self.client.flush().await;
    }

    /// The largest message the server and the stream take.
    fn limit(&self) -> usize {
        let max = self.client.max_payload();
        let limit = self.stream_max.map_or(max, |s| s.min(max)).saturating_sub(HEADER_ROOM);
        match self.shrunk.load(std::sync::atomic::Ordering::Relaxed) {
            0 => limit,
            shrunk => shrunk.min(limit),
        }
    }

    /// Publish `row` and wait for the stream to store every message, retrying
    /// until it does. `false` when the exporter stopped first.
    async fn send(&self, q: &mut Queue, row: &Exchange) -> bool {
        let subject = subject(&row.client_id);
        let mut delay = RETRY_MIN;
        let mut failures = 0u32;
        let mut encoded: Option<(usize, Vec<Message>)> = None;
        // Parts the stream has stored, kept across retries.
        let mut sent = 0;
        loop {
            // The server's limit can change when the client reconnects to another server.
            let limit = self.limit();
            if encoded.as_ref().is_none_or(|(l, _)| *l != limit) {
                match encode(row, limit) {
                    Ok(messages) => {
                        if messages.len() > 1 {
                            tracing::debug!(id = %row.id, parts = messages.len(), limit, "NATS export: row sent in parts");
                        }
                        encoded = Some((limit, messages));
                        sent = 0;
                    }
                    Err(size) => {
                        tracing::error!(id = %row.id, size, limit, "NATS export: the row's fields other than its bodies are larger than a message; it waits in the spool. Raise the server's max_payload or the stream's max_msg_size");
                        failures += 1;
                        if q.pause(delay).await {
                            return false;
                        }
                        delay = (delay * 2).min(RETRY_MAX);
                        continue;
                    }
                }
            }
            let (_, messages) = encoded.as_ref().expect("encoded");
            let encoded_body = !row.request_encoding.is_empty() || !row.response_encoding.is_empty();
            if self.schema < 2 && (messages.len() > 1 || encoded_body) {
                // Tables made for an earlier version would load each part as a
                // whole row, and drop the encoding that tells base64 from text.
                let why = if encoded_body { "has a base64 body" } else { "is larger than a message and must be sent in parts" };
                tracing::error!(id = %row.id, size = row.size(), limit, "NATS export: the row {why}, which the tables of export.nats.schema = 1 can't hold; it waits in the spool, and so do the rows behind it. Add the encoding columns, the part table and the views (see the NATS export docs), then set export.nats.schema = 2");
                failures += 1;
                if q.pause(delay).await {
                    return false;
                }
                delay = (delay * 2).min(RETRY_MAX);
                encoded = None;
                continue;
            }
            let mut failed = None;
            for (id, payload) in &messages[sent..] {
                let publish = PublishMessage::build().payload(payload.clone()).message_id(id);
                let result = match self.js.send_publish(subject.clone(), publish).await {
                    Ok(ack) => ack.await,
                    Err(e) => Err(e),
                };
                match result {
                    Ok(_) => sent += 1,
                    Err(e) => {
                        failed = Some(e);
                        break;
                    }
                }
            }
            let Some(e) = failed else {
                count(SINK, "published", 1);
                if failures > 0 {
                    tracing::info!(failures, "NATS export: publishing again");
                }
                return true;
            };
            failures += 1;
            if e.kind() == PublishErrorKind::MaxPayloadExceeded || too_large(&e) {
                // The limits fell since the row was encoded: encode it again, smaller.
                tracing::warn!(id = %row.id, error = %e, "NATS export: a message was too large; splitting the row again");
                encoded = None;
                self.shrink();
            } else if failures == 1 {
                tracing::warn!(error = %e, "NATS export publish failed; retrying while rows wait in the spool");
            } else {
                tracing::debug!(error = %e, failures, "NATS export publish failed again");
            }
            if q.pause(delay).await {
                return false;
            }
            delay = (delay * 2).min(RETRY_MAX);
        }
    }

    /// After a message was refused as too large, aim lower next time.
    fn shrink(&self) {
        let limit = self.limit();
        self.shrunk.store(limit / 2, std::sync::atomic::Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests;
