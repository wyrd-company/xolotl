use std::sync::Arc;

use async_nats::jetstream::stream;
use serde_json::json;

use super::*;
use crate::export::tests::{collecting, next};
use crate::export::{BodyInfo, Exporter};
use crate::forward_proxy::capture::{CaptureSink, Forwarded, Observed};
use crate::proxy::TokenUsage;

fn row(id: &str) -> Exchange {
    Exchange {
        id: id.to_string(),
        started_at: "2026-11-07 10:00:00.250".into(),
        finished_at: "2026-11-07 10:00:01.750".into(),
        client_id: "team/laptop".into(),
        session_key: "abc".into(),
        provider: "claude".into(),
        status: 200,
        request: json!({"messages": [{"role": "user", "content": "héllo"}]}).to_string(),
        response: "data: {\"x\":1}\n\n".into(),
        output_text: "ok".into(),
        ..Default::default()
    }
}

/// The row a destination reads back from a row's messages.
fn joined(messages: &[Message]) -> Exchange {
    let mut parts: Vec<Value> = messages.iter().map(|(_, p)| serde_json::from_slice(p).unwrap()).collect();
    if parts.len() == 1 && parts[0].get("part").is_none() {
        return serde_json::from_value(parts.remove(0)).unwrap();
    }
    let n = parts.len() as u64;
    let mut row: Exchange = serde_json::from_value(parts[0].clone()).unwrap();
    for field in ["request", "response", "output", "output_text"] {
        let whole: String = parts.iter().map(|p| p[field].as_str().unwrap()).collect();
        match field {
            "request" => row.request = whole,
            "response" => row.response = whole,
            "output" => row.output = whole,
            _ => row.output_text = whole,
        }
    }
    for (i, p) in parts.iter().enumerate() {
        assert_eq!((p["part"].as_u64(), p["parts"].as_u64()), (Some(i as u64 + 1), Some(n)));
    }
    row
}

#[test]
fn stream_subjects_must_cover_the_rows() {
    for pattern in ["xolotl.exchanges.>", "xolotl.>", ">", "xolotl.*.>", "*.exchanges.>"] {
        assert!(covers(pattern, SUBJECTS), "{pattern}");
    }
    for pattern in ["xolotl.exchanges.*", "xolotl.exchanges", "xolotl.other.>", "xolotl.exchanges.team.>", "xolotl.*", "other.>"] {
        assert!(!covers(pattern, SUBJECTS), "{pattern}");
    }
}

#[test]
fn subjects_are_per_client() {
    assert_eq!(subject("team/laptop"), "xolotl.exchanges.team/laptop");
    assert_eq!(subject(""), "xolotl.exchanges._");
    assert_eq!(subject("a.b *>"), "xolotl.exchanges.a_b___");
}

#[test]
fn escaped_len_matches_serde_json() {
    let s = "plain \"quoted\" back\\slash\nnew\ttab\u{1}ctl é 漢字 🦎";
    assert_eq!(escaped_len(s), serde_json::to_string(s).unwrap().len() - 2);
    for room in 0..escaped_len(s) {
        let p = escaped_prefix(s, room);
        assert!(serde_json::to_string(p).unwrap().len() - 2 <= room, "{room}");
    }
}

#[test]
fn a_row_that_fits_is_one_message() {
    let r = row("1");
    let messages = encode(&r, 1 << 20).unwrap();
    assert_eq!(messages.len(), 1);
    assert_eq!(messages[0].0, "1");
    assert_eq!(serde_json::from_slice::<Value>(&messages[0].1).unwrap(), serde_json::to_value(&r).unwrap());
}

#[test]
fn a_large_row_is_sent_in_parts_that_join_back_exactly() {
    let mut r = row(&uuid::Uuid::now_v7().to_string());
    r.request = format!("{{\"text\":\"{}\"}}", "é\"\n🦎".repeat(3000));
    r.response = "\"quoted\"\n\u{1}".repeat(1000);
    r.output = "[]".into();
    r.output_text = "漢字".repeat(500);
    for limit in [2048, 4000, 10_000, 40_000] {
        let messages = encode(&r, limit).unwrap();
        assert!(messages.len() > 1, "{limit}");
        for (i, (id, payload)) in messages.iter().enumerate() {
            assert!(
                payload.len() <= limit,
                "{limit}: part {i} is {}: {}",
                payload.len(),
                String::from_utf8_lossy(&payload[..200.min(payload.len())])
            );
            assert_eq!(id, &format!("{}.{}.{}", r.id, messages.len(), i + 1));
        }
        assert_eq!(joined(&messages), r, "{limit}");
    }
    // A retry after the limit changed may split the row differently, but a
    // message ID always names the same bytes: the stream drops a retried
    // part as a duplicate, so different bytes under one ID would corrupt the row.
    let mut seen = std::collections::HashMap::new();
    for limit in (2048..40_000).step_by(997) {
        for (id, payload) in encode(&r, limit).unwrap() {
            assert_eq!(seen.entry(id.clone()).or_insert_with(|| payload.clone()), &payload, "{id} at {limit}");
        }
    }
    // No room for the fields other than the bodies.
    let fixed = serde_json::to_vec(&Exchange {
        request: String::new(),
        response: String::new(),
        output: String::new(),
        output_text: String::new(),
        ..r.clone()
    })
    .unwrap()
    .len();
    assert!(encode(&r, fixed).is_err());
}

const CODE_ASSIST_REQUEST: &str = r#"{"model":"gemini","request":{"contents":[{"text":"éé"}]}}"#;
const FIRST_EVENT: &str = "data: {\"response\":{\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"PO\"}]}}]}}\n\n";
const LAST_EVENT: &str =
    "data: {\"response\":{\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"NG!\"}]},\"finishReason\":\"STOP\"}]}}\n\n";

fn forwarded(response_coding: Option<&str>) -> Forwarded {
    let path = "/v1internal:streamGenerateContent";
    Forwarded {
        client_id: "team/laptop".into(),
        host: "daily-cloudcode-pa.googleapis.com".into(),
        path: path.into(),
        status: 200,
        started_at: "2026-11-07T10:00:00.250Z".parse().unwrap(),
        latency_ms: 1500,
        trace_id: "0123456789abcdef0123456789abcdef".into(),
        request: BodyInfo { sse: false, coding: None },
        response: BodyInfo { sse: true, coding: response_coding.map(str::to_string) },
        observed: Observed {
            model: Some("gemini".into()),
            session_key: Some("session-digest".into()),
            usage: TokenUsage { input: Some(7), output: Some(3), cached: Some(1), cache_write: None },
            complete: true,
            ..Default::default()
        },
        cost: None,
        context_window: None,
        error: None,
    }
}

/// A forward-proxy exchange through the hold: its frames, then its outcome.
async fn forward(exporter: &Arc<Exporter>, response: &[u8], coding: Option<&str>) {
    let hold = exporter.clone().hold("team/laptop", "daily-cloudcode-pa.googleapis.com", "/v1internal:streamGenerateContent", "").unwrap();
    if let Some(w) = hold.write(true, Bytes::from_static(CODE_ASSIST_REQUEST.as_bytes())) {
        w.await.unwrap();
    }
    for chunk in response.chunks(20) {
        if let Some(w) = hold.write(false, Bytes::copy_from_slice(chunk)) {
            w.await.unwrap();
        }
    }
    hold.submit(forwarded(coding));
}

#[tokio::test]
async fn a_forwarded_exchange_reaches_each_destination_with_one_id() {
    let dir = tempfile::tempdir().unwrap();
    let (full, mut full_rx) = collecting("full", true);
    let (bare, mut bare_rx) = collecting("bare", false);
    let exporter = Exporter::new(dir.path(), 1 << 30, vec![full, bare]).unwrap();
    forward(&exporter, [FIRST_EVENT, LAST_EVENT].concat().as_bytes(), None).await;
    let (full, bare) = (next(&mut full_rx).await, next(&mut bare_rx).await);
    assert_eq!(full.id, bare.id);
    for row in [&full, &bare] {
        assert_eq!(subject(&row.client_id), "xolotl.exchanges.team/laptop");
        assert_eq!(row.account_kind, "forward-proxy");
        assert_eq!((row.started_at.as_str(), row.finished_at.as_str()), ("2026-11-07 10:00:00.250", "2026-11-07 10:00:01.750"));
        assert_eq!((row.input_tokens, row.output_tokens, row.cached_tokens), (Some(7), Some(3), Some(1)));
        assert_eq!((row.session_key.as_str(), row.session_source.as_str()), ("session-digest", "cloud-code"));
        assert_eq!(row.model, "gemini");
        assert!(row.streamed);
    }
    assert_eq!(full.request, CODE_ASSIST_REQUEST);
    assert_eq!(full.response, [FIRST_EVENT, LAST_EVENT].concat());
    assert_eq!(full.output_text, "PONG!");
    assert_eq!(full.stop_reason, "end");
    assert_eq!(serde_json::from_str::<Value>(&full.output).unwrap(), json!([{"type": "text", "text": "PONG!"}]));
    assert!(bare.request.is_empty() && bare.response.is_empty() && bare.output_text.is_empty());
    exporter.shutdown().await;
    assert_eq!(exporter.spool().used(), 0);
}

#[tokio::test]
async fn a_forwarded_body_is_decoded_or_kept_as_sent() {
    use async_compression::tokio::bufread::GzipEncoder;
    use tokio::io::AsyncReadExt;
    let plain = [FIRST_EVENT, LAST_EVENT].concat();
    let mut gzip = Vec::new();
    GzipEncoder::new(plain.as_bytes()).read_to_end(&mut gzip).await.unwrap();
    let dir = tempfile::tempdir().unwrap();
    let (sink, mut rx) = collecting("test", true);
    let exporter = Exporter::new(dir.path(), 1 << 30, vec![sink]).unwrap();
    forward(&exporter, &gzip, Some("gzip")).await;
    let row = next(&mut rx).await;
    assert_eq!(row.response, plain);
    assert_eq!(row.output_text, "PONG!");
    // A coding xolotl can't decode: the bytes as sent, and the error says so.
    forward(&exporter, &gzip, Some("compress")).await;
    let row = next(&mut rx).await;
    assert_eq!(row.response_encoding, crate::export::BASE64);
    assert_eq!(base64::Engine::decode(&base64::engine::general_purpose::STANDARD, &row.response).unwrap(), gzip);
    assert!(row.error.contains("could not decode the response Content-Encoding"), "{}", row.error);
    exporter.shutdown().await;
}

// Against a real server with JetStream: `XOLOTL_TEST_NATS=nats://host:4222 cargo test -- --ignored nats`.
// Each test makes its own stream on `xolotl.exchanges.>` and deletes it, so they take turns.

static SERVER: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

struct Server {
    url: String,
    js: jetstream::Context,
    stream: String,
}

impl Server {
    async fn new(subjects: &[&str], max_message_size: i32) -> Option<Self> {
        let url = std::env::var("XOLOTL_TEST_NATS").ok()?;
        let client = async_nats::connect(&url).await.unwrap();
        let js = jetstream::new(client);
        let name = format!("XOLOTL_TEST_{}", uuid::Uuid::new_v4().simple());
        js.create_stream(stream::Config {
            name: name.clone(),
            subjects: subjects.iter().map(|s| s.to_string()).collect(),
            max_message_size,
            duplicate_window: Duration::from_secs(120),
            ..Default::default()
        })
        .await
        .unwrap();
        Some(Self { url, js, stream: name })
    }

    fn cfg(&self) -> NatsConfig {
        NatsConfig { url: self.url.clone(), stream: self.stream.clone(), schema: 2, ..Default::default() }
    }

    async fn messages(&self) -> Vec<(String, String, Value)> {
        let stream = self.js.get_stream(&self.stream).await.unwrap();
        let n = stream.get_info().await.unwrap().state.last_sequence;
        let mut out = Vec::new();
        for seq in 1..=n {
            let Ok(m) = stream.get_raw_message(seq).await else { continue };
            let id = m.headers.get("Nats-Msg-Id").map(|v| v.to_string()).unwrap_or_default();
            out.push((m.subject.to_string(), id, serde_json::from_slice(&m.payload).unwrap()));
        }
        out
    }

    async fn delete(self) {
        self.js.delete_stream(&self.stream).await.unwrap();
    }
}

/// An exporter with this NATS destination, on its own spool.
async fn exporter(cfg: NatsConfig, dir: &std::path::Path) -> Arc<Exporter> {
    Exporter::new(dir, 1 << 32, vec![start(cfg, None).await.unwrap()]).unwrap()
}

async fn drained(exporter: &Exporter, secs: u64) -> bool {
    for _ in 0..secs * 20 {
        if exporter.spool().used() == 0 {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    false
}

#[tokio::test]
#[ignore = "needs a NATS server"]
async fn nats_checks_the_stream_after_connecting() {
    let _turn = SERVER.lock().await;
    let Some(s) = Server::new(&["xolotl.exchanges.team.>"], -1).await else { return };
    let client = async_nats::connect(&s.url).await.unwrap();
    let err = check_stream(&s.cfg(), client.clone()).await.err().expect("a stream that misses rows is refused");
    assert!(format!("{err:#}").contains("don't cover 'xolotl.exchanges.>'"), "{err:#}");
    let missing = NatsConfig { stream: "XOLOTL_TEST_MISSING".into(), ..s.cfg() };
    let err = check_stream(&missing, client).await.err().expect("a missing stream is refused");
    assert!(format!("{err:#}").contains("NATS stream \"XOLOTL_TEST_MISSING\" not found"), "{err:#}");
    s.delete().await;
}

#[tokio::test]
#[ignore = "needs a NATS server"]
async fn nats_private_ca_requires_tls_even_with_a_nats_url() {
    let _turn = SERVER.lock().await;
    let Some(s) = Server::new(&[SUBJECTS], -1).await else { return };
    assert!(s.url.starts_with("nats://"), "the test needs a plaintext NATS server");
    let dir = tempfile::tempdir().unwrap();
    let ca = dir.path().join("ca.pem");
    let mut params = rcgen::CertificateParams::default();
    params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
    let cert = params.self_signed(&rcgen::KeyPair::generate().unwrap()).unwrap();
    std::fs::write(&ca, cert.pem()).unwrap();

    let cfg = NatsConfig { ca_cert: Some(ca), ..s.cfg() };
    let (opts, servers) = options(&cfg, None).unwrap();
    let err = opts.connect(servers).await.expect_err("a CA file requires TLS");
    assert_eq!(err.kind(), async_nats::ConnectErrorKind::Tls);
    s.delete().await;
}

#[tokio::test]
#[ignore = "needs a NATS server"]
async fn nats_publishes_each_row_once() {
    let _turn = SERVER.lock().await;
    let Some(s) = Server::new(&[SUBJECTS], -1).await else { return };
    let dir = tempfile::tempdir().unwrap();
    let exporter = exporter(s.cfg(), dir.path()).await;
    let r = row(&uuid::Uuid::now_v7().to_string());
    exporter.enqueue_row(r.clone()).await;
    assert!(drained(&exporter, 10).await);
    // Published again, as after a lost ack or a restart: the stream's duplicate window drops it.
    exporter.enqueue_row(r.clone()).await;
    assert!(drained(&exporter, 10).await);
    let messages = s.messages().await;
    assert_eq!(messages.len(), 1);
    let (subject, id, body) = &messages[0];
    assert_eq!(subject, "xolotl.exchanges.team/laptop");
    assert_eq!(id, &r.id);
    assert_eq!(body["request"], json!(r.request));
    exporter.shutdown().await;
    s.delete().await;
}

#[tokio::test]
#[ignore = "needs a NATS server"]
async fn nats_sends_rows_too_large_for_the_stream_in_parts() {
    let _turn = SERVER.lock().await;
    // The stream's own limit is lower than the server's `max_payload`.
    let Some(s) = Server::new(&[SUBJECTS], 64 * 1024).await else { return };
    let dir = tempfile::tempdir().unwrap();
    let mut big = row(&uuid::Uuid::now_v7().to_string());
    big.request = "é".repeat(100 * 1024);
    big.response = "r".repeat(100 * 1024);
    big.output_text = "o".repeat(100 * 1024);
    // Until the tables can join parts and read the encoding, those rows wait:
    // tables made for an earlier version would lose parts and the encoding.
    let binary = row(&uuid::Uuid::now_v7().to_string());
    let binary_dir = tempfile::tempdir().unwrap();
    for (dir, binary_body) in [(&dir, false), (&binary_dir, true)] {
        let waiting = exporter(NatsConfig { schema: 1, ..s.cfg() }, dir.path()).await;
        if binary_body {
            waiting.enqueue_bodies(binary.clone(), vec![0, 0xff], Vec::new()).await;
        } else {
            waiting.enqueue_row(big.clone()).await;
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
        waiting.shutdown().await;
        assert!(waiting.spool().used() > 0 && s.messages().await.is_empty(), "nothing is sent that old tables would mistake for rows");
    }
    let sent = exporter(s.cfg(), binary_dir.path()).await;
    assert!(drained(&sent, 10).await);
    sent.shutdown().await;
    let published = s.messages().await;
    assert_eq!(published.len(), 1);
    assert_eq!((published[0].2["request"].as_str(), published[0].2["request_encoding"].as_str()), (Some("AP8="), Some("base64")));
    let exporter = exporter(s.cfg(), dir.path()).await;
    assert!(drained(&exporter, 10).await);
    let messages = &s.messages().await[1..];
    assert!(messages.len() > 4);
    let parts: Vec<Message> = messages.iter().map(|(_, id, body)| (id.clone(), Bytes::from(serde_json::to_vec(body).unwrap()))).collect();
    assert!(parts.iter().all(|(_, p)| p.len() <= 64 * 1024));
    let back = joined(&parts);
    assert_eq!((back.request, back.response, back.output_text), (big.request, big.response, big.output_text));
    exporter.shutdown().await;
    s.delete().await;
}

#[tokio::test]
#[ignore = "needs a NATS server"]
async fn nats_rows_left_at_shutdown_are_published_after_a_restart() {
    let _turn = SERVER.lock().await;
    let Some(s) = Server::new(&[SUBJECTS], -1).await else { return };
    let dir = tempfile::tempdir().unwrap();
    // Unreachable: the rows wait in the spool through shutdown.
    let offline = NatsConfig { url: "nats://127.0.0.1:9".into(), ..s.cfg() };
    let exporter1 = exporter(offline, dir.path()).await;
    let ids: Vec<String> = (0..50).map(|_| uuid::Uuid::now_v7().to_string()).collect();
    for id in &ids {
        exporter1.enqueue_row(row(id)).await;
    }
    exporter1.shutdown().await;
    assert!(exporter1.spool().used() > 0);
    let exporter2 = exporter(s.cfg(), dir.path()).await;
    assert!(drained(&exporter2, 20).await);
    let stored: Vec<String> = s.messages().await.into_iter().map(|(_, id, _)| id).collect();
    assert_eq!(stored, ids);
    exporter2.shutdown().await;
    s.delete().await;
}

/// The spool holds rows while NATS restarts. `XOLOTL_TEST_NATS_CONTAINER` names
/// the docker container of the server, which the test stops and starts.
#[tokio::test]
#[ignore = "needs a NATS server in docker"]
async fn nats_rows_wait_for_a_restart() {
    let _turn = SERVER.lock().await;
    let Ok(container) = std::env::var("XOLOTL_TEST_NATS_CONTAINER") else { return };
    let Some(s) = Server::new(&[SUBJECTS], -1).await else { return };
    let dir = tempfile::tempdir().unwrap();
    let exporter = exporter(s.cfg(), dir.path()).await;
    let docker = |verb: &str| {
        let ok = std::process::Command::new("docker").args([verb, &container]).status().unwrap().success();
        assert!(ok, "docker {verb} {container}");
    };
    docker("stop");
    let ids: Vec<String> = (0..20).map(|_| uuid::Uuid::now_v7().to_string()).collect();
    for id in &ids {
        exporter.enqueue_row(row(id)).await;
    }
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert!(exporter.spool().used() > 0, "rows wait while NATS is down");
    docker("start");
    assert!(drained(&exporter, 30).await, "the spool drained after the restart");
    // The test's client reconnects too.
    let s = Server { js: jetstream::new(async_nats::connect(&s.url).await.unwrap()), ..s };
    let stored: Vec<String> = s.messages().await.into_iter().map(|(_, id, _)| id).collect();
    assert_eq!(stored, ids);
    exporter.shutdown().await;
    s.delete().await;
}

/// Through ClickHouse, set up as the NATS export docs say: stream `XOLOTL`,
/// consumer `clickhouse`, and the tables in database `xolotl`.
/// `XOLOTL_TEST_NATS_E2E=nats://host:4222`, `XOLOTL_TEST_NATS_USER`/`_PASSWORD`,
/// `XOLOTL_TEST_CLICKHOUSE=http://user:password@host:8123`, and
/// `XOLOTL_TEST_CLICKHOUSE_CONTAINER`, which the test stops while it publishes.
/// `scripts/export-e2e.sh` sets all of this up.
#[tokio::test]
#[ignore = "needs NATS and ClickHouse in docker"]
async fn nats_rows_reach_clickhouse_after_its_outage() {
    let _turn = SERVER.lock().await;
    let (Ok(url), Ok(ch), Ok(container)) =
        (std::env::var("XOLOTL_TEST_NATS_E2E"), std::env::var("XOLOTL_TEST_CLICKHOUSE"), std::env::var("XOLOTL_TEST_CLICKHOUSE_CONTAINER"))
    else {
        return;
    };
    let mut secret = Map::new();
    for (k, env) in [("user", "XOLOTL_TEST_NATS_USER"), ("password", "XOLOTL_TEST_NATS_PASSWORD")] {
        if let Ok(v) = std::env::var(env) {
            secret.insert(k.into(), Value::String(v));
        }
    }
    let cfg_url = url.clone();
    let cfg = NatsConfig { url, schema: 2, ..Default::default() };
    let dir = tempfile::tempdir().unwrap();
    let exporter = Exporter::new(dir.path(), 1 << 32, vec![start(cfg, Some(secret)).await.unwrap()]).unwrap();
    let docker = |verb: &str| {
        let ok = std::process::Command::new("docker").args([verb, &container]).status().unwrap().success();
        assert!(ok, "docker {verb} {container}");
    };
    let select = |q: String| {
        let ch = ch.clone();
        async move {
            let u = url::Url::parse(&ch).unwrap();
            let mut base = u.clone();
            base.set_username("").unwrap();
            base.set_password(None).unwrap();
            let resp = reqwest::Client::new()
                .post(base)
                .basic_auth(u.username(), u.password())
                .body(q)
                .send()
                .await
                .and_then(|r| r.error_for_status());
            match resp {
                Ok(r) => r.text().await.ok(),
                Err(_) => None,
            }
        }
    };
    docker("stop");
    let run = uuid::Uuid::new_v4().simple().to_string();
    let mut ids = Vec::new();
    for i in 0..200 {
        let mut r = row(&uuid::Uuid::now_v7().to_string());
        r.session_key = run.clone();
        r.request = format!("{{\"n\":{i},\"text\":\"{}\"}}", "héllo 漢字 🦎 ".repeat(200));
        ids.push(r.id.clone());
        exporter.enqueue_row(r).await;
    }
    // Larger than the server's `max_payload`: sent in parts, joined back whole.
    let mut big = row(&uuid::Uuid::now_v7().to_string());
    big.session_key = run.clone();
    big.request = "q".repeat(5 << 20);
    big.response = "r".repeat(5 << 20);
    exporter.enqueue_row(big.clone()).await;
    // Not UTF-8: base64, with its encoding.
    let binary: Vec<u8> = (0..300_000).map(|i| (i % 256) as u8).collect();
    let mut bin = row(&uuid::Uuid::now_v7().to_string());
    bin.session_key = run.clone();
    let request = bin.request.clone().into_bytes();
    exporter.enqueue_bodies(bin.clone(), request, binary.clone()).await;
    // The same row split other ways, as when the message limit changed between
    // tries: one split complete, another cut short. The view takes one whole row.
    let js = jetstream::new(async_nats::connect(&cfg_url).await.unwrap());
    let complete = encode(&big, 4 << 20).unwrap();
    let partial = encode(&big, 1 << 20).unwrap();
    assert!(complete.len() != partial.len() && partial.len() > 3);
    for (id, payload) in complete.iter().chain(&partial[..3]) {
        let publish = PublishMessage::build().payload(payload.clone()).message_id(id);
        js.send_publish(subject(&big.client_id), publish).await.unwrap().await.unwrap();
    }
    assert!(drained(&exporter, 30).await, "the stream took the rows while ClickHouse was down");
    docker("start");
    let count = format!("SELECT count(), uniqExact(id) FROM xolotl.exchanges_all WHERE session_key = '{run}' FORMAT TSV");
    let mut seen = String::new();
    for _ in 0..600 {
        if let Some(t) = select(count.clone()).await {
            seen = t.trim().to_string();
            if seen == "202\t202" {
                break;
            }
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    assert_eq!(seen, "202\t202", "every row once, after ClickHouse came back");
    let q = format!("SELECT JSONExtractString(request, 'text') FROM xolotl.exchanges_all WHERE id = '{}' FORMAT TSV", ids[0]);
    assert_eq!(select(q).await.unwrap(), format!("{}\n", "héllo 漢字 🦎 ".repeat(200)));
    use sha2::{Digest, Sha256};
    let sha = |b: &[u8]| hex::encode_upper(Sha256::digest(b));
    let q = format!(
        "SELECT length(request), hex(SHA256(request)), hex(SHA256(response)) FROM xolotl.exchanges_all WHERE id = '{}' FORMAT TSV",
        big.id
    );
    let whole = format!("5242880\t{}\t{}\n", sha(big.request.as_bytes()), sha(big.response.as_bytes()));
    assert_eq!(select(q).await.unwrap(), whole, "the row sent in parts is joined back exactly");
    let q = format!(
        "SELECT response_encoding, hex(SHA256(if(response_encoding = 'base64', base64Decode(response), response))) FROM xolotl.exchanges_all WHERE id = '{}' FORMAT TSV",
        bin.id
    );
    assert_eq!(select(q).await.unwrap(), format!("base64\t{}\n", sha(&binary)));
    let errors = select("SELECT count() FROM xolotl.exchanges_errors FORMAT TSV".into()).await.unwrap();
    assert_eq!(errors.trim(), "0");
    exporter.shutdown().await;
}

/// Repair either a missing stream or its subject coverage without restarting
/// the gateway. No row may be consumed before the stream passes validation.
#[tokio::test]
#[ignore = "needs a NATS server"]
async fn nats_rows_wait_for_stream_repair() {
    let _ = tracing_subscriber::fmt().with_test_writer().try_init();
    let _turn = SERVER.lock().await;
    for missing in [true, false] {
        let Some(s) = Server::new(&[&subject("team/laptop")], -1).await else { panic!("set XOLOTL_TEST_NATS") };
        if missing {
            s.js.delete_stream(&s.stream).await.unwrap();
        }
        let dir = tempfile::tempdir().unwrap();
        let exporter = exporter(s.cfg(), dir.path()).await;
        let r = row(&uuid::Uuid::now_v7().to_string());
        exporter.enqueue_row(r.clone()).await;
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert!(exporter.spool().used() > 0, "invalid stream must keep rows in the spool");
        let config = stream::Config {
            name: s.stream.clone(),
            subjects: vec![SUBJECTS.into()],
            duplicate_window: Duration::from_secs(120),
            ..Default::default()
        };
        if missing {
            s.js.create_stream(config).await.unwrap();
        } else {
            s.js.update_stream(config).await.unwrap();
        }
        assert!(drained(&exporter, 15).await, "repair must resume publishing without restarting xolotl");
        let messages = s.messages().await;
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].1, r.id);
        exporter.shutdown().await;
        s.delete().await;
    }
}

/// Stop the server before sink initialization, then prove initial retry, first
/// connection stream validation, spool delivery, and a later reconnect.
#[tokio::test]
#[ignore = "needs a NATS server in docker"]
async fn nats_initial_outage_preserves_rows_and_later_reconnects() {
    let _turn = SERVER.lock().await;
    let container = std::env::var("XOLOTL_TEST_NATS_CONTAINER").expect("set XOLOTL_TEST_NATS_CONTAINER");
    let Some(s) = Server::new(&[SUBJECTS], -1).await else { panic!("set XOLOTL_TEST_NATS") };
    let docker = |verb: &str| {
        assert!(std::process::Command::new("docker").args([verb, &container]).status().unwrap().success());
    };
    docker("stop");
    let sink =
        tokio::time::timeout(Duration::from_secs(1), start(s.cfg(), None)).await.expect("offline startup must return promptly").unwrap();
    let dir = tempfile::tempdir().unwrap();
    let exporter = Exporter::new(dir.path(), 1 << 32, vec![sink]).unwrap();
    let mut ids = Vec::new();
    for _ in 0..2 {
        let id = uuid::Uuid::now_v7().to_string();
        exporter.enqueue_row(row(&id)).await;
        ids.push(id);
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert!(exporter.spool().used() > 0, "rows wait through each outage");
        docker("start");
        assert!(drained(&exporter, 30).await, "the spool drains after NATS comes back");
        if ids.len() < 2 {
            docker("stop");
        }
    }
    let s = Server { js: jetstream::new(async_nats::connect(&s.url).await.unwrap()), ..s };
    let stored: Vec<String> = s.messages().await.into_iter().map(|(_, id, _)| id).collect();
    assert_eq!(stored, ids);
    exporter.shutdown().await;
    s.delete().await;
}
