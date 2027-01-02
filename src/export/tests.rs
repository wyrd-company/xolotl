use serde_json::json;
use wiremock::matchers::{body_string_contains, header, method, query_param};
use wiremock::{Mock, MockServer, Request, ResponseTemplate};

use super::clickhouse::{Client, create_table_sql};
use super::*;
use crate::config::ClickHouseConfig;

/// An exporter with ClickHouse as its one destination, and its spool directory.
fn start(cfg: ClickHouseConfig, user: Option<String>, password: Option<String>) -> anyhow::Result<(tempfile::TempDir, Arc<Exporter>)> {
    let dir = tempfile::tempdir()?;
    let exporter = Exporter::new(dir.path(), 1 << 30, vec![clickhouse::start(cfg, user, password)?])?;
    Ok((dir, exporter))
}

fn bytes_of(v: &Value) -> Bytes {
    Bytes::from(serde_json::to_vec(v).unwrap())
}

fn cfg(url: &str) -> ClickHouseConfig {
    ClickHouseConfig { url: url.to_string(), flush_secs: 1, ..Default::default() }
}

pub(super) fn record(endpoint: &str, status: u16) -> RequestRecord {
    RequestRecord {
        client_id: Some("team/laptop".into()),
        provider: "claude".into(),
        account_id: Some("acct".into()),
        model: Some("sonnet".into()),
        endpoint: endpoint.into(),
        status,
        latency_ms: 1500,
        trace_id: Some("trace".into()),
        context_tokens: Some(12),
        ..Default::default()
    }
}

pub(super) fn finished<'a>(record: &'a RequestRecord, tools: &'a [String], sse: bool) -> Finished<'a> {
    Finished {
        record,
        started_at: "2026-11-07T10:00:00.250Z".parse().unwrap(),
        session_key: "abc",
        session_source: "claude-code",
        account_kind: "claude",
        upstream_model: "claude-sonnet-5-5",
        usage: TokenUsage { input: Some(12), output: Some(7), cached: Some(4), cache_write: None },
        tools,
        sse,
    }
}

/// A destination that hands each row it is given to the test.
pub(super) fn collecting(name: &'static str, bodies: bool) -> (Sink, tokio::sync::mpsc::UnboundedReceiver<Exchange>) {
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    let sink = Sink::new(name, bodies, move |mut q: Queue| async move {
        while let Some(batch) = q.next(100, usize::MAX).await {
            for ready in &batch {
                for row in &ready.rows {
                    let _ = tx.send(row.as_ref().clone());
                }
            }
            q.done(&batch);
        }
    });
    (sink, rx)
}

pub(super) async fn next(rx: &mut tokio::sync::mpsc::UnboundedReceiver<Exchange>) -> Exchange {
    tokio::time::timeout(Duration::from_secs(5), rx.recv()).await.expect("a row").expect("a row")
}

/// One exchange through the spool to a collecting destination: the request
/// body, then each attempt's response chunks and outcome.
async fn exchange(endpoint: &str, request: &[u8], attempts: &[(&RequestRecord, &[&[u8]], bool)], bodies: bool) -> Vec<Exchange> {
    let dir = tempfile::tempdir().unwrap();
    let (sink, mut rx) = collecting("test", bodies);
    let exporter = Exporter::new(dir.path(), 1 << 30, vec![sink]).unwrap();
    let capture = exporter.capture(endpoint, "team/laptop", Some(&Bytes::copy_from_slice(request))).await.unwrap();
    for (record, chunks, sse) in attempts {
        let n = capture.attempt();
        if capture.bodies() {
            for chunk in *chunks {
                capture.write_response(n, Bytes::copy_from_slice(chunk)).await.unwrap();
            }
        }
        capture.pending(n).submit(finished(record, &[], *sse)).await;
    }
    drop(capture);
    let mut rows = Vec::new();
    for _ in attempts {
        rows.push(next(&mut rx).await);
    }
    exporter.shutdown().await;
    assert_eq!(exporter.spool().used(), 0, "delivered exchanges leave the spool");
    rows
}

/// Every request ClickHouse received, as (query, body).
async fn received(s: &MockServer) -> Vec<(String, String)> {
    let reqs: Vec<Request> = s.received_requests().await.unwrap_or_default();
    reqs.iter()
        .map(|r| {
            let body = String::from_utf8_lossy(&r.body).into_owned();
            match r.url.query_pairs().find(|(k, _)| k == "query") {
                Some((_, q)) => (q.into_owned(), body),
                // A statement without input data is the body.
                None => (body, String::new()),
            }
        })
        .collect()
}

async fn inserted(s: &MockServer) -> Vec<Value> {
    received(s)
        .await
        .into_iter()
        .filter(|(q, _)| q.starts_with("INSERT"))
        .flat_map(|(_, b)| b.lines().map(|l| serde_json::from_str(l).unwrap()).collect::<Vec<Value>>())
        .collect()
}

async fn wait_for_inserts(s: &MockServer, n: usize) -> Vec<Value> {
    for _ in 0..200 {
        let rows = inserted(s).await;
        if rows.len() >= n {
            return rows;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("ClickHouse got fewer than {n} rows");
}

/// A ClickHouse whose export table has every column.
async fn clickhouse() -> MockServer {
    let s = MockServer::start().await;
    columns(&s, &["id", "request", "request_encoding", "response", "response_encoding"]).await;
    s
}

async fn columns(s: &MockServer, names: &[&str]) {
    columns_and_engine(s, names, "ReplacingMergeTree SETTINGS non_replicated_deduplication_window = 1000").await;
}

async fn columns_and_engine(s: &MockServer, names: &[&str], engine: &str) {
    Mock::given(method("POST"))
        .and(body_string_contains("system.columns"))
        .respond_with(ResponseTemplate::new(200).set_body_string(format!("{}\nengine:{engine}", names.join("\n"))))
        .mount(s)
        .await;
}

fn decoded(column: &Value, encoding: &Value) -> Vec<u8> {
    let text = column.as_str().unwrap();
    match encoding.as_str().unwrap() {
        "" => text.as_bytes().to_vec(),
        BASE64 => base64::engine::general_purpose::STANDARD.decode(text).unwrap(),
        other => panic!("unknown encoding {other}"),
    }
}

#[test]
fn truncates_on_a_char_boundary() {
    assert_eq!(truncate("héllo".into(), 2), ("h".to_string(), true));
    assert_eq!(truncate("héllo".into(), 3), ("hé".to_string(), true));
    assert_eq!(truncate("hi".into(), 2), ("hi".to_string(), false));
}

#[test]
fn a_body_that_is_not_utf8_is_kept_in_base64() {
    assert_eq!(encode_body(b"h\xc3\xa9".to_vec()), ("hé".to_string(), String::new()));
    let binary = vec![0xff, 0x00, 0xc3];
    let (text, encoding) = encode_body(binary.clone());
    assert_eq!(encoding, BASE64);
    assert_eq!(decoded(&json!(text), &json!(encoding)), binary);
}

#[test]
fn existing_export_timestamps_round_trip_at_millisecond_precision() {
    let stored = json!({"started_at": "2026-11-07 10:00:00.250", "finished_at": "2026-11-07 10:00:02.000"});
    let row: Exchange = serde_json::from_value(stored.clone()).unwrap();
    let serialized = serde_json::to_value(row).unwrap();
    assert_eq!(serialized["started_at"], stored["started_at"]);
    assert_eq!(serialized["finished_at"], stored["finished_at"]);
    assert_eq!(timestamp("2026-11-07T02:00:00.250987654-08:00".parse().unwrap()), stored["started_at"].as_str().unwrap());
    assert_eq!(timestamp("2026-11-07T10:00:02+00:00".parse().unwrap()), stored["finished_at"].as_str().unwrap());
}

#[tokio::test]
async fn assembles_a_streamed_messages_response() {
    let sse = concat!(
        "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"m\",\"usage\":{\"input_tokens\":12}}}\n\n",
        "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
        "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"Hello \"}}\n\n",
        "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"there\"}}\n\n",
        "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
        "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":1,\"content_block\":{\"type\":\"tool_use\",\"id\":\"t1\",\"name\":\"Read\",\"input\":{}}}\n\n",
        "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"path\\\":\\\"a\\\"}\"}}\n\n",
        "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":1}\n\n",
        "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"tool_use\"},\"usage\":{\"output_tokens\":7}}\n\n",
        "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
    );
    let request = bytes_of(&json!({"model": "sonnet", "messages": [{"role": "user", "content": "hi"}]}));
    let r = record("/v1/messages", 200);
    // The stream arrives in pieces that split lines and characters.
    let pieces: Vec<&[u8]> = sse.as_bytes().chunks(37).collect();
    let [row] = exchange("/v1/messages", &request, &[(&r, &pieces, true)], true).await.try_into().unwrap();
    assert_eq!(row.started_at, "2026-11-07 10:00:00.250");
    assert_eq!(row.finished_at, "2026-11-07 10:00:01.750");
    assert_eq!(row.client_endpoint, "/v1/messages");
    assert_eq!(row.session_key, "abc");
    assert!(row.streamed);
    assert_eq!(row.output_text, "Hello there");
    assert_eq!(row.stop_reason, "tool_use");
    assert_eq!(row.error, "");
    let output: Value = serde_json::from_str(&row.output).unwrap();
    assert_eq!(output[1], json!({"type": "tool_call", "id": "t1", "name": "Read", "arguments": "{\"path\":\"a\"}"}));
    assert_eq!(row.request.as_bytes(), &request[..]);
    assert_eq!(row.response, sse);
    assert_eq!((row.request_encoding.as_str(), row.response_encoding.as_str()), ("", ""));
}

#[tokio::test]
async fn a_forwarded_row_carries_the_captures_price_and_leaves_an_unknown_one_null() {
    let dir = tempfile::tempdir().unwrap();
    let (sink, mut rx) = collecting("test", false);
    let exporter = Exporter::new(dir.path(), 1 << 30, vec![sink]).unwrap();
    for (cost, context_window) in [(Some(0.25), Some(1_048_576)), (None, None)] {
        let hold = exporter.clone().hold("team/laptop", "models.example", "/v1internal:generateContent", "").unwrap();
        hold.submit(Forwarded {
            client_id: "team/laptop".into(),
            host: "models.example".into(),
            path: "/v1internal:generateContent".into(),
            status: 200,
            started_at: "2026-11-07T10:00:00.250Z".parse().unwrap(),
            latency_ms: 1500,
            trace_id: String::new(),
            request: BodyInfo::default(),
            response: BodyInfo::default(),
            observed: Default::default(),
            cost,
            context_window,
            error: None,
        });
        let row = serde_json::to_value(next(&mut rx).await).unwrap();
        assert_eq!((&row["cost"], &row["context_window"]), (&json!(cost), &json!(context_window)));
    }
}

#[tokio::test]
async fn records_the_upstream_error_and_each_attempt() {
    let failed = record("/v1/responses", 429);
    let body: &[u8] = br#"{"error":{"type":"usage_limit_reached","message":"try later"}}"#;
    let ok = record("/v1/responses", 200);
    let answer = json!({"output": [{"type": "message", "content": [{"type": "output_text", "text": "yes"}]}]}).to_string();
    let rows = exchange("/v1/chat/completions", b"{}", &[(&failed, &[body], false), (&ok, &[answer.as_bytes()], false)], true).await;
    assert_eq!(rows[0].error, "usage_limit_reached: try later");
    assert_eq!(rows[0].output, "");
    assert_eq!(rows[0].response.as_bytes(), body);
    assert_eq!(rows[1].status, 200);
    assert_eq!(rows[1].response, answer);
    assert_ne!(rows[0].id, rows[1].id, "each attempt is a row of its own");
    assert!(uuid::Uuid::parse_str(&rows[1].id).is_ok());
    // No response at all: a request that never reached an upstream.
    let [row] = exchange("/v1/responses", b"{}", &[(&record("/v1/responses", 503), &[], false)], true).await.try_into().unwrap();
    assert_eq!((row.status, row.response.as_str(), row.error.as_str()), (503, "", ""));
}

#[tokio::test]
async fn without_bodies_keeps_only_the_log_fields() {
    let r = record("/v1/messages", 200);
    let [row] = exchange("/v1/messages", b"{\"model\":\"secret prompt\"}", &[(&r, &[b"{}"], false)], false).await.try_into().unwrap();
    assert_eq!((row.request.as_str(), row.response.as_str()), ("", ""));
    assert_eq!(row.input_tokens, Some(12));
}

#[tokio::test]
async fn binary_and_large_bodies_are_kept_exactly() {
    // Larger than the old 4 MiB limit, and not UTF-8.
    let request: Vec<u8> = (0..5 * 1024 * 1024 + 7).map(|i| (i * 31 % 256) as u8).collect();
    let response: Vec<u8> = (0..6 * 1024 * 1024).map(|i| (i * 17 % 251) as u8).collect();
    let r = record("/v1/audio/speech", 200);
    let pieces: Vec<&[u8]> = response.chunks(64 * 1024).collect();
    let [row] = exchange("/v1/audio/speech", &request, &[(&r, &pieces, false)], true).await.try_into().unwrap();
    assert_eq!(decoded(&json!(row.request), &json!(row.request_encoding)), request);
    assert_eq!(decoded(&json!(row.response), &json!(row.response_encoding)), response);
    assert_eq!(row.response_encoding, BASE64);
}

#[tokio::test]
async fn a_cut_off_stream_keeps_what_arrived() {
    let sse = concat!(
        "data: {\"type\":\"response.created\",\"response\":{\"id\":\"r\"}}\n\n",
        "data: {\"type\":\"response.output_item.added\",\"output_index\":0,\"item\":{\"type\":\"message\",\"role\":\"assistant\"}}\n\n",
        "data: {\"type\":\"response.content_part.added\",\"output_index\":0,\"content_index\":0,\"part\":{\"type\":\"output_text\",\"text\":\"\"}}\n\n",
        "data: {\"type\":\"response.output_text.delta\",\"output_index\":0,\"content_index\":0,\"delta\":\"partial ans\"}\n\n",
    );
    let r = record("/v1/responses", 200);
    let [row] = exchange("/v1/responses", b"{}", &[(&r, &[sse.as_bytes()], true)], true).await.try_into().unwrap();
    assert_eq!(row.output_text, "partial ans");
    assert_eq!(row.response, sse);
    assert!(row.error.contains("ended before the response completed"), "{}", row.error);
    assert_eq!(row.stop_reason, "");
}

#[tokio::test]
async fn a_passthrough_query_string_still_assembles() {
    let body = json!({"choices": [{"message": {"role": "assistant", "content": "yes"}, "finish_reason": "stop"}]}).to_string();
    let r = record("/v1/chat/completions?beta=1", 200);
    let [row] = exchange("/v1/chat/completions", b"{}", &[(&r, &[body.as_bytes()], false)], true).await.try_into().unwrap();
    assert_eq!(row.output_text, "yes");
}

#[tokio::test]
async fn an_error_body_without_a_message_is_cut_in_the_error_column_only() {
    let body = "x".repeat(MAX_ERROR_BYTES * 4);
    let r = record("/v1/chat/completions", 500);
    let [row] = exchange("/", b"{}", &[(&r, &[body.as_bytes()], false)], true).await.try_into().unwrap();
    assert!(row.error.len() <= MAX_ERROR_BYTES && row.error.starts_with("api_error: xxx"), "{}", row.error.len());
    assert_eq!(row.response, body, "the response itself is whole");
}

#[tokio::test]
async fn a_streamed_request_is_spooled_before_it_moves_on() {
    use futures::StreamExt;
    let dir = tempfile::tempdir().unwrap();
    let (sink, mut rx) = collecting("test", true);
    let exporter = Exporter::new(dir.path(), 1 << 30, vec![sink]).unwrap();
    let capture = exporter.capture("/v1/audio/transcriptions", "team/laptop", None).await.unwrap();
    let parts: Vec<Result<Bytes, std::io::Error>> = vec![Ok(Bytes::from_static(b"\x00\xffmulti")), Ok(Bytes::from_static(b"part\xfe"))];
    let sent: Vec<Bytes> = capture.tee_request(futures::stream::iter(parts)).map(|c| c.unwrap()).collect().await;
    assert_eq!(sent.concat(), b"\x00\xffmultipart\xfe");
    let n = capture.attempt();
    capture.pending(n).submit(finished(&record("/v1/audio/transcriptions", 200), &[], false)).await;
    drop(capture);
    let row = next(&mut rx).await;
    assert_eq!(decoded(&json!(row.request), &json!(row.request_encoding)), b"\x00\xffmultipart\xfe");
    exporter.shutdown().await;
}

#[tokio::test]
async fn a_full_spool_refuses_the_request_before_it_moves_on() {
    let dir = tempfile::tempdir().unwrap();
    // A destination that never delivers.
    let sink = Sink::new("stuck", true, |_q: Queue| futures::future::pending::<()>());
    let exporter = Exporter::new(dir.path(), 1024, vec![sink]).unwrap();
    let first = exporter.capture("/v1/messages", "c", Some(&Bytes::from(vec![b'x'; 2048]))).await.unwrap();
    let refused = exporter.capture("/v1/messages", "c", Some(&Bytes::from_static(b"{}"))).await;
    assert!(matches!(refused, Err(Refused::Full { .. })), "{refused:?}");
    drop(first);
}

#[tokio::test]
async fn a_request_is_exported_when_the_spool_fails_before_the_first_response_chunk() {
    let dir = tempfile::tempdir().unwrap();
    let (sink, mut rx) = collecting("test", true);
    let exporter = Exporter::new(dir.path(), 1 << 30, vec![sink]).unwrap();
    let capture = exporter.capture("/v1/messages", "team/laptop", Some(&Bytes::from_static(b"{\"q\":1}"))).await.unwrap();
    let n = capture.attempt();
    capture.break_spool();
    assert!(capture.write_response(n, Bytes::from_static(b"event: message_start\n")).await.is_err());
    capture.pending(n).submit(finished(&record("/v1/messages", 200), &[], false)).await;
    drop(capture);
    let row = next(&mut rx).await;
    assert_eq!(row.request, "{\"q\":1}");
    assert_eq!(row.status, 499);
    assert!(row.error.starts_with("incomplete"), "{}", row.error);
    exporter.shutdown().await;
}

#[tokio::test]
async fn an_exchange_interrupted_by_a_crash_is_exported_after_the_restart() {
    let dir = tempfile::tempdir().unwrap();
    {
        let sink = Sink::new("test", true, |_q: Queue| futures::future::pending::<()>());
        let exporter = Exporter::new(dir.path(), 1 << 30, vec![sink]).unwrap();
        let capture = exporter.capture("/v1/messages", "team/laptop", Some(&Bytes::from_static(b"{\"q\":1}"))).await.unwrap();
        let n = capture.attempt();
        capture.write_response(n, Bytes::from_static(b"event: message_start\n")).await.unwrap();
        // The process dies here: nothing is finished or handed on.
        std::mem::forget(capture);
    }
    let (sink, mut rx) = collecting("test", true);
    let exporter = Exporter::new(dir.path(), 1 << 30, vec![sink]).unwrap();
    let row = next(&mut rx).await;
    assert_eq!(row.request, "{\"q\":1}");
    assert_eq!(row.response, "event: message_start\n");
    assert_eq!(row.client_id, "team/laptop");
    assert_eq!(row.error, "incomplete: xolotl stopped before the exchange finished");
    exporter.shutdown().await;
    assert_eq!(exporter.spool().used(), 0);
}

#[tokio::test]
async fn creates_the_table_then_inserts_batches() {
    let s = clickhouse().await;
    Mock::given(method("POST"))
        .and(header("X-ClickHouse-User", "xolotl"))
        .and(header("X-ClickHouse-Key", "pw"))
        .and(query_param("input_format_skip_unknown_fields", "1"))
        .respond_with(ResponseTemplate::new(200))
        .mount(&s)
        .await;
    let (_dir, exporter) =
        start(ClickHouseConfig { batch_rows: 2, ttl_days: 30, ..cfg(&s.uri()) }, Some("xolotl".into()), Some("pw".into())).unwrap();
    for _ in 0..3 {
        let capture = exporter.capture("/v1/messages", "team/laptop", Some(&bytes_of(&json!({"model": "m"})))).await.unwrap();
        let n = capture.attempt();
        capture.pending(n).submit(finished(&record("/v1/messages", 200), &[], false)).await;
    }
    let rows = wait_for_inserts(&s, 3).await;
    assert_eq!(rows[0]["session_key"], "abc");
    assert_eq!(rows[0]["cached_tokens"], 4);
    assert_eq!(rows[0]["cache_write_tokens"], Value::Null);
    let queries = received(&s).await;
    assert!(queries[0].0.starts_with("CREATE TABLE IF NOT EXISTS xolotl.llm_exchanges"), "{}", queries[0].0);
    assert!(queries[0].0.contains("INTERVAL 30 DAY"));
    assert_eq!(queries.iter().filter(|(q, _)| q.starts_with("CREATE")).count(), 1);
    exporter.shutdown().await;
    assert_eq!(exporter.spool().used(), 0);
}

#[tokio::test]
async fn a_failed_insert_waits_in_the_spool_and_is_retried_with_one_token_across_a_restart() {
    let submit = async |exporter: &Arc<Exporter>, q: u32| {
        let capture = exporter.capture("/v1/messages", "team/laptop", Some(&bytes_of(&json!({"q": q})))).await.unwrap();
        let n = capture.attempt();
        capture.pending(n).submit(finished(&record("/v1/messages", 200), &[], false)).await;
    };
    let s = clickhouse().await;
    // ClickHouse may have stored the first insert before it failed: the retry must be recognisable.
    Mock::given(method("POST"))
        .and(body_string_contains("\"request\""))
        .respond_with(ResponseTemplate::new(500).set_body_string("Code: 999. DB::Exception: lost"))
        .up_to_n_times(1)
        .mount(&s)
        .await;
    let dir = tempfile::tempdir().unwrap();
    let ch = ClickHouseConfig { create_table: false, batch_rows: 10, flush_secs: 1, ..cfg(&s.uri()) };
    let exporter = Exporter::new(dir.path(), 1 << 30, vec![clickhouse::start(ch.clone(), None, None).unwrap()]).unwrap();
    submit(&exporter, 1).await;
    // Stop while the batch waits for its retry: it stays in the spool.
    for _ in 0..100 {
        if received(&s).await.iter().any(|(q, _)| q.starts_with("INSERT")) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    // Another exchange arrives meanwhile: after the restart it must not join
    // the batch, or the batch would carry another token and be stored twice.
    submit(&exporter, 2).await;
    exporter.shutdown().await;
    assert!(exporter.spool().used() > 0, "the failed batch waits in the spool");
    Mock::given(method("POST")).respond_with(ResponseTemplate::new(200)).mount(&s).await;
    let exporter = Exporter::new(dir.path(), 1 << 30, vec![clickhouse::start(ch, None, None).unwrap()]).unwrap();
    wait_for_inserts(&s, 3).await;
    exporter.shutdown().await;
    assert_eq!(exporter.spool().used(), 0);
    let reqs = s.received_requests().await.unwrap();
    let tokens: Vec<String> = reqs
        .iter()
        .filter_map(|r| r.url.query_pairs().find(|(k, _)| k == "insert_deduplication_token").map(|(_, v)| v.into_owned()))
        .collect();
    assert_eq!(tokens.len(), 3);
    assert_eq!(tokens[0], tokens[1], "the retry after the restart carries the same token");
    assert_ne!(tokens[1], tokens[2]);
    assert!(
        reqs.iter()
            .filter(|r| r.url.query().is_some_and(|q| q.contains("INSERT")))
            .all(|r| r.url.query_pairs().any(|(k, v)| k == "wait_end_of_query" && v == "1"))
    );
}

#[tokio::test]
async fn a_batch_cleaned_up_halfway_is_retried_with_its_token() {
    let s = clickhouse().await;
    // Stored, but the answer was lost.
    Mock::given(method("POST"))
        .and(body_string_contains("\"request\""))
        .respond_with(ResponseTemplate::new(500).set_body_string("Code: 999. DB::Exception: lost"))
        .mount(&s)
        .await;
    let dir = tempfile::tempdir().unwrap();
    let ch = ClickHouseConfig { create_table: false, batch_rows: 2, flush_secs: 5, ..cfg(&s.uri()) };
    let exporter = Exporter::new(dir.path(), 1 << 30, vec![clickhouse::start(ch.clone(), None, None).unwrap()]).unwrap();
    for q in 0..2 {
        let capture = exporter.capture("/v1/messages", "c", Some(&bytes_of(&json!({"q": q})))).await.unwrap();
        let n = capture.attempt();
        capture.pending(n).submit(finished(&record("/v1/messages", 200), &[], false)).await;
    }
    wait_for_inserts(&s, 2).await;
    exporter.shutdown().await;
    // Killed while removing the stored batch's files: one is gone, one is left.
    let waiting = exporter.spool().ready("clickhouse").unwrap();
    assert_eq!(waiting.len(), 2);
    exporter.spool().release(&waiting[0]).unwrap();
    s.reset().await;
    columns(&s, &["id", "request", "request_encoding", "response", "response_encoding"]).await;
    Mock::given(method("POST")).respond_with(ResponseTemplate::new(200)).mount(&s).await;
    let first = std::fs::read_to_string(dir.path().join("batch-clickhouse")).unwrap();
    let exporter = Exporter::new(dir.path(), 1 << 30, vec![clickhouse::start(ch, None, None).unwrap()]).unwrap();
    wait_for_inserts(&s, 1).await;
    exporter.shutdown().await;
    let token = s
        .received_requests()
        .await
        .unwrap()
        .iter()
        .find_map(|r| r.url.query_pairs().find(|(k, _)| k == "insert_deduplication_token").map(|(_, v)| v.into_owned()))
        .unwrap();
    use sha2::{Digest, Sha256};
    let mut ids = Sha256::new();
    for name in first.lines() {
        ids.update(name.as_bytes());
        ids.update(b"\n");
    }
    assert_eq!(token, hex::encode(ids.finalize()), "the rest of the batch carries the token the stored batch had");
    assert_eq!(exporter.spool().used(), 0);
}

#[tokio::test]
async fn a_table_without_the_body_columns_holds_the_rows_in_the_spool() {
    let s = MockServer::start().await;
    columns(&s, &["id", "request", "response"]).await;
    Mock::given(method("POST")).respond_with(ResponseTemplate::new(200)).mount(&s).await;
    let (_dir, exporter) = start(ClickHouseConfig { create_table: false, ..cfg(&s.uri()) }, None, None).unwrap();
    let capture = exporter.capture("/v1/messages", "c", Some(&bytes_of(&json!({})))).await.unwrap();
    let n = capture.attempt();
    capture.pending(n).submit(finished(&record("/v1/messages", 200), &[], false)).await;
    drop(capture);
    tokio::time::sleep(Duration::from_millis(1500)).await;
    exporter.shutdown().await;
    assert!(inserted(&s).await.is_empty(), "nothing is inserted into a table that would drop the encodings");
    assert!(exporter.spool().used() > 0);
}

#[tokio::test]
async fn a_table_that_keeps_repeated_inserts_holds_the_rows_in_the_spool() {
    let s = MockServer::start().await;
    // A table made by an earlier version.
    columns_and_engine(
        &s,
        &["id", "request", "request_encoding", "response", "response_encoding"],
        "MergeTree PARTITION BY toYYYYMM(started_at) ORDER BY (client_id, started_at)",
    )
    .await;
    Mock::given(method("POST")).respond_with(ResponseTemplate::new(200)).mount(&s).await;
    let (_dir, exporter) = start(ClickHouseConfig { create_table: false, ..cfg(&s.uri()) }, None, None).unwrap();
    let capture = exporter.capture("/v1/messages", "c", Some(&bytes_of(&json!({})))).await.unwrap();
    let n = capture.attempt();
    capture.pending(n).submit(finished(&record("/v1/messages", 200), &[], false)).await;
    drop(capture);
    tokio::time::sleep(Duration::from_millis(1500)).await;
    exporter.shutdown().await;
    assert!(inserted(&s).await.is_empty(), "nothing is inserted into a table that could store a retried batch twice");
    assert!(exporter.spool().used() > 0);
}

#[test]
fn a_table_dedupes_when_replicated_or_given_a_window() {
    for (engine, dedupes) in [
        ("ReplicatedReplacingMergeTree('/t', '{replica}') ORDER BY id", true),
        ("SharedMergeTree ORDER BY id", true),
        ("ReplacingMergeTree ORDER BY id SETTINGS non_replicated_deduplication_window = 1000, index_granularity = 8192", true),
        ("MergeTree ORDER BY id SETTINGS non_replicated_deduplication_window = 0", false),
        ("MergeTree ORDER BY id SETTINGS index_granularity = 8192", false),
        ("", false),
    ] {
        assert_eq!(clickhouse::dedupes(engine), dedupes, "{engine}");
    }
}

#[test]
fn the_table_sql_has_every_column() {
    let sql = create_table_sql(&ClickHouseConfig::default());
    let row = serde_json::to_value(Exchange::default()).unwrap();
    for column in row.as_object().unwrap().keys() {
        assert!(sql.contains(&format!("\n    {column} ")), "{column} is not in the table");
    }
    assert!(!sql.contains("TTL"));
    assert!(sql.contains("ReplacingMergeTree") && sql.contains("started_at, id)"));
}

#[tokio::test]
async fn an_exception_after_a_200_is_a_failure() {
    let s = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_string("Code: 241. DB::Exception: memory"))
        .mount(&s)
        .await;
    let client = Client { http: reqwest::Client::new(), url: s.uri(), user: None, password: None };
    assert!(client.query("INSERT INTO t FORMAT JSONEachRow", bytes::Bytes::from_static(b"{}\n"), &[]).await.is_err());
}

#[tokio::test]
async fn shutdown_waits_for_rows_being_built() {
    let s = clickhouse().await;
    Mock::given(method("POST")).respond_with(ResponseTemplate::new(200)).mount(&s).await;
    let (_dir, exporter) = start(ClickHouseConfig { create_table: false, flush_secs: 3600, ..cfg(&s.uri()) }, None, None).unwrap();
    let capture = exporter.capture("/v1/messages", "c", Some(&bytes_of(&json!({})))).await.unwrap();
    let pending = capture.pending(capture.attempt());
    drop(capture);
    let late = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(200)).await;
        pending.submit(finished(&record("/v1/messages", 200), &[], false)).await;
    });
    exporter.shutdown().await;
    late.await.unwrap();
    assert_eq!(wait_for_inserts(&s, 1).await.len(), 1);
}

#[tokio::test]
async fn a_ca_bundle_that_cant_be_read_stops_startup() {
    let missing = ClickHouseConfig { ca_cert: Some("/nonexistent/ca.pem".into()), ..cfg("https://127.0.0.1:9") };
    let err = clickhouse::start(missing, None, None).err().expect("a missing CA bundle is an error");
    assert!(format!("{err:#}").contains("reading ClickHouse CA /nonexistent/ca.pem"), "{err:#}");

    let dir = tempfile::tempdir().unwrap();
    let garbage = dir.path().join("ca.pem");
    std::fs::write(&garbage, "-----BEGIN CERTIFICATE-----\nnot base64\n-----END CERTIFICATE-----\n").unwrap();
    let bad = ClickHouseConfig { ca_cert: Some(garbage), ..cfg("https://127.0.0.1:9") };
    assert!(clickhouse::start(bad, None, None).is_err(), "an unparseable CA bundle is an error");
}

/// Against a real server: `XOLOTL_TEST_CLICKHOUSE=http://user:password@host:8123 cargo test -- --ignored clickhouse`.
/// The database `xolotl` must exist. Stops and restarts the destination
/// mid-way, and checks the stored bytes.
#[tokio::test]
#[ignore = "needs a ClickHouse server"]
async fn inserts_into_a_real_clickhouse() {
    let Ok(raw) = std::env::var("XOLOTL_TEST_CLICKHOUSE") else { return };
    let url = url::Url::parse(&raw).unwrap();
    let (user, password) = (Some(url.username().to_string()), url.password().map(str::to_string));
    let mut base = url.clone();
    base.set_username("").unwrap();
    base.set_password(None).unwrap();
    let table = format!("test_{}", uuid::Uuid::new_v4().simple());
    let ch = ClickHouseConfig { url: base.to_string(), table: table.clone(), ttl_days: 7, ..cfg(base.as_str()) };
    let dir = tempfile::tempdir().unwrap();
    let request = bytes_of(&json!({"model": "m", "messages": [{"role": "user", "content": "héllo"}]}));
    let binary: Vec<u8> = (0..5 * 1024 * 1024).map(|i| (i % 256) as u8).collect();
    let started_at = Timestamp::now();
    {
        let exporter =
            Exporter::new(dir.path(), 1 << 32, vec![clickhouse::start(ch.clone(), user.clone(), password.clone()).unwrap()]).unwrap();
        let capture = exporter.capture("/v1/messages", "team/laptop", Some(&request)).await.unwrap();
        let ok = record("/v1/messages", 200);
        let n = capture.attempt();
        capture.write_response(n, Bytes::from_static(b"data: {\"x\":1}\n\n")).await.unwrap();
        capture.pending(n).submit(Finished { started_at, ..finished(&ok, &[], true) }).await;
        drop(capture);
        let capture = exporter.capture("/v1/audio/speech", "team/laptop", Some(&Bytes::from_static(b"{}"))).await.unwrap();
        let n = capture.attempt();
        for chunk in binary.chunks(100_000) {
            capture.write_response(n, Bytes::copy_from_slice(chunk)).await.unwrap();
        }
        capture.pending(n).submit(Finished { started_at, ..finished(&record("/v1/audio/speech", 200), &[], false) }).await;
        drop(capture);
        exporter.shutdown().await;
    }
    // A restart delivers whatever shutdown left.
    let exporter = Exporter::new(dir.path(), 1 << 32, vec![clickhouse::start(ch, user.clone(), password.clone()).unwrap()]).unwrap();
    for _ in 0..100 {
        if exporter.spool().used() == 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    exporter.shutdown().await;
    assert_eq!(exporter.spool().used(), 0);

    let client = Client { http: reqwest::Client::new(), url: base.to_string(), user, password };
    let select = format!(
        "SELECT client_endpoint, hex(SHA256(request)) AS req, hex(SHA256(if(response_encoding = 'base64', base64Decode(response), response))) AS resp \
         FROM xolotl.{table} FINAL ORDER BY client_endpoint FORMAT JSONEachRow"
    );
    let text = client.select(&select).await.unwrap();
    let _ = client.query(&format!("DROP TABLE xolotl.{table}"), bytes::Bytes::new(), &[]).await;
    let rows: Vec<Value> = text.lines().map(|l| serde_json::from_str(l).unwrap_or_else(|e| panic!("{e}: {text}"))).collect();
    use sha2::{Digest, Sha256};
    let sha = |b: &[u8]| hex::encode_upper(Sha256::digest(b));
    assert_eq!(rows.len(), 2, "{text}");
    assert_eq!(rows[0]["client_endpoint"], "/v1/audio/speech");
    assert_eq!(rows[0]["resp"], sha(&binary));
    assert_eq!(rows[1]["req"], sha(&request));
    assert_eq!(rows[1]["resp"], sha(b"data: {\"x\":1}\n\n"));
}
