//! The capture of model requests on an intercepted host. Forwarding hands
//! each request's heads and frames to a capture task of its own, through a
//! queue bounded by bytes, and never waits for it. The capture task reads
//! the model, session and usage from the bodies and submits one
//! [`Forwarded`] to the [`CaptureSink`]. The bodies themselves go to the
//! sink's spool before each frame moves on ([`Tap::spool`]).

pub(crate) mod coding;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use bytes::Bytes;
use http::HeaderMap;
use jiff::Timestamp;
use opentelemetry::{KeyValue, metrics::Counter};
use parking_lot::Mutex;
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader, DuplexStream};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio::time::Instant;

use self::coding::Coding;
use crate::catalog::ModelCatalog;
use crate::context::SessionId;
use crate::db::{Db, RequestRecord};
use crate::export::BodyInfo;
use crate::export::spool::WriteFuture;
use crate::proxy::TokenUsage;

/// The model calls of the Code Assist API: only these are captured.
const MODEL_PATHS: [&str; 2] = ["/v1internal:streamGenerateContent", "/v1internal:generateContent"];
/// Bytes of frames waiting for the capture task, both directions together.
pub(super) const QUEUE_LIMIT: usize = 8 * 1024 * 1024;
/// The most of one SSE event, or of a JSON response, read for metadata.
const MAX_JSON_SCAN: usize = 4 * 1024 * 1024;
/// The longest model or session identifier kept.
const MAX_FIELD: usize = 256;
const MAX_TOOL_CALLS: usize = 256;
const MAX_TOOL_NAME: usize = 128;
pub(crate) const SESSION_SOURCE: &str = "cloud-code";
/// A key longer than this is never one of the keys the scanner looks for.
const MAX_KEY: usize = 16;
const DECODE_CHUNK: usize = 16 * 1024;
/// Leave room for compression framing when the decoded body fits its budget.
const CODED_FRAMING_ALLOWANCE: usize = 64 * 1024;

/// One captured request on an intercepted host.
#[derive(Debug, Clone)]
pub struct Forwarded {
    pub client_id: String,
    pub host: String,
    /// The path without its query string.
    pub path: String,
    /// Xolotl's own answer when it answered; otherwise the upstream's; 499
    /// when neither answered.
    pub status: u16,
    /// From the guard: the UTC start, and the time to the end of forwarding.
    pub started_at: Timestamp,
    pub latency_ms: u64,
    pub trace_id: String,
    /// What the bodies were, besides their bytes, which the sink spooled:
    /// `sse` for `text/event-stream`, and the `Content-Encoding`.
    pub request: BodyInfo,
    pub response: BodyInfo,
    pub observed: Observed,
    /// The API-equivalent cost of the usage, and the model's context window.
    /// [`LoggedCapture`] fills both from the model catalog; `None` when unknown.
    pub cost: Option<f64>,
    pub context_window: Option<i64>,
    /// Xolotl's own failure, or why the request ended early.
    pub error: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Observed {
    pub model: Option<String>,
    /// The session digest, never the raw value.
    pub session_key: Option<String>,
    pub usage: TokenUsage,
    /// One entry per call, repeats included.
    pub tool_calls: Vec<String>,
    /// False when a limit skipped anything this would have read.
    pub complete: bool,
}

impl Observed {
    /// The token counts to report: none from a partial reading.
    pub(crate) fn counted_usage(&self) -> TokenUsage {
        if self.complete { self.usage } else { TokenUsage::default() }
    }
}

pub trait CaptureSink: Send + Sync {
    /// Hold the sink open for one request, from admission until its row is
    /// written. Shutdown waits for every hold. `Err` says why the sink
    /// can't keep the request, which must then be refused.
    fn hold(self: Arc<Self>, client_id: &str, host: &str, path: &str, trace_id: &str) -> Result<CaptureHold, String>;
}

/// Spools one frame of the request (`true`) or the response: `None` when
/// the sink keeps no bodies.
pub type Writer = Arc<dyn Fn(bool, Bytes) -> Option<WriteFuture> + Send + Sync>;

/// Keeps the export open for one request's capture.
pub struct CaptureHold {
    writer: Writer,
    submit: Option<Box<dyn FnOnce(Forwarded) + Send>>,
}

impl CaptureHold {
    /// A hold whose frames go to `writer` and whose `submit` runs `f`.
    /// Dropping the hold without submitting drops `f`, which releases
    /// whatever it holds.
    pub fn new(
        writer: impl Fn(bool, Bytes) -> Option<WriteFuture> + Send + Sync + 'static,
        f: impl FnOnce(Forwarded) + Send + 'static,
    ) -> Self {
        Self { writer: Arc::new(writer), submit: Some(Box::new(f)) }
    }

    /// Spool one frame of the request (`true`) or the response.
    #[cfg(test)]
    pub fn write(&self, request: bool, data: Bytes) -> Option<WriteFuture> {
        (self.writer)(request, data)
    }

    /// Build the rows, queue them on every destination, then release the hold.
    /// Runs on the capture task and can't fail the request.
    pub fn submit(mut self, forwarded: Forwarded) {
        if let Some(submit) = self.submit.take() {
            submit(forwarded);
        }
    }
}

/// Writes the usage log from the same observation as the exchange export.
pub(crate) struct LoggedCapture {
    pub export: Arc<dyn CaptureSink>,
    pub db: Db,
    pub catalog: Arc<ModelCatalog>,
}

impl CaptureSink for LoggedCapture {
    fn hold(self: Arc<Self>, client_id: &str, host: &str, path: &str, trace_id: &str) -> Result<CaptureHold, String> {
        let export = self.export.clone().hold(client_id, host, path, trace_id)?;
        Ok(CaptureHold {
            writer: export.writer.clone(),
            submit: Some(Box::new(move |mut forwarded| {
                tokio::spawn(async move {
                    self.price(&mut forwarded);
                    if let Err(error) = self.db.log_request(&self.request_record(&forwarded)).await {
                        tracing::error!(%error, "failed to log forward-proxy request");
                    }
                    // The export hold stays active through the database write.
                    export.submit(forwarded);
                });
            })),
        })
    }
}

impl LoggedCapture {
    /// Price the request once, so the usage log and the export agree.
    fn price(&self, forwarded: &mut Forwarded) {
        let Some(model) = forwarded.observed.model.as_deref() else { return };
        let usage = forwarded.observed.counted_usage();
        let prices = self.catalog.forward_proxy_metadata(&forwarded.host, model);
        crate::telemetry::metrics().record_pricing_miss(&forwarded.host, model, &prices, usage);
        forwarded.cost = prices.values.cost(usage);
        forwarded.context_window = prices.values.max_input_tokens.and_then(|n| i64::try_from(n).ok());
    }

    fn request_record(&self, forwarded: &Forwarded) -> RequestRecord {
        let observed = &forwarded.observed;
        let usage = observed.counted_usage();
        RequestRecord {
            started_at: Some(forwarded.started_at.as_second()),
            client_id: Some(forwarded.client_id.clone()),
            provider: forwarded.host.clone(),
            model: observed.model.clone(),
            endpoint: forwarded.path.clone(),
            status: forwarded.status,
            input_tokens: usage.input,
            output_tokens: usage.output,
            cached_tokens: usage.cached,
            cache_write_tokens: usage.cache_write,
            api_equivalent_cost: forwarded.cost,
            latency_ms: forwarded.latency_ms as i64,
            trace_id: (!forwarded.trace_id.is_empty()).then(|| forwarded.trace_id.clone()),
            session_key: observed.session_key.clone(),
            forward_proxy: true,
            ..Default::default()
        }
    }
}

/// Whether a request on a capture host is a model call.
pub(super) fn is_model_request(method: &http::Method, path: &str) -> bool {
    method == http::Method::POST && MODEL_PATHS.contains(&path)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Direction {
    Request = 0,
    Response = 1,
}

/// What the capture needs of a head.
#[derive(Debug)]
pub(super) struct Head {
    status: Option<u16>,
    sse: bool,
    /// Identity or one supported coding. An error skips reading the body.
    encoding: Result<Option<Coding>, ()>,
    /// The `Content-Encoding` header as sent, for decoding the spooled body.
    coding: Option<String>,
}

impl Head {
    pub fn new(status: Option<u16>, headers: &HeaderMap) -> Self {
        let content_type = headers.get(http::header::CONTENT_TYPE).and_then(|v| v.to_str().ok()).unwrap_or_default();
        let sse = content_type.split(';').next().unwrap_or_default().trim().eq_ignore_ascii_case("text/event-stream");
        let mut codings = headers
            .get_all(http::header::CONTENT_ENCODING)
            .iter()
            .flat_map(|v| v.to_str().unwrap_or("unreadable").split(','))
            .map(str::trim)
            .filter(|coding| !coding.is_empty() && !coding.eq_ignore_ascii_case("identity"));
        // A single coding uses one decoder and produces only one decoded stream.
        let encoding = match codings.next() {
            None => Ok(None),
            Some(name) if codings.next().is_none() => Coding::parse(name).map(Some).ok_or(()),
            Some(_) => Err(()),
        };
        let coding: Vec<&str> =
            headers.get_all(http::header::CONTENT_ENCODING).iter().map(|v| v.to_str().unwrap_or("unreadable")).collect();
        let coding = (!coding.is_empty()).then(|| coding.join(", "));
        Self { status, sse, encoding, coding }
    }
}

enum Event {
    Head(Direction, Head),
    Frame(Direction, Bytes),
    End(Direction),
    Terminal(Terminal),
}

struct Terminal {
    status: u16,
    error: Option<String>,
    relayed: [u64; 2],
    queued: [u64; 2],
    started_at: Timestamp,
    latency_ms: u64,
}

/// Who and what a captured request is, known at admission.
pub(super) struct Admission {
    pub client_id: String,
    pub host: String,
    pub path: String,
    pub trace_id: String,
}

/// The forwarding side of one captured request. Every part of forwarding
/// holds a clone; the last one dropped sends the terminal event.
#[derive(Clone)]
pub(super) struct Tap {
    inner: Arc<Guard>,
}

struct Guard {
    tx: mpsc::UnboundedSender<Event>,
    writer: Writer,
    waiting: Arc<AtomicUsize>,
    overflow: AtomicBool,
    started_at: Timestamp,
    started: Instant,
    state: Mutex<GuardState>,
}

#[derive(Default)]
struct GuardState {
    relayed: [u64; 2],
    queued: [u64; 2],
    /// The status of the last response head.
    response_status: Option<u16>,
    outcome: Option<(u16, Option<String>)>,
}

impl Tap {
    /// Admit a request: take a hold from the sink, and start its capture task.
    /// `Err` when the sink can't keep the request: refuse it before forwarding.
    pub fn admit(sink: Arc<dyn CaptureSink>, admission: Admission, max_decoded: usize, requests: Counter<u64>) -> Result<Self, String> {
        let hold = sink.hold(&admission.client_id, &admission.host, &admission.path, &admission.trace_id)?;
        let writer = hold.writer.clone();
        let (tx, rx) = mpsc::unbounded_channel();
        let waiting = Arc::new(AtomicUsize::new(0));
        let task = CaptureTask { rx, waiting: waiting.clone(), max_decoded, requests, codings: [None, None] };
        tokio::spawn(task.run(hold, admission));
        let inner = Guard {
            tx,
            writer,
            waiting,
            overflow: AtomicBool::new(false),
            started_at: Timestamp::now(),
            started: Instant::now(),
            state: Mutex::new(GuardState::default()),
        };
        Ok(Self { inner: Arc::new(inner) })
    }

    /// The spool write of a frame, which must finish before the frame moves on.
    pub fn spool(&self, direction: Direction, data: Bytes) -> Option<WriteFuture> {
        (self.inner.writer)(direction == Direction::Request, data)
    }

    pub fn head(&self, direction: Direction, head: Head) {
        if direction == Direction::Response {
            self.inner.state.lock().response_status = head.status;
        }
        let _ = self.inner.tx.send(Event::Head(direction, head));
    }

    /// A data frame, already on its way to the other side.
    pub fn frame(&self, direction: Direction, data: &Bytes) {
        let len = data.len();
        let mut state = self.inner.state.lock();
        state.relayed[direction as usize] += len as u64;
        if self.inner.overflow.load(Ordering::Acquire) {
            return;
        }
        if self.inner.waiting.fetch_add(len, Ordering::AcqRel) + len > QUEUE_LIMIT {
            self.inner.waiting.fetch_sub(len, Ordering::AcqRel);
            self.inner.overflow.store(true, Ordering::Release);
            return;
        }
        state.queued[direction as usize] += len as u64;
        drop(state);
        let _ = self.inner.tx.send(Event::Frame(direction, data.clone()));
    }

    pub fn end(&self, direction: Direction) {
        let _ = self.inner.tx.send(Event::End(direction));
    }

    /// The outcome of the request. The first one set is kept.
    pub fn finish(&self, status: u16, error: Option<String>) {
        self.inner.state.lock().outcome.get_or_insert((status, error));
    }

    /// The upstream's status, when its response head arrived.
    pub fn response_status(&self) -> Option<u16> {
        self.inner.state.lock().response_status
    }
}

impl Drop for Guard {
    fn drop(&mut self) {
        let state = std::mem::take(&mut *self.state.lock());
        let (status, error) = state
            .outcome
            .unwrap_or_else(|| (state.response_status.unwrap_or(499), Some("incomplete: the request ended without an outcome".to_owned())));
        let _ = self.tx.send(Event::Terminal(Terminal {
            status,
            error,
            relayed: state.relayed,
            queued: state.queued,
            started_at: self.started_at,
            latency_ms: self.started.elapsed().as_millis() as u64,
        }));
    }
}

struct CaptureTask {
    rx: mpsc::UnboundedReceiver<Event>,
    waiting: Arc<AtomicUsize>,
    max_decoded: usize,
    requests: Counter<u64>,
    /// The `Content-Encoding` of each direction's body.
    codings: [Option<String>; 2],
}

impl CaptureTask {
    async fn run(mut self, hold: CaptureHold, admission: Admission) {
        let mut bodies = [BodyInput::new(Direction::Request), BodyInput::new(Direction::Response)];
        let max_coded = self.max_decoded.saturating_add(CODED_FRAMING_ALLOWANCE);
        while let Some(event) = self.rx.recv().await {
            match event {
                Event::Head(direction, mut head) => {
                    self.codings[direction as usize] = head.coding.take();
                    bodies[direction as usize] = BodyInput::from_head(direction, head, self.max_decoded, max_coded)
                }
                Event::Frame(direction, data) => {
                    bodies[direction as usize].frame(&data, self.max_decoded).await;
                    self.waiting.fetch_sub(data.len(), Ordering::AcqRel);
                }
                Event::End(direction) => bodies[direction as usize].end(),
                Event::Terminal(terminal) => {
                    let [request, response] = bodies;
                    let bodies = [request.into_capture().await, response.into_capture().await];
                    let skipped = bodies.iter().any(|body| body.skipped);
                    let codings = std::mem::take(&mut self.codings);
                    let (forwarded, cut) = forwarded(admission, bodies, codings, &terminal);
                    let capture = if skipped {
                        "skipped"
                    } else if cut || !forwarded.observed.complete {
                        "cut"
                    } else {
                        "full"
                    };
                    self.requests.add(
                        1,
                        &[
                            KeyValue::new("host", forwarded.host.clone()),
                            KeyValue::new("status", i64::from(forwarded.status)),
                            KeyValue::new("capture", capture),
                        ],
                    );
                    hold.submit(forwarded);
                    return;
                }
            }
        }
    }
}

/// The request as the capture saw it, and whether reading it for metadata was cut short.
fn forwarded(admission: Admission, bodies: [BodyCapture; 2], codings: [Option<String>; 2], terminal: &Terminal) -> (Forwarded, bool) {
    let [request, response] = bodies;
    let lost = |d: Direction| terminal.relayed[d as usize] > terminal.queued[d as usize];
    let complete = request.complete() && response.complete() && !lost(Direction::Request) && !lost(Direction::Response);
    let error = terminal.error.clone().or_else(|| {
        // A capture gap can make a valid coded stream end early.
        let body = if request.decode_error && !lost(Direction::Request) {
            "request"
        } else if response.decode_error && !lost(Direction::Response) {
            "response"
        } else {
            return None;
        };
        Some(format!("capture_error: could not decode the {body} Content-Encoding"))
    });
    let observed = Observed {
        model: request.scanner.model.clone(),
        session_key: request.scanner.session.as_deref().map(|value| SessionId::sent(SESSION_SOURCE, value).key),
        usage: response.usage,
        tool_calls: response.tools.clone(),
        complete,
    };
    let cut = request.cut || response.cut || lost(Direction::Request) || lost(Direction::Response);
    let [request_coding, response_coding] = codings;
    let request = BodyInfo { sse: request.sse, coding: request_coding };
    let response = BodyInfo { sse: response.sse, coding: response_coding };
    let forwarded = Forwarded {
        client_id: admission.client_id,
        host: admission.host,
        path: admission.path,
        status: terminal.status,
        started_at: terminal.started_at,
        latency_ms: terminal.latency_ms,
        trace_id: admission.trace_id,
        request,
        response,
        observed,
        cost: None,
        context_window: None,
        error,
    };
    (forwarded, cut)
}

enum BodyInput {
    Plain(Box<BodyCapture>),
    Encoded {
        direction: Direction,
        sse: bool,
        input: Option<DuplexStream>,
        remaining: usize,
        input_cut: bool,
        ended: bool,
        capture: JoinHandle<Box<BodyCapture>>,
    },
}

impl BodyInput {
    fn new(direction: Direction) -> Self {
        Self::Plain(Box::new(BodyCapture::new(direction)))
    }

    fn from_head(direction: Direction, head: Head, max_decoded: usize, max_coded: usize) -> Self {
        let mut capture = Box::new(BodyCapture::new(direction));
        capture.sse = head.sse;
        let coding = match head.encoding {
            Ok(Some(coding)) => coding,
            Ok(None) => return Self::Plain(capture),
            Err(()) => {
                capture.skipped = true;
                capture.complete = false;
                capture.readable = false;
                return Self::Plain(capture);
            }
        };
        let (input, source) = tokio::io::duplex(DECODE_CHUNK);
        let worker = tokio::spawn(async move {
            let mut source = BufReader::new(source);
            // An empty HTTP body can still have a Content-Encoding header.
            if matches!(source.fill_buf().await, Ok([])) {
                return capture;
            }
            let mut decoder = coding.reader(source);
            let mut buf = [0; DECODE_CHUNK];
            loop {
                let room = max_decoded.saturating_sub(capture.decoded);
                // One extra byte distinguishes the exact limit from a cut.
                let read = room.saturating_add(1).min(buf.len());
                match decoder.read(&mut buf[..read]).await {
                    Ok(0) => {
                        capture.end();
                        break;
                    }
                    Ok(n) => {
                        capture.frame(&buf[..n], max_decoded);
                        if n > room {
                            break;
                        }
                        tokio::task::consume_budget().await;
                    }
                    Err(_) => {
                        capture.decode_error = true;
                        capture.mark_cut();
                        break;
                    }
                }
            }
            capture
        });
        Self::Encoded {
            direction,
            sse: head.sse,
            input: Some(input),
            remaining: max_coded,
            input_cut: false,
            ended: false,
            capture: worker,
        }
    }

    async fn frame(&mut self, data: &[u8], max_decoded: usize) {
        match self {
            Self::Plain(capture) => capture.frame(data, max_decoded),
            Self::Encoded { input, remaining, input_cut, .. } => {
                let Some(writer) = input else { return };
                let len = data.len().min(*remaining);
                *remaining -= len;
                *input_cut = len < data.len();
                if writer.write_all(&data[..len]).await.is_err() || *input_cut {
                    *input = None;
                }
            }
        }
    }

    fn end(&mut self) {
        match self {
            Self::Plain(capture) => capture.end(),
            Self::Encoded { input, ended, .. } => {
                *ended = true;
                *input = None;
            }
        }
    }

    async fn into_capture(self) -> BodyCapture {
        match self {
            Self::Plain(capture) => *capture,
            Self::Encoded { direction, sse, input, input_cut, ended, capture, .. } => {
                drop(input);
                match capture.await {
                    Ok(mut capture) => {
                        if input_cut {
                            capture.mark_cut();
                        }
                        // An early upstream response can end capture before the upload completes.
                        if input_cut || (direction == Direction::Request && !ended) {
                            capture.decode_error = false;
                        }
                        *capture
                    }
                    Err(_) => {
                        let mut capture = BodyCapture::new(direction);
                        capture.sse = sse;
                        capture.decode_error = true;
                        capture.mark_cut();
                        capture
                    }
                }
            }
        }
    }
}

/// One direction's body, as the capture task sees it.
struct BodyCapture {
    direction: Direction,
    /// Reading stopped short of the body's end.
    cut: bool,
    sse: bool,
    /// Whether the body is still read for metadata.
    readable: bool,
    /// The body is in a coding xolotl doesn't decode.
    skipped: bool,
    decode_error: bool,
    decoded: usize,
    scanner: Scanner,
    json: Vec<u8>,
    events: Sse,
    usage: TokenUsage,
    tools: Vec<String>,
    complete: bool,
}

impl BodyCapture {
    fn new(direction: Direction) -> Self {
        Self {
            direction,
            cut: false,
            sse: false,
            readable: true,
            skipped: false,
            decode_error: false,
            decoded: 0,
            scanner: Scanner::default(),
            json: Vec::new(),
            events: Sse::default(),
            usage: TokenUsage::default(),
            tools: Vec::new(),
            complete: true,
        }
    }

    fn frame(&mut self, data: &[u8], max_decoded: usize) {
        if self.skipped {
            self.cut |= !data.is_empty();
            return;
        }
        let room = max_decoded.saturating_sub(self.decoded);
        let data = if data.len() > room {
            self.mark_cut();
            &data[..room]
        } else {
            data
        };
        self.decoded += data.len();
        if !self.readable {
            return;
        }
        match (self.direction, self.sse) {
            (Direction::Request, _) => self.scanner.feed(data),
            (Direction::Response, true) => {
                for event in self.events.feed(data) {
                    observe(&event, &mut self.usage, &mut self.tools, &mut self.complete);
                }
            }
            (Direction::Response, false) => {
                if self.json.len() + data.len() > MAX_JSON_SCAN {
                    self.json = Vec::new();
                    self.complete = false;
                    self.readable = false;
                } else {
                    self.json.extend_from_slice(data);
                }
            }
        }
    }

    fn mark_cut(&mut self) {
        self.complete = false;
        self.cut = true;
    }

    fn end(&mut self) {
        if !self.readable {
            return;
        }
        match (self.direction, self.sse) {
            (Direction::Request, _) => {}
            (Direction::Response, true) => {
                if let Some(event) = self.events.finish() {
                    observe(&event, &mut self.usage, &mut self.tools, &mut self.complete);
                }
            }
            (Direction::Response, false) => {
                if let Ok(value) = serde_json::from_slice::<Value>(&self.json) {
                    observe(&value, &mut self.usage, &mut self.tools, &mut self.complete);
                }
            }
        }
    }

    /// Whether the metadata read from this body is whole: no limit skipped
    /// any of it, including a field the scanner dropped or an SSE event over
    /// the scan limit.
    fn complete(&self) -> bool {
        self.complete && !self.scanner.overflow && !self.events.skipped
    }
}

/// Read one Code Assist response, the JSON body or one SSE event: the last
/// `usageMetadata`, and each `functionCall`.
fn observe(value: &Value, usage: &mut TokenUsage, tools: &mut Vec<String>, complete: &mut bool) {
    let response = value.get("response").unwrap_or(value);
    if let Some(metadata) = response.get("usageMetadata").filter(|m| m.is_object()) {
        let count = |key: &str| metadata.get(key).and_then(Value::as_i64);
        let output = match (count("candidatesTokenCount"), count("thoughtsTokenCount")) {
            (None, None) => None,
            (candidates, thoughts) => Some(candidates.unwrap_or(0).saturating_add(thoughts.unwrap_or(0))),
        };
        *usage = TokenUsage { input: count("promptTokenCount"), output, cached: count("cachedContentTokenCount"), cache_write: None };
    }
    let candidates = response.get("candidates").and_then(Value::as_array).into_iter().flatten();
    let parts = candidates.filter_map(|c| c.pointer("/content/parts")?.as_array()).flatten();
    for name in parts.filter_map(|part| part.pointer("/functionCall/name")?.as_str()) {
        if tools.len() >= MAX_TOOL_CALLS {
            *complete = false;
            return;
        }
        tools.push(name.chars().take(MAX_TOOL_NAME).collect());
    }
}

/// The events of an SSE stream, each `data` parsed as JSON.
#[derive(Default)]
struct Sse {
    line: Vec<u8>,
    data: Vec<u8>,
    /// Lines of the current event are being dropped: it is over the limit.
    dropping: bool,
    /// An event was over the limit.
    skipped: bool,
}

impl Sse {
    fn feed(&mut self, mut chunk: &[u8]) -> Vec<Value> {
        let mut events = Vec::new();
        while let Some(end) = chunk.iter().position(|b| *b == b'\n') {
            self.push_line(&chunk[..end]);
            chunk = &chunk[end + 1..];
            let line = std::mem::take(&mut self.line);
            let line = line.strip_suffix(b"\r").unwrap_or(&line);
            if line.is_empty() {
                events.extend(self.dispatch());
            } else if let Some(data) = line.strip_prefix(b"data:") {
                let data = data.strip_prefix(b" ").unwrap_or(data);
                if !self.data.is_empty() {
                    self.data.push(b'\n');
                }
                self.data.extend_from_slice(data);
                if self.data.len() > MAX_JSON_SCAN {
                    self.data = Vec::new();
                    self.dropping = true;
                    self.skipped = true;
                }
            }
        }
        self.push_line(chunk);
        events
    }

    fn push_line(&mut self, bytes: &[u8]) {
        if self.dropping {
            return;
        }
        self.line.extend_from_slice(bytes);
        if self.line.len() > MAX_JSON_SCAN {
            self.line = Vec::new();
            self.dropping = true;
            self.skipped = true;
        }
    }

    fn dispatch(&mut self) -> Option<Value> {
        let dropping = std::mem::take(&mut self.dropping);
        let data = std::mem::take(&mut self.data);
        if dropping || data.is_empty() {
            return None;
        }
        serde_json::from_slice(&data).ok()
    }

    fn finish(&mut self) -> Option<Value> {
        let line = std::mem::take(&mut self.line);
        if !line.is_empty() {
            self.feed(&[line.as_slice(), b"\n"].concat());
        }
        self.dispatch()
    }
}

/// Reads the top-level `model` and the `request.session_id` or
/// `request.sessionId` string as a JSON object streams.
#[derive(Default)]
struct Scanner {
    depth: usize,
    /// For depths 1 and 2: whether the container is an object waiting for a key.
    expect_key: [bool; 3],
    is_object: [bool; 3],
    top_key: Option<Vec<u8>>,
    /// Depth 2 is the object under the top-level `request`.
    in_request: bool,
    request_key: Option<Vec<u8>>,
    string: Option<Capture>,
    in_string: bool,
    escape: bool,
    model: Option<String>,
    session: Option<String>,
    /// A field was longer than its limit.
    overflow: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Role {
    TopKey,
    RequestKey,
    Model,
    Session,
}

struct Capture {
    role: Role,
    bytes: Vec<u8>,
    overflow: bool,
}

impl Scanner {
    fn feed(&mut self, data: &[u8]) {
        for &byte in data {
            if self.in_string {
                self.string_byte(byte);
                continue;
            }
            match byte {
                b'"' => self.start_string(),
                b'{' | b'[' => {
                    let is_object = byte == b'{';
                    if self.depth == 1 && is_object && !self.expect_key[1] && self.top_key.as_deref() == Some(b"request") {
                        self.in_request = true;
                    }
                    self.depth += 1;
                    if self.depth <= 2 {
                        self.is_object[self.depth] = is_object;
                        self.expect_key[self.depth] = is_object;
                    }
                }
                b'}' | b']' => {
                    if self.depth == 2 {
                        self.in_request = false;
                    }
                    self.depth = self.depth.saturating_sub(1);
                }
                b':' if self.depth <= 2 => self.expect_key[self.depth] = false,
                b',' if self.depth <= 2 => self.expect_key[self.depth] = self.is_object[self.depth],
                _ => {}
            }
        }
    }

    fn start_string(&mut self) {
        self.in_string = true;
        let key = self.depth <= 2 && self.is_object[self.depth] && self.expect_key[self.depth];
        let role = match (self.depth, key) {
            (1, true) => Some(Role::TopKey),
            (2, true) if self.in_request => Some(Role::RequestKey),
            (1, false) if self.top_key.as_deref() == Some(b"model") => Some(Role::Model),
            (2, false) if self.in_request && matches!(self.request_key.as_deref(), Some(b"session_id" | b"sessionId")) => {
                Some(Role::Session)
            }
            _ => None,
        };
        self.string = role.map(|role| Capture { role, bytes: Vec::new(), overflow: false });
    }

    fn string_byte(&mut self, byte: u8) {
        if !self.escape && byte == b'"' {
            self.in_string = false;
            if let Some(capture) = self.string.take() {
                self.end_string(capture);
            }
            return;
        }
        self.escape = !self.escape && byte == b'\\';
        if let Some(capture) = &mut self.string {
            let limit = if matches!(capture.role, Role::TopKey | Role::RequestKey) { MAX_KEY } else { MAX_FIELD };
            if capture.bytes.len() < limit {
                capture.bytes.push(byte);
            } else {
                capture.overflow = true;
            }
        }
    }

    fn end_string(&mut self, capture: Capture) {
        let value = || -> Option<String> {
            let quoted = [b"\"".as_slice(), &capture.bytes, b"\""].concat();
            serde_json::from_slice(&quoted).ok()
        };
        match capture.role {
            Role::TopKey => self.top_key = (!capture.overflow).then(|| value().map(String::into_bytes)).flatten(),
            Role::RequestKey => self.request_key = (!capture.overflow).then(|| value().map(String::into_bytes)).flatten(),
            Role::Model | Role::Session if capture.overflow => self.overflow = true,
            Role::Model => self.model = value(),
            Role::Session => self.session = value(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::CatalogConfig;
    use crate::metadata::{Metadata, Override};

    struct Sink {
        tx: mpsc::UnboundedSender<Forwarded>,
    }

    impl CaptureSink for Sink {
        fn hold(self: Arc<Self>, _: &str, _: &str, _: &str, _: &str) -> Result<CaptureHold, String> {
            let tx = self.tx.clone();
            Ok(CaptureHold::new(|_, _| None, move |forwarded| tx.send(forwarded).unwrap()))
        }
    }

    fn headers(pairs: &[(&'static str, &'static str)]) -> HeaderMap {
        pairs.iter().map(|(k, v)| (http::HeaderName::from_static(k), http::HeaderValue::from_static(v))).collect()
    }

    fn admit() -> (Tap, mpsc::UnboundedReceiver<Forwarded>) {
        let (tx, rx) = mpsc::unbounded_channel();
        let admission = Admission { client_id: "c".into(), host: "h.example".into(), path: "/p".into(), trace_id: String::new() };
        let requests = opentelemetry::global::meter("test").u64_counter("test").build();
        (Tap::admit(Arc::new(Sink { tx }), admission, 64 * 1024 * 1024, requests).unwrap(), rx)
    }

    /// Frames for `body`, cut into pieces of at most `size`.
    fn frames(body: &[u8], size: usize) -> Vec<Bytes> {
        body.chunks(size).map(Bytes::copy_from_slice).collect()
    }

    const USAGE: &[u8] = b"{\"response\":{\"usageMetadata\":{\"promptTokenCount\":7,\"candidatesTokenCount\":1}}}";

    /// An SSE response of exactly `len` bytes, in events under the scan
    /// limit, whose usage comes last.
    fn response_of(len: usize) -> Vec<u8> {
        let last = [b"data: ".as_slice(), USAGE, b"\n\n"].concat();
        let mut body = Vec::new();
        let mut left = len - last.len();
        while left > 0 {
            let event = left.min(1024 * 1024);
            let pad = event.saturating_sub(b"data: {\"p\":\"\"}\n\n".len());
            let piece = if pad == 0 { vec![b'\n'; event] } else { [b"data: {\"p\":\"".as_slice(), &vec![b'x'; pad], b"\"}\n\n"].concat() };
            left -= piece.len();
            body.extend(piece);
        }
        body.extend(last);
        assert_eq!(body.len(), len);
        body
    }

    /// Queue every event before the capture task runs: the test's runtime
    /// runs it only once the test awaits.
    async fn capture(request: &[u8], response: &[u8]) -> Forwarded {
        let (tap, mut rx) = admit();
        tap.head(Direction::Request, Head::new(None, &headers(&[("content-type", "application/json")])));
        for frame in frames(request, 64 * 1024) {
            tap.frame(Direction::Request, &frame);
        }
        tap.end(Direction::Request);
        tap.head(Direction::Response, Head::new(Some(200), &headers(&[("content-type", "text/event-stream")])));
        for frame in frames(response, 64 * 1024) {
            tap.frame(Direction::Response, &frame);
        }
        tap.end(Direction::Response);
        tap.finish(200, None);
        drop(tap);
        rx.recv().await.unwrap()
    }

    /// Each case: the model, its `usageMetadata`, whether the reading was
    /// complete, and the cost and context window of both rows.
    #[tokio::test]
    async fn the_usage_log_and_the_export_carry_the_same_price() {
        let priced = Override {
            values: Metadata {
                max_input_tokens: Some(1000),
                input_cost_per_token: Some(0.01),
                output_cost_per_token: Some(0.02),
                ..Default::default()
            },
            ..Default::default()
        };
        let cfg = CatalogConfig { metadata: [("h.example/priced".to_string(), priced)].into(), ..Default::default() };
        let db = Db::in_memory().await.unwrap();
        let (tx, mut rx) = mpsc::unbounded_channel();
        let catalog = Arc::new(ModelCatalog::new(cfg, Default::default()));
        let logged = Arc::new(LoggedCapture { export: Arc::new(Sink { tx }), db: db.clone(), catalog });
        const TOKENS: &str = r#""promptTokenCount":7,"candidatesTokenCount":1"#;
        const CACHED: &str = r#""promptTokenCount":7,"cachedContentTokenCount":4,"candidatesTokenCount":1"#;
        for (model, usage, complete, cost, window) in [
            ("priced", TOKENS, true, Some(0.09), Some(1000)),
            // A priced model without a rate for cache reads.
            ("priced", CACHED, true, None, Some(1000)),
            ("priced", "", true, None, Some(1000)),
            ("priced", TOKENS, false, None, Some(1000)),
            ("unknown", TOKENS, true, None, None),
        ] {
            let request = format!(r#"{{"model":"{model}"}}"#);
            let response = format!("data: {{\"response\":{{\"usageMetadata\":{{{usage}}}}}}}\n\n");
            let mut forwarded = capture(request.as_bytes(), response.as_bytes()).await;
            forwarded.observed.complete = complete;
            logged.clone().hold("c", "h.example", "/p", "").unwrap().submit(forwarded);

            // The export is submitted after the usage log is written.
            let exported = rx.recv().await.unwrap();
            let logged_cost: Option<f64> = sqlx::query_scalar("SELECT api_equivalent_cost FROM request_log ORDER BY id DESC LIMIT 1")
                .fetch_one(&db.pool)
                .await
                .unwrap();
            let case = format!("{model} {{{usage}}} complete={complete}");
            assert_eq!(exported.cost, logged_cost, "{case}");
            assert_eq!(exported.cost.map(|c| (c * 1e9).round()), cost.map(|c: f64| (c * 1e9).round()), "{case}");
            assert_eq!(exported.context_window, window, "{case}");
        }
    }

    #[tokio::test]
    async fn a_response_that_fills_the_queue_is_complete_and_one_more_byte_is_cut() {
        let request = br#"{"model":"m"}"#;
        let full = capture(request, &response_of(QUEUE_LIMIT - request.len())).await;
        assert!(full.response.sse);
        assert!(full.observed.complete);
        assert_eq!(full.observed.usage.input, Some(7));

        let cut = capture(request, &response_of(QUEUE_LIMIT - request.len() + 1)).await;
        assert!(!cut.observed.complete, "the reader lost bytes");
        assert_eq!(cut.observed.usage, TokenUsage::default(), "no token counts from a cut response");
        assert_eq!(cut.observed.model.as_deref(), Some("m"));
    }

    #[tokio::test]
    async fn metadata_a_reader_skipped_leaves_the_observation_incomplete() {
        // An SSE event over the scan limit, then an ordinary usage event.
        let oversized = [b"data: ".as_slice(), &vec![b'x'; MAX_JSON_SCAN + 1], b"\n\n"].concat();
        let response = [oversized, [b"data: ".as_slice(), USAGE, b"\n\n"].concat()].concat();
        let row = capture(br#"{"model":"m"}"#, &response).await;
        assert_eq!(row.observed.usage.input, Some(7), "the later event is still read");
        assert!(!row.observed.complete, "a skipped event leaves the token counts partial");

        // A `model` longer than its limit.
        let request = format!(r#"{{"model":"{}"}}"#, "m".repeat(MAX_FIELD + 1));
        let row = capture(request.as_bytes(), &[b"data: ".as_slice(), USAGE, b"\n\n"].concat()).await;
        assert_eq!(row.observed.model, None);
        assert!(!row.observed.complete);

        // Without either, the same exchange is complete.
        let row = capture(br#"{"model":"m"}"#, &[b"data: ".as_slice(), USAGE, b"\n\n"].concat()).await;
        assert!(row.observed.complete);
    }

    #[test]
    fn reading_cut_short_in_either_direction_marks_the_capture_cut() {
        for cut_request in [true, false] {
            let body = |direction, cut: bool| {
                let mut body = BodyCapture::new(direction);
                body.frame(if cut { b"0123456789" } else { b"{}" }, 4);
                body.end();
                body
            };
            let (request, response) = (body(Direction::Request, cut_request), body(Direction::Response, !cut_request));
            let relayed = [if cut_request { 10 } else { 2 }, if cut_request { 2 } else { 10 }];
            let terminal = Terminal { status: 200, error: None, relayed, queued: relayed, started_at: Timestamp::now(), latency_ms: 0 };
            let admission = Admission { client_id: "c".into(), host: "h.example".into(), path: "/p".into(), trace_id: String::new() };
            let (row, cut) = forwarded(admission, [request, response], [None, Some("gzip".into())], &terminal);
            assert!(cut, "cut request: {cut_request}");
            assert!(!row.observed.complete);
            assert_eq!(row.response.coding.as_deref(), Some("gzip"));
        }
    }

    #[tokio::test]
    async fn unknown_codings_are_not_read_and_are_passed_on_for_the_export() {
        let (tap, mut rx) = admit();
        tap.head(Direction::Request, Head::new(None, &headers(&[("content-type", "application/json"), ("content-encoding", "unknown")])));
        tap.frame(Direction::Request, &Bytes::from_static(b"opaque"));
        tap.end(Direction::Request);
        tap.head(Direction::Response, Head::new(Some(200), &headers(&[("content-type", "application/json")])));
        tap.frame(Direction::Response, &Bytes::from_static(USAGE));
        tap.end(Direction::Response);
        tap.finish(200, None);
        drop(tap);
        let row = rx.recv().await.unwrap();
        assert_eq!(row.request.coding.as_deref(), Some("unknown"), "the export decodes, or keeps the bytes as sent");
        assert_eq!(row.observed.usage.input, Some(7));
        assert!(!row.observed.complete, "the coded request was not read");

        // A plain body is read for metadata.
        let (tap, mut rx) = admit();
        tap.head(Direction::Response, Head::new(Some(200), &headers(&[])));
        tap.frame(Direction::Response, &Bytes::from_static(USAGE));
        tap.end(Direction::Response);
        tap.finish(200, None);
        drop(tap);
        let row = rx.recv().await.unwrap();
        assert_eq!(row.response.coding, None);
        assert_eq!(row.observed.usage.output, Some(1));
        assert!(row.observed.complete);
    }

    async fn encode(name: &str, body: &[u8]) -> Vec<u8> {
        use async_compression::tokio::write::{BrotliEncoder, GzipEncoder, ZlibEncoder, ZstdEncoder};
        use tokio::io::AsyncWrite;

        let mut compressed = Vec::new();
        let mut encoder: Box<dyn AsyncWrite + Unpin + Send> = match name {
            "gzip" | "x-gzip" => Box::new(GzipEncoder::new(&mut compressed)),
            "deflate" => Box::new(ZlibEncoder::new(&mut compressed)),
            "br" => Box::new(BrotliEncoder::new(&mut compressed)),
            "zstd" => Box::new(ZstdEncoder::new(&mut compressed)),
            _ => panic!("unknown fixture coding"),
        };
        encoder.write_all(body).await.unwrap();
        encoder.shutdown().await.unwrap();
        drop(encoder);
        compressed
    }

    async fn coded_response(head: Head, wire: &[u8], max_decoded: usize, max_coded: usize) -> BodyCapture {
        let mut body = BodyInput::from_head(Direction::Response, head, max_decoded, max_coded);
        for chunk in wire.chunks(3) {
            body.frame(chunk, max_decoded).await;
        }
        body.end();
        body.into_capture().await
    }

    #[tokio::test]
    async fn each_supported_encoding_decodes_at_the_exact_budget() {
        let head = |fields: &[(&'static str, &'static str)]| Head::new(Some(200), &headers(fields));
        for name in ["gzip", "x-gzip", "deflate", "br", "zstd"] {
            let compressed = encode(name, USAGE).await;
            let decoded = coded_response(head(&[("content-encoding", name)]), &compressed, USAGE.len(), 1024).await;
            assert!(decoded.complete(), "{name}");
            assert_eq!(decoded.usage.input, Some(7), "{name}");
            assert!(!decoded.cut);
            assert_eq!(coding::decode(name, &compressed).await.as_deref(), Some(USAGE), "{name}");
        }

        // A gzip body can have several members within the single HTTP coding.
        let midpoint = USAGE.len() / 2;
        let members = [encode("gzip", &USAGE[..midpoint]).await, encode("gzip", &USAGE[midpoint..]).await].concat();
        let decoded = coded_response(head(&[("content-encoding", "GZIP"), ("content-encoding", "identity")]), &members, 1024, 1024).await;
        assert!(decoded.complete());
        assert_eq!(decoded.usage.input, Some(7));
        assert_eq!(coding::decode("GZIP, identity", &members).await.as_deref(), Some(USAGE));
    }

    #[tokio::test]
    async fn stacked_codings_skip_body_capture_and_metadata() {
        let encoded = encode("br", &encode("gzip", USAGE).await).await;
        for fields in [headers(&[("content-encoding", "gzip, br")]), headers(&[("content-encoding", "gzip"), ("content-encoding", "br")])] {
            let body = coded_response(Head::new(Some(200), &fields), &encoded, 1024, 1024).await;
            assert!(body.skipped);
            assert_eq!(body.decoded, 0);
            assert!(!body.complete());
            assert!(!body.decode_error);
            assert_eq!(body.usage, TokenUsage::default());
            assert!(body.cut);
            assert_eq!(coding::decode("gzip, br", &encoded).await, None, "the export keeps stacked codings as sent");
        }
    }

    #[tokio::test]
    async fn an_empty_coded_body_has_no_decode_error_or_cut() {
        for name in ["gzip", "x-gzip", "deflate", "br", "zstd"] {
            let head = Head::new(Some(503), &headers(&[("content-encoding", name)]));
            let body = coded_response(head, b"", 1024, 1024).await;
            assert!(body.complete(), "{name}");
            assert!(!body.decode_error, "{name}");
            assert!(!body.cut, "{name}");
        }
    }

    #[tokio::test]
    async fn the_decoded_limit_and_invalid_codings_mark_the_reading_cut() {
        let head = || Head::new(Some(200), &headers(&[("content-encoding", "gzip")]));
        let compressed = encode("gzip", USAGE).await;
        let limit = USAGE.len() - 1;
        let bounded = coded_response(head(), &compressed, limit, 1024).await;
        assert!(!bounded.complete());
        assert!(!bounded.decode_error);
        assert_eq!(bounded.usage, TokenUsage::default());
        assert!(bounded.cut);

        let corrupt = &compressed[..compressed.len() - 1];
        let decoded = coded_response(head(), corrupt, 1024, 1024).await;
        assert!(!decoded.complete());
        assert!(decoded.decode_error && decoded.cut);
        assert_eq!(coding::decode("gzip", corrupt).await, None, "the export keeps a body that doesn't decode as sent");

        let mut plain = BodyCapture::new(Direction::Response);
        plain.frame(USAGE, limit);
        plain.end();
        assert!(!plain.complete() && plain.cut);
    }

    #[tokio::test]
    async fn the_coded_input_budget_applies_even_before_any_output() {
        let head = || Head::new(Some(200), &headers(&[("content-encoding", "deflate")]));
        let empty = encode("deflate", b"").await;
        let ordinary = encode("deflate", USAGE).await;
        let wire = [empty.as_slice(), ordinary.as_slice()].concat();

        let exact = coded_response(head(), &empty, 1024, empty.len()).await;
        assert!(exact.complete() && !exact.decode_error && !exact.cut);
        let full = coded_response(head(), &wire, 1024, wire.len()).await;
        assert!(full.complete());
        assert_eq!(full.usage.input, Some(7));

        // Stop at the first member's end or just before its trailer completes.
        for max_coded in [empty.len(), empty.len() - 1] {
            let body = coded_response(head(), &wire, 1024, max_coded).await;
            assert_eq!(body.decoded, 0);
            assert!(!body.complete() && !body.decode_error && body.cut);
        }
    }

    #[tokio::test]
    async fn exports_decode_errors_and_preserves_the_forwarding_outcome() {
        use crate::export::{Exporter, Sink};

        let (tx, mut rx) = mpsc::unbounded_channel();
        let dir = tempfile::tempdir().unwrap();
        let exporter = Exporter::new(
            dir.path(),
            1 << 30,
            vec![Sink::new("test", true, |mut queue| async move {
                while let Some(batch) = queue.next(1, usize::MAX).await {
                    for ready in &batch {
                        for row in &ready.rows {
                            tx.send(row.as_ref().clone()).unwrap();
                        }
                    }
                    queue.done(&batch);
                }
            })],
        )
        .unwrap();
        let compressed = encode("gzip", USAGE).await;
        let without_trailer = &compressed[..compressed.len() - 1];
        let mut invalid_gzip = compressed.clone();
        invalid_gzip[3] |= 0x20; // RFC 1952 reserves bits 5–7 of FLG.
        let refusal = br#"{"error":{"message":"upstream refused the upload"}}"#;
        let request_decode_error = "capture_error: could not decode the request Content-Encoding";
        let response_decode_error = "capture_error: could not decode the response Content-Encoding";
        let request_export_error = "capture_error: could not decode the request Content-Encoding \"gzip\"";
        let response_export_error = "capture_error: could not decode the response Content-Encoding \"gzip\"";
        let upstream_read_error = "proxy_error: upstream read failed";
        for (wire, direction, frame_lost, ended, forwarding_error, expected) in [
            (without_trailer, Direction::Request, false, true, None, request_decode_error),
            (without_trailer, Direction::Response, false, true, None, response_decode_error),
            (&invalid_gzip, Direction::Response, false, true, None, response_decode_error),
            // A frame the reader lost: the export decodes the whole spooled body itself.
            (without_trailer, Direction::Request, true, true, None, request_export_error),
            (without_trailer, Direction::Response, true, true, None, response_export_error),
            (without_trailer, Direction::Response, false, true, Some(upstream_read_error), upstream_read_error),
            (without_trailer, Direction::Request, false, false, None, "invalid_request_error: upstream refused the upload"),
        ] {
            let mut bodies = [BodyCapture::new(Direction::Request), BodyCapture::new(Direction::Response)];
            let head = Head::new(None, &headers(&[("content-encoding", "gzip")]));
            let mut body = BodyInput::from_head(direction, head, 1024, 1024);
            body.frame(wire, 1024).await;
            if ended {
                body.end();
            }
            bodies[direction as usize] = body.into_capture().await;

            let status = if ended {
                200
            } else {
                let response = &mut bodies[Direction::Response as usize];
                response.frame(refusal, 1024);
                response.end();
                400
            };
            let mut queued = [0; 2];
            queued[direction as usize] = wire.len() as u64;
            if !ended {
                queued[Direction::Response as usize] = refusal.len() as u64;
            }
            let mut relayed = queued;
            relayed[direction as usize] += u64::from(frame_lost);
            let terminal = Terminal {
                status,
                error: forwarding_error.map(str::to_owned),
                relayed,
                queued,
                started_at: Timestamp::now(),
                latency_ms: 0,
            };
            let admission =
                Admission { client_id: "c".into(), host: "h.example".into(), path: MODEL_PATHS[1].into(), trace_id: String::new() };
            let mut codings = [None, None];
            codings[direction as usize] = Some("gzip".to_string());
            let (row, cut) = forwarded(admission, bodies, codings, &terminal);
            assert!(cut && !row.observed.complete);
            let hold = exporter.clone().hold("c", "h.example", MODEL_PATHS[1], "").unwrap();
            // The bodies as relayed, which the export keeps whole.
            if let Some(w) = hold.write(direction == Direction::Request, Bytes::copy_from_slice(wire)) {
                w.await.unwrap();
            }
            if !ended && let Some(w) = hold.write(false, Bytes::from_static(refusal)) {
                w.await.unwrap();
            }
            hold.submit(row);
            let row =
                tokio::time::timeout(std::time::Duration::from_secs(2), rx.recv()).await.expect("capture enqueues an exchange").unwrap();
            assert!(row.error.starts_with(expected), "{} != {expected}", row.error);
            let (kept, encoding) = match direction {
                Direction::Request => (&row.request, &row.request_encoding),
                Direction::Response => {
                    assert!(row.output.is_empty() && row.output_text.is_empty());
                    assert_eq!((row.input_tokens, row.output_tokens, row.cached_tokens, row.cache_write_tokens), (None, None, None, None));
                    (&row.response, &row.response_encoding)
                }
            };
            assert_eq!(encoding, crate::export::BASE64);
            assert_eq!(base64::Engine::decode(&base64::engine::general_purpose::STANDARD, kept).unwrap(), wire);
        }
    }

    #[tokio::test]
    async fn a_failed_decoder_task_keeps_the_exchange_capture() {
        let capture = tokio::spawn(std::future::pending());
        capture.abort();
        let input = BodyInput::Encoded {
            direction: Direction::Response,
            sse: true,
            input: None,
            remaining: 1024,
            input_cut: false,
            ended: false,
            capture,
        };
        let body = input.into_capture().await;
        assert!(body.decode_error);
        assert!(!body.complete());
        assert!(body.sse && body.cut);
    }

    #[tokio::test]
    async fn a_guard_dropped_without_an_outcome_reports_it() {
        let (tap, mut rx) = admit();
        drop(tap);
        let row = rx.recv().await.unwrap();
        assert_eq!(row.status, 499);
        assert_eq!(row.error.as_deref(), Some("incomplete: the request ended without an outcome"));

        let (tap, mut rx) = admit();
        tap.head(Direction::Response, Head::new(Some(200), &headers(&[])));
        tap.clone().finish(200, Some("proxy_error: first".into()));
        tap.finish(502, Some("second".into()));
        drop(tap);
        let row = rx.recv().await.unwrap();
        assert_eq!((row.status, row.error.as_deref()), (200, Some("proxy_error: first")));
    }

    #[test]
    fn the_scanner_reads_only_the_top_level_model_and_request_session() {
        let scan = |body: &[u8], step: usize| {
            let mut scanner = Scanner::default();
            for chunk in body.chunks(step) {
                scanner.feed(chunk);
            }
            (scanner.model, scanner.session, scanner.overflow)
        };
        let body = r#" {"contents":[{"model":"no"}],"request":{"x":{"session_id":"no"},"session_id":"s\"1é","model":"no"},"model":"gémini","n":[1,{"model":"no"}]}"#;
        let body = body.as_bytes();
        for step in [1, 3, body.len()] {
            assert_eq!(scan(body, step), (Some("gémini".into()), Some("s\"1é".into()), false), "step {step}");
        }
        assert_eq!(scan(br#"[{"model":"no"}]"#, 1), (None, None, false));
        assert_eq!(scan(br#"{"model":7,"request":"session_id"}"#, 1), (None, None, false));
        assert_eq!(scan(br#"{"request":{"sessionId":"checkpoint-session"}}"#, 1), (None, Some("checkpoint-session".into()), false));
        assert_eq!(scan(br#"{"sessionId":"top","request":{"labels":{"sessionId":"nested"}}}"#, 1), (None, None, false));
        let long = format!(r#"{{"model":"{}"}}"#, "m".repeat(MAX_FIELD + 1));
        assert_eq!(scan(long.as_bytes(), 7), (None, None, true));
        let exact = format!(r#"{{"model":"{}"}}"#, "m".repeat(MAX_FIELD));
        assert_eq!(scan(exact.as_bytes(), 7).0.map(|m| m.len()), Some(MAX_FIELD));
    }

    #[test]
    fn sse_events_are_read_across_frames() {
        let stream = b"data: {\"response\":{\"candidates\":[{\"content\":{\"parts\":[{\"functionCall\":{\"name\":\"a\"}},{\"functionCall\":{\"name\":\"a\"}}]}}]}}\r\n\r\n: comment\n\ndata: {\"response\":{\"usageMetadata\":{\"promptTokenCount\":3,\"thoughtsTokenCount\":2}}}\n\ndata: {\"response\":{\"usageMetadata\":{\"promptTokenCount\":9}}}";
        for step in [1, 5, stream.len()] {
            let mut sse = Sse::default();
            let mut events: Vec<Value> = stream.chunks(step).flat_map(|chunk| sse.feed(chunk)).collect();
            events.extend(sse.finish());
            let (mut usage, mut tools, mut complete) = (TokenUsage::default(), Vec::new(), true);
            for event in &events {
                observe(event, &mut usage, &mut tools, &mut complete);
            }
            assert_eq!(events.len(), 3, "step {step}");
            assert_eq!(tools, ["a", "a"]);
            assert_eq!(usage, TokenUsage { input: Some(9), ..Default::default() }, "the last usageMetadata");
            assert!(complete && !sse.skipped);
        }
        let mut sse = Sse::default();
        let big = [b"data: ".as_slice(), &vec![b'x'; MAX_JSON_SCAN + 1], b"\n\ndata: {}\n\n"].concat();
        assert_eq!(sse.feed(&big).len(), 1, "the event after the oversized one is read");
        assert!(sse.skipped);
    }

    #[test]
    fn tool_calls_are_bounded() {
        let parts: Vec<Value> = (0..MAX_TOOL_CALLS + 1).map(|_| serde_json::json!({"functionCall": {"name": "n".repeat(200)}})).collect();
        let event = serde_json::json!({"response": {"candidates": [{"content": {"parts": parts}}]}});
        let (mut usage, mut tools, mut complete) = (TokenUsage::default(), Vec::new(), true);
        observe(&event, &mut usage, &mut tools, &mut complete);
        assert_eq!(tools.len(), MAX_TOOL_CALLS);
        assert_eq!(tools[0].len(), MAX_TOOL_NAME);
        assert!(!complete);
    }

    #[test]
    fn only_model_posts_are_captured() {
        assert!(is_model_request(&http::Method::POST, "/v1internal:streamGenerateContent"));
        assert!(is_model_request(&http::Method::POST, "/v1internal:generateContent"));
        assert!(!is_model_request(&http::Method::OPTIONS, "/v1internal:generateContent"));
        assert!(!is_model_request(&http::Method::POST, "/v1internal:countTokens"));
        assert!(!is_model_request(&http::Method::POST, "/v1internal:loadCodeAssist"));
    }
}
