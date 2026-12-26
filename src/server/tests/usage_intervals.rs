use super::*;
use crate::db::{AccountUsage, INTERVAL_SECS, RequestRecord, UsageWindow, now};
use crate::metadata::{Metadata, Override};

fn boundary() -> i64 {
    now().div_euclid(INTERVAL_SECS) * INTERVAL_SECS
}

async fn claude_account(h: &Harness) -> String {
    h.account(Credential {
        provider: SubProvider::Claude,
        access_token: "claude-token".into(),
        expires_at: Some(now() + 3600),
        account_id: Some("claude-account".into()),
        device_id: Some("claude-device".into()),
        ..Default::default()
    })
    .await
}

async fn page(h: &Harness, since: i64, limit: u16) -> Value {
    let (status, body) = h.call("GET", &format!("/admin/usage/intervals?since={since}&limit={limit}"), Some(&h.admin), None).await;
    assert_eq!(status, 200, "{body}");
    body
}

#[tokio::test]
async fn intervals_count_logged_requests_by_client_session_model_and_pool() {
    let h = harness_with(|cfg| {
        cfg.catalog.metadata.insert(
            "claude/claude-opus-5".into(),
            Override {
                values: Metadata {
                    input_cost_per_token: Some(0.01),
                    output_cost_per_token: Some(0.02),
                    cache_read_input_token_cost: Some(0.005),
                    cache_creation_input_token_cost: Some(0.03),
                    ..Default::default()
                },
                ..Default::default()
            },
        );
    })
    .await;
    let account = claude_account(&h).await;
    let key = h.key(policy("example")).await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "content": [{"type": "text", "text": "private completion"}],
            "usage": {"input_tokens": 8, "output_tokens": 2, "cache_read_input_tokens": 2, "cache_creation_input_tokens": 3}
        })))
        .expect(4)
        .mount(&h.upstream)
        .await;
    let mut sessions = Vec::new();
    for (session, model) in [
        ("raw-conversation-a", "claude/claude-opus-5"),
        ("raw-conversation-b", "claude/claude-opus-5"),
        ("raw-conversation-a", "claude/claude-opus-5"),
        ("raw-conversation-a", "claude/claude-haiku-5-5"),
    ] {
        let auth = format!("Bearer {key}");
        let headers = [("authorization", auth.as_str()), ("x-claude-code-session-id", session)];
        let request = json!({"model": model, "messages": [{"role": "user", "content": "private prompt"}]});
        let (status, response) = h.call_with("POST", "/claude/v1/messages", &headers, Some(request)).await;
        assert_eq!(status, 200, "{response}");
        let mut header_map = HeaderMap::new();
        header_map.insert("x-claude-code-session-id", session.parse().unwrap());
        sessions.push(crate::context::resolve(&header_map, &json!({})).unwrap().key);
    }
    let db = &h.state.db;
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while db.usage_summary("client", 0, &Default::default()).await.unwrap().iter().map(|row| row.requests).sum::<i64>() < 4 {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();

    let closed = boundary();
    let start = closed - 3 * INTERVAL_SECS;
    sqlx::query("UPDATE usage_interval_retention SET starts_at = ?").bind(start).execute(&db.pool).await.unwrap();
    sqlx::query("UPDATE usage_interval_accounts SET created_at = ?").bind(closed).execute(&db.pool).await.unwrap();
    sqlx::query("UPDATE request_log SET ts = ?, started_at = ?").bind(start).bind(start - 123).execute(&db.pool).await.unwrap();
    // A legacy or unpriced row counts, including when it has no session or key.
    sqlx::query(
        "INSERT INTO request_log (ts, provider, model, endpoint, status, latency_ms) VALUES (?, 'llama', 'legacy', '/v1/chat', 500, 0)",
    )
    .bind(start + INTERVAL_SECS)
    .execute(&db.pool)
    .await
    .unwrap();
    let first = page(&h, start, 2).await;
    let intervals = first["intervals"].as_array().unwrap();
    assert_eq!(first["next_since"], closed - INTERVAL_SECS);
    assert_eq!(intervals[0]["starts_at"], start);
    assert_eq!(intervals[0]["ends_at"], start + INTERVAL_SECS);
    let usage = intervals[0]["usage"].as_array().unwrap();
    assert_eq!(usage.len(), 3, "the same session has separate rows for separate models");
    for (session, count) in [(&sessions[0], 2), (&sessions[1], 1)] {
        let row = usage.iter().find(|row| row["session_key"] == *session && row["model"] == "claude/claude-opus-5").unwrap();
        let expected = json!({
            "client_id": "example/client", "session_key": session, "provider": "claude", "account_id": account,
            "model": "claude/claude-opus-5", "requests": count, "input_tokens": 13 * count, "output_tokens": 2 * count,
            "cached_tokens": 2 * count, "cache_write_tokens": 3 * count, "priced_requests": count, "unpriced_requests": 0,
            "api_equivalent_cost": row["api_equivalent_cost"]
        });
        assert_eq!(*row, expected);
        assert!((row["api_equivalent_cost"].as_f64().unwrap() - 0.22 * f64::from(count)).abs() < 1e-12);
    }
    let haiku = usage.iter().find(|row| row["model"] == "claude/claude-haiku-5-5").unwrap();
    assert_eq!(haiku["session_key"], sessions[0]);
    assert_eq!(haiku["requests"], 1);
    assert_eq!(haiku["unpriced_requests"], 1);
    assert_eq!(
        intervals[1]["usage"],
        json!([{
            "client_id": null, "session_key": null, "provider": "llama", "account_id": null, "model": "legacy", "requests": 1,
            "input_tokens": 0, "output_tokens": 0, "cached_tokens": 0, "cache_write_tokens": null,
            "api_equivalent_cost": null, "priced_requests": 0, "unpriced_requests": 0
        }])
    );
    let legacy = db.usage_summary("provider", start, &Default::default()).await.unwrap();
    assert_eq!(legacy.iter().map(|r| r.requests).sum::<i64>(), 5);
    assert_eq!(legacy.iter().map(|r| r.input_tokens).sum::<i64>(), 52);
    assert_eq!(legacy.iter().map(|r| r.output_tokens).sum::<i64>(), 8);
    assert_eq!(legacy.iter().map(|r| r.cached_tokens).sum::<i64>(), 8);
    assert!((legacy.iter().filter_map(|r| r.api_equivalent_cost).sum::<f64>() - 0.66).abs() < 1e-12);
    let next = page(&h, closed - INTERVAL_SECS, 1).await;
    assert_eq!(next["intervals"], json!([{"starts_at": closed - INTERVAL_SECS, "ends_at": closed, "usage": [], "accounts": []}]));
    for private in [&key, "raw-conversation-a", "private prompt", "private completion"] {
        assert!(!first.to_string().contains(private));
    }

    // This request was admitted before the cutoff but written after it.
    db.log_request(&RequestRecord { started_at: Some(start), provider: "llama".into(), ..Default::default() }).await.unwrap();
    assert_eq!(page(&h, start, 2).await, first);
}

#[tokio::test]
async fn intervals_keep_window_read_times_and_account_lifetimes() {
    let h = harness().await;
    let db = &h.state.db;
    let account = h.codex_account().await;
    let missing = claude_account(&h).await;
    let start = boundary() - 3 * INTERVAL_SECS;
    sqlx::query("UPDATE usage_interval_retention SET starts_at = ?").bind(start).execute(&db.pool).await.unwrap();
    sqlx::query("UPDATE usage_interval_accounts SET created_at = ?").bind(start).execute(&db.pool).await.unwrap();

    let window = |name: &str, used_percent, window_secs| UsageWindow {
        name: name.into(),
        used_percent,
        resets_at: Some(start + 3600),
        window_secs: Some(window_secs),
    };
    let first = AccountUsage {
        account_id: account.clone(),
        fetched_at: start + 1,
        windows: vec![window("5h", 20.0, 18_000), window("7d", 10.0, 604_800), window("iguana_necktie", 99.0, 3600)],
        raw: Some(json!({"reset_credits": 2, "sensitive": "raw provider body"})),
    };
    db.put_usage(&first).await.unwrap();
    sqlx::query("UPDATE usage_interval_windows SET starts_at = ?").bind(start).execute(&db.pool).await.unwrap();
    sqlx::query("UPDATE usage_interval_window_names SET first_seen = ?").bind(start).execute(&db.pool).await.unwrap();

    Mock::given(method("POST"))
        .and(path("/backend-api/codex/responses"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("x-codex-primary-used-percent", "45")
                .insert_header("x-codex-primary-window-minutes", "300")
                .set_body_raw("data: {\"type\":\"response.completed\"}\n\n", "text/event-stream"),
        )
        .expect(1)
        .mount(&h.upstream)
        .await;
    let key = h.key(policy("partial-header")).await;
    let (status, body) = h.call("POST", "/codex/v1/responses", Some(&key), Some(json!({"model": "gpt-6-codex", "input": []}))).await;
    assert_eq!(status, 200, "{body}");
    let snapshot = db.get_usage(&account).await.unwrap().unwrap();
    assert_eq!(snapshot.raw.unwrap()["reset_credits"], 2);
    let next_read = start + INTERVAL_SECS;
    // Place the real response-header write just across a past interval boundary.
    sqlx::query("UPDATE usage_interval_windows SET starts_at = ?, fetched_at = ? WHERE fetched_at = ?")
        .bind(next_read)
        .bind(next_read)
        .bind(snapshot.fetched_at)
        .execute(&db.pool)
        .await
        .unwrap();

    let before = page(&h, start, 2).await;
    let reading = |interval: usize, id: &str| {
        before["intervals"][interval]["accounts"].as_array().unwrap().iter().find(|a| a["account_id"] == id).unwrap()
    };
    assert_eq!(reading(0, &missing)["windows"], Value::Null);
    assert_eq!(
        reading(0, &account),
        &json!({"account_id": account, "provider": "codex", "windows": [
            {"name": "5h", "used_percent": 20.0, "resets_at": start + 3600, "window_secs": 18000, "fetched_at": start + 1},
            {"name": "7d", "used_percent": 10.0, "resets_at": start + 3600, "window_secs": 604800, "fetched_at": start + 1}
        ]})
    );
    assert_eq!(reading(1, &account)["windows"][0]["used_percent"], 45.0);
    assert_eq!(reading(1, &account)["windows"][0]["fetched_at"], next_read);
    assert_eq!(reading(1, &account)["windows"][1]["fetched_at"], start + 1, "a partial header does not refresh the weekly clock");
    db.put_usage(&first).await.unwrap();
    let history: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM usage_interval_windows WHERE name = '5h'").fetch_one(&db.pool).await.unwrap();
    assert_eq!(history, 2, "an out-of-order observation cannot supersede a newer reading");
    assert!(db.delete_account(&account).await.unwrap());
    let replacement = h.codex_account().await;
    assert_eq!(replacement, account);
    assert_eq!(page(&h, start, 2).await, before);
}

#[tokio::test]
async fn intervals_require_admin_and_validate_the_cursor() {
    let h = harness().await;
    let since = boundary() + INTERVAL_SECS;
    let path = format!("/admin/usage/intervals?since={since}");
    assert_eq!(h.call("GET", &path, None, None).await.0, 401);
    let mut limited = policy("proxy-only");
    limited.scopes = vec![Scope::Proxy];
    let key = h.key(limited).await;
    assert_eq!(h.call("GET", &path, Some(&key), None).await.0, 403);
    for path in [
        "/admin/usage/intervals",
        "/admin/usage/intervals?since=1",
        "/admin/usage/intervals?since=0&limit=0",
        "/admin/usage/intervals?since=0&limit=289",
    ] {
        let (status, body) = h.call("GET", path, Some(&h.admin), None).await;
        assert_eq!(status, 400);
        assert!(body["error"]["message"].is_string());
    }
    let open_or_later = page(&h, since, 1).await;
    assert_eq!(open_or_later["next_since"], since);
    assert_eq!(open_or_later["intervals"], json!([]));
}

#[tokio::test]
async fn usage_intervals_never_serve_the_open_interval() {
    let h = harness().await;
    let start = boundary();
    let result = page(&h, start, 2).await;
    let closed_through = boundary();
    assert!(result["intervals"].as_array().unwrap().iter().all(|interval| interval["ends_at"].as_i64().unwrap() <= closed_through));
    assert!(result["next_since"].as_i64().unwrap() <= closed_through);
}
