//! Anthropic and OpenAI API accounts at the route: the endpoints a Claude or
//! Codex subscription serves, policy, usage.
// ---
// relationships:
//   tests: accounts
// ---
use super::*;

/// `anth` (Anthropic API) and `oai` (OpenAI API) provider accounts on the mock server.
async fn api_harness() -> Harness {
    let secrets: Secrets = Arc::new(MemoryStore::default());
    secrets.put("providers/anth", json!({"api_key": "anth-key"}).as_object().unwrap().clone()).await.unwrap();
    secrets.put("providers/oai", json!({"api_key": "oai-key"}).as_object().unwrap().clone()).await.unwrap();
    harness_with_secrets(
        |cfg| {
            let uri = cfg.subscription.endpoints.claude_api.clone();
            let account = |kind, base: String| ProviderConfig { kind, base_url: Some(base), ..Default::default() };
            cfg.gateway.providers.insert("anth".into(), account(ProviderKind::Anthropic, format!("{uri}/anth")));
            cfg.gateway.providers.insert("oai".into(), account(ProviderKind::Openai, format!("{uri}/oai/v1")));
            cfg.catalog.static_models.insert("anth".into(), vec!["claude-haiku-5-5".into()]);
            cfg.catalog.static_models.insert("oai".into(), vec!["gpt-6".into()]);
        },
        secrets,
    )
    .await
}

fn message(text: &str) -> Value {
    json!({"id": "msg_1", "type": "message", "role": "assistant", "content": [{"type": "text", "text": text}],
        "stop_reason": "end_turn", "usage": {"input_tokens": 7, "output_tokens": 3, "cache_read_input_tokens": 5}})
}

#[tokio::test]
async fn anthropic_api_accounts_serve_the_claude_code_path() {
    let h = api_harness().await;
    Mock::given(method("POST"))
        .and(path("/anth/v1/messages"))
        .and(header("x-api-key", "anth-key"))
        .and(header("anthropic-version", "2023-06-01"))
        .respond_with(ResponseTemplate::new(200).set_body_json(message("hello")))
        .mount(&h.upstream)
        .await;
    Mock::given(method("POST"))
        .and(path("/anth/v1/messages/count_tokens"))
        .and(header("x-api-key", "anth-key"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"input_tokens": 9})))
        .mount(&h.upstream)
        .await;
    let renames = BTreeMap::from([("anth/claude-haiku-5-5".to_string(), "haiku".to_string())]);
    let key = h.key(Policy { renames, ..policy("p") }).await;

    // A Claude Code request, with a cache breakpoint and its betas.
    let system = json!([{"type": "text", "text": "long prompt", "cache_control": {"type": "ephemeral", "ttl": "1h"}}]);
    let body = json!({"model": "haiku", "max_tokens": 8, "system": system, "betas": ["context-1m-2025-08-07"],
        "messages": [{"role": "user", "content": "hi"}]});
    let auth = format!("Bearer {key}");
    let headers = [("authorization", auth.as_str()), ("anthropic-beta", "oauth-2025-04-20,interleaved-thinking-2025-05-14")];
    let (status, out) = h.call_with("POST", "/anth/v1/messages", &headers, Some(body)).await;
    assert_eq!(status, 200, "{out}");
    assert_eq!(out["content"][0]["text"], "hello");

    let reqs = h.upstream.received_requests().await.unwrap();
    let sent = reqs.iter().find(|r| r.url.path() == "/anth/v1/messages").unwrap();
    assert!(sent.headers.get("authorization").is_none(), "the key goes in x-api-key only");
    assert_eq!(sent.headers["anthropic-beta"], "interleaved-thinking-2025-05-14,context-1m-2025-08-07", "no OAuth beta");
    let sent: Value = serde_json::from_slice(&sent.body).unwrap();
    assert_eq!((sent["model"].clone(), sent["system"].clone()), (json!("claude-haiku-5-5"), system), "cache breakpoints are kept");
    assert!(sent.get("betas").is_none());

    let count = json!({"model": "anth/claude-haiku-5-5", "messages": [{"role": "user", "content": "hi"}]});
    let (status, out) = h.call("POST", "/anth/v1/messages/count_tokens", Some(&key), Some(count)).await;
    assert_eq!((status, out["input_tokens"].clone()), (200, json!(9)), "{out}");

    // Usage is recorded against the account, cached tokens included.
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    let rows = h.state.db.usage_summary("provider", 0, &Default::default()).await.unwrap();
    let row = rows.iter().find(|r| r.key.as_deref() == Some("anth")).unwrap_or_else(|| panic!("{rows:?}"));
    assert_eq!((row.input_tokens, row.output_tokens, row.cached_tokens), (12, 3, 5));

    // A policy that leaves the account out can't reach it.
    let restricted = h.key(Policy { name: "r".into(), providers: vec!["claude".into()], ..Default::default() }).await;
    let body = json!({"model": "anth/claude-haiku-5-5", "max_tokens": 8, "messages": [{"role": "user", "content": "hi"}]});
    assert_eq!(h.call("POST", "/anth/v1/messages", Some(&restricted), Some(body)).await.0, 403);
}

#[tokio::test]
async fn openai_api_accounts_serve_responses_and_chat() {
    let mut h = api_harness().await;
    let clickhouse = MockServer::start().await;
    Mock::given(method("POST")).respond_with(ResponseTemplate::new(200)).mount(&clickhouse).await;
    crate::export::testing::clickhouse_columns(&clickhouse).await;
    let cfg = crate::config::ClickHouseConfig { url: clickhouse.uri(), create_table: false, flush_secs: 3600, ..Default::default() };
    let export = crate::export::Exporter::new(
        &crate::export::testing::spool(),
        1 << 30,
        vec![crate::export::clickhouse::start(cfg, None, None).unwrap()],
    )
    .unwrap();
    h.state.export = Some(export.clone());
    Mock::given(method("POST"))
        .and(path("/oai/v1/responses"))
        .and(header("authorization", "Bearer oai-key"))
        .and(body_partial_json(json!({"model": "gpt-6", "prompt_cache_key": "session-1"})))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "resp_1", "object": "response", "status": "completed", "model": "gpt-6",
            "output": [{"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "hi"}]}],
            "usage": {"input_tokens": 4, "output_tokens": 2, "input_tokens_details": {"cached_tokens": 3}},
        })))
        .mount(&h.upstream)
        .await;
    Mock::given(method("POST"))
        .and(path("/oai/v1/chat/completions"))
        .and(header("authorization", "Bearer oai-key"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "choices": [{"index": 0, "message": {"role": "assistant", "content": "hi"}, "finish_reason": "stop"}],
            "usage": {"prompt_tokens": 4, "completion_tokens": 1},
        })))
        .mount(&h.upstream)
        .await;
    let key = h.key(policy("p")).await;

    let body = json!({"model": "gpt-6", "input": "hi", "prompt_cache_key": "session-1"});
    let (status, out) = h.call("POST", "/oai/v1/responses", Some(&key), Some(body)).await;
    assert_eq!(status, 200, "{out}");
    assert_eq!(out["output"][0]["content"][0]["text"], "hi");
    let chat = json!({"model": "gpt-6", "messages": [{"role": "user", "content": "hi"}]});
    let (status, out) = h.call("POST", "/oai/v1/chat/completions", Some(&key), Some(chat)).await;
    assert_eq!(status, 200, "{out}");

    let (_, models) = h.call("GET", "/oai/v1/models", Some(&key), None).await;
    let gpt = models["data"].as_array().unwrap().iter().find(|m| m["id"] == "gpt-6").unwrap().clone();
    assert_eq!(gpt["endpoints"], json!(["/v1/responses", "/v1/chat/completions"]));

    // Exported like any other account, under its kind.
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    export.shutdown().await;
    let rows = crate::export::testing::inserted_rows(&clickhouse).await;
    assert_eq!(rows.len(), 2, "{rows:?}");
    assert!(rows.iter().all(|r| r["account_kind"] == "openai" && r["provider"] == "oai"), "{rows:?}");
}
