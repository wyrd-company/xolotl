//! Interception against a local TLS origin, with certificates from the test PKI.

use std::sync::atomic::AtomicUsize;

use bytes::Bytes;
use futures::future::BoxFuture;
use http::{Request as HttpRequest, Response as HttpResponse};
use http_body_util::{BodyExt, Full, StreamBody, combinators::UnsyncBoxBody};
use hyper::body::{Frame, Incoming};
use hyper_util::rt::{TokioExecutor, TokioIo};
use rcgen::{BasicConstraints, CertificateParams, CertifiedIssuer, DnType, IsCa, KeyPair};
use tokio::sync::{mpsc, oneshot};
use tokio_rustls::rustls::pki_types::ServerName;

use super::*;
use crate::context::SessionId;
use crate::db::{INTERVAL_SECS, now};
use crate::forward_proxy::capture::{CaptureHold, Forwarded, LoggedCapture};
use crate::forward_proxy::testpki::TestPki;
use crate::server::tests::Harness;

type BoxError = Box<dyn std::error::Error + Send + Sync>;
type TestBody = UnsyncBoxBody<Bytes, BoxError>;
type Handler = Arc<dyn Fn(HttpRequest<Incoming>) -> BoxFuture<'static, HttpResponse<TestBody>> + Send + Sync>;

const MODEL_PATH: &str = "/v1internal:streamGenerateContent";
const UPSTREAM_TOKEN: &str = "Bearer ya29.upstream-fixture";
const REQUEST_BODY: &str = r#"{"model":"gemini-3-pro","project":"p","request":{"session_id":"sess-1","contents":[{"role":"user","parts":[{"text":"PING!"}]}],"generationConfig":{"model":"not-this"}}}"#;
const SSE_BODY: &str = concat!(
    "data: {\"response\":{\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"PONG\"}]}}]},\"traceId\":\"t\"}\r\n\r\n",
    "data: {\"response\":{\"candidates\":[{\"content\":{\"parts\":[{\"functionCall\":{\"name\":\"read_file\",\"args\":{}}}]},\"finishReason\":\"STOP\"}],",
    "\"usageMetadata\":{\"promptTokenCount\":10,\"candidatesTokenCount\":3,\"thoughtsTokenCount\":2,\"cachedContentTokenCount\":4}},\"traceId\":\"t\"}\r\n\r\n",
);

fn full(body: impl Into<Bytes>) -> TestBody {
    Full::new(body.into()).map_err(|never| match never {}).boxed_unsync()
}

async fn gzip(body: &str) -> Vec<u8> {
    let mut encoder = async_compression::tokio::write::GzipEncoder::new(Vec::new());
    encoder.write_all(body.as_bytes()).await.unwrap();
    encoder.shutdown().await.unwrap();
    encoder.into_inner()
}

/// A CA of the test's own.
fn ca(name: &str) -> CertifiedIssuer<'static, KeyPair> {
    let mut params = CertificateParams::new(Vec::<String>::new()).unwrap();
    params.distinguished_name.push(DnType::CommonName, name);
    params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    CertifiedIssuer::self_signed(params, generate_p256_key()).unwrap()
}

/// What the origin received.
#[derive(Debug, Clone)]
struct Seen {
    method: String,
    target: String,
    /// `:authority` over HTTP/2; over HTTP/1.1, an absolute-form target's.
    authority: Option<String>,
    version: http::Version,
    headers: http::HeaderMap,
    body: Bytes,
}

/// A local TLS origin for the capture host, its certificate from a CA of its own.
struct Origin {
    address: SocketAddr,
    ca: CertificateDer<'static>,
    handshakes: Arc<AtomicUsize>,
}

/// Which requests an origin resets instead of answering.
type Refuse = fn(&HttpRequest<Incoming>) -> bool;

impl Origin {
    async fn start(alpn: &[&[u8]], handler: Handler) -> Self {
        Self::start_refusing(alpn, handler, |_| false).await
    }

    /// An origin that resets each request `refuse` picks out: over HTTP/2,
    /// hyper resets the stream when the service fails.
    async fn start_refusing(alpn: &[&[u8]], handler: Handler, refuse: Refuse) -> Self {
        let ca = ca("origin test CA");
        let leaf = CertificateParams::new(vec![CAPTURE.to_owned(), OAUTH.to_owned()]).unwrap();
        let key = generate_p256_key();
        let leaf = leaf.signed_by(&key, &ca).unwrap();
        let mut tls = crate::forward_proxy::server_tls()
            .with_no_client_auth()
            .with_single_cert(vec![leaf.der().clone()], PrivateKeyDer::try_from(key.serialize_der()).unwrap())
            .unwrap();
        tls.alpn_protocols = alpn.iter().map(|p| p.to_vec()).collect();
        let acceptor = TlsAcceptor::from(Arc::new(tls));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let handshakes = Arc::new(AtomicUsize::new(0));
        let count = handshakes.clone();
        tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else { return };
                let (acceptor, handler, count) = (acceptor.clone(), handler.clone(), count.clone());
                tokio::spawn(async move {
                    let Ok(stream) = acceptor.accept(stream).await else { return };
                    count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    let service = hyper::service::service_fn(move |request| {
                        let response = (!refuse(&request)).then(|| handler(request));
                        async move {
                            match response {
                                Some(response) => Ok(response.await),
                                None => Err(std::io::Error::other("the origin refused the request")),
                            }
                        }
                    });
                    let _ = hyper_util::server::conn::auto::Builder::new(TokioExecutor::new())
                        .serve_connection_with_upgrades(TokioIo::new(stream), service)
                        .await;
                });
            }
        });
        Self { address, ca: ca.der().clone(), handshakes }
    }
}

/// Records each request, and answers the model path with [`SSE_BODY`].
fn recording(seen: Arc<Mutex<Vec<Seen>>>) -> Handler {
    Arc::new(move |request: HttpRequest<Incoming>| {
        let seen = seen.clone();
        Box::pin(async move {
            let (parts, body) = request.into_parts();
            let body = body.collect().await.unwrap().to_bytes();
            let target = parts.uri.path_and_query().unwrap().to_string();
            seen.lock().unwrap().push(Seen {
                method: parts.method.to_string(),
                target: target.clone(),
                authority: parts.uri.authority().map(|a| a.to_string()),
                version: parts.version,
                headers: parts.headers,
                body,
            });
            let builder = HttpResponse::builder()
                .header("x-goog-safety", "checked")
                .header("set-cookie", "upstream=1")
                .header("alt-svc", "h3=\":443\"; ma=2592000");
            if target.starts_with(MODEL_PATH) {
                let builder = builder.header("content-type", "text/event-stream");
                if target.ends_with("&compressed=1") {
                    builder.header("content-encoding", "gzip").body(full(gzip(SSE_BODY).await)).unwrap()
                } else {
                    builder.body(full(SSE_BODY)).unwrap()
                }
            } else if target.starts_with("/gzip") {
                // An opaque coded body: forwarded as sent.
                builder
                    .header("content-type", "application/json")
                    .header("content-encoding", "gzip")
                    .body(full(&b"\x1f\x8b\x08\x00opaque"[..]))
                    .unwrap()
            } else {
                builder.header("content-type", "application/json").body(full("{}")).unwrap()
            }
        })
    })
}

#[derive(Debug)]
/// A captured request as the test sees it: what was submitted, and the
/// bytes of each body the sink was given to spool.
struct Captured {
    forwarded: Forwarded,
    request_bytes: Vec<u8>,
    response_bytes: Vec<u8>,
}

impl std::ops::Deref for Captured {
    type Target = Forwarded;
    fn deref(&self) -> &Forwarded {
        &self.forwarded
    }
}

/// A capture sink that sends each capture to the test, or panics.
struct TestSink {
    tx: mpsc::UnboundedSender<Captured>,
    holds: Arc<AtomicUsize>,
    panic: bool,
}

impl TestSink {
    fn new(panic: bool) -> (Arc<Self>, mpsc::UnboundedReceiver<Captured>) {
        let (tx, rx) = mpsc::unbounded_channel();
        (Arc::new(Self { tx, holds: Default::default(), panic }), rx)
    }
}

impl CaptureSink for TestSink {
    fn hold(self: Arc<Self>, _: &str, _: &str, _: &str, _: &str) -> Result<CaptureHold, String> {
        self.holds.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let (tx, panic) = (self.tx.clone(), self.panic);
        let bodies: Arc<Mutex<[Vec<u8>; 2]>> = Default::default();
        let spooled = bodies.clone();
        Ok(CaptureHold::new(
            move |request, data: bytes::Bytes| {
                spooled.lock().unwrap()[usize::from(!request)].extend_from_slice(&data);
                Some(Box::pin(async { Ok(()) }) as crate::export::spool::WriteFuture)
            },
            move |forwarded| {
                assert!(!panic, "the capture consumer failed");
                let [request_bytes, response_bytes] = std::mem::take(&mut *bodies.lock().unwrap());
                tx.send(Captured { forwarded, request_bytes, response_bytes }).unwrap();
            },
        ))
    }
}

struct Setup {
    proxy: Proxy,
    pki: TestPki,
    key: String,
    h: Harness,
}

async fn setup(origin: &Origin, capture: Option<Arc<dyn CaptureSink>>, idle: Duration) -> Setup {
    setup_with(origin, capture, idle, origin.ca.clone()).await
}

/// A proxy whose capture host is `origin`, verified against `upstream_ca`.
async fn setup_with(origin: &Origin, capture: Option<Arc<dyn CaptureSink>>, idle: Duration, upstream_ca: CertificateDer<'static>) -> Setup {
    let dialer = Arc::new(TestDialer { upstream: Some(origin.address), ..Default::default() });
    setup_dialer(harness().await, dialer, capture, idle, upstream_ca, vec![]).await
}

async fn setup_dialer(
    h: Harness,
    dialer: Arc<TestDialer>,
    capture: Option<Arc<dyn CaptureSink>>,
    idle: Duration,
    upstream_ca: CertificateDer<'static>,
    ports: Vec<u16>,
) -> Setup {
    let key = h.key(egress_policy()).await;
    let pki = TestPki::start(&[CAPTURE], &[CAPTURE]).await;
    let interception =
        Interception { ports, capture_hosts: vec![CAPTURE.into()], vault: Some(pki.vault()), capture, upstream_ca: Some(upstream_ca) };
    let proxy = Proxy::start_with(h.state.keys.clone(), dialer, idle, interception).await;
    Setup { proxy, pki, key, h }
}

/// A client whose proxy is the test proxy, trusting only the listener's
/// certificate and `roots`.
fn client(proxy: &Proxy, key: &str, roots: &[&CertificateDer<'static>], http1: bool) -> reqwest::Client {
    let mut certs = vec![reqwest::Certificate::from_der(&proxy.tls.cert).unwrap()];
    certs.extend(roots.iter().map(|root| reqwest::Certificate::from_der(root).unwrap()));
    let builder = reqwest::Client::builder()
        .proxy(reqwest::Proxy::all(format!("https://client:{key}@{}", proxy.address)).unwrap())
        .tls_certs_only(certs)
        .timeout(TEST_TIMEOUT);
    if http1 { builder.http1_only() } else { builder }.build().unwrap()
}

fn model_request(client: &reqwest::Client) -> reqwest::RequestBuilder {
    client
        .post(format!("https://{CAPTURE}{MODEL_PATH}?alt=sse"))
        .header("authorization", UPSTREAM_TOKEN)
        .header("cookie", "session=cookie-fixture")
        .header("x-goog-api-client", "gl-node/22.0.0")
        .header("user-agent", "antigravity-test/1.0")
        .header("accept-encoding", "gzip, deflate, br, zstd")
        .header("content-type", "application/json")
        .body(REQUEST_BODY)
}

async fn next_capture(rx: &mut mpsc::UnboundedReceiver<Captured>) -> Captured {
    timeout(TEST_TIMEOUT, rx.recv()).await.expect("a captured request").unwrap()
}

async fn harness_with_gemini_prices() -> Harness {
    let h = harness().await;
    Mock::given(method("GET"))
        .and(path("/metadata"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "gemini/gemini-4-neon": {
                "max_input_tokens": 1_000_000,
                "input_cost_per_token": 0.01, "output_cost_per_token": 0.02, "cache_read_input_token_cost": 0.005
            }
        })))
        .expect(1)
        .mount(&h.upstream)
        .await;
    h.state.catalog.refresh_metadata(&reqwest::Client::new()).await;
    h
}

#[tokio::test]
async fn intercepts_a_capture_host_and_forwards_unchanged() {
    for http1 in [false, true] {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let alpn: &[&[u8]] = if http1 { &[b"http/1.1"] } else { &[b"h2", b"http/1.1"] };
        let origin = Origin::start(alpn, recording(seen.clone())).await;
        let (sink, mut rows) = TestSink::new(false);
        let s = setup(&origin, Some(sink.clone()), TEST_TIMEOUT).await;
        // The client trusts the test PKI, not the origin's CA: the certificate it sees is xolotl's.
        let client = client(&s.proxy, &s.key, &[&s.pki.root], http1);

        let mut request = model_request(&client);
        if http1 {
            request = request.header("connection", "x-hop").header("x-hop", "dropped");
        }
        let response = request.send().await.unwrap();
        assert_eq!(response.status(), 200);
        assert_eq!(response.version(), if http1 { http::Version::HTTP_11 } else { http::Version::HTTP_2 });
        assert_eq!(response.headers()["content-type"], "text/event-stream");
        assert_eq!(response.headers()["x-goog-safety"], "checked");
        assert_eq!(response.headers()["set-cookie"], "upstream=1");
        assert!(response.headers().get("alt-svc").is_none());
        assert_eq!(response.text().await.unwrap(), SSE_BODY);

        let coded = client.get(format!("https://{CAPTURE}/gzip")).header("accept-encoding", "gzip").send().await.unwrap();
        assert_eq!(coded.headers()["content-encoding"], "gzip");
        assert_eq!(coded.bytes().await.unwrap(), &b"\x1f\x8b\x08\x00opaque"[..]);
        let other = client.get(format!("https://{CAPTURE}/v1internal:loadCodeAssist")).send().await.unwrap();
        assert_eq!(other.status(), 200);
        let options = client.request(reqwest::Method::OPTIONS, format!("https://{CAPTURE}{MODEL_PATH}")).send().await.unwrap();
        assert_eq!(options.status(), 200);

        let seen = seen.lock().unwrap().clone();
        assert_eq!(seen.len(), 4);
        let model = &seen[0];
        assert_eq!((model.method.as_str(), model.target.as_str()), ("POST", "/v1internal:streamGenerateContent?alt=sse"));
        assert_eq!(model.version, if http1 { http::Version::HTTP_11 } else { http::Version::HTTP_2 });
        // The CONNECT host is the authority: `Host` over HTTP/1.1, `:authority` over HTTP/2.
        let authority = (model.headers.get("host").map(|v| v.to_str().unwrap()), model.authority.as_deref());
        assert_eq!(authority, if http1 { (Some(CAPTURE), None) } else { (None, Some(CAPTURE)) });
        assert_eq!(model.body, REQUEST_BODY.as_bytes());
        for (name, value) in [
            ("authorization", UPSTREAM_TOKEN),
            ("cookie", "session=cookie-fixture"),
            ("x-goog-api-client", "gl-node/22.0.0"),
            ("user-agent", "antigravity-test/1.0"),
            ("accept-encoding", "gzip, deflate, br, zstd"),
            ("content-type", "application/json"),
        ] {
            assert_eq!(model.headers.get(name).map(|v| v.to_str().unwrap()), Some(value), "{name}");
        }
        for name in ["proxy-authorization", "x-hop", "connection"] {
            assert!(model.headers.get(name).is_none(), "{name} reached the origin");
        }
        assert_eq!(seen[3].method, "OPTIONS");

        // One model request, one capture: in its own task, with no header and no query string.
        let row = next_capture(&mut rows).await;
        assert_eq!((row.client_id.as_str(), row.host.as_str(), row.path.as_str()), ("egress/client", CAPTURE, MODEL_PATH));
        assert_eq!((row.status, row.error.as_deref()), (200, None));
        assert!(row.started_at <= jiff::Timestamp::now() && row.latency_ms < TEST_TIMEOUT.as_millis() as u64);
        assert!(row.trace_id.is_empty() || row.trace_id.len() == 32, "{}", row.trace_id);
        assert_eq!(row.request_bytes, REQUEST_BODY.as_bytes());
        assert_eq!(row.response_bytes, SSE_BODY.as_bytes());
        assert!(row.response.sse);
        assert_eq!(row.observed.model.as_deref(), Some("gemini-3-pro"));
        assert_eq!(row.observed.session_key, Some(SessionId::sent("cloud-code", "sess-1").key));
        assert_eq!(row.observed.usage, crate::proxy::TokenUsage { input: Some(10), output: Some(5), cached: Some(4), cache_write: None });
        assert_eq!(row.observed.tool_calls, ["read_file"]);
        assert!(row.observed.complete);
        let text = format!("{row:?}");
        for secret in ["ya29", "cookie-fixture", "alt=sse", "gl-node", "sess-1"] {
            assert!(!text.contains(secret), "{secret} is in the capture");
        }
        assert!(rows.try_recv().is_err(), "only the model request is captured");
        assert_eq!(sink.holds.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(*s.pki.requests.lock().unwrap(), [CAPTURE]);
        s.proxy.stop().await;
        drop(s.h);
    }
}

/// Google's front end resets an HTTP/2 request that carries a `host` field
/// beside `:authority`.
fn resets_host_over_h2(request: &HttpRequest<Incoming>) -> bool {
    request.version() == http::Version::HTTP_2 && request.headers().contains_key("host")
}

#[tokio::test]
async fn an_http1_client_reaches_an_h2_upstream_with_its_host_as_the_authority() {
    // agy speaks HTTP/1.1 to the proxy, and the capture host answers over HTTP/2.
    let seen = Arc::new(Mutex::new(Vec::new()));
    let origin = Origin::start_refusing(&[b"h2", b"http/1.1"], recording(seen.clone()), resets_host_over_h2).await;
    let (sink, mut rows) = TestSink::new(false);
    let s = setup(&origin, Some(sink), TEST_TIMEOUT).await;
    let client = client(&s.proxy, &s.key, &[&s.pki.root], true);

    let loaded = client.post(format!("https://{CAPTURE}/v1internal:loadCodeAssist")).body("{}").send().await.unwrap();
    assert_eq!(loaded.status(), 200);
    assert_eq!(loaded.version(), http::Version::HTTP_11);
    assert_eq!(loaded.text().await.unwrap(), "{}");
    let port =
        client.post(format!("https://{CAPTURE}/v1internal:loadCodeAssist")).header("host", format!("{CAPTURE}:443")).send().await.unwrap();
    assert_eq!(port.status(), 200);
    let model = model_request(&client).send().await.unwrap();
    assert_eq!(model.status(), 200);
    assert_eq!(model.text().await.unwrap(), SSE_BODY);

    let seen = seen.lock().unwrap().clone();
    assert_eq!(seen.len(), 3);
    for request in &seen {
        assert_eq!(request.version, http::Version::HTTP_2);
        assert_eq!(request.authority.as_deref(), Some(CAPTURE));
        assert!(request.headers.get("host").is_none(), "host reached the origin beside :authority");
    }
    assert_eq!(seen[2].headers["authorization"], UPSTREAM_TOKEN);
    assert_eq!(seen[2].body, REQUEST_BODY.as_bytes());
    let row = next_capture(&mut rows).await;
    assert_eq!((row.status, row.error.as_deref()), (200, None));
    assert_eq!(row.observed.model.as_deref(), Some("gemini-3-pro"));
    s.proxy.stop().await;
}

#[tokio::test]
async fn an_http2_head_response_keeps_the_content_length_without_a_body() {
    let handler: Handler = Arc::new(|request| {
        Box::pin(async move {
            assert_eq!(request.version(), http::Version::HTTP_2);
            assert_eq!(request.method(), http::Method::HEAD);
            HttpResponse::builder().header("content-length", "4").body(full("")).unwrap()
        })
    });
    let origin = Origin::start(&[b"h2"], handler).await;
    let s = setup(&origin, None, TEST_TIMEOUT).await;
    let client = client(&s.proxy, &s.key, &[&s.pki.root], false);

    let response = client.head(format!("https://{CAPTURE}/head")).send().await.unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(response.version(), http::Version::HTTP_2);
    assert_eq!(response.headers()["content-length"], "4");
    assert!(response.bytes().await.unwrap().is_empty());
    s.proxy.stop().await;
}

#[tokio::test]
async fn model_posts_export_one_exchange_and_report_one_priced_usage_row() {
    let clickhouse = wiremock::MockServer::start().await;
    Mock::given(method("POST")).respond_with(ResponseTemplate::new(200)).expect(1).mount(&clickhouse).await;
    crate::export::testing::clickhouse_columns(&clickhouse).await;
    let cfg = crate::config::ClickHouseConfig { url: clickhouse.uri(), create_table: false, flush_secs: 3600, ..Default::default() };
    let spool = tempfile::tempdir().unwrap();
    let export = Exporter::new(spool.path(), 1 << 30, vec![crate::export::clickhouse::start(cfg, None, None).unwrap()]).unwrap();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let origin = Origin::start(&[b"h2", b"http/1.1"], recording(seen.clone())).await;
    let h = harness_with_gemini_prices().await;
    let model_name = "gemini-4-neon-high";
    let capture = Arc::new(LoggedCapture { export: export.clone(), db: h.state.db.clone(), catalog: h.state.catalog.clone() });
    let dialer = Arc::new(TestDialer { upstream: Some(origin.address), ..Default::default() });
    let s = setup_dialer(h, dialer, Some(capture), TEST_TIMEOUT, origin.ca.clone(), vec![]).await;
    let client = client(&s.proxy, &s.key, &[&s.pki.root, &origin.ca], false);

    // Independently calculated from the signed FNV-1a of the synthetic conversation
    // ID 9f5f6cdc-5117-4d3b-9096-d7a8c45301f9, as Broam would do.
    let raw_session = "-3347837234397013453";
    let digest = "a2f240e8f4513a3e05a0088b2e0942d1";
    let request_body = REQUEST_BODY.replace("session_id", "sessionId").replace("sess-1", raw_session).replace("gemini-3-pro", model_name);
    let compressed_request = gzip(&request_body).await;
    let mut model = model_request(&client).header("content-encoding", "gzip").body(compressed_request.clone()).build().unwrap();
    model.url_mut().query_pairs_mut().append_pair("compressed", "1");
    let model = client.execute(model).await.unwrap();
    assert_eq!(model.headers()["set-cookie"], "upstream=1");
    assert_eq!(model.headers()["content-encoding"], "gzip");
    assert_eq!(model.bytes().await.unwrap(), gzip(SSE_BODY).await);
    let token = client.post(format!("https://{OAUTH}/token")).body("refresh_token=oauth-fixture").send().await.unwrap();
    assert_eq!(token.text().await.unwrap(), "{}");
    let non_model = client.post(format!("https://{CAPTURE}/v1internal:loadCodeAssist")).body("non-model-fixture").send().await.unwrap();
    assert_eq!(non_model.text().await.unwrap(), "{}");
    let options = client.request(reqwest::Method::OPTIONS, format!("https://{CAPTURE}{MODEL_PATH}")).send().await.unwrap();
    assert_eq!(options.status(), 200);
    s.proxy.stop().await;
    export.shutdown().await;

    let inserts: Vec<_> = clickhouse
        .received_requests()
        .await
        .unwrap()
        .into_iter()
        .filter(|r| r.url.query_pairs().any(|(k, v)| k == "query" && v.starts_with("INSERT")))
        .collect();
    assert_eq!(inserts.len(), 1);
    let insert = &inserts[0];
    assert!(insert.url.query_pairs().any(|(key, value)| key == "query" && value.ends_with("FORMAT JSONEachRow")));
    let body = std::str::from_utf8(&insert.body).unwrap();
    assert_eq!(body.lines().count(), 1);
    for private in ["ya29", "cookie-fixture", "gl-node", "upstream=1", "checked", "alt=sse", "oauth-fixture", "non-model-fixture", &s.key] {
        assert!(!body.contains(private), "{private} in export");
    }
    let row: crate::export::Exchange = serde_json::from_str(body).unwrap();
    assert_eq!((row.client_id.as_str(), row.provider.as_str(), row.account_kind.as_str()), ("egress/client", CAPTURE, "forward-proxy"));
    assert!(row.account_id.is_empty());
    assert_eq!(row.context_window, Some(1_000_000));
    assert_eq!((row.client_endpoint.as_str(), row.endpoint.as_str()), (MODEL_PATH, MODEL_PATH));
    assert_eq!((row.model.as_str(), row.upstream_model.as_str()), (model_name, model_name));
    assert_eq!((row.session_source.as_str(), row.session_key.as_str()), ("cloud-code", digest));
    assert_eq!((row.input_tokens, row.output_tokens, row.cached_tokens), (Some(10), Some(5), Some(4)));
    assert_eq!((row.request.as_str(), row.response.as_str()), (request_body.as_str(), SSE_BODY));
    assert!(row.streamed && row.error.is_empty());
    assert_eq!((row.output_text.as_str(), row.stop_reason.as_str()), ("PONG", "tool_use"));
    assert_eq!(row.tool_calls, ["read_file"]);

    let db = &s.h.state.db;
    let (client_id, provider, endpoint, status, session_key): (String, String, String, u16, String) =
        sqlx::query_as("SELECT client_id, provider, endpoint, status, session_key FROM request_log").fetch_one(&db.pool).await.unwrap();
    assert_eq!(
        (client_id.as_str(), provider.as_str(), endpoint.as_str(), status, session_key.as_str()),
        ("egress/client", CAPTURE, MODEL_PATH, 200, digest)
    );
    assert!(db.request_counts_since(0).await.unwrap().is_empty(), "limit counters must stay exempt after restart");

    // Move the real log row into a closed interval without waiting on the wall clock.
    let start = now().div_euclid(INTERVAL_SECS) * INTERVAL_SECS - INTERVAL_SECS;
    sqlx::query("UPDATE usage_interval_retention SET starts_at = ?").bind(start).execute(&db.pool).await.unwrap();
    sqlx::query("UPDATE request_log SET ts = ?").bind(start).execute(&db.pool).await.unwrap();
    let (status, report) = s.h.call("GET", &format!("/admin/usage/intervals?since={start}&limit=1"), Some(&s.h.admin), None).await;
    assert_eq!(status, 200, "{report}");
    let rows = report["intervals"][0]["usage"].as_array().unwrap();
    assert_eq!(rows.len(), 1);
    let interval = &rows[0];
    assert_eq!(
        interval,
        &json!({
            "client_id": "egress/client", "provider": CAPTURE, "account_id": null, "model": model_name,
            "session_key": digest, "requests": 1, "input_tokens": 10, "output_tokens": 5, "cached_tokens": 4,
            "cache_write_tokens": null, "priced_requests": 1, "unpriced_requests": 0,
            "api_equivalent_cost": interval["api_equivalent_cost"],
        })
    );
    let expected_cost = 6.0 * 0.01 + 5.0 * 0.02 + 4.0 * 0.005;
    assert!((interval["api_equivalent_cost"].as_f64().unwrap() - expected_cost).abs() < 1e-12);
    assert_eq!(row.cost, interval["api_equivalent_cost"].as_f64(), "the export and the request log agree");
    for private in [raw_session, "PING!", "PONG", "upstream-fixture", &s.key] {
        assert!(!report.to_string().contains(private), "{private} in the interval report");
    }

    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 4);
    assert_eq!(seen[0].headers["content-encoding"], "gzip");
    assert_eq!(seen[0].body, compressed_request);
}

/// An SSE response of two chunks; the second waits for `release`.
fn two_chunks(first_chunk: &'static str, release: oneshot::Receiver<()>) -> Handler {
    let release = Arc::new(Mutex::new(Some(release)));
    Arc::new(move |_request| {
        let release = release.clone();
        Box::pin(async move {
            let release = release.lock().unwrap().take().unwrap();
            let chunks = futures::stream::unfold((0, Some(release)), move |(step, release)| async move {
                match step {
                    0 => Some((Ok::<_, BoxError>(Frame::data(Bytes::from_static(first_chunk.as_bytes()))), (1, release))),
                    1 => {
                        release.unwrap().await.unwrap();
                        Some((Ok(Frame::data(Bytes::from_static(b"data: {\"n\":2}\n\n"))), (2, None)))
                    }
                    _ => None,
                }
            });
            HttpResponse::builder().header("content-type", "text/event-stream").body(StreamBody::new(chunks).boxed_unsync()).unwrap()
        })
    })
}

#[tokio::test]
async fn streamed_chunks_reach_the_client_as_they_arrive() {
    // The second chunk waits until the client has read the first.
    let (release_tx, release_rx) = oneshot::channel::<()>();
    let handler = two_chunks("data: {\"n\":1}\n\n", release_rx);
    let origin = Origin::start(&[b"h2", b"http/1.1"], handler).await;
    let (sink, mut rows) = TestSink::new(false);
    let s = setup(&origin, Some(sink), TEST_TIMEOUT).await;
    let client = client(&s.proxy, &s.key, &[&s.pki.root], false);
    let mut response = model_request(&client).send().await.unwrap();
    let first = timeout(TEST_TIMEOUT, response.chunk()).await.expect("the first chunk before the second is sent").unwrap();
    assert_eq!(first.as_deref(), Some(&b"data: {\"n\":1}\n\n"[..]));
    release_tx.send(()).unwrap();
    let second = timeout(TEST_TIMEOUT, response.chunk()).await.unwrap().unwrap();
    assert_eq!(second.as_deref(), Some(&b"data: {\"n\":2}\n\n"[..]));
    while let Some(rest) = response.chunk().await.unwrap() {
        assert!(rest.is_empty(), "{rest:?}");
    }
    assert_eq!(next_capture(&mut rows).await.response_bytes, b"data: {\"n\":1}\n\ndata: {\"n\":2}\n\n");
    s.proxy.stop().await;
}

#[tokio::test]
async fn client_hangup_keeps_usage_seen_in_the_stream() {
    const FIRST_CHUNK: &str = concat!(
        "data: {\"response\":{\"usageMetadata\":{\"promptTokenCount\":10,\"cachedContentTokenCount\":4,",
        "\"candidatesTokenCount\":3,\"thoughtsTokenCount\":2}}}\n\n"
    );
    let (_keep_stream_open, wait) = oneshot::channel();
    let origin = Origin::start(&[b"h2"], two_chunks(FIRST_CHUNK, wait)).await;
    let (sink, mut captures) = TestSink::new(false);
    let h = harness_with_gemini_prices().await;
    let capture = Arc::new(LoggedCapture { export: sink, db: h.state.db.clone(), catalog: h.state.catalog.clone() });
    let dialer = Arc::new(TestDialer { upstream: Some(origin.address), ..Default::default() });
    let s = setup_dialer(h, dialer, Some(capture), TEST_TIMEOUT, origin.ca.clone(), vec![]).await;
    let client = client(&s.proxy, &s.key, &[&s.pki.root], false);
    let body = REQUEST_BODY.replace("gemini-3-pro", "gemini-4-neon");
    let mut response = model_request(&client).body(body).send().await.unwrap();
    assert_eq!(response.version(), http::Version::HTTP_2);
    assert_eq!(response.chunk().await.unwrap().unwrap(), FIRST_CHUNK);
    drop(response);

    let capture = next_capture(&mut captures).await;
    assert_eq!(capture.error.as_deref(), Some("proxy_error: the connection closed before the response ended"));
    let (status, input, cached, output, cost): (u16, Option<i64>, Option<i64>, Option<i64>, Option<f64>) =
        sqlx::query_as("SELECT status, input_tokens, cached_tokens, output_tokens, api_equivalent_cost FROM request_log")
            .fetch_one(&s.h.state.db.pool)
            .await
            .unwrap();
    assert_eq!((status, input, cached, output), (200, Some(10), Some(4), Some(5)));
    assert!((cost.unwrap() - 0.18).abs() < 1e-12);
    s.proxy.stop().await;
}

#[tokio::test]
async fn failed_export_does_not_interrupt_the_next_live_stream() {
    let clickhouse = wiremock::MockServer::start().await;
    let (attempts, mut observed) = mpsc::unbounded_channel();
    Mock::given(method("POST"))
        .respond_with(move |_: &wiremock::Request| {
            let _ = attempts.send(());
            ResponseTemplate::new(500)
        })
        .mount(&clickhouse)
        .await;
    let cfg = crate::config::ClickHouseConfig { url: clickhouse.uri(), create_table: false, batch_rows: 1, ..Default::default() };
    // Reserve an unlistening port so the NATS destination remains disconnected.
    let refused = tokio::net::TcpSocket::new_v4().unwrap();
    refused.bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let nats = crate::config::NatsConfig { url: format!("nats://{}", refused.local_addr().unwrap()), ..Default::default() };
    let export = Exporter::new(
        &crate::export::testing::spool(),
        1 << 30,
        vec![crate::export::clickhouse::start(cfg, None, None).unwrap(), crate::export::nats::start(nats, None).await.unwrap()],
    )
    .unwrap();
    let (release, wait) = oneshot::channel();
    let streaming = two_chunks("data: {\"n\":1}\n\n", wait);
    let origin = Origin::start(
        &[b"h2", b"http/1.1"],
        Arc::new(move |request| {
            if request.uri().query() == Some("prime=1") {
                Box::pin(async { HttpResponse::builder().header("content-type", "text/event-stream").body(full(SSE_BODY)).unwrap() })
            } else {
                streaming(request)
            }
        }),
    )
    .await;
    let s = setup(&origin, Some(export.clone()), TEST_TIMEOUT).await;
    let client = client(&s.proxy, &s.key, &[&s.pki.root], false);

    let mut live = model_request(&client).send().await.unwrap();
    assert_eq!(live.status(), 200);
    assert_eq!(live.chunk().await.unwrap().unwrap(), "data: {\"n\":1}\n\n");
    let prime = client.post(format!("https://{CAPTURE}{MODEL_PATH}?prime=1")).body(REQUEST_BODY).send().await.unwrap();
    assert_eq!(prime.text().await.unwrap(), SSE_BODY);
    timeout(TEST_TIMEOUT, observed.recv()).await.unwrap().unwrap();
    assert!(export.spool().ready("nats").unwrap().len() == 1, "the disconnected NATS destination holds the earlier row");

    release.send(()).unwrap();
    assert_eq!(live.bytes().await.unwrap(), "data: {\"n\":2}\n\n");
    s.proxy.stop().await;
}

#[tokio::test]
async fn an_upstream_that_fails_validation_fails_the_request() {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let origin = Origin::start(&[b"h2", b"http/1.1"], recording(seen.clone())).await;
    let (sink, mut rows) = TestSink::new(false);
    // The upstream verifier trusts a third CA, not the origin's.
    let s = setup_with(&origin, Some(sink), TEST_TIMEOUT, ca("untrusted test CA").der().clone()).await;
    let client = client(&s.proxy, &s.key, &[&s.pki.root], false);

    let response = model_request(&client).send().await.unwrap();
    assert_eq!(response.status(), 502);
    let body: serde_json::Value = response.json().await.unwrap();
    assert_eq!(body["error"]["code"], 502);
    assert_eq!(body["error"]["status"], "UNAVAILABLE");
    assert!(body["error"]["message"].as_str().unwrap().contains("UnknownIssuer"), "{body}");
    assert!(seen.lock().unwrap().is_empty(), "nothing reached the origin");
    assert_eq!(origin.handshakes.load(std::sync::atomic::Ordering::SeqCst), 0);
    let row = next_capture(&mut rows).await;
    assert_eq!(row.status, 502);
    assert!(row.error.clone().unwrap().starts_with("proxy_error: can't reach the upstream"));
    s.proxy.stop().await;
}

#[tokio::test]
async fn a_failing_capture_consumer_leaves_the_request_working() {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let origin = Origin::start(&[b"h2", b"http/1.1"], recording(seen.clone())).await;
    let (sink, _rows) = TestSink::new(true);
    let s = setup(&origin, Some(sink.clone()), TEST_TIMEOUT).await;
    let client = client(&s.proxy, &s.key, &[&s.pki.root], false);
    for _ in 0..3 {
        let response = model_request(&client).send().await.unwrap();
        assert_eq!(response.status(), 200);
        assert_eq!(response.text().await.unwrap(), SSE_BODY);
    }
    assert_eq!(seen.lock().unwrap().len(), 3);
    assert_eq!(sink.holds.load(std::sync::atomic::Ordering::SeqCst), 3);
    s.proxy.stop().await;
}

#[tokio::test]
async fn a_name_outside_the_pki_role_is_tunneled_not_intercepted() {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let origin = Origin::start(&[b"h2", b"http/1.1"], recording(seen.clone())).await;
    let h = harness().await;
    let key = h.key(egress_policy()).await;
    // The role signs only another name, so the capture host gets no certificate.
    let pki = TestPki::start(&["other.example"], &["other.example"]).await;
    let (sink, mut rows) = TestSink::new(false);
    let dialer = Arc::new(TestDialer { upstream: Some(origin.address), ..Default::default() });
    let interception = Interception {
        capture_hosts: vec![CAPTURE.into()],
        vault: Some(pki.vault()),
        capture: Some(sink),
        upstream_ca: Some(origin.ca.clone()),
        ..Default::default()
    };
    let proxy = Proxy::start_with(h.state.keys.clone(), dialer, TEST_TIMEOUT, interception).await;

    // A client that trusts only the test PKI can't complete TLS: the connection is a tunnel to the origin.
    let pki_only = client(&proxy, &key, &[&pki.root], false);
    assert!(model_request(&pki_only).send().await.is_err());
    let direct = client(&proxy, &key, &[&origin.ca], false);
    assert_eq!(model_request(&direct).send().await.unwrap().text().await.unwrap(), SSE_BODY);
    assert_eq!(seen.lock().unwrap().len(), 1);
    assert!(pki.requests.lock().unwrap().iter().all(|name| name == CAPTURE));
    assert!(timeout(Duration::from_millis(200), rows.recv()).await.is_err(), "a tunnel is not captured");
    proxy.stop().await;
}

#[tokio::test]
async fn only_the_connect_host_is_served() {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let origin = Origin::start(&[b"http/1.1"], recording(seen.clone())).await;
    let s = setup(&origin, None, TEST_TIMEOUT).await;

    // A non-capture host causes no certificate request.
    let mut stream = s.proxy.stream().await;
    stream.write_all(connect_request(&format!("{ORIGIN}:443"), &s.key).as_bytes()).await.unwrap();
    let _ = timeout(TEST_TIMEOUT, read_response_head(&mut stream)).await.unwrap();
    assert!(!s.pki.requests.lock().unwrap().iter().any(|name| name == ORIGIN));

    // A client's SNI must be the CONNECT host.
    let mut stream = s.proxy.stream().await;
    stream.write_all(connect_request(&format!("{CAPTURE}:443"), &s.key).as_bytes()).await.unwrap();
    let stream = timeout(TEST_TIMEOUT, read_response_head(stream)).await.unwrap().into_inner();
    let mut roots = tokio_rustls::rustls::RootCertStore::empty();
    roots.add(s.pki.root.clone()).unwrap();
    let tls = crate::forward_proxy::client_tls().with_root_certificates(roots).with_no_client_auth();
    let name = ServerName::try_from("other.example").unwrap();
    assert!(timeout(TEST_TIMEOUT, TlsConnector::from(Arc::new(tls)).connect(name, stream)).await.unwrap().is_err());

    // A request whose Host names another host, or another port, is misdirected.
    let client = client(&s.proxy, &s.key, &[&s.pki.root], true);
    for host in ["other.example".to_owned(), format!("{CAPTURE}:8443"), "[::1]:443".to_owned()] {
        let response = client.get(format!("https://{CAPTURE}/v1internal:loadCodeAssist")).header("host", &host).send().await.unwrap();
        assert_eq!(response.status(), 421, "{host}");
        let body: serde_json::Value = response.json().await.unwrap();
        assert_eq!(body["error"]["code"], 421);
    }
    assert!(seen.lock().unwrap().is_empty());
    for host in [format!("{CAPTURE}:443"), format!("{}.", CAPTURE.to_ascii_uppercase())] {
        let response = client.get(format!("https://{CAPTURE}/v1internal:loadCodeAssist")).header("host", &host).send().await.unwrap();
        assert_eq!(response.status(), 200, "{host}");
    }
    assert_eq!(seen.lock().unwrap().len(), 2);
    seen.lock().unwrap().clear();

    // A key that stops passing gets 403 on its next request, and the connection closes.
    assert_eq!(client.get(format!("https://{CAPTURE}/v1internal:loadCodeAssist")).send().await.unwrap().status(), 200);
    s.h.state.keys.revoke("egress/client").await.unwrap();
    let refused = client.get(format!("https://{CAPTURE}/v1internal:loadCodeAssist")).send().await.unwrap();
    assert_eq!(refused.status(), 403);
    assert_eq!(refused.headers()["connection"], "close");
    let body: serde_json::Value = refused.json().await.unwrap();
    assert_eq!(body["error"]["status"], "PERMISSION_DENIED");
    // A new connection now gets 407 at its CONNECT.
    assert!(client.get(format!("https://{CAPTURE}/v1internal:loadCodeAssist")).send().await.is_err());
    assert_eq!(seen.lock().unwrap().len(), 1);
    s.proxy.stop().await;
}

#[tokio::test]
async fn an_upgrade_is_joined_as_a_tunnel() {
    let handler: Handler = Arc::new(|mut request: HttpRequest<Incoming>| {
        Box::pin(async move {
            assert_eq!(request.headers()["upgrade"], "websocket");
            assert_eq!(request.headers()["connection"], "upgrade");
            assert_eq!(request.headers()["host"], CAPTURE, "a request without Host gets the CONNECT host");
            assert_eq!(request.uri().path(), MODEL_PATH);
            assert_eq!(request.uri().query(), Some("alt=sse&label=a%2Fb"));
            let upgrade = hyper::upgrade::on(&mut request);
            tokio::spawn(async move {
                let mut io = TokioIo::new(upgrade.await.unwrap());
                let mut ping = [0; 4];
                io.read_exact(&mut ping).await.unwrap();
                io.write_all(b"pong").await.unwrap();
            });
            HttpResponse::builder()
                .status(101)
                .header("upgrade", "websocket")
                .header("connection", "upgrade, x-hop")
                .header("x-hop", "dropped")
                .header("sec-websocket-accept", "s3pPLMBiTxaQ9kYGzzhZRbK+xOo=")
                .header("x-origin", "kept")
                .header("alt-svc", "h3=\":443\"")
                .body(full(""))
                .unwrap()
        })
    });
    let origin = Origin::start(&[b"h2", b"http/1.1"], handler).await;
    let (sink, mut rows) = TestSink::new(false);
    let s = setup(&origin, Some(sink), TEST_TIMEOUT).await;
    let mut stream = s.proxy.stream().await;
    stream.write_all(connect_request(&format!("{CAPTURE}:443"), &s.key).as_bytes()).await.unwrap();
    let stream = timeout(TEST_TIMEOUT, read_response_head(stream)).await.unwrap().into_inner();
    let mut roots = tokio_rustls::rustls::RootCertStore::empty();
    roots.add(s.pki.root.clone()).unwrap();
    let mut tls = crate::forward_proxy::client_tls().with_root_certificates(roots).with_no_client_auth();
    tls.alpn_protocols = vec![b"http/1.1".to_vec()];
    let stream = TlsConnector::from(Arc::new(tls)).connect(ServerName::try_from(CAPTURE).unwrap(), stream).await.unwrap();
    let mut stream = BufReader::new(stream);
    // An absolute-form target with a mixed-case scheme and no Host header.
    let request = format!(
        "POST HtTpS://{CAPTURE}{MODEL_PATH}?alt=sse&label=a%2Fb HTTP/1.1\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nContent-Length: 0\r\n\r\n"
    );
    stream.get_mut().write_all(request.as_bytes()).await.unwrap();
    let mut head = String::new();
    while !head.ends_with("\r\n\r\n") {
        assert_ne!(timeout(TEST_TIMEOUT, stream.read_line(&mut head)).await.unwrap().unwrap(), 0);
    }
    assert!(head.starts_with("HTTP/1.1 101 "), "{head}");
    let lower = head.to_ascii_lowercase();
    assert!(lower.contains("\r\nupgrade: websocket\r\n") && lower.contains("\r\nconnection: upgrade\r\n"), "{head}");
    // The origin's application headers reach the client; its connection-specific ones don't.
    assert!(lower.contains("\r\nsec-websocket-accept: s3pplmbitxaq9kygzzhzrbk+xoo=\r\n"), "{head}");
    assert!(lower.contains("\r\nx-origin: kept\r\n"), "{head}");
    assert!(!lower.contains("x-hop") && !lower.contains("alt-svc"), "{head}");
    stream.get_mut().write_all(b"ping").await.unwrap();
    let mut pong = [0; 4];
    timeout(TEST_TIMEOUT, stream.read_exact(&mut pong)).await.unwrap().unwrap();
    assert_eq!(&pong, b"pong");
    assert!(timeout(Duration::from_millis(200), rows.recv()).await.is_err(), "an upgrade is not captured");
    s.proxy.stop().await;
}

#[tokio::test]
async fn a_declined_upgrade_returns_the_upstream_response() {
    let handler: Handler = Arc::new(|request| {
        Box::pin(async move {
            assert_eq!(request.headers()["upgrade"], "websocket");
            HttpResponse::builder().status(403).body(full("upgrade declined")).unwrap()
        })
    });
    let origin = Origin::start(&[b"http/1.1"], handler).await;
    let s = setup(&origin, None, TEST_TIMEOUT).await;
    let client = client(&s.proxy, &s.key, &[&s.pki.root], true);

    let response = client
        .get(format!("https://{CAPTURE}/upgrade"))
        .header("connection", "upgrade")
        .header("upgrade", "websocket")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 403);
    assert_eq!(response.text().await.unwrap(), "upgrade declined");
    s.proxy.stop().await;
}

/// An HTTP/1.1 origin that reads a request, then does what its `case` query
/// says: `close` before any headers, `silent` with no answer, `cut` the body
/// short, or `stall` in the body.
async fn misbehaving_origin() -> Origin {
    let ca = ca("origin test CA");
    let key = generate_p256_key();
    let leaf = CertificateParams::new(vec![CAPTURE.to_owned()]).unwrap().signed_by(&key, &ca).unwrap();
    let mut tls = crate::forward_proxy::server_tls()
        .with_no_client_auth()
        .with_single_cert(vec![leaf.der().clone()], PrivateKeyDer::try_from(key.serialize_der()).unwrap())
        .unwrap();
    tls.alpn_protocols = vec![b"http/1.1".to_vec()];
    let acceptor = TlsAcceptor::from(Arc::new(tls));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else { return };
            let acceptor = acceptor.clone();
            tokio::spawn(async move {
                let Ok(stream) = acceptor.accept(stream).await else { return };
                let mut stream = BufReader::new(stream);
                let mut head = String::new();
                while !head.ends_with("\r\n\r\n") {
                    if stream.read_line(&mut head).await.unwrap_or(0) == 0 {
                        return;
                    }
                }
                let length = head
                    .lines()
                    .find_map(|line| line.to_ascii_lowercase().strip_prefix("content-length:").map(|v| v.trim().parse::<usize>().unwrap()))
                    .unwrap_or(0);
                let mut body = vec![0; length];
                stream.read_exact(&mut body).await.unwrap();
                let case = head.split_once("case=").map(|(_, rest)| rest.split([' ', '&']).next().unwrap().to_owned()).unwrap_or_default();
                let stream = stream.get_mut();
                let partial = "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: 100\r\n\r\n{\"a\":";
                match case.as_str() {
                    "close" => {}
                    "silent" => std::future::pending::<()>().await,
                    "cut" => stream.write_all(partial.as_bytes()).await.unwrap(),
                    "stall" => {
                        stream.write_all(partial.as_bytes()).await.unwrap();
                        stream.flush().await.unwrap();
                        std::future::pending::<()>().await;
                    }
                    other => panic!("unknown case {other}"),
                }
                let _ = stream.shutdown().await;
            });
        }
    });
    Origin { address, ca: ca.der().clone(), handshakes: Default::default() }
}

#[tokio::test]
async fn each_failure_gives_its_answer_and_its_row() {
    let origin = misbehaving_origin().await;
    let (sink, mut rows) = TestSink::new(false);
    let s = setup(&origin, Some(sink), Duration::from_secs(1)).await;
    for http1 in [false, true] {
        let client = client(&s.proxy, &s.key, &[&s.pki.root], http1);
        let call = |case: &str| {
            client
                .post(format!("https://{CAPTURE}/v1internal:generateContent?case={case}"))
                .header("content-type", "application/json")
                .body(r#"{"model":"m"}"#)
                .send()
        };

        let response = call("close").await.unwrap();
        assert_eq!(response.status(), 502);
        let body: serde_json::Value = response.json().await.unwrap();
        assert_eq!(
            (body["error"]["status"].as_str(), body["error"]["message"].as_str()),
            (Some("UNAVAILABLE"), Some("upstream closed before response headers"))
        );
        let row = next_capture(&mut rows).await;
        assert_eq!((row.status, row.error.as_deref()), (502, Some("proxy_error: upstream closed before response headers")));

        let response = call("silent").await.unwrap();
        assert_eq!(response.status(), 504);
        let body: serde_json::Value = response.json().await.unwrap();
        assert_eq!(body["error"]["status"], "DEADLINE_EXCEEDED");
        let row = next_capture(&mut rows).await;
        assert_eq!(row.status, 504);
        assert!(row.error.clone().unwrap().contains("no response headers within 1 s"));

        for (case, error) in [("cut", "proxy_error: upstream read failed"), ("stall", "proxy_error: no data from the upstream for 1 s")] {
            let response = call(case).await.unwrap();
            assert_eq!(response.status(), 200);
            assert!(response.bytes().await.is_err(), "{case}: the client never sees a complete body");
            let row = next_capture(&mut rows).await;
            assert_eq!(row.status, 200, "{case}");
            assert!(row.error.as_deref().unwrap().starts_with(error), "{case}: {:?}", row.error);
            assert_eq!(row.response_bytes, b"{\"a\":", "{case}: the partial copy");
        }

        // The client goes away after the status.
        let response = call("stall").await.unwrap();
        assert_eq!(response.status(), 200);
        drop(response);
        let row = next_capture(&mut rows).await;
        assert_eq!(row.status, 200);
        assert_eq!(row.error.as_deref(), Some("proxy_error: the connection closed before the response ended"));
    }
    s.proxy.stop().await;
}

#[tokio::test]
async fn shutdown_lets_a_request_in_flight_finish() {
    let (release_tx, release_rx) = oneshot::channel::<()>();
    let origin = Origin::start(&[b"h2", b"http/1.1"], two_chunks("data: {\"n\":1}\n\n", release_rx)).await;
    let (sink, mut rows) = TestSink::new(false);
    let s = setup(&origin, Some(sink), TEST_TIMEOUT).await;
    let client = client(&s.proxy, &s.key, &[&s.pki.root], false);
    let mut response = model_request(&client).send().await.unwrap();
    assert!(timeout(TEST_TIMEOUT, response.chunk()).await.unwrap().unwrap().is_some());
    s.proxy.shutdown.cancel();
    tokio::time::sleep(Duration::from_millis(100)).await;
    release_tx.send(()).unwrap();
    assert_eq!(timeout(TEST_TIMEOUT, response.chunk()).await.unwrap().unwrap().as_deref(), Some(&b"data: {\"n\":2}\n\n"[..]));
    let row = next_capture(&mut rows).await;
    assert_eq!((row.status, row.error.clone()), (200, None));
    timeout(TEST_TIMEOUT, s.proxy.task).await.unwrap().unwrap().unwrap();
    // The listener has stopped.
    assert!(model_request(&client).send().await.is_err());
}

#[tokio::test]
async fn a_revoked_key_closes_an_idle_intercepted_connection() {
    let origin = Origin::start(&[b"http/1.1"], recording(Default::default())).await;
    let s = setup(&origin, None, Duration::from_secs(60)).await;
    let mut stream = s.proxy.stream().await;
    stream.write_all(connect_request(&format!("{CAPTURE}:443"), &s.key).as_bytes()).await.unwrap();
    let stream = timeout(TEST_TIMEOUT, read_response_head(stream)).await.unwrap().into_inner();
    let mut roots = tokio_rustls::rustls::RootCertStore::empty();
    roots.add(s.pki.root.clone()).unwrap();
    let tls = crate::forward_proxy::client_tls().with_root_certificates(roots).with_no_client_auth();
    let stream = TlsConnector::from(Arc::new(tls)).connect(ServerName::try_from(CAPTURE).unwrap(), stream).await.unwrap();
    // One answered request shows the connection is being served.
    let mut stream = BufReader::new(stream);
    stream.get_mut().write_all(format!("GET /v1internal:loadCodeAssist HTTP/1.1\r\nHost: {CAPTURE}\r\n\r\n").as_bytes()).await.unwrap();
    let mut head = String::new();
    while !head.ends_with("\r\n\r\n") {
        assert_ne!(timeout(TEST_TIMEOUT, stream.read_line(&mut head)).await.unwrap().unwrap(), 0);
    }
    assert!(head.starts_with("HTTP/1.1 200 "), "{head}");
    let mut body = [0; 2];
    stream.read_exact(&mut body).await.unwrap();
    s.h.state.keys.revoke("egress/client").await.unwrap();
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(15)).await;
    let mut byte = [0];
    let read = timeout(TEST_TIMEOUT, stream.read(&mut byte)).await.unwrap();
    assert!(matches!(read, Ok(0) | Err(_)), "{read:?}");
    tokio::time::resume();
    s.proxy.stop().await;
}

#[tokio::test]
async fn each_upstream_connection_checks_the_address_again() {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let origin = Origin::start(&[b"h2", b"http/1.1"], recording(seen.clone())).await;
    let dialer = Arc::new(TestDialer { upstream: Some(origin.address), ..Default::default() });
    // The CONNECT sees a public address; the upstream connection's own lookup sees a private one.
    dialer.capture_answers.lock().unwrap().extend([vec![PUBLIC.parse().unwrap()], vec!["10.0.0.1:443".parse().unwrap()]]);
    let (sink, mut rows) = TestSink::new(false);
    let s = setup_dialer(harness().await, dialer.clone(), Some(sink), TEST_TIMEOUT, origin.ca.clone(), vec![]).await;
    let client = client(&s.proxy, &s.key, &[&s.pki.root], false);
    let response = model_request(&client).send().await.unwrap();
    assert_eq!(response.status(), 502);
    let row = next_capture(&mut rows).await;
    assert_eq!(row.error.as_deref(), Some("proxy_error: can't reach the upstream: client error (Connect): refused: address"));
    assert!(dialer.connections.lock().unwrap().is_empty(), "no private address was dialed");
    assert_eq!(*dialer.resolutions.lock().unwrap(), vec![(CAPTURE.into(), 443); 2]);
    assert!(seen.lock().unwrap().is_empty());
    s.proxy.stop().await;
}

#[tokio::test]
async fn a_capture_host_on_another_port_is_tunneled() {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let origin = Origin::start(&[b"h2", b"http/1.1"], recording(seen.clone())).await;
    let dialer = Arc::new(TestDialer { upstream: Some(origin.address), ..Default::default() });
    let (sink, mut rows) = TestSink::new(false);
    let s = setup_dialer(harness().await, dialer, Some(sink), TEST_TIMEOUT, origin.ca.clone(), vec![8443]).await;
    // Trusting only the origin's CA works only through a tunnel.
    let client = client(&s.proxy, &s.key, &[&origin.ca], false);
    let response = client.post(format!("https://{CAPTURE}:8443{MODEL_PATH}")).body(REQUEST_BODY).send().await.unwrap();
    assert_eq!(response.text().await.unwrap(), SSE_BODY);
    assert_eq!(seen.lock().unwrap().len(), 1);
    assert!(timeout(Duration::from_millis(200), rows.recv()).await.is_err(), "a tunnel is not captured");
    s.proxy.stop().await;
}
