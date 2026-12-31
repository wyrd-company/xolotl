use std::time::Duration;

use super::*;
use crate::db::{AccountUsage, UsageWindow};

pub(super) struct Gateway {
    pub(super) h: Harness,
    /// A key with the `budget` scope and nothing else.
    pub(super) budget: String,
    /// A key of `dev/client`, which the coding agents use.
    pub(super) agent: String,
}

fn budget_policy() -> Policy {
    Policy { name: "budget".into(), scopes: vec![Scope::Budget], ..Default::default() }
}

fn codex_answer() -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_raw("data: {\"type\":\"response.completed\",\"response\":{}}\n\n", "text/event-stream")
}

fn claude_answer() -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_json(json!({"content": [], "usage": {"input_tokens": 8, "output_tokens": 2}}))
}

impl Gateway {
    /// Upstreams that answer after `delay`.
    pub(super) async fn new(delay: Duration) -> Self {
        let h = harness().await;
        h.codex_account().await;
        h.account(Credential {
            provider: SubProvider::Claude,
            access_token: "claude-token".into(),
            expires_at: Some(now() + 3600),
            account_id: Some("claude-account".into()),
            ..Default::default()
        })
        .await;
        Mock::given(path("/v1/messages")).respond_with(claude_answer().set_delay(delay)).mount(&h.upstream).await;
        Mock::given(path("/v1/messages/count_tokens")).respond_with(claude_answer()).mount(&h.upstream).await;
        Mock::given(path("/backend-api/codex/responses")).respond_with(codex_answer().set_delay(delay)).mount(&h.upstream).await;
        let (budget, agent) = (h.key(budget_policy()).await, h.key(policy("dev")).await);
        Self { h, budget, agent }
    }

    pub(super) async fn ask(&self, method: &str, uri: &str, body: Option<Value>) -> Value {
        let (status, answer) = self.h.call(method, uri, Some(&self.budget), body).await;
        assert_eq!(status, 200, "{method} {uri}: {answer}");
        answer
    }

    pub(super) async fn needs_budget_scope(&self, method: &str, uri: &str, body: Option<Value>) {
        let call = async |key: Option<&str>| self.h.call(method, uri, key, body.clone()).await;
        assert_eq!(call(Some(&self.budget)).await.0, 200, "{method} {uri}");
        assert_eq!(call(Some(&self.h.admin)).await.0, 200, "admin includes it: {method} {uri}");
        assert_eq!(call(None).await.0, 401, "{method} {uri}");
        let (status, answer) = call(Some(&self.agent)).await;
        assert_eq!((status, answer["error"]["message"].as_str()), (403, Some("key dev/client lacks the budget scope")), "{method} {uri}");
    }
}

#[tokio::test]
async fn a_budget_key_does_what_a_budget_service_needs_and_nothing_else() {
    let g = Gateway::new(Duration::ZERO).await;
    let since = now() / 300 * 300;
    for uri in [&format!("/admin/usage/intervals?since={since}"), "/admin/usage/accounts", &format!("/admin/key-lookup/{}", "0".repeat(64))]
    {
        g.needs_budget_scope("GET", uri, None).await;
    }
    for uri in [
        "/admin/policies",
        "/admin/policies/dev",
        "/admin/policies/dev/view",
        "/admin/catalog",
        "/admin/catalog/routes",
        "/admin/catalog/status",
        "/admin/catalog/pricing",
        "/admin/keys",
        "/admin/account-kinds",
        "/admin/accounts",
        "/admin/providers",
        "/admin/usage",
        "/admin/sessions",
        "/admin/tools",
        "/admin/mcp/servers",
        "/admin/mcp/usage",
        "/admin/mcp/calls",
        "/admin/status",
        "/codex/v1/models",
    ] {
        assert_eq!(g.h.call("GET", uri, Some(&g.budget), None).await.0, 403, "{uri}");
    }
    let model = json!({"model": "gpt-6-codex", "input": []});
    let issue = json!({"policy": "dev", "name": "new"});
    for (method, uri, body) in [
        ("POST", "/codex/v1/responses", Some(model)),
        ("POST", "/admin/keys", Some(issue)),
        ("DELETE", "/admin/keys/dev/client", None),
        ("POST", "/admin/keys/dev/client/disable", None),
        ("PUT", "/admin/policies/dev", Some(json!(policy("dev")))),
        ("DELETE", "/admin/policies/dev", None),
        ("POST", "/admin/reload", None),
        ("POST", "/mcp", Some(json!({}))),
    ] {
        assert_eq!(g.h.call(method, uri, Some(&g.budget), body).await.0, 403, "{method} {uri}");
    }
    assert_eq!(g.h.call("GET", "/v0/management/auth-files", Some(&g.budget), None).await.0, 401);
}

#[tokio::test]
async fn a_budget_policy_needs_no_provider_and_no_other_key_can_issue_it() {
    let h = harness().await;
    let put =
        async |p: Value| h.call("PUT", &format!("/admin/policies/{}", p["name"].as_str().unwrap()), Some(&h.admin), Some(p.clone())).await;
    let (status, saved) = put(json!({"name": "budget", "scopes": ["budget"]})).await;
    assert_eq!((status, &saved["scopes"], saved.get("warnings")), (200, &json!(["budget"]), None), "{saved}");
    let (status, refused) = put(json!({"name": "both", "scopes": ["egress", "budget"]})).await;
    assert_eq!(status, 400);
    assert!(refused["error"]["message"].as_str().unwrap().contains("budget"), "{refused}");

    let issuer =
        h.key(Policy { name: "issuer".into(), scopes: vec![Scope::Keys], key_policies: vec!["budget".into()], ..Default::default() }).await;
    let (status, _) = h.call("POST", "/admin/keys", Some(&issuer), Some(json!({"policy": "budget", "name": "budget"}))).await;
    assert_eq!(status, 403, "it could hold conversations of keys the issuer can't reach");
}

#[tokio::test]
async fn a_budget_service_learns_whose_key_a_digest_is() {
    let g = Gateway::new(Duration::ZERO).await;
    let ask = async |digest: &str| g.ask("GET", &format!("/admin/key-lookup/{digest}"), None).await;
    let of = |key: &str| crate::keys::sha256_hex(key);
    let known = json!({"status": "known", "client_id": "dev/client"});
    let unknown = json!({"status": "unknown", "client_id": null});
    assert_eq!(ask(&of(&g.agent)).await, known);
    assert_eq!(ask(&of(&g.agent).to_uppercase()).await, known);
    assert_eq!(ask(&of(&g.budget)).await["client_id"], "budget/client", "its own as well");
    assert_eq!(ask(&of("xol_nobody")).await, unknown);
    assert_eq!(ask(&of(&g.h.admin)).await, unknown, "the admin token is not a client key");
    let (status, bad) = g.h.call("GET", "/admin/key-lookup/abc", Some(&g.budget), None).await;
    assert_eq!(status, 400, "{bad}");

    // A disabled key is still that client's. An old one is while it works.
    g.h.state.keys.set_disabled("dev/client", true).await.unwrap();
    assert_eq!(ask(&of(&g.agent)).await, known);
    g.h.state.keys.rotate("dev/client", 1).await.unwrap();
    assert_eq!(ask(&of(&g.agent)).await, known, "in its grace period");
    tokio::time::sleep(Duration::from_millis(1_050)).await;
    assert_eq!(ask(&of(&g.agent)).await, unknown, "after it");
    let rotated = g.h.state.secrets.get("keys/dev/client").await.unwrap().unwrap()["api_key"].as_str().unwrap().to_string();
    assert_eq!(ask(&of(&rotated)).await, known);
    g.h.state.keys.revoke("dev/client").await.unwrap();
    assert_eq!(ask(&of(&rotated)).await, unknown);
}

#[tokio::test]
async fn a_key_issued_by_another_instance_is_found() {
    let g = Gateway::new(Duration::ZERO).await;
    let other = KeyManager::new(g.h.state.secrets.clone());
    other.reload().await.unwrap();
    other.issue(IssueRequest { policy: "dev".into(), name: "new".into(), ..Default::default() }).await.unwrap();
    let key = g.h.state.secrets.get("keys/dev/new").await.unwrap().unwrap()["api_key"].as_str().unwrap().to_string();
    let answer = g.ask("GET", &format!("/admin/key-lookup/{}", crate::keys::sha256_hex(&key)), None).await;
    assert_eq!(answer["client_id"], "dev/new");
}

#[tokio::test]
async fn account_readings_have_each_window_s_length_and_each_held_reset_s_kind_and_expiry() {
    let g = Gateway::new(Duration::ZERO).await;
    let accounts = g.ask("GET", "/admin/usage/accounts", None).await;
    let accounts = accounts.as_array().unwrap();
    assert_eq!(accounts.iter().map(|a| a["provider"].as_str().unwrap()).collect::<Vec<_>>(), ["claude", "codex"]);
    let claude = accounts[0]["account_id"].as_str().unwrap();
    assert_eq!(accounts[0], json!({"account_id": claude, "provider": "claude", "windows": null, "held_resets": null}), "nothing read yet");

    let day = 86_400;
    let (soon, later) = (now() + day, now() + 30 * day);
    let iso = |at: i64| jiff::Timestamp::from_second(at).unwrap().to_string();
    let reset = json!({"utilization": 34.0, "resets_at": iso(soon)});
    Mock::given(path("/api/oauth/usage"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "five_hour": reset, "seven_day": reset,
            "limits": [{"kind": "weekly_scoped", "percent": 50, "resets_at": iso(soon), "scope": {"model": {"display_name": "Fable"}}}],
            "cedar_ember": {"eligible": true, "next_grant_id": "a", "grants": [
                {"id": "a", "resets_left": 2, "usable_now": true, "ends_at": iso(later),
                 "type": "full", "clears": ["seven_day_overage_included"], "gives_back_weekly": true},
                {"id": "b", "resets_left": 1, "usable_now": true, "clears": ["new_limit"]},
                {"id": "d", "resets_left": 1, "usable_now": true, "ends_at": iso(later), "clears": ["five_hour", "seven_day"]},
                {"id": "c", "resets_left": 0, "usable_now": true, "ends_at": iso(later)}
            ]}
        })))
        .mount(&g.h.upstream)
        .await;
    g.h.state.subs.poll_usage(claude).await.unwrap();
    let codex = accounts[1]["account_id"].as_str().unwrap().to_string();
    let window = |name: &str, secs| UsageWindow { name: name.into(), used_percent: 32.0, resets_at: Some(soon), window_secs: Some(secs) };
    let usage = AccountUsage {
        account_id: codex.clone(),
        fetched_at: now() - 60,
        windows: vec![window("7d", 604_800)],
        raw: Some(json!({"email": "me@x.com", "reset_credits": 2, "held_resets": [
            {"expires_at": now() - 1, "count": 1}, {"expires_at": later, "count": 1}
        ]})),
    };
    g.h.state.db.put_usage(&usage).await.unwrap();

    let accounts = g.ask("GET", "/admin/usage/accounts", None).await;
    let read_at = accounts[0]["windows"][0]["fetched_at"].as_i64().unwrap();
    let reading = |name: &str, used: f64, secs: i64, at: i64| json!({"name": name, "used_percent": used, "resets_at": soon, "window_secs": secs, "fetched_at": at});
    assert_eq!(
        accounts,
        json!([
            {"account_id": claude, "provider": "claude", "windows": [
                reading("5h", 34.0, 18_000, read_at), reading("7d", 34.0, 604_800, read_at), reading("7d-fable", 50.0, 604_800, read_at)
            ], "held_resets": [
                {"expires_at": later, "count": 2, "refills": ["7d-fable"], "gives_back_weekly": true},
                {"expires_at": null, "count": 1, "refills": null, "gives_back_weekly": null},
                {"expires_at": later, "count": 1, "refills": ["5h", "7d"], "gives_back_weekly": false}
            ]},
            {"account_id": codex, "provider": "codex", "windows": [reading("7d", 32.0, 604_800, usage.fetched_at)],
             "held_resets": [{"expires_at": later, "count": 1, "refills": null, "gives_back_weekly": null}]}
        ]),
        "with an expired reset left out, a snapshot from before xolotl read the kinds as unknown, and nothing else of the snapshot"
    );
}
