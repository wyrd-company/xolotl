//! Each provider's path (`/<provider>/v1/...`): it reaches that provider
//! and no other, in the provider's own format, under the caller's policy.

use super::*;

/// Every path the upstream was asked for, in order.
async fn asked(h: &Harness) -> Vec<String> {
    h.upstream.received_requests().await.unwrap().iter().map(|r| r.url.path().to_string()).collect()
}

async fn oauth_account(h: &Harness, provider: SubProvider) {
    h.account(Credential {
        provider,
        access_token: format!("{provider}-tok"),
        refresh_token: Some("rt".into()),
        expires_at: Some(now() + 3600),
        account_id: Some("acct".into()),
        device_id: Some("dev".into()),
        ..Default::default()
    })
    .await;
}

fn ids(list: &Value) -> Vec<&str> {
    list["data"].as_array().unwrap().iter().map(|m| m["id"].as_str().unwrap()).collect()
}

#[tokio::test]
async fn each_subscription_provider_has_its_own_path() {
    let h = harness().await;
    for p in [SubProvider::Claude, SubProvider::Codex, SubProvider::Grok] {
        oauth_account(&h, p).await;
    }
    let done = "data: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\",\"output\":[]}}\n\n";
    for (upstream, provider, model, answer) in [
        ("/v1/messages", "claude", "claude-opus-5", ResponseTemplate::new(200).set_body_json(json!({"type": "message", "content": []}))),
        ("/backend-api/codex/responses", "codex", "gpt-6-codex", ResponseTemplate::new(200).set_body_raw(done, "text/event-stream")),
        ("/grok/v1/responses", "grok", "grok-build", ResponseTemplate::new(200).set_body_raw(done, "text/event-stream")),
    ] {
        Mock::given(method("POST"))
            .and(path(upstream))
            .and(header("authorization", format!("Bearer {provider}-tok").as_str()))
            .and(body_partial_json(json!({"model": model})))
            .respond_with(answer)
            .expect(if provider == "codex" { 2 } else { 1 })
            .mount(&h.upstream)
            .await;
    }
    let key = h.key(policy("p")).await;
    // Claude Code marks a million-token window in the name.
    let body = json!({"model": "claude-opus-5[1m]", "max_tokens": 1, "messages": [{"role": "user", "content": "hi"}]});
    let (status, out) = h.call("POST", "/claude/v1/messages", Some(&key), Some(body)).await;
    assert_eq!((status, &out["type"]), (200, &json!("message")), "{out}");
    let body = json!({"model": "gpt-6-codex", "stream": true, "input": "hi"});
    assert_eq!(h.call("POST", "/codex/v1/responses", Some(&key), Some(body)).await.0, 200);
    let body = json!({"model": "gpt-6-codex", "stream": true, "input": "hi"});
    assert_eq!(h.call("POST", "/codex/backend-api/codex/responses", Some(&key), Some(body)).await.0, 200, "the ChatGPT backend's path");
    for uri in ["/codex/v1/responses", "/codex/backend-api/codex/responses"] {
        assert_eq!(h.call("GET", uri, Some(&key), None).await.0, 426, "Codex then falls back to HTTP");
    }
    // Grok only streams: a client that didn't ask to gets JSON.
    let (status, out) = h.call("POST", "/grok/v1/responses", Some(&key), Some(json!({"model": "grok-build", "input": "hi"}))).await;
    assert_eq!((status, &out["status"]), (200, &json!("completed")), "{out}");
}

#[tokio::test]
async fn a_providers_path_never_reaches_another_provider() {
    let h = harness_with(|cfg| {
        // A gateway that sells another provider's models, in the client's own format.
        cfg.catalog.static_models.get_mut("llama").unwrap().push("anthropic/claude-opus-5".into());
    })
    .await;
    oauth_account(&h, SubProvider::Claude).await;
    // Both would answer anything, so only xolotl can refuse.
    for upstream in ["/llama/v1/messages", "/v1/messages"] {
        Mock::given(path(upstream)).respond_with(ResponseTemplate::new(200).set_body_json(json!({}))).mount(&h.upstream).await;
    }
    let renames = [("llama/busy", "house"), ("llama/qwen3", "small"), ("claude/claude-haiku-5-5", "small")];
    let renames = renames.into_iter().map(|(model, name)| (model.to_string(), name.to_string())).collect();
    let key = h.key(Policy { renames, ..policy("p") }).await;
    let ask = |uri: &'static str, model: &'static str| {
        h.call("POST", uri, Some(&key), Some(json!({"model": model, "max_tokens": 1, "messages": [{"role": "user", "content": "hi"}]})))
    };
    // By its plain name, its full name, one its provider doesn't list, and a rename.
    for model in ["anthropic/claude-opus-5", "llama/anthropic/claude-opus-5", "llama/unlisted", "qwen3", "house"] {
        let (status, body) = ask("/claude/v1/messages", model).await;
        assert_eq!((status, &body["error"]["type"]), (404, &json!("not_found_error")), "{model}: {body}");
    }
    assert_eq!(asked(&h).await, Vec::<String>::new(), "xolotl refuses");

    // A name two providers give a model means the path's provider's, and a
    // model the provider hasn't listed is its own to answer for.
    for (model, sent) in [("small", "claude-haiku-5-5"), ("claude-new", "claude-new"), ("claude/claude-new", "claude-new")] {
        assert_eq!(ask("/claude/v1/messages", model).await.0, 200, "{model}");
        let requests = h.upstream.received_requests().await.unwrap();
        let last = requests.last().unwrap();
        assert_eq!((last.url.path(), &last.body_json::<Value>().unwrap()["model"]), ("/v1/messages", &json!(sent)));
    }
}

#[tokio::test]
async fn another_providers_rename_does_not_take_a_providers_own_name() {
    let h = harness().await;
    oauth_account(&h, SubProvider::Claude).await;
    Mock::given(method("POST")).respond_with(ResponseTemplate::new(200).set_body_json(json!({}))).mount(&h.upstream).await;
    let renames = BTreeMap::from([("opencode-go/kimi-k3".to_string(), "claude-opus-5".to_string())]);
    let key = h.key(Policy { renames, ..policy("p") }).await;
    let (_, list) = h.call("GET", "/claude/v1/models", Some(&key), None).await;
    assert_eq!(ids(&list), ["claude-haiku-5-5", "claude-opus-5"], "Claude's own models");
    for model in ["claude-haiku-5-5", "claude-opus-5"] {
        let body = json!({"model": model, "max_tokens": 1, "messages": [{"role": "user", "content": "hi"}]});
        assert_eq!(h.call("POST", "/claude/v1/messages", Some(&key), Some(body)).await.0, 200);
        let requests = h.upstream.received_requests().await.unwrap();
        let last = requests.last().unwrap();
        assert_eq!((last.url.path(), &last.body_json::<Value>().unwrap()["model"]), ("/v1/messages", &json!(model)));
    }
}

#[tokio::test]
async fn a_providers_path_keeps_the_query() {
    let h = harness().await;
    h.account(Credential { provider: SubProvider::OpencodeGo, api_key: Some("ocg-key".into()), ..Default::default() }).await;
    Mock::given(method("POST")).respond_with(ResponseTemplate::new(200).set_body_json(json!({}))).mount(&h.upstream).await;
    let key = h.key(policy("p")).await;
    let body = |model: &str| Some(json!({"model": model, "max_tokens": 1, "messages": [{"role": "user", "content": "hi"}]}));
    assert_eq!(h.call("POST", "/llama/v1/messages?beta=true&a=b", Some(&key), body("qwen3")).await.0, 200);
    assert_eq!(h.call("POST", "/opencode-go/v1/messages?beta=true", Some(&key), body("claude-haiku-5-5")).await.0, 200);
    let requests = h.upstream.received_requests().await.unwrap();
    let urls: Vec<_> = requests.iter().map(|r| (r.url.path(), r.url.query())).collect();
    assert_eq!(urls, [("/llama/v1/messages", Some("beta=true&a=b")), ("/zen/go/v1/messages", Some("beta=true"))]);
    // The log names the endpoint, without the query.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        let rows: Vec<String> = sqlx::query_scalar("SELECT endpoint FROM request_log").fetch_all(&h.state.db.pool).await.unwrap();
        if rows.len() == 2 {
            assert_eq!(rows, ["/v1/messages", "/v1/messages"]);
            break;
        }
        assert!(std::time::Instant::now() < deadline, "{rows:?}");
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
}

#[tokio::test]
async fn nothing_is_translated() {
    let h = harness().await;
    oauth_account(&h, SubProvider::Codex).await;
    oauth_account(&h, SubProvider::Claude).await;
    let key = h.key(policy("p")).await;
    for uri in ["/claude/v1/chat/completions", "/claude/v1/responses"] {
        let body = json!({"model": "claude-opus-5", "input": "hi", "messages": [{"role": "user", "content": "hi"}]});
        assert_eq!(h.call("POST", uri, Some(&key), Some(body)).await.0, 404, "{uri}");
    }
    let body = json!({"model": "gpt-6-codex", "max_tokens": 1, "messages": [{"role": "user", "content": "hi"}]});
    let (status, out) = h.call("POST", "/codex/v1/messages", Some(&key), Some(body.clone())).await;
    assert_eq!((status, &out["type"]), (404, &json!("error")), "{out}");
    assert_eq!(h.call("POST", "/codex/v1/chat/completions", Some(&key), Some(body.clone())).await.0, 404);
    assert_eq!(h.call("POST", "/codex/v1/embeddings", Some(&key), Some(body)).await.0, 404);
    assert_eq!(asked(&h).await, Vec::<String>::new());

    // A provider account gets the client's format, whether or not the catalog knows it speaks it.
    Mock::given(path("/llama/v1/messages"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"ok": 1})))
        .mount(&h.upstream)
        .await;
    let body = json!({"model": "qwen3", "max_tokens": 1, "messages": []});
    assert_eq!(h.call("POST", "/llama/v1/messages", Some(&key), Some(body)).await, (200, json!({"ok": 1})));
}

#[tokio::test]
async fn a_providers_model_list_holds_its_own_models_the_policy_allows() {
    let h = harness().await;
    let key = h
        .key(Policy {
            rules: vec![crate::policy::Rule::Deny("claude/claude-opus-5".into())],
            renames: BTreeMap::from([("llama/qwen3".to_string(), "house".to_string())]),
            ..policy("p")
        })
        .await;
    let auth = format!("Bearer {key}");
    let list = async |uri: &str, extra: &[(&str, &str)]| {
        let headers: Vec<_> = [("authorization", auth.as_str())].into_iter().chain(extra.iter().copied()).collect();
        let (status, body) = h.call_with("GET", uri, &headers, None).await;
        assert_eq!(status, 200, "{uri}: {body}");
        body
    };
    // In Claude Code's shape.
    let claude = list("/claude/v1/models?limit=1000", &[("anthropic-version", "2023-06-01")]).await;
    assert_eq!(ids(&claude), ["claude-haiku-5-5"]);
    assert_eq!(claude["data"][0]["type"], "model");
    // Both providers of a name list it.
    assert_eq!(ids(&list("/opencode-go/v1/models", &[]).await), ["claude-haiku-5-5", "kimi-k3"]);
    assert_eq!(ids(&list("/llama/v1/models", &[]).await), ["busy", "house"]);
    let codex = list("/codex/v1/models", &[]).await;
    assert_eq!(ids(&codex), ["gpt-6-codex"]);
    assert_eq!(codex["data"][0]["endpoints"], json!(["/v1/responses"]));
    let native = list("/codex/backend-api/codex/models", &[]).await;
    assert_eq!(native["models"].as_array().unwrap().iter().map(|m| &m["slug"]).collect::<Vec<_>>(), ["gpt-6-codex"]);
    assert_eq!(asked(&h).await, Vec::<String>::new(), "no upstream list is relayed");

    let other = h.key(Policy { name: "o".into(), providers: vec!["codex".into()], ..Default::default() }).await;
    assert_eq!(h.call("GET", "/claude/v1/models", Some(&other), None).await.0, 403);
    assert_eq!(h.call("GET", "/claude/v1/models", None, None).await.0, 401);
    assert_eq!(h.call("GET", "/nope/v1/models", Some(&key), None).await.0, 404);
}

#[tokio::test]
async fn the_policy_holds_on_a_providers_path() {
    let h = harness().await;
    let rules = vec![crate::policy::Rule::Deny("busy".into())];
    let renames = BTreeMap::from([("llama/qwen3".to_string(), "house".to_string())]);
    let key = h.key(Policy { rules, renames, ..policy("p") }).await;
    let other = h.key(Policy { name: "o".into(), providers: vec!["codex".into()], ..Default::default() }).await;
    for uri in ["/llama/v1/chat/completions", "/llama/v1/embeddings"] {
        h.upstream.reset().await;
        Mock::given(path(uri)).respond_with(ResponseTemplate::new(200).set_body_json(json!({}))).mount(&h.upstream).await;
        let ask = |key: &str, model: &str| {
            let (key, body) = (key.to_string(), json!({"model": model, "input": "x", "messages": []}));
            let h = &h;
            async move { h.call("POST", uri, Some(&key), Some(body)).await.0 }
        };
        assert_eq!(ask(&key, "busy").await, 403, "{uri}");
        assert_eq!(ask(&other, "qwen3").await, 403, "{uri}");
        // The name the policy gives the model, the provider's own, one with the
        // provider in front, and one the catalog doesn't list.
        for (name, sent) in [("house", "qwen3"), ("qwen3", "qwen3"), ("llama/qwen3", "qwen3"), ("org/new", "org/new")] {
            assert_eq!(ask(&key, name).await, 200, "{uri} {name}");
            let requests = h.upstream.received_requests().await.unwrap();
            assert_eq!(requests.last().unwrap().body_json::<Value>().unwrap()["model"], sent, "{uri} {name}");
        }
        assert_eq!(asked(&h).await.len(), 4, "a refused request is not sent");
    }
}

#[tokio::test]
async fn no_endpoint_is_shared_by_all_providers() {
    let h = harness().await;
    oauth_account(&h, SubProvider::Claude).await;
    let key = h.key(policy("p")).await;
    let body = json!({"model": "claude/claude-opus-5", "max_tokens": 1, "messages": [{"role": "user", "content": "hi"}]});
    for (method, uri) in [
        ("GET", "/v1/models"),
        ("POST", "/v1/messages"),
        ("POST", "/v1/messages/count_tokens"),
        ("POST", "/v1/responses"),
        ("GET", "/v1/responses"),
        ("POST", "/v1/chat/completions"),
        ("POST", "/v1/embeddings"),
        ("GET", "/backend-api/codex/models"),
        ("POST", "/backend-api/codex/responses"),
    ] {
        let (status, out) = h.call(method, uri, Some(&key), (method == "POST").then(|| body.clone())).await;
        assert_eq!(status, 404, "{method} {uri}: {out}");
        assert!(out["error"]["message"].as_str().unwrap().contains("/claude"), "says what to change: {out}");
    }
    assert_eq!(asked(&h).await, Vec::<String>::new());
}
