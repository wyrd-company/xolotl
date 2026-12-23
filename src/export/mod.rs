//! Export of LLM exchanges for analysis: each request a client key sends to
//! an account, of any kind, and its response becomes a row, sent to one or
//! more destinations. [`clickhouse`] inserts rows into a ClickHouse table in
//! batches; [`nats`] publishes each row to a NATS JetStream stream that
//! ClickHouse loads.
//!
//! Nothing is cut, left out or dropped. Every byte of a request is written
//! to the [`spool`] and synced before it is sent upstream, and every byte of
//! a response before the client gets it. The destinations read finished
//! exchanges from the spool and delete each one only once they have stored
//! it. When the spool can't take an exchange, the request is refused before
//! any of it moves on.
// ---
// relationships:
//   implements: ../docs/design/export.md
// ---

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU16, AtomicUsize, Ordering};
use std::time::Duration;

use base64::Engine;
use bytes::Bytes;
use futures::future::BoxFuture;
use jiff::{SignedDuration, Timestamp};
use opentelemetry::KeyValue;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::oneshot;

use self::spool::{Entry, Head, Kind, Refused, Spool, Stored, WriteFuture};
use crate::catalog::Wire;
use crate::db::RequestRecord;
use crate::forward_proxy::capture::{CaptureHold, CaptureSink, Forwarded, SESSION_SOURCE};
use crate::proxy::TokenUsage;
use crate::telemetry::metrics;
use crate::translate::{self, ir};

pub mod clickhouse;
pub mod nats;
pub mod spool;

/// Longer `error` values are cut: it is derived from the response, which the row keeps whole.
const MAX_ERROR_BYTES: usize = 4096;
/// How long shutdown lets the destinations deliver what waits. What is
/// left stays in the spool for the next start.
const SHUTDOWN_WAIT: Duration = Duration::from_secs(10);
/// `request_encoding` and `response_encoding` of a body that is not UTF-8.
pub const BASE64: &str = "base64";

/// One request and its response: a row of the exchange table.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct Exchange {
    pub id: String,
    pub started_at: String,
    pub finished_at: String,
    pub trace_id: String,
    pub client_id: String,
    pub session_key: String,
    pub session_source: String,
    pub provider: String,
    pub account_id: String,
    /// The account kind ([`crate::accounts::AccountKind`]), or `forward-proxy`.
    pub account_kind: String,
    /// The model name the client asked for.
    pub model: String,
    pub upstream_model: String,
    /// The endpoint the client called.
    pub client_endpoint: String,
    /// The endpoint the upstream served; differs from `client_endpoint` when translated.
    pub endpoint: String,
    pub status: u16,
    pub latency_ms: u64,
    pub streamed: bool,
    pub input_tokens: Option<i64>,
    pub output_tokens: Option<i64>,
    pub cached_tokens: Option<i64>,
    pub cache_write_tokens: Option<i64>,
    pub context_tokens: Option<i64>,
    pub context_window: Option<i64>,
    pub cost: Option<f64>,
    pub tool_calls: Vec<String>,
    pub stop_reason: String,
    /// The failure the response reports: `kind: message`.
    pub error: String,
    /// The request body as the client sent it, whole.
    pub request: String,
    /// Empty when `request` is the body's UTF-8 text; `base64` when the body
    /// is not UTF-8 and `request` is its bytes in base64.
    pub request_encoding: String,
    /// The response body as the upstream sent it, whole: JSON, the SSE stream, or any other bytes.
    pub response: String,
    /// As `request_encoding`, for `response`.
    pub response_encoding: String,
    /// The response's blocks in a format-neutral JSON array.
    pub output: String,
    /// The response's text blocks, joined.
    pub output_text: String,
}

impl Exchange {
    /// Take the response body and, for a success, what it says.
    fn set_response(&mut self, body: &[u8], sse: bool, assemble: impl FnOnce(&[u8], bool) -> Option<Assembled>) {
        self.streamed = sse;
        if (200..300).contains(&self.status) {
            if let Some((out, error)) = assemble(body, sse) {
                match error {
                    Some((kind, message)) if self.error.is_empty() => self.error = error_text(&kind, &message),
                    Some(_) => {}
                    None => self.stop_reason = stop_reason(out.stop).to_string(),
                }
                self.output_text = output_text(&out);
                self.output = output_json(&out).to_string();
            }
        } else if self.error.is_empty() && !body.is_empty() {
            let status = http::StatusCode::from_u16(self.status).unwrap_or(http::StatusCode::BAD_GATEWAY);
            let (kind, message) = translate::upstream_error(status, body);
            self.error = error_text(&kind, &message);
        }
        (self.response, self.response_encoding) = encode_body(body.to_vec());
    }

    /// Roughly the bytes the row holds: every string, and a fixed allowance for the rest.
    fn size(&self) -> usize {
        let strings = [
            &self.id,
            &self.started_at,
            &self.finished_at,
            &self.trace_id,
            &self.client_id,
            &self.session_key,
            &self.session_source,
            &self.provider,
            &self.account_id,
            &self.account_kind,
            &self.model,
            &self.upstream_model,
            &self.client_endpoint,
            &self.endpoint,
            &self.stop_reason,
            &self.error,
            &self.request,
            &self.request_encoding,
            &self.response,
            &self.response_encoding,
            &self.output,
            &self.output_text,
        ];
        let tools: usize = self.tool_calls.iter().map(|t| t.len() + std::mem::size_of::<String>()).sum();
        strings.iter().map(|s| s.len()).sum::<usize>() + tools + std::mem::size_of::<Self>()
    }
}

/// A body as a column and its encoding: its text when it is UTF-8, else its
/// bytes in base64. Either way the exact bytes can be recovered.
pub fn encode_body(body: Vec<u8>) -> (String, String) {
    match String::from_utf8(body) {
        Ok(text) => (text, String::new()),
        Err(e) => (base64::engine::general_purpose::STANDARD.encode(e.as_bytes()), BASE64.to_string()),
    }
}

/// What the spool keeps of a finished attempt: its row without the bodies,
/// and what reading the bodies back needs.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct FinishedRecord {
    row: Exchange,
    sse: bool,
    /// The forward proxy's `Content-Encoding` of each body, which delivery decodes.
    #[serde(default)]
    request_coding: Option<String>,
    #[serde(default)]
    response_coding: Option<String>,
}

/// The request side of an exchange, taken when the request arrives. Its
/// spool file is handed to the destinations once every attempt is done and
/// the capture is dropped.
pub struct Capture {
    exporter: Arc<Exporter>,
    entry: Arc<Entry>,
    endpoint: String,
    attempts: AtomicU16,
    hold: Option<InFlight>,
}

impl std::fmt::Debug for Capture {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Capture").field("endpoint", &self.endpoint).field("entry", &self.entry).finish_non_exhaustive()
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        let entry = self.entry.clone();
        let hold = self.hold.take();
        seal(entry, hold);
    }
}

/// Hand an entry to the destinations off the async threads, then release its hold.
fn seal(entry: Arc<Entry>, hold: Option<InFlight>) {
    let work = move || {
        entry.seal_sync();
        drop(hold);
    };
    match tokio::runtime::Handle::try_current() {
        Ok(rt) => drop(rt.spawn_blocking(work)),
        Err(_) => work(),
    }
}

/// A row that will be written. Taken when the request finishes, before
/// the row is built in another task.
pub struct Pending {
    capture: Arc<Capture>,
    attempt: u16,
}

impl Pending {
    pub async fn submit(self, f: Finished<'_>) {
        let row = self.capture.row(&f);
        let record = FinishedRecord { row, sse: f.sse, ..Default::default() };
        self.capture.write_finished(self.attempt, &record).await;
    }
}

struct InFlight(Arc<Exporter>);

impl Drop for InFlight {
    fn drop(&mut self) {
        self.0.in_flight.fetch_sub(1, Ordering::AcqRel);
    }
}

/// What a finished request adds to its capture.
pub struct Finished<'a> {
    pub record: &'a RequestRecord,
    pub started_at: Timestamp,
    /// Empty for a request without a session.
    pub session_key: &'a str,
    pub session_source: &'a str,
    pub account_kind: &'a str,
    pub upstream_model: &'a str,
    pub usage: TokenUsage,
    pub tools: &'a [String],
    /// Whether the response was an SSE stream.
    pub sse: bool,
}

impl Capture {
    /// Whether the bodies are kept: then each response chunk is spooled
    /// before it moves on.
    pub fn bodies(&self) -> bool {
        self.exporter.bodies
    }

    /// Make the spool fail from now on; the path of the exchange's file.
    #[cfg(test)]
    pub(crate) fn break_spool(&self) -> std::path::PathBuf {
        self.entry.break_for_test().to_path_buf()
    }

    /// Number a new attempt at serving the request: each becomes a row.
    pub fn attempt(&self) -> u16 {
        self.attempts.fetch_add(1, Ordering::AcqRel) + 1
    }

    /// The write of one response chunk of `attempt`.
    pub fn write_response(&self, attempt: u16, chunk: Bytes) -> WriteFuture {
        let entry = self.entry.clone();
        Box::pin(async move { entry.write(Kind::Response, attempt, chunk).await })
    }

    /// The write of one chunk of a request body that streams to the upstream.
    pub fn write_request(&self, chunk: Bytes) -> WriteFuture {
        let entry = self.entry.clone();
        Box::pin(async move { entry.write(Kind::Request, 0, chunk).await })
    }

    /// The request body stream failed or was cut off: record why.
    pub fn request_failed(&self, why: String) -> WriteFuture {
        let entry = self.entry.clone();
        Box::pin(async move { entry.write(Kind::RequestError, 0, Bytes::from(why)).await })
    }

    /// A body that streams to the upstream, spooled chunk by chunk before
    /// each moves on. A chunk the spool can't take ends the stream with an error.
    pub fn tee_request<S, E>(self: &Arc<Self>, body: S) -> impl futures::Stream<Item = Result<Bytes, axum::BoxError>> + Send + 'static
    where
        S: futures::Stream<Item = Result<Bytes, E>> + Send + Unpin + 'static,
        E: Into<axum::BoxError> + std::fmt::Display,
    {
        TeeRequest { capture: self.clone(), inner: body, gate: spool::Gate::default(), done: false }
    }

    /// Hold the exporter open for a row that is being built: shutdown waits
    /// for it.
    pub fn pending(self: &Arc<Self>, attempt: u16) -> Pending {
        Pending { capture: self.clone(), attempt }
    }

    async fn write_finished(&self, attempt: u16, record: &FinishedRecord) {
        let data = match serde_json::to_vec(record) {
            Ok(d) => Bytes::from(d),
            Err(e) => {
                tracing::error!(error = %e, "export: could not serialize a finished row");
                return;
            }
        };
        if let Err(e) = self.entry.write(Kind::Finished, attempt, data).await {
            metrics().export_rows.add(1, &[KeyValue::new("sink", "spool"), KeyValue::new("outcome", "failed")]);
            tracing::error!(id = %self.entry.id(), error = %e, "export spool: could not write a finished row; it is exported as interrupted after a restart");
        }
    }

    /// The row of a finished attempt, without its bodies.
    fn row(&self, f: &Finished<'_>) -> Exchange {
        let r = f.record;
        let finished = f.started_at + SignedDuration::from_millis(r.latency_ms);
        Exchange {
            started_at: timestamp(f.started_at),
            finished_at: timestamp(finished),
            trace_id: r.trace_id.clone().unwrap_or_default(),
            client_id: r.client_id.clone().unwrap_or_default(),
            session_key: f.session_key.to_string(),
            session_source: f.session_source.to_string(),
            provider: r.provider.clone(),
            account_id: r.account_id.clone().unwrap_or_default(),
            account_kind: f.account_kind.to_string(),
            model: r.model.clone().unwrap_or_default(),
            upstream_model: f.upstream_model.to_string(),
            client_endpoint: self.endpoint.clone(),
            endpoint: r.endpoint.clone(),
            status: r.status,
            latency_ms: r.latency_ms.max(0) as u64,
            input_tokens: f.usage.input,
            output_tokens: f.usage.output,
            cached_tokens: f.usage.cached,
            cache_write_tokens: f.usage.cache_write,
            context_tokens: r.context_tokens,
            context_window: r.context_window,
            cost: r.api_equivalent_cost,
            tool_calls: f.tools.to_vec(),
            ..Default::default()
        }
    }
}

/// A request body that streams to the upstream through the spool.
struct TeeRequest<S> {
    capture: Arc<Capture>,
    inner: S,
    gate: spool::Gate<Bytes>,
    done: bool,
}

impl<S, E> futures::Stream for TeeRequest<S>
where
    S: futures::Stream<Item = Result<Bytes, E>> + Unpin,
    E: Into<axum::BoxError> + std::fmt::Display,
{
    type Item = Result<Bytes, axum::BoxError>;

    fn poll_next(mut self: std::pin::Pin<&mut Self>, cx: &mut std::task::Context<'_>) -> std::task::Poll<Option<Self::Item>> {
        use std::task::Poll;
        let this = &mut *self;
        if this.done {
            return Poll::Ready(None);
        }
        if this.gate.is_holding() {
            return match std::task::ready!(this.gate.poll_release(cx)) {
                Some((Ok(()), chunk)) => Poll::Ready(Some(Ok(chunk))),
                Some((Err(e), _)) => {
                    this.done = true;
                    Poll::Ready(Some(Err(format!("export spool failed; the request was not sent on: {e}").into())))
                }
                None => Poll::Ready(None),
            };
        }
        match std::task::ready!(std::pin::Pin::new(&mut this.inner).poll_next(cx)) {
            Some(Ok(chunk)) => {
                let write = this.capture.write_request(chunk.clone());
                this.gate.hold(write, chunk);
                cx.waker().wake_by_ref();
                Poll::Pending
            }
            Some(Err(e)) => {
                this.done = true;
                // Recorded so the row says the request was cut off; the error moves on regardless.
                drop(tokio::spawn(this.capture.request_failed(format!("the client's request body failed: {e}"))));
                Poll::Ready(Some(Err(e.into())))
            }
            None => {
                this.done = true;
                Poll::Ready(None)
            }
        }
    }
}

type Assembled = (ir::Response, Option<(String, String)>);

/// `kind: message`, short: an error body without a message is all message.
fn error_text(kind: &str, message: &str) -> String {
    truncate(format!("{kind}: {message}"), MAX_ERROR_BYTES).0
}

fn timestamp(t: Timestamp) -> String {
    t.strftime("%Y-%m-%d %H:%M:%S%.3f").to_string()
}

fn stop_reason(s: ir::StopReason) -> &'static str {
    match s {
        ir::StopReason::End => "end",
        ir::StopReason::MaxTokens => "max_tokens",
        ir::StopReason::ToolUse => "tool_use",
        ir::StopReason::StopSequence => "stop_sequence",
        ir::StopReason::ContentFilter => "content_filter",
    }
}

fn output_text(r: &ir::Response) -> String {
    r.blocks
        .iter()
        .filter_map(|b| match b {
            ir::Block::Text(t) => Some(t.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn output_json(r: &ir::Response) -> Value {
    let blocks: Vec<Value> = r
        .blocks
        .iter()
        .map(|b| match b {
            ir::Block::Text(t) => json!({"type": "text", "text": t}),
            ir::Block::Reasoning(x) => json!({"type": "reasoning", "text": x.text}),
            ir::Block::ToolCall(c) => json!({"type": "tool_call", "id": c.id, "name": c.name, "arguments": c.arguments}),
        })
        .collect();
    Value::Array(blocks)
}

/// Keep at most `limit` bytes of `s`, cut on a character boundary.
fn truncate(mut s: String, limit: usize) -> (String, bool) {
    if s.len() <= limit {
        return (s, false);
    }
    let mut end = limit;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    s.truncate(end);
    s.shrink_to_fit();
    (s, true)
}

/// The rows of an exchange read back from the spool: one for each attempt.
/// `bodies` is whether the destination takes the bodies.
pub async fn rows(id: &str, stored: &Stored, bodies: bool) -> Vec<Exchange> {
    let head = stored.head.clone().unwrap_or_default();
    let forward = head.source == "forward";
    let mut rows = Vec::new();
    for (&n, attempt) in &stored.attempts {
        let record = attempt.finished.as_deref().and_then(|f| serde_json::from_slice::<FinishedRecord>(f).ok());
        let (mut row, sse, request_coding, response_coding) = match record {
            Some(r) => (r.row, r.sse, r.request_coding, r.response_coding),
            None => (interrupted_row(&head, stored), looks_like_sse(&attempt.response), None, None),
        };
        // An exchange's rows share its id; a retried attempt gets its own.
        if row.id.is_empty() {
            row.id = if n <= 1 { id.to_string() } else { attempt_id(id, n) };
        }
        if row.error.is_empty()
            && let Some(why) = &stored.request_error
        {
            row.error = truncate(format!("request_error: {why}"), MAX_ERROR_BYTES).0;
        }
        if !bodies {
            row.streamed = sse;
            rows.push(row);
            continue;
        }
        if forward {
            forwarded_bodies(&mut row, &stored.request, request_coding.as_deref(), &attempt.response, response_coding.as_deref(), sse)
                .await;
        } else {
            (row.request, row.request_encoding) = encode_body(stored.request.clone());
            let path = row.endpoint.split('?').next().unwrap_or_default().to_string();
            row.set_response(&attempt.response, sse, |body, sse| Wire::for_path(&path).map(|wire| translate::assemble(wire, body, sse)));
        }
        rows.push(row);
    }
    if rows.is_empty() {
        // No attempt answered, because xolotl stopped or the spool failed
        // first: the request is all there is, and it was accepted.
        let mut row = interrupted_row(&head, stored);
        row.id = id.to_string();
        if bodies {
            (row.request, row.request_encoding) = encode_body(stored.request.clone());
        }
        rows.push(row);
    }
    rows
}

/// The id of a later attempt: still a UUID, derived from the exchange's.
fn attempt_id(id: &str, n: u16) -> String {
    use sha2::{Digest, Sha256};
    let digest = Sha256::new().chain_update(id.as_bytes()).chain_update(n.to_le_bytes()).finalize();
    let mut bytes = [0u8; 16];
    bytes.copy_from_slice(&digest[..16]);
    uuid::Builder::from_custom_bytes(bytes).into_uuid().to_string()
}

fn looks_like_sse(body: &[u8]) -> bool {
    body.starts_with(b"event:") || body.starts_with(b"data:") || body.starts_with(b":")
}

/// What is known of an attempt that never finished, because xolotl stopped.
fn interrupted_row(head: &Head, stored: &Stored) -> Exchange {
    let forward = head.source == "forward";
    Exchange {
        started_at: head.started_at.clone(),
        finished_at: head.started_at.clone(),
        trace_id: head.trace_id.clone(),
        client_id: head.client_id.clone(),
        provider: head.host.clone(),
        account_kind: if forward { "forward-proxy".into() } else { String::new() },
        client_endpoint: head.endpoint.clone(),
        endpoint: head.endpoint.clone(),
        status: 499,
        error: if stored.interrupted {
            "incomplete: xolotl stopped before the exchange finished".into()
        } else {
            "incomplete: the exchange ended without an outcome".into()
        },
        ..Default::default()
    }
}

/// The forward proxy's bodies: decoded from their `Content-Encoding` when
/// that decodes, else the bytes as they were sent, with the error saying so.
async fn forwarded_bodies(
    row: &mut Exchange,
    request: &[u8],
    request_coding: Option<&str>,
    response: &[u8],
    response_coding: Option<&str>,
    sse: bool,
) {
    let mut note = None;
    let mut decode = async |body: &[u8], coding: Option<&str>, what: &str| -> (Vec<u8>, bool) {
        let Some(coding) = coding.filter(|c| !c.trim().is_empty()) else { return (body.to_vec(), true) };
        match crate::forward_proxy::capture::coding::decode(coding, body).await {
            Some(decoded) => (decoded, true),
            None => {
                note.get_or_insert(format!(
                    "capture_error: could not decode the {what} Content-Encoding {coding:?}; the column holds the bytes as sent"
                ));
                (body.to_vec(), false)
            }
        }
    };
    let (request, _) = decode(request, request_coding, "request").await;
    let (response, decoded) = decode(response, response_coding, "response").await;
    (row.request, row.request_encoding) = encode_body(request);
    if response.is_empty() {
        row.streamed = sse;
    } else if decoded {
        row.set_response(&response, sse, |body, sse| Some(translate::cloudcode::assemble(body, sse)));
    } else {
        // Coded bytes say nothing readable: keep them, and only them.
        row.streamed = sse;
        (row.response, row.response_encoding) = encode_body(response);
    }
    // The upstream's own error says more than a body that didn't decode.
    if row.error.is_empty()
        && let Some(note) = note
    {
        row.error = note;
    }
}

/// A destination: its name, whether it takes bodies, and the task that
/// delivers the exchanges the spool hands it.
pub struct Sink {
    name: &'static str,
    bodies: bool,
    run: Mutex<Option<Run>>,
    stop: Mutex<Option<oneshot::Sender<()>>>,
    task: Mutex<Option<tokio::task::JoinHandle<()>>>,
}

/// A destination's task, before it starts.
type Run = Box<dyn FnOnce(Queue) -> BoxFuture<'static, ()> + Send>;

/// A finished exchange waiting for one destination.
pub struct Ready {
    pub path: std::path::PathBuf,
    pub rows: Vec<Arc<Exchange>>,
}

impl Ready {
    pub fn size(&self) -> usize {
        self.rows.iter().map(|r| r.size()).sum()
    }
}

/// A destination's view of the spool, for its task.
pub struct Queue {
    pub spool: Arc<Spool>,
    pub name: &'static str,
    pub bodies: bool,
    /// Fires when the exporter shuts down: deliver what waits, then stop.
    pub stop: oneshot::Receiver<()>,
    pub stopping: bool,
    /// The names a pinned batch was pinned with, when `next` returned one.
    pub pinned: Option<Vec<String>>,
}

impl Queue {
    /// The oldest waiting exchanges, up to `max_rows` rows and `max_bytes`
    /// (at least one exchange), waiting for one to arrive. `None` once the
    /// exporter is stopping and nothing waits.
    pub async fn next(&mut self, max_rows: usize, max_bytes: usize) -> Option<Vec<Ready>> {
        let notify = self.spool.notified(self.name);
        // A batch pinned before a restart goes first, as it was.
        self.pinned = None;
        match self.spool.pinned(self.name) {
            Ok((names, files)) if !files.is_empty() => {
                let mut batch = Vec::new();
                for path in files {
                    batch.extend(self.load(path).await);
                }
                if !batch.is_empty() {
                    self.pinned = Some(names);
                    return Some(batch);
                }
            }
            Ok(_) => {}
            Err(e) => tracing::error!(sink = self.name, error = %e, "export spool: could not read the batch pinned before the restart"),
        }
        loop {
            let waiting = notify.notified();
            let files = match self.spool.ready(self.name) {
                Ok(f) => f,
                Err(e) => {
                    tracing::error!(sink = self.name, error = %e, "export spool: could not list waiting exchanges; retrying");
                    Vec::new()
                }
            };
            if !files.is_empty() {
                let mut batch = Vec::new();
                let (mut rows, mut bytes) = (0, 0);
                for path in files {
                    let Some(ready) = self.load(path).await else { continue };
                    rows += ready.rows.len();
                    bytes += ready.size();
                    batch.push(ready);
                    if rows >= max_rows || bytes >= max_bytes {
                        break;
                    }
                }
                if !batch.is_empty() {
                    return Some(batch);
                }
                continue;
            }
            if self.stopping {
                return None;
            }
            tokio::select! {
                _ = waiting => {}
                _ = tokio::time::sleep(Duration::from_secs(1)) => {}
                _ = &mut self.stop => self.stopping = true,
            }
        }
    }

    /// Read one exchange. A file that can't be read is set aside, kept, and reported.
    async fn load(&self, path: std::path::PathBuf) -> Option<Ready> {
        let read = {
            let path = path.clone();
            tokio::task::spawn_blocking(move || spool::read(&path)).await.map_err(std::io::Error::other).and_then(|r| r)
        };
        match read {
            Ok(stored) => {
                let id = path.file_name().and_then(|n| n.to_str()).unwrap_or_default().to_string();
                let rows = rows(&id, &stored, self.bodies).await.into_iter().map(Arc::new).collect();
                Some(Ready { path, rows })
            }
            Err(e) => {
                count(self.name, "unreadable", 1);
                match self.spool.set_aside(&path) {
                    Ok(kept) => {
                        tracing::error!(sink = self.name, file = %kept.display(), error = %e, "export spool: an exchange can't be read; it is kept for an operator")
                    }
                    Err(e2) => {
                        tracing::error!(sink = self.name, file = %path.display(), error = %e, set_aside = %e2, "export spool: an exchange can't be read or set aside")
                    }
                }
                None
            }
        }
    }

    /// Keep `batch` together across a restart, until `done`. For a
    /// destination that knows a repeated batch by its exchanges.
    pub fn pin(&self, names: &[String]) -> std::io::Result<()> {
        self.spool.pin(self.name, names)
    }

    /// The destination has stored these exchanges.
    pub fn done(&self, batch: &[Ready]) {
        let mut released = true;
        for ready in batch {
            if let Err(e) = self.spool.release(&ready.path) {
                released = false;
                tracing::error!(sink = self.name, file = %ready.path.display(), error = %e, "export spool: could not remove a delivered exchange; it is delivered again, as part of the same batch");
            }
        }
        // A pin outlives a release that failed or a restart midway, so what is
        // left is tried again as part of the batch it was stored with.
        if !released {
            return;
        }
        if let Err(e) = self.spool.unpin(self.name) {
            tracing::error!(sink = self.name, error = %e, "export spool: could not remove the delivered batch's pin");
        }
    }

    /// Wait `delay`, unless the exporter stops first. Whether it stopped.
    pub async fn pause(&mut self, delay: Duration) -> bool {
        if self.stopping {
            return true;
        }
        tokio::select! {
            _ = tokio::time::sleep(delay) => false,
            _ = &mut self.stop => {
                self.stopping = true;
                true
            }
        }
    }
}

impl Sink {
    /// A destination whose task, `run`, starts with the exporter.
    pub fn new<F, Fut>(name: &'static str, bodies: bool, run: F) -> Self
    where
        F: FnOnce(Queue) -> Fut + Send + 'static,
        Fut: Future<Output = ()> + Send + 'static,
    {
        Self { name, bodies, run: Mutex::new(Some(Box::new(move |q| Box::pin(run(q))))), stop: Mutex::new(None), task: Mutex::new(None) }
    }

    pub fn name(&self) -> &'static str {
        self.name
    }
}

/// Count rows that reached an outcome at a destination, in `xolotl.export.rows`.
pub fn count(sink: &'static str, outcome: &'static str, n: usize) {
    metrics().export_rows.add(n as u64, &[KeyValue::new("sink", sink), KeyValue::new("outcome", outcome)]);
}

/// Takes exchanges into the spool and runs the destinations that deliver them.
pub struct Exporter {
    spool: Arc<Spool>,
    sinks: Vec<Sink>,
    /// Whether any destination takes the bodies.
    bodies: bool,
    /// Exchanges taken but not yet handed to the destinations.
    in_flight: AtomicUsize,
}

impl Exporter {
    fn hold_row(self: &Arc<Self>) -> InFlight {
        self.in_flight.fetch_add(1, Ordering::AcqRel);
        InFlight(self.clone())
    }

    /// Open the spool at `dir`, holding at most `limit` bytes, finish what an
    /// earlier run left in it, and start the destinations.
    pub fn new(dir: &Path, limit: u64, sinks: Vec<Sink>) -> std::io::Result<Arc<Self>> {
        let names: Vec<&'static str> = sinks.iter().map(|s| s.name).collect();
        let spool = Spool::open(dir, limit, &names)?;
        tracing::info!(dir = %dir.display(), used = spool.used(), limit, "export spool open");
        let bodies = sinks.iter().any(|s| s.bodies);
        let exporter = Arc::new(Self { spool: spool.clone(), sinks, bodies, in_flight: AtomicUsize::new(0) });
        for sink in &exporter.sinks {
            let (tx, rx) = oneshot::channel();
            *sink.stop.lock() = Some(tx);
            if let Some(run) = sink.run.lock().take() {
                let q = Queue { spool: spool.clone(), name: sink.name, bodies: sink.bodies, stop: rx, stopping: false, pinned: None };
                *sink.task.lock() = Some(tokio::spawn(run(q)));
            }
        }
        Ok(exporter)
    }

    /// The destinations, in the order they were given.
    pub fn sinks(&self) -> &[Sink] {
        &self.sinks
    }

    pub fn spool(&self) -> &Arc<Spool> {
        &self.spool
    }

    /// The request side of an exchange on `endpoint`. `body` is the request
    /// as the client sent it, spooled before this returns; `None` is a body
    /// that streams to the upstream through [`Capture::tee_request`].
    /// `Err` means the export can't keep the exchange: refuse the request.
    pub async fn capture(self: &Arc<Self>, endpoint: &str, client_id: &str, body: Option<&Bytes>) -> Result<Arc<Capture>, Refused> {
        let head = Head {
            source: "gateway".into(),
            client_id: client_id.to_string(),
            endpoint: endpoint.to_string(),
            started_at: timestamp(Timestamp::now()),
            trace_id: crate::telemetry::current_trace_id().unwrap_or_default(),
            host: String::new(),
        };
        let entry = self.spool.begin(&head).inspect_err(refused)?;
        let capture = Arc::new(Capture {
            exporter: self.clone(),
            entry: entry.clone(),
            endpoint: endpoint.to_string(),
            attempts: AtomicU16::new(0),
            hold: Some(self.hold_row()),
        });
        let data = match body {
            Some(body) if self.bodies => body.clone(),
            _ => Bytes::new(),
        };
        // Write the head now even without a body, so that a crash still leaves the request.
        entry
            .write(Kind::Request, 0, data)
            .await
            .inspect_err(|e| tracing::error!(error = %e, "export spool: write failed; request refused"))?;
        Ok(capture)
    }

    /// Spool `row` as a finished exchange, as built: for tests of the destinations.
    #[cfg(test)]
    pub(crate) async fn enqueue_row(self: &Arc<Self>, row: Exchange) {
        let (request, response) = (row.request.clone().into_bytes(), row.response.clone().into_bytes());
        self.enqueue_bodies(row, request, response).await;
    }

    /// Spool `row` with these bodies, as built otherwise.
    #[cfg(test)]
    pub(crate) async fn enqueue_bodies(self: &Arc<Self>, row: Exchange, request: Vec<u8>, response: Vec<u8>) {
        let head = Head { source: "gateway".into(), client_id: row.client_id.clone(), ..Default::default() };
        let entry = self.spool.begin(&head).unwrap();
        entry.write(Kind::Request, 0, Bytes::from(request)).await.unwrap();
        entry.write(Kind::Response, 1, Bytes::from(response)).await.unwrap();
        let bare = Exchange { request: String::new(), response: String::new(), endpoint: String::new(), ..row };
        let record = FinishedRecord { row: bare, ..Default::default() };
        entry.write(Kind::Finished, 1, Bytes::from(serde_json::to_vec(&record).unwrap())).await.unwrap();
        entry.seal_sync();
    }

    /// Wait for the exchanges being written, let each destination deliver
    /// what waits until the deadline, and stop. What is not delivered stays
    /// in the spool for the next start.
    pub async fn shutdown(&self) {
        let deadline = tokio::time::Instant::now() + SHUTDOWN_WAIT;
        while self.in_flight.load(Ordering::Acquire) > 0 && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        for sink in &self.sinks {
            if let Some(stop) = sink.stop.lock().take() {
                let _ = stop.send(());
            }
        }
        for sink in &self.sinks {
            let task = sink.task.lock().take();
            if let Some(mut task) = task
                && tokio::time::timeout_at(deadline, &mut task).await.is_err()
            {
                task.abort();
                tracing::warn!(
                    sink = sink.name,
                    "export: shutdown came before every exchange was delivered; they wait in the spool for the next start"
                );
            }
        }
    }
}

fn refused(e: &Refused) {
    count("spool", "refused", 1);
    tracing::error!(error = %e, "export: request refused because the exchange could not be kept");
}

impl CaptureSink for Exporter {
    fn hold(self: Arc<Self>, client_id: &str, host: &str, path: &str, trace_id: &str) -> Result<CaptureHold, String> {
        let head = Head {
            source: "forward".into(),
            client_id: client_id.to_string(),
            endpoint: path.to_string(),
            started_at: timestamp(Timestamp::now()),
            trace_id: trace_id.to_string(),
            host: host.to_string(),
        };
        let entry = self.spool.begin(&head).map_err(|e| {
            refused(&e);
            e.to_string()
        })?;
        let hold = self.hold_row();
        let writer = {
            let entry = entry.clone();
            let bodies = self.bodies;
            move |request: bool, data: Bytes| -> Option<WriteFuture> {
                if !bodies {
                    return None;
                }
                let entry = entry.clone();
                let kind = if request { Kind::Request } else { Kind::Response };
                let attempt = if request { 0 } else { 1 };
                Some(Box::pin(async move { entry.write(kind, attempt, data).await }))
            }
        };
        Ok(CaptureHold::new(writer, move |forwarded| {
            let record = forwarded_record(forwarded);
            tokio::spawn(async move {
                match serde_json::to_vec(&record) {
                    Ok(data) => {
                        if let Err(e) = entry.write(Kind::Finished, 1, Bytes::from(data)).await {
                            tracing::error!(id = %entry.id(), error = %e, "export spool: could not write a finished row; it is exported as interrupted after a restart");
                        }
                    }
                    Err(e) => tracing::error!(error = %e, "export: could not serialize a finished row"),
                }
                seal(entry, Some(hold));
            });
        }))
    }
}

/// The row of a forward-proxy capture, without its bodies.
fn forwarded_record(f: Forwarded) -> FinishedRecord {
    let usage = if f.observed.complete { f.observed.usage } else { TokenUsage::default() };
    let session_source = if f.observed.session_key.is_some() { SESSION_SOURCE } else { "" };
    let model = f.observed.model.unwrap_or_default();
    let finished = f.started_at + SignedDuration::from_millis(f.latency_ms as i64);
    let row = Exchange {
        started_at: timestamp(f.started_at),
        finished_at: timestamp(finished),
        trace_id: f.trace_id,
        client_id: f.client_id,
        session_key: f.observed.session_key.unwrap_or_default(),
        session_source: session_source.to_string(),
        provider: f.host,
        account_kind: "forward-proxy".to_string(),
        model: model.clone(),
        upstream_model: model,
        client_endpoint: f.path.clone(),
        endpoint: f.path,
        status: f.status,
        latency_ms: f.latency_ms,
        streamed: f.response.sse,
        input_tokens: usage.input,
        output_tokens: usage.output,
        cached_tokens: usage.cached,
        tool_calls: f.observed.tool_calls,
        error: truncate(f.error.unwrap_or_default(), MAX_ERROR_BYTES).0,
        ..Default::default()
    };
    FinishedRecord { row, sse: f.response.sse, request_coding: f.request.coding, response_coding: f.response.coding }
}

/// What the forward proxy saw of a body besides its bytes, which are in the spool.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BodyInfo {
    pub sse: bool,
    /// The `Content-Encoding` header, when there is one.
    pub coding: Option<String>,
}

#[cfg(test)]
mod tests;

/// Helpers for tests elsewhere that export.
#[cfg(test)]
pub(crate) mod testing {
    use serde_json::Value;
    use wiremock::matchers::{body_string_contains, method};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    /// A spool directory of its own, left behind in the temporary directory.
    pub fn spool() -> std::path::PathBuf {
        tempfile::tempdir().unwrap().keep()
    }

    /// Have a mock ClickHouse report an export table with every column.
    pub async fn clickhouse_columns(s: &MockServer) {
        Mock::given(method("POST"))
            .and(body_string_contains("system.columns"))
            .respond_with(ResponseTemplate::new(200).set_body_string("id\nrequest\nrequest_encoding\nresponse\nresponse_encoding\nengine:ReplacingMergeTree SETTINGS non_replicated_deduplication_window = 1000"))
            .with_priority(1)
            .mount(s)
            .await;
    }

    /// The rows a mock ClickHouse was given to insert.
    pub async fn inserted_rows(s: &MockServer) -> Vec<Value> {
        s.received_requests()
            .await
            .unwrap_or_default()
            .iter()
            .filter(|r| r.url.query_pairs().any(|(k, v)| k == "query" && v.starts_with("INSERT")))
            .flat_map(|r| String::from_utf8_lossy(&r.body).lines().map(|l| serde_json::from_str(l).unwrap()).collect::<Vec<Value>>())
            .collect()
    }
}
