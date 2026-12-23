// ---
// relationships:
//   tests: admin
// ---
use std::collections::BTreeMap;
use std::sync::Arc;

use axum::body::Body;
use axum::http::Request;
use serde_json::{Value, json};
use tower::ServiceExt;
use wiremock::matchers::{body_partial_json, header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use super::*;
use crate::config::{CatalogConfig, Endpoints, GatewayConfig, ProviderConfig, ProviderKind};
use crate::db::now;
use crate::keys::{IssueRequest, Scope};
use crate::limits::{Limits, Meter};
use crate::policy::{AliasTargets, Policy};
use crate::secrets::MemoryStore;
use crate::subscription::{Credential, SubProvider, auth_index};

mod api_accounts;
mod context;

pub(crate) struct Harness {
    pub(crate) state: AppState,
    admin: String,
    pub(crate) upstream: MockServer,
}

pub(crate) async fn harness() -> Harness {
    harness_with(|_| {}).await
}

async fn harness_with(tweak: impl FnOnce(&mut Config)) -> Harness {
    harness_with_secrets(tweak, Arc::new(MemoryStore::default())).await
}

async fn harness_with_secrets(tweak: impl FnOnce(&mut Config), secrets: Secrets) -> Harness {
    let upstream = MockServer::start().await;
    let uri = upstream.uri();
    secrets.put("admin", json!({"token": "boot"}).as_object().unwrap().clone()).await.unwrap();
    secrets.put("providers/llama", json!({"api_key": "llama-key"}).as_object().unwrap().clone()).await.unwrap();

    let mut cfg = Config {
        gateway: GatewayConfig {
            providers: BTreeMap::from([(
                "llama".to_string(),
                ProviderConfig { kind: ProviderKind::OpenaiCompatible, base_url: Some(format!("{uri}/llama/v1")), ..Default::default() },
            )]),
        },
        catalog: CatalogConfig {
            static_models: BTreeMap::from([
                ("claude".to_string(), vec!["claude-haiku-5-5".to_string(), "claude-opus-5".to_string()]),
                ("codex".to_string(), vec!["gpt-6-codex".to_string()]),
                ("grok".to_string(), vec!["grok-build".to_string()]),
                ("opencode-go".to_string(), vec!["claude-haiku-5-5".to_string(), "kimi-k3".to_string()]),
                ("llama".to_string(), vec!["qwen3".to_string(), "busy".to_string()]),
            ]),
            ..Default::default()
        },
        ..Default::default()
    };
    cfg.subscription.endpoints = Endpoints {
        codex_backend: format!("{uri}/backend-api"),
        codex_auth: uri.clone(),
        claude_api: uri.clone(),
        claude_authorize: format!("{uri}/oauth/authorize"),
        claude_token: format!("{uri}/v1/oauth/token"),
        claude_manual_redirect: format!("{uri}/cb"),
        opencode_go: format!("{uri}/zen/go"),
        grok_api: format!("{uri}/grok/v1"),
        grok_auth: uri.clone(),
    };
    cfg.catalog.metadata_url = format!("{uri}/metadata");
    tweak(&mut cfg);
    let db = Db::in_memory().await.unwrap();
    let http = crate::proxy::upstream_client(std::time::Duration::from_secs(30)).unwrap();
    let keys = Arc::new(KeyManager::new(secrets.clone()));
    keys.reload().await.unwrap();
    let limiter = Arc::new(Limiter::default());
    let gateway = Gateway::new(&cfg.gateway, secrets.clone(), http.clone(), db.clone()).with_limiter(limiter.clone());
    let catalog = Arc::new(ModelCatalog::new(cfg.catalog.clone(), gateway.kinds()).with_db(db.clone()).await);
    let gateway = Arc::new(gateway.with_catalog(catalog.clone()));
    let subs = Arc::new(
        Subscriptions::new(cfg.subscription.clone(), db.clone(), secrets.clone(), http.clone())
            .with_limiter(limiter.clone())
            .with_catalog(catalog.clone()),
    );
    let mcp = Arc::new(McpHub::new(&cfg, secrets.clone(), db.clone()));
    let state = AppState {
        cfg: Arc::new(cfg),
        db,
        secrets,
        keys,
        subs,
        gateway,
        catalog,
        vault: None,
        sessions: Default::default(),
        mcp,
        limiter,
        export: None,
    };
    Harness { state, admin: "boot".into(), upstream }
}

fn policy(name: &str) -> Policy {
    Policy { name: name.into(), providers: vec!["*".into()], accounts: every_account(), ..Default::default() }
}

/// Every account of every pool.
fn every_account() -> BTreeMap<String, Vec<String>> {
    SubProvider::ALL.iter().map(|p| (p.as_str().to_string(), vec!["*".to_string()])).collect()
}

impl Harness {
    async fn call_with(&self, method: &str, uri: &str, headers: &[(&str, &str)], body: Option<Value>) -> (u16, Value) {
        let mut req = Request::builder().method(method).uri(uri);
        for (k, v) in headers {
            req = req.header(*k, *v);
        }
        let body = match body {
            Some(b) => {
                req = req.header("content-type", "application/json");
                Body::from(b.to_string())
            }
            None => Body::empty(),
        };
        let resp = router(self.state.clone()).oneshot(req.body(body).unwrap()).await.unwrap();
        let status = resp.status().as_u16();
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        let v = serde_json::from_slice(&bytes).unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into()));
        (status, v)
    }

    pub(crate) async fn call(&self, method: &str, uri: &str, key: Option<&str>, body: Option<Value>) -> (u16, Value) {
        let auth = key.map(|k| format!("Bearer {k}"));
        let headers: Vec<(&str, &str)> = auth.iter().map(|a| ("authorization", a.as_str())).collect();
        self.call_with(method, uri, &headers, body).await
    }

    /// Create the policy and issue a key under it; returns the key read from the vault.
    pub(crate) async fn key(&self, p: Policy) -> String {
        let name = p.name.clone();
        self.state.keys.put_policy(p, &self.state.catalog.known_providers(), &self.state.mcp.server_names()).await.unwrap();
        let issued = self.state.keys.issue(IssueRequest { policy: name, name: "client".into(), ..Default::default() }).await.unwrap();
        let info = issued.info();
        let rec = self.state.secrets.get(&info.vault_path).await.unwrap().unwrap();
        rec["api_key"].as_str().unwrap().to_string()
    }

    async fn account(&self, cred: Credential) -> String {
        self.state.subs.save_account(cred).await.unwrap().id
    }

    async fn codex_account(&self) -> String {
        self.account(Credential {
            provider: SubProvider::Codex,
            access_token: "codex-tok".into(),
            refresh_token: Some("rt".into()),
            expires_at: Some(now() + 3600),
            account_id: Some("acct-1".into()),
            email: Some("me@x.com".into()),
            plan: Some("pro".into()),
            ..Default::default()
        })
        .await
    }
}

#[tokio::test]
async fn health_and_auth() {
    let h = harness().await;
    assert_eq!(h.call("GET", "/healthz", None, None).await.0, 200);
    assert_eq!(h.call("GET", "/readyz", None, None).await.0, 200);
    assert_eq!(h.call("POST", "/v1/chat/completions", None, Some(json!({}))).await.0, 401);
    assert_eq!(h.call("POST", "/v1/chat/completions", Some("xol_nope"), Some(json!({}))).await.0, 401);
    let proxy_key = h.key(policy("p")).await;
    assert_eq!(h.call("GET", "/admin/keys", Some(&proxy_key), None).await.0, 403);
    assert_eq!(h.call("GET", "/v0/management/auth-files", Some(&proxy_key), None).await.0, 401);
}

#[tokio::test]
async fn repeating_issue_and_revoke_is_safe_over_http() {
    let h = harness().await;
    h.state.keys.put_policy(policy("dev"), &h.state.catalog.known_providers(), &h.state.mcp.server_names()).await.unwrap();
    let issue = json!({"policy": "dev", "name": "a"});

    let (status, first) = h.call("POST", "/admin/keys", Some(&h.admin), Some(issue.clone())).await;
    assert_eq!((status, first["status"].as_str()), (201, Some("created")), "{first}");
    let key = h.state.secrets.get("keys/dev/a").await.unwrap().unwrap()["api_key"].as_str().unwrap().to_string();

    let (status, again) = h.call("POST", "/admin/keys", Some(&h.admin), Some(issue.clone())).await;
    assert_eq!((status, again["status"].as_str()), (200, Some("exists")), "{again}");
    assert_eq!(again["vault_path"], "keys/dev/a");
    assert!(again.get("api_key").is_none());
    assert!(!again.to_string().contains(&key), "no key material in the answer");
    assert!(h.state.keys.authenticate(&key).await.is_some(), "not rotated");

    let (status, gone) = h.call("DELETE", "/admin/keys/dev/a", Some(&h.admin), None).await;
    assert_eq!((status, gone["status"].as_str(), gone["revoked"].as_str()), (200, Some("revoked"), Some("dev/a")));
    let (status, again) = h.call("DELETE", "/admin/keys/dev/a", Some(&h.admin), None).await;
    assert_eq!((status, again["status"].as_str()), (200, Some("already_revoked")));
    let (status, missing) = h.call("DELETE", "/admin/keys/dev/never", Some(&h.admin), None).await;
    assert_eq!((status, missing["status"].as_str()), (200, Some("absent")));

    let (status, reissued) = h.call("POST", "/admin/keys", Some(&h.admin), Some(issue)).await;
    assert_eq!((status, reissued["status"].as_str()), (201, Some("created")), "a revoked name can be issued again");
}

#[tokio::test]
async fn invalid_issues_are_refused_and_vault_failures_are_not_blamed_on_the_request() {
    let store = Arc::new(crate::secrets::testing::GatedStore::default());
    let h = harness_with_secrets(|_| {}, store.clone()).await;
    h.state.keys.put_policy(policy("dev"), &h.state.catalog.known_providers(), &h.state.mcp.server_names()).await.unwrap();

    for bad in [
        json!({"policy": "nope", "name": "a"}),
        json!({"policy": "dev", "name": "A/b"}),
        json!({"policy": "dev", "name": "a", "ttl_secs": i64::MAX}),
    ] {
        assert_eq!(h.call("POST", "/admin/keys", Some(&h.admin), Some(bad.clone())).await.0, 400, "{bad}");
    }

    store.set_fail_writes(true);
    assert_eq!(h.call("POST", "/admin/keys", Some(&h.admin), Some(json!({"policy": "dev", "name": "a"}))).await.0, 500);
    store.set_fail_writes(false);
    assert_eq!(h.call("POST", "/admin/keys", Some(&h.admin), Some(json!({"policy": "dev", "name": "a"}))).await.0, 201);

    store.fail_destroys.store(true, std::sync::atomic::Ordering::SeqCst);
    assert_eq!(h.call("DELETE", "/admin/keys/dev/a", Some(&h.admin), None).await.0, 500, "versions may still hold the key");
}

#[tokio::test]
async fn key_routes_refuse_a_name_that_leaves_the_vault_path() {
    let h = harness().await;
    h.state.keys.put_policy(policy("dev"), &h.state.catalog.known_providers(), &h.state.mcp.server_names()).await.unwrap();
    for (method, uri) in [
        ("DELETE", "/admin/keys/dev/..%2F..%2Fadmin"),
        ("DELETE", "/admin/keys/..%2F..%2Fadmin/x"),
        ("DELETE", "/admin/keys/dev/a%3Fversion=1"),
        ("POST", "/admin/keys/dev/..%2F..%2Fadmin/disable"),
        ("POST", "/admin/keys/dev/..%2F..%2Fadmin/enable"),
        ("POST", "/admin/keys/dev/..%2F..%2Fadmin/rotate"),
    ] {
        assert_eq!(h.call(method, uri, Some(&h.admin), None).await.0, 400, "{method} {uri}");
    }
}

impl Harness {
    async fn save(&self, p: Policy) {
        self.state.keys.put_policy(p, &self.state.catalog.known_providers(), &self.state.mcp.server_names()).await.unwrap();
    }

    /// A policy `issuer` with the `keys` scope, its key, and the listed policy `target`.
    async fn issuer_key(&self) -> String {
        self.save(policy("target")).await;
        self.key(Policy { name: "issuer".into(), scopes: vec![Scope::Keys], key_policies: vec!["target".into()], ..Default::default() })
            .await
    }
}

#[tokio::test]
async fn keys_key_manages_keys_of_listed_policies() {
    let h = harness().await;
    let issuer = h.issuer_key().await;
    let k = Some(issuer.as_str());
    h.save(policy("other")).await;
    h.call("POST", "/admin/keys", Some(&h.admin), Some(json!({"policy": "other", "name": "theirs"}))).await;

    let (status, issued) = h.call("POST", "/admin/keys", k, Some(json!({"policy": "target", "name": "a"}))).await;
    assert_eq!((status, issued["status"].as_str()), (201, Some("created")), "{issued}");
    let (status, again) = h.call("POST", "/admin/keys", k, Some(json!({"policy": "target", "name": "a"}))).await;
    assert_eq!((status, again["status"].as_str()), (200, Some("exists")), "{again}");
    assert_eq!(h.call("POST", "/admin/keys", k, Some(json!({"policy": "target", "name": "bad/name"}))).await.0, 400);

    let (status, listed) = h.call("GET", "/admin/keys", k, None).await;
    assert_eq!(status, 200);
    let ids: Vec<&str> = listed.as_array().unwrap().iter().filter_map(|k| k["client_id"].as_str()).collect();
    assert_eq!(ids, vec!["target/a"], "only listed policies, and not its own key");

    let (status, disabled) = h.call("POST", "/admin/keys/target/a/disable", k, None).await;
    assert_eq!((status, disabled["disabled"].as_bool()), (200, Some(true)));
    assert_eq!(h.call("POST", "/admin/keys/target/a/disable", k, None).await.0, 200, "safe to repeat");
    assert_eq!(h.call("POST", "/admin/keys/target/a/enable", k, None).await.0, 403, "enable stays with admin");
    assert_eq!(h.call("POST", "/admin/keys/target/a/rotate", k, Some(json!({}))).await.0, 403);

    let (status, revoked) = h.call("DELETE", "/admin/keys/target/a", k, None).await;
    assert_eq!((status, revoked["status"].as_str()), (200, Some("revoked")));
    assert_eq!(h.call("DELETE", "/admin/keys/target/a", k, None).await.1["status"], "already_revoked");
    assert_eq!(h.call("DELETE", "/admin/keys/target/never", k, None).await.1["status"], "absent");
    assert!(h.state.secrets.get("keys/target/a").await.unwrap().unwrap().get("api_key").is_none());
}

#[tokio::test]
async fn keys_key_is_refused_outside_its_list_and_changes_nothing() {
    let h = harness().await;
    let issuer = h.issuer_key().await;
    let k = Some(issuer.as_str());
    h.save(policy("other")).await;
    h.call("POST", "/admin/keys", Some(&h.admin), Some(json!({"policy": "other", "name": "theirs"}))).await;
    let stored = h.state.secrets.get_versioned("keys/other/theirs").await.unwrap();

    assert_eq!(h.call("POST", "/admin/keys", k, Some(json!({"policy": "other", "name": "new"}))).await.0, 403);
    assert_eq!(h.call("POST", "/admin/keys", k, Some(json!({"policy": "other", "name": "theirs"}))).await.0, 403);
    assert_eq!(h.call("POST", "/admin/keys", k, Some(json!({"policy": "absent", "name": "new"}))).await.0, 403, "no hint a policy exists");
    assert_eq!(h.call("DELETE", "/admin/keys/other/theirs", k, None).await.0, 403);
    assert_eq!(h.call("DELETE", "/admin/keys/absent/never", k, None).await.0, 403);
    assert_eq!(h.call("POST", "/admin/keys/other/theirs/disable", k, None).await.0, 403);

    assert_eq!(h.state.secrets.get_versioned("keys/other/theirs").await.unwrap(), stored);
    assert!(h.state.secrets.get("keys/other/new").await.unwrap().is_none());
}

/// A key under a listed policy must not be worth more than the key that made it.
#[tokio::test]
async fn keys_key_cannot_manage_keys_that_could_do_more_than_it() {
    for (scopes, extra) in
        [(vec![Scope::Admin], vec![]), (vec![Scope::Proxy, Scope::Management], vec![]), (vec![Scope::Keys], vec!["target".to_string()])]
    {
        let h = harness().await;
        let issuer = h.issuer_key().await;
        let k = Some(issuer.as_str());
        h.save(policy("wide")).await;
        h.call("POST", "/admin/keys", Some(&h.admin), Some(json!({"policy": "wide", "name": "live"}))).await;
        h.save(Policy {
            name: "issuer".into(),
            scopes: vec![Scope::Keys],
            key_policies: vec!["target".into(), "wide".into()],
            ..Default::default()
        })
        .await;
        h.save(Policy { scopes: scopes.clone(), key_policies: extra, ..policy("wide") }).await;
        let stored = h.state.secrets.get_versioned("keys/wide/live").await.unwrap();

        assert_eq!(h.call("POST", "/admin/keys", k, Some(json!({"policy": "wide", "name": "new"}))).await.0, 403, "{scopes:?}");
        assert_eq!(h.call("DELETE", "/admin/keys/wide/live", k, None).await.0, 403, "{scopes:?}");
        assert_eq!(h.call("POST", "/admin/keys/wide/live/disable", k, None).await.0, 403, "{scopes:?}");
        assert_eq!(h.call("GET", "/admin/keys", k, None).await.1, json!([]), "{scopes:?}");

        assert_eq!(h.state.secrets.get_versioned("keys/wide/live").await.unwrap(), stored, "{scopes:?}");
        assert!(h.state.secrets.get("keys/wide/new").await.unwrap().is_none(), "{scopes:?}");
    }
}

#[tokio::test]
async fn keys_key_under_a_listed_policy_that_did_not_load_is_refused() {
    let h = harness().await;
    let issuer = h.issuer_key().await;
    let k = Some(issuer.as_str());
    h.call("POST", "/admin/keys", Some(&h.admin), Some(json!({"policy": "target", "name": "live"}))).await;
    h.state.secrets.put("policies/target", json!({"name": "target", "unknown": 1}).as_object().unwrap().clone()).await.unwrap();
    h.state.keys.reload().await.unwrap();

    assert_eq!(h.call("DELETE", "/admin/keys/target/live", k, None).await.0, 403, "its scopes can't be checked");
    assert_eq!(h.call("GET", "/admin/keys", k, None).await.1, json!([]));
    assert_eq!(h.call("DELETE", "/admin/keys/target/live", Some(&h.admin), None).await.0, 200, "admin can still clean up");
}

#[tokio::test]
async fn keys_key_can_finish_cleanup_after_a_listed_policy_is_deleted() {
    let h = harness().await;
    let issuer = h.issuer_key().await;
    let k = Some(issuer.as_str());
    assert_eq!(h.call("DELETE", "/admin/policies/target", Some(&h.admin), None).await.0, 200);

    assert_eq!(h.call("DELETE", "/admin/keys/target/gone", k, None).await.1["status"], "absent");
    assert_eq!(h.call("POST", "/admin/keys", k, Some(json!({"policy": "target", "name": "new"}))).await.0, 400, "nothing to issue under");
}

/// Over the routes: a request passes the first check, then waits behind a
/// policy write that makes its target an admin policy.
#[tokio::test]
async fn keys_key_request_waiting_behind_a_policy_write_is_refused() {
    for (method, uri, body) in [
        ("POST", "/admin/keys", Some(json!({"policy": "target", "name": "new"}))),
        ("DELETE", "/admin/keys/target/live", None),
        ("POST", "/admin/keys/target/live/disable", None),
    ] {
        let store = Arc::new(crate::secrets::testing::GatedStore::default());
        let h = Arc::new(harness_with_secrets(|_| {}, store.clone()).await);
        let issuer = h.issuer_key().await;
        h.call("POST", "/admin/keys", Some(&h.admin), Some(json!({"policy": "target", "name": "live"}))).await;
        let before = h.state.secrets.get_versioned("keys/target/live").await.unwrap();

        store.arm("put", "policies/target");
        let write = tokio::spawn({
            let h = h.clone();
            async move { h.save(Policy { scopes: vec![Scope::Admin], ..policy("target") }).await }
        });
        store.reached.notified().await;
        let queued = tokio::spawn({
            let h = h.clone();
            async move { h.call(method, uri, Some(&issuer), body).await }
        });
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        assert!(!queued.is_finished(), "{method} {uri} passes the first check and waits");
        store.release.notify_one();
        write.await.unwrap();

        let (status, answer) = queued.await.unwrap();
        assert_eq!(status, 403, "{method} {uri}: {answer}");
        assert_eq!(h.state.secrets.get_versioned("keys/target/live").await.unwrap(), before, "{method} {uri}");
        assert!(h.state.secrets.get("keys/target/new").await.unwrap().is_none(), "{method} {uri}");
    }
}

#[tokio::test]
async fn keys_key_reaches_nothing_else() {
    let h = harness().await;
    let issuer = h.issuer_key().await;
    let k = Some(issuer.as_str());

    // With valid bodies, so that the scope is what answers.
    for (method, uri, body) in [
        ("PUT", "/admin/policies/target", Some(json!({"name": "target", "providers": ["*"], "scopes": ["admin"]}))),
        ("PUT", "/admin/policies/issuer", Some(json!({"name": "issuer", "scopes": ["admin"], "providers": ["*"]}))),
        ("DELETE", "/admin/policies/target", None),
        ("GET", "/admin/policies", None),
        ("POST", "/admin/accounts/import", Some(json!({"provider": "codex", "data": {}}))),
        ("GET", "/admin/accounts", None),
        ("DELETE", "/admin/accounts/codex-x", None),
        ("POST", "/admin/providers/llama/key", Some(json!({"api_key": "new"}))),
        ("GET", "/admin/providers", None),
        ("GET", "/admin/status", None),
        ("POST", "/admin/reload", None),
        ("POST", "/v1/chat/completions", Some(json!({"model": "qwen3", "messages": []}))),
        ("GET", "/v1/models", None),
    ] {
        assert_eq!(h.call(method, uri, k, body).await.0, 403, "{method} {uri}");
    }
    assert_eq!(h.call("GET", "/v0/management/auth-files", k, None).await.0, 401);
    assert_eq!(h.call("POST", "/mcp", k, Some(json!({}))).await.0, 403);
    assert_eq!(h.state.keys.policy("target").unwrap().scopes, vec![Scope::Proxy]);
    assert_eq!(h.state.secrets.get("providers/llama").await.unwrap().unwrap()["api_key"], "llama-key");

    // Every admin route, read from the router's source: only the key routes
    // and the two public routes answer anything but a refusal to this key.
    let source = include_str!("admin.rs");
    let allowed = ["GET /keys", "POST /keys", "DELETE /keys/{policy}/{name}", "POST /keys/{policy}/{name}/disable"];
    let public = ["GET /mcp/oauth/callback", "GET /mcp/oauth/client-metadata.json"];
    let routes: Vec<&str> = source.lines().filter_map(|l| l.trim().strip_prefix(".route(\"")).filter_map(|l| l.split('"').next()).collect();
    assert!(routes.len() > 40, "{}", routes.len());
    for route in routes {
        let uri = format!(
            "/admin{}",
            route.replace("{policy}", "other").replace("{name}", "x").replace("{id}", "x").replace("{provider}", "codex")
        );
        for method in ["GET", "POST", "PUT", "DELETE"] {
            let name = format!("{method} {route}");
            if allowed.contains(&name.as_str()) || public.contains(&name.as_str()) {
                continue;
            }
            let (status, body) = h.call(method, &uri, k, None).await;
            assert!(!(200..300).contains(&status), "{name}: {status} {body}");
        }
    }
}

#[tokio::test]
async fn admin_manages_keys_of_every_policy() {
    let h = harness().await;
    h.issuer_key().await;
    h.save(Policy { scopes: vec![Scope::Admin], ..policy("wide") }).await;
    let (status, _) = h.call("POST", "/admin/keys", Some(&h.admin), Some(json!({"policy": "wide", "name": "a"}))).await;
    assert_eq!(status, 201, "the listing rules bind only a keys key");
    let (_, listed) = h.call("GET", "/admin/keys", Some(&h.admin), None).await;
    assert_eq!(listed.as_array().unwrap().len(), 2);
}

#[tokio::test]
async fn gateway_routing_respects_policy() {
    let h = harness().await;
    Mock::given(method("POST"))
        .and(path("/llama/v1/chat/completions"))
        .and(header("authorization", "Bearer llama-key"))
        .and(body_partial_json(json!({"model": "qwen3"})))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({"choices": [], "usage": {"prompt_tokens": 3, "completion_tokens": 4}})),
        )
        .mount(&h.upstream)
        .await;
    let key = h.key(Policy { name: "local".into(), providers: vec!["llama".into()], ..Default::default() }).await;
    // Plain name (unique in the catalog) and explicit form both work.
    assert_eq!(h.call("POST", "/v1/chat/completions", Some(&key), Some(json!({"model": "qwen3", "messages": []}))).await.0, 200);
    assert_eq!(h.call("POST", "/v1/chat/completions", Some(&key), Some(json!({"model": "llama/qwen3", "messages": []}))).await.0, 200);
    // Providers outside the policy are invisible.
    let (status, body) = h.call("POST", "/v1/responses", Some(&key), Some(json!({"model": "gpt-6-codex"}))).await;
    assert_eq!(status, 404, "{body}");
}

#[tokio::test]
async fn precedence_decides_plain_names_and_prefix_reaches_losers() {
    let h = harness().await;
    h.account(Credential {
        provider: SubProvider::Claude,
        access_token: "claude-tok".into(),
        expires_at: Some(now() + 3600),
        account_id: Some("u1".into()),
        ..Default::default()
    })
    .await;
    h.account(Credential { provider: SubProvider::OpencodeGo, api_key: Some("ocg-key".into()), ..Default::default() }).await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .and(header("authorization", "Bearer claude-tok"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"from": "claude"})))
        .mount(&h.upstream)
        .await;
    Mock::given(method("POST"))
        .and(path("/zen/go/v1/messages"))
        .and(header("x-api-key", "ocg-key"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"from": "opencode-go"})))
        .mount(&h.upstream)
        .await;
    let body = json!({"model": "claude-haiku-5-5", "messages": []});

    let default_key = h.key(policy("default")).await;
    let (status, v) = h.call("POST", "/v1/messages", Some(&default_key), Some(body.clone())).await;
    assert_eq!((status, v["from"].as_str()), (200, Some("claude")), "subscription default order");
    let (_, v) = h.call("POST", "/v1/messages", Some(&default_key), Some(json!({"model": "opencode-go/claude-haiku-5-5"}))).await;
    assert_eq!(v["from"], "opencode-go", "explicit prefix reaches the losing provider");

    let mut p = policy("go-first");
    p.precedence = vec!["opencode-go".into()];
    let go_key = h.key(p).await;
    let (_, v) = h.call("POST", "/v1/messages", Some(&go_key), Some(body)).await;
    assert_eq!(v["from"], "opencode-go");

    // Claude Code's model list, in Anthropic's shape, marks translated routes.
    let auth = format!("Bearer {default_key}");
    let (status, list) = h.call_with("GET", "/v1/models", &[("authorization", &auth), ("anthropic-version", "2023-06-01")], None).await;
    assert_eq!(status, 200);
    let data = list["data"].as_array().unwrap();
    let entry = |id: &str| data.iter().find(|m| m["id"] == id).unwrap_or_else(|| panic!("{id} missing from {list}")).clone();
    assert_eq!(entry("claude-opus-5")["type"], "model");
    assert_eq!(entry("claude-opus-5")["endpoints"], json!(["/v1/messages"]));
    assert_eq!(entry("gpt-6-codex")["endpoints"], json!(["/v1/responses"]));
    assert_eq!(entry("gpt-6-codex")["translated_endpoints"], json!(["/v1/messages", "/v1/chat/completions"]));
    let (_, list) = h.call("GET", "/v1/models", Some(&default_key), None).await;
    let kimi = list["data"].as_array().unwrap().iter().find(|m| m["id"] == "kimi-k3").unwrap().clone();
    assert_eq!(kimi["object"], "model");
    assert_eq!(kimi["translated_endpoints"], json!(["/v1/messages", "/v1/responses"]));
}

#[tokio::test]
async fn malformed_translated_count_has_anthropic_error() {
    let h = harness().await;
    let key = h.key(policy("p")).await;
    let (status, body) = h.call("POST", "/v1/messages/count_tokens", Some(&key), Some(json!({"model": "gpt-6-codex"}))).await;
    assert_eq!(status, 400);
    assert!(body.to_string().contains("messages must be an array"), "{body}");
    assert_eq!(body["type"], "error", "Anthropic envelope on /v1/messages");
}

#[tokio::test]
async fn messages_client_reaches_codex_through_translation() {
    let h = harness().await;
    h.codex_account().await;
    let stream = [
        json!({"type": "response.output_item.added", "output_index": 0, "item": {"type": "message"}}),
        json!({"type": "response.output_text.delta", "delta": "from codex"}),
        json!({"type": "response.output_item.done", "item": {"type": "message"}}),
        json!({"type": "response.completed", "response": {"status": "completed", "usage": {"input_tokens": 11, "output_tokens": 5}}}),
    ]
    .iter()
    .map(|e| format!("data: {e}\n\n"))
    .collect::<String>();
    Mock::given(method("POST"))
        .and(path("/backend-api/codex/responses"))
        .and(header("authorization", "Bearer codex-tok"))
        .and(body_partial_json(json!({"model": "gpt-6-codex", "stream": true, "store": false})))
        .respond_with(ResponseTemplate::new(200).set_body_raw(stream, "text/event-stream"))
        .mount(&h.upstream)
        .await;
    let key = h.key(policy("p")).await;
    let body = json!({"model": "gpt-6-codex", "max_tokens": 100, "stream": true, "system": "sys", "messages": [{"role": "user", "content": "hi"}]});
    let (status, out) = h.call_with("POST", "/v1/messages", &[("x-api-key", &key), ("anthropic-version", "2023-06-01")], Some(body)).await;
    assert_eq!(status, 200, "{out}");
    let text = out.as_str().unwrap();
    assert!(text.starts_with("event: message_start"), "{text}");
    assert!(text.contains(r#""text":"from codex""#), "{text}");
    assert!(text.contains(r#""stop_reason":"end_turn""#), "{text}");

    // Sent in Codex's format, without the client's Anthropic headers.
    let reqs = h.upstream.received_requests().await.unwrap();
    let sent = reqs.iter().find(|r| r.url.path() == "/backend-api/codex/responses").unwrap();
    assert!(sent.headers.get("anthropic-version").is_none());
    let sent: Value = serde_json::from_slice(&sent.body).unwrap();
    assert_eq!(sent["input"][0]["role"], "developer");
    assert_eq!(sent["input"][1]["content"][0], json!({"type": "input_text", "text": "hi"}));

    // Usage is recorded from the upstream response, against the upstream endpoint.
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    let rows = h.state.db.usage_summary("model", 0, &Default::default()).await.unwrap();
    let row = rows.iter().find(|r| r.key.as_deref() == Some("gpt-6-codex")).unwrap_or_else(|| panic!("{rows:?}"));
    assert_eq!((row.input_tokens, row.output_tokens), (11, 5));
}

#[tokio::test]
async fn claude_accounts_serve_only_the_claude_code_path() {
    let mut h = harness().await;
    // A wire override can't put Claude accounts on another endpoint (config validation also rejects it).
    let mut catalog = h.state.cfg.catalog.clone();
    catalog.wires.insert("claude".into(), vec![Wire::Chat, Wire::Responses]);
    h.state.catalog = Arc::new(ModelCatalog::new(catalog, h.state.gateway.kinds()));
    h.account(Credential {
        provider: SubProvider::Claude,
        access_token: "claude-tok".into(),
        expires_at: Some(now() + 3600),
        account_id: Some("u1".into()),
        ..Default::default()
    })
    .await;
    h.account(Credential { provider: SubProvider::OpencodeGo, api_key: Some("ocg-key".into()), ..Default::default() }).await;
    Mock::given(method("POST"))
        .and(path("/zen/go/v1/messages"))
        .and(header("x-api-key", "ocg-key"))
        .and(body_partial_json(json!({
            "model": "claude-haiku-5-5",
            "thinking": {"type": "adaptive"},
            "output_config": {"effort": "high"},
            "messages": [{"role": "user", "content": [{"type": "text", "text": "hi"}]}],
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "msg_1", "type": "message", "role": "assistant", "content": [{"type": "text", "text": "hello"}],
            "stop_reason": "end_turn", "usage": {"input_tokens": 2, "output_tokens": 3},
        })))
        .mount(&h.upstream)
        .await;
    let mut p = policy("p");
    p.aliases.insert("haiku".into(), AliasTargets::Many(vec!["claude/claude-haiku-5-5".into(), "opencode-go/claude-haiku-5-5".into()]));
    let key = h.key(p).await;
    let chat = |model: &str| json!({"model": model, "reasoning_effort": "high", "messages": [{"role": "user", "content": "hi"}]});

    // A Claude subscription account is never translated: the other endpoints get a 400 naming the Messages path.
    for (path, body) in
        [("/v1/chat/completions", chat("claude-opus-5")), ("/v1/responses", json!({"model": "claude-opus-5", "input": "hi"}))]
    {
        let (status, out) = h.call("POST", path, Some(&key), Some(body)).await;
        assert_eq!(status, 400, "{path}: {out}");
        assert!(out["error"]["message"].as_str().unwrap().contains("/v1/messages"), "{out}");
    }
    let (_, models) = h.call("GET", "/v1/models", Some(&key), None).await;
    let opus = models["data"].as_array().unwrap().iter().find(|m| m["id"] == "claude-opus-5").unwrap().clone();
    assert_eq!((opus["endpoints"].clone(), opus["translated_endpoints"].clone()), (json!(["/v1/messages"]), json!([])));

    // The same model family on another provider is translated.
    let (status, out) = h.call("POST", "/v1/chat/completions", Some(&key), Some(chat("opencode-go/claude-haiku-5-5"))).await;
    assert_eq!(status, 200, "{out}");
    assert_eq!(out["object"], "chat.completion");
    assert_eq!(out["choices"][0]["message"]["content"], "hello");
    assert_eq!(out["usage"]["total_tokens"], 5);
    // An alias over both skips the Claude account off the Claude Code path.
    let (status, out) = h.call("POST", "/v1/chat/completions", Some(&key), Some(chat("haiku"))).await;
    assert_eq!(status, 200, "{out}");
    let claude_calls = h.upstream.received_requests().await.unwrap().iter().filter(|r| r.url.path() == "/v1/messages").count();
    assert_eq!(claude_calls, 0, "nothing reached the Claude account");
}

#[tokio::test]
async fn responses_client_reaches_a_chat_provider_through_translation() {
    let h = harness().await;
    Mock::given(method("POST"))
        .and(path("/llama/v1/chat/completions"))
        .and(header("authorization", "Bearer llama-key"))
        .and(body_partial_json(json!({"model": "qwen3", "messages": [{"role": "system", "content": "sys"}, {"role": "user", "content": "hi"}]})))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "choices": [{"index": 0, "message": {"role": "assistant", "content": null,
                "tool_calls": [{"id": "c1", "type": "function", "function": {"name": "f", "arguments": "{}"}}]}, "finish_reason": "tool_calls"}],
            "usage": {"prompt_tokens": 4, "completion_tokens": 1},
        })))
        .mount(&h.upstream)
        .await;
    let key = h.key(policy("p")).await;
    let body = json!({"model": "qwen3", "instructions": "sys", "input": "hi", "tools": [{"type": "function", "name": "f", "parameters": {"type": "object"}}]});
    let (status, out) = h.call("POST", "/v1/responses", Some(&key), Some(body)).await;
    assert_eq!(status, 200, "{out}");
    assert_eq!(out["object"], "response");
    assert_eq!(out["status"], "completed");
    assert_eq!(out["output"][0]["type"], "function_call");
    assert_eq!(out["output"][0]["call_id"], "c1");
}

#[tokio::test]
async fn alias_falls_back_between_targets() {
    let h = harness().await;
    Mock::given(path("/llama/v1/chat/completions"))
        .and(body_partial_json(json!({"model": "busy"})))
        .respond_with(ResponseTemplate::new(429))
        .mount(&h.upstream)
        .await;
    Mock::given(path("/llama/v1/chat/completions"))
        .and(body_partial_json(json!({"model": "qwen3"})))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"ok": true})))
        .mount(&h.upstream)
        .await;
    let mut p = policy("p");
    p.aliases.insert("fast".into(), AliasTargets::Many(vec!["llama/busy".into(), "llama/qwen3".into()]));
    let key = h.key(p).await;
    let (status, body) = h.call("POST", "/v1/chat/completions", Some(&key), Some(json!({"model": "fast"}))).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["ok"], true);
}

#[tokio::test]
async fn passthroughs_swap_credentials() {
    let h = harness().await;
    Mock::given(method("GET"))
        .and(path("/llama/v1/props"))
        .and(header("authorization", "Bearer llama-key"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"ok": true})))
        .mount(&h.upstream)
        .await;
    h.account(Credential { provider: SubProvider::OpencodeGo, api_key: Some("ocg-key".into()), ..Default::default() }).await;
    Mock::given(method("GET"))
        .and(path("/zen/go/v1/models"))
        .and(header("authorization", "Bearer ocg-key"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data": [{"id": "kimi-k3"}]})))
        .mount(&h.upstream)
        .await;
    let key = h.key(policy("p")).await;
    let (status, body) = h.call("GET", "/llama/v1/props", Some(&key), None).await;
    assert_eq!(status, 200, "{body}");
    let (status, body) = h.call("GET", "/opencode-go/v1/models", Some(&key), None).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["data"][0]["id"], "kimi-k3");
    assert_eq!(h.call("GET", "/nope/v1/props", Some(&key), None).await.0, 404);

    let restricted = h.key(Policy { name: "r".into(), providers: vec!["claude".into()], ..Default::default() }).await;
    assert_eq!(h.call("GET", "/llama/v1/props", Some(&restricted), None).await.0, 403);
    assert_eq!(h.call("GET", "/opencode-go/v1/models", Some(&restricted), None).await.0, 403);
}

#[tokio::test]
async fn provider_accounts_are_added_changed_and_removed_at_runtime() {
    let h = harness().await;
    let admin = Some(h.admin.as_str());
    let uri = h.upstream.uri();
    Mock::given(method("GET"))
        .and(path("/local/v1/models"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data": [{"id": "m1"}]})))
        .mount(&h.upstream)
        .await;
    Mock::given(method("GET"))
        .and(path("/local/v1/props"))
        .and(header("authorization", "Bearer local-key"))
        .and(header("x-team", "blue"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"ok": true})))
        .mount(&h.upstream)
        .await;

    let (status, kinds) = h.call("GET", "/admin/account-kinds", admin, None).await;
    assert_eq!(status, 200, "{kinds}");
    let kind = |k: &str| kinds.as_array().unwrap().iter().find(|i| i["kind"] == k).unwrap().clone();
    assert_eq!(kind("codex")["placement"], "pool");
    assert_eq!(kind("codex")["provider"], "codex");
    assert_eq!(kind("opencode-go")["add"], json!(["api-key"]));
    assert_eq!(kind("openai-compatible")["placement"], "provider");
    assert_eq!(kind("openai-compatible")["default_base_url"], Value::Null);
    assert_eq!(kind("vercel")["default_base_url"], "https://ai-gateway.vercel.sh");

    let local = json!({
        "kind": "openai-compatible", "name": "local", "base_url": format!("{uri}/local/v1"),
        "api_key": "local-key", "headers": {"x-team": "blue"},
    });
    let (status, added) = h.call("POST", "/admin/accounts", admin, Some(local.clone())).await;
    assert_eq!(status, 200, "{added}");
    assert_eq!(added["source"], "vault");
    assert_eq!(added["has_key"], true);
    assert_eq!(added["headers"], json!(["x-team"]));
    assert_eq!(added["catalog_refresh"]["models"], 1, "{added}");
    let stored = h.state.secrets.get("providers/local").await.unwrap().unwrap();
    assert_eq!(stored["kind"], "openai-compatible");
    assert_eq!(stored["api_key"], "local-key");

    // It serves like a config-file provider.
    let key = h.key(policy("p")).await;
    let (status, body) = h.call("GET", "/local/v1/props", Some(&key), None).await;
    assert_eq!(status, 200, "{body}");
    assert!(h.state.catalog.models()["local"].contains("m1"));

    // Refusals.
    assert_eq!(h.call("POST", "/admin/accounts", admin, Some(local.clone())).await.0, 409, "a duplicate");
    let mut taken = local.clone();
    taken["name"] = json!("llama");
    let (status, body) = h.call("POST", "/admin/accounts", admin, Some(taken)).await;
    assert_eq!(status, 409, "a config-file name: {body}");
    let mut reserved = local.clone();
    reserved["name"] = json!("codex");
    assert_eq!(h.call("POST", "/admin/accounts", admin, Some(reserved)).await.0, 400, "a pool name");
    let (status, body) = h.call("POST", "/admin/accounts", admin, Some(json!({"kind": "mistral", "name": "nokey"}))).await;
    assert_eq!(status, 400, "no key: {body}");
    let (status, _) =
        h.call("POST", "/admin/accounts", admin, Some(json!({"kind": "openai-compatible", "name": "nourl", "api_key": "k"}))).await;
    assert_eq!(status, 400, "openai-compatible without base_url");
    assert_eq!(h.call("POST", "/admin/accounts", admin, Some(json!({"kind": "codex", "api_key": "k"}))).await.0, 400, "an OAuth kind");
    assert_eq!(h.call("POST", "/admin/accounts", admin, Some(json!({"kind": "vercel", "name": "v", "api_key": "k", "x": 1}))).await.0, 422);

    // A change keeps the key; a new key keeps the fields.
    let change = json!({"kind": "openai-compatible", "base_url": format!("{uri}/local/v1"), "headers": {"x-team": "blue"}});
    let (status, body) = h.call("PUT", "/admin/providers/local", admin, Some(change)).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(h.state.secrets.get("providers/local").await.unwrap().unwrap()["api_key"], "local-key");
    let (status, body) = h.call("POST", "/admin/providers/local/key", admin, Some(json!({"api_key": "next"}))).await;
    assert_eq!(status, 200, "{body}");
    let stored = h.state.secrets.get("providers/local").await.unwrap().unwrap();
    assert_eq!((stored["api_key"].as_str(), stored["kind"].as_str()), (Some("next"), Some("openai-compatible")));
    assert_eq!(h.call("PUT", "/admin/providers/llama", admin, Some(json!({"kind": "openai-compatible"}))).await.0, 409);
    let keyless = json!({"kind": "openai-compatible", "base_url": format!("{uri}/local/v1"), "no_auth": true});
    assert_eq!(h.call("PUT", "/admin/providers/local", admin, Some(keyless)).await.0, 200);
    let needs_key = json!({"kind": "openai-compatible", "base_url": format!("{uri}/local/v1")});
    assert_eq!(h.call("PUT", "/admin/providers/local", admin, Some(needs_key)).await.0, 200, "the stored key is kept");
    h.state.secrets.put("providers/bare", json!({"kind": "mistral"}).as_object().unwrap().clone()).await.unwrap();
    h.state.gateway.reload().await.unwrap();
    let (status, body) = h.call("PUT", "/admin/providers/bare", admin, Some(json!({"kind": "mistral"}))).await;
    assert_eq!(status, 400, "a change can't leave an account without a key: {body}");

    // A policy that names the provider keeps it.
    h.state
        .keys
        .put_policy(
            Policy { name: "named".into(), providers: vec!["local".into()], ..Default::default() },
            &h.state.catalog.known_providers(),
            &h.state.mcp.server_names(),
        )
        .await
        .unwrap();
    let (status, body) = h.call("DELETE", "/admin/providers/local", admin, None).await;
    assert_eq!(status, 409, "{body}");
    assert_eq!(h.call("DELETE", "/admin/policies/named", admin, None).await.0, 200);
    assert_eq!(h.call("DELETE", "/admin/providers/llama", admin, None).await.0, 409, "config-file providers stay");
    let (status, body) = h.call("DELETE", "/admin/providers/local", admin, None).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(h.state.secrets.get("providers/local").await.unwrap(), Some(Default::default()), "emptied, key gone");
    assert!(!h.state.catalog.models().contains_key("local"));
    assert_eq!(h.call("GET", "/local/v1/props", Some(&key), None).await.0, 404);
    assert_eq!(h.call("DELETE", "/admin/providers/local", admin, None).await.0, 404);
}

#[tokio::test]
async fn provider_accounts_load_from_the_vault() {
    let secrets: Secrets = Arc::new(MemoryStore::default());
    let put = |k: &'static str, v: Value| {
        let s = secrets.clone();
        async move { s.put(k, v.as_object().unwrap().clone()).await.unwrap() }
    };
    put("providers/stored", json!({"kind": "mistral", "api_key": "k"})).await;
    put("providers/orphan", json!({"api_key": "left over"})).await;
    put("providers/broken", json!({"kind": "openai-compatible", "api_key": "k"})).await;
    let h = harness_with_secrets(|_| {}, secrets.clone()).await;
    assert_eq!(h.state.gateway.reload().await.unwrap(), 1);
    assert_eq!(h.state.gateway.kind("stored"), Some(ProviderKind::Mistral));
    assert!(!h.state.gateway.has_provider("orphan") && !h.state.gateway.has_provider("broken"));
    assert!(h.state.catalog.known_providers().contains("stored"));

    // A vault account with a config-file name is ignored; the config's key stays.
    put("providers/llama", json!({"kind": "mistral", "api_key": "llama-key"})).await;
    h.state.gateway.reload().await.unwrap();
    assert_eq!(h.state.gateway.kind("llama"), Some(ProviderKind::OpenaiCompatible));

    // Another instance removed it.
    secrets.delete("providers/stored").await.unwrap();
    assert_eq!(h.state.gateway.reload().await.unwrap(), 0);
    assert!(!h.state.catalog.known_providers().contains("stored"));

    // Adding a name whose key is already stored keeps the key.
    let (status, body) = h.call("POST", "/admin/accounts", Some(&h.admin), Some(json!({"kind": "vercel", "name": "orphan"}))).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["has_key"], true);
}

#[tokio::test]
async fn pool_api_key_accounts_are_added_by_kind() {
    let h = harness().await;
    let body = json!({"kind": "opencode-go", "api_key": "ocg-key", "label": "team"});
    let (status, row) = h.call("POST", "/admin/accounts", Some(&h.admin), Some(body)).await;
    assert_eq!(status, 200, "{row}");
    assert_eq!(row["provider"], "opencode-go");
    assert_eq!(row["label"], "team");
    let body = json!({"kind": "opencode-go", "api_key": "k2", "base_url": "http://x"});
    assert_eq!(h.call("POST", "/admin/accounts", Some(&h.admin), Some(body)).await.0, 400);
    assert_eq!(h.call("POST", "/admin/accounts", Some(&h.admin), Some(json!({"kind": "opencode-go"}))).await.0, 400);
}

#[tokio::test]
async fn client_credentials_never_reach_upstream() {
    let h = harness().await;
    Mock::given(method("GET")).and(path("/llama/v1/props")).respond_with(ResponseTemplate::new(200)).mount(&h.upstream).await;
    // The bootstrap token sent as x-management-key authenticates the request
    // and must be stripped like the other client credential headers.
    let (status, body) = h.call_with("GET", "/llama/v1/props", &[("x-management-key", h.admin.as_str())], None).await;
    assert_eq!(status, 200, "{body}");
    let reqs = h.upstream.received_requests().await.unwrap();
    let sent = &reqs.last().unwrap().headers;
    assert!(sent.get("x-management-key").is_none(), "client credential forwarded upstream");
    assert_eq!(sent.get("authorization").unwrap(), "Bearer llama-key");
}

#[tokio::test]
async fn responses_route_to_codex_pool_and_websocket_gets_426() {
    let h = harness().await;
    h.codex_account().await;
    Mock::given(method("POST"))
        .and(path("/backend-api/codex/responses"))
        .and(header("authorization", "Bearer codex-tok"))
        .respond_with(ResponseTemplate::new(200).set_body_raw("data: {\"type\":\"response.completed\"}\n\n", "text/event-stream"))
        .mount(&h.upstream)
        .await;
    let key = h
        .key(Policy {
            name: "codex".into(),
            providers: vec!["codex".into()],
            accounts: BTreeMap::from([("codex".into(), vec!["*".into()])]),
            ..Default::default()
        })
        .await;
    let (status, body) = h.call("POST", "/v1/responses", Some(&key), Some(json!({"model": "gpt-6-codex", "input": []}))).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(h.call("GET", "/v1/responses", Some(&key), None).await.0, 426);
}

#[tokio::test]
async fn grok_shell_gets_its_model_shape_limited_by_policy() {
    let h = harness().await;
    let key = h.key(Policy { name: "grok".into(), providers: vec!["grok".into(), "codex".into()], ..Default::default() }).await;
    let auth = format!("Bearer {key}");
    let ua = ("user-agent", "grok-shell/1.0.52 (linux; x86_64)");
    let (status, v) = h.call_with("GET", "/v1/models", &[("authorization", &auth), ua], None).await;
    assert_eq!(status, 200, "{v}");
    let data = v["data"].as_array().unwrap();
    assert_eq!(data.len(), 2, "only the policy's names: {v}");
    let grok = data.iter().find(|m| m["id"] == "grok-build").unwrap();
    assert_eq!(
        *grok,
        json!({"id": "grok-build", "model": "grok-build", "name": "grok-build", "api_backend": "responses", "supported_in_api": true})
    );
    // Other clients keep the OpenAI shape.
    let (_, v) = h.call("GET", "/v1/models", Some(&key), None).await;
    assert_eq!(v["data"][0]["object"], "model");

    // Names no target can serve on Responses are left out.
    let key = h.key(policy("all")).await;
    let auth = format!("Bearer {key}");
    let (_, v) = h.call_with("GET", "/v1/models", &[("authorization", &auth), ua], None).await;
    let ids: Vec<&str> = v["data"].as_array().unwrap().iter().map(|m| m["id"].as_str().unwrap()).collect();
    for id in ["claude-opus-5", "claude-haiku-5-5"] {
        assert!(!ids.contains(&id), "{id} belongs to the Claude pool, which serves only /v1/messages: {ids:?}");
    }
    for id in ["grok-build", "gpt-6-codex", "qwen3", "kimi-k3"] {
        assert!(ids.contains(&id), "{id} reaches Responses natively or translated: {ids:?}");
    }
}

#[tokio::test]
async fn native_responses_clients_get_json_unless_they_stream() {
    let h = harness().await;
    h.account(Credential {
        provider: SubProvider::Grok,
        access_token: "xai-tok".into(),
        refresh_token: Some("rt".into()),
        expires_at: Some(now() + 3600),
        account_id: Some("sub-1".into()),
        ..Default::default()
    })
    .await;
    let stream = [
        json!({"type": "response.created", "response": {"id": "resp_1", "status": "in_progress"}}),
        json!({"type": "keepalive"}),
        json!({"type": "response.output_item.done", "output_index": 0, "item": {"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "hi there"}]}}),
        json!({"type": "response.completed", "response": {"id": "resp_1", "status": "completed", "output": [], "usage": {"input_tokens": 4, "output_tokens": 2}}}),
    ]
    .iter()
    .map(|e| format!("data: {e}\n\n"))
    .collect::<String>();
    Mock::given(method("POST"))
        .and(path("/grok/v1/responses"))
        .and(body_partial_json(json!({"stream": true})))
        .respond_with(ResponseTemplate::new(200).set_body_raw(stream, "text/event-stream"))
        .mount(&h.upstream)
        .await;
    let key = h.key(policy("p")).await;
    for body in [json!({"model": "grok-build", "input": "hi"}), json!({"model": "grok-build", "input": "hi", "stream": false})] {
        let (status, out) = h.call("POST", "/v1/responses", Some(&key), Some(body.clone())).await;
        assert_eq!(status, 200, "{out}");
        assert!(out.is_object(), "JSON for {body}: {out}");
        assert_eq!(out["id"], "resp_1");
        assert_eq!(out["output"][0]["content"][0]["text"], "hi there", "{out}");
    }
    let (status, out) =
        h.call("POST", "/v1/responses", Some(&key), Some(json!({"model": "grok-build", "input": "hi", "stream": true}))).await;
    assert_eq!(status, 200);
    let text = out.as_str().unwrap();
    assert!(text.contains("response.completed") && text.contains(": keepalive"), "{text}");
}

#[tokio::test]
async fn chat_client_reaches_grok_through_translation() {
    let h = harness().await;
    h.account(Credential {
        provider: SubProvider::Grok,
        access_token: "xai-tok".into(),
        refresh_token: Some("rt".into()),
        expires_at: Some(now() + 3600),
        account_id: Some("sub-1".into()),
        ..Default::default()
    })
    .await;
    let stream = [
        json!({"type": "response.output_item.added", "output_index": 0, "item": {"type": "message"}}),
        json!({"type": "keepalive"}),
        json!({"type": "response.output_text.delta", "delta": "from grok"}),
        json!({"type": "response.output_item.done", "item": {"type": "message"}}),
        json!({"type": "response.completed", "response": {"status": "completed", "usage": {"input_tokens": 3, "output_tokens": 2}}}),
    ]
    .iter()
    .map(|e| format!("data: {e}\n\n"))
    .collect::<String>();
    Mock::given(method("POST"))
        .and(path("/grok/v1/responses"))
        .and(header("authorization", "Bearer xai-tok"))
        .and(header("x-xai-token-auth", "xai-grok-cli"))
        .and(body_partial_json(json!({"model": "grok-build", "stream": true})))
        .respond_with(ResponseTemplate::new(200).set_body_raw(stream, "text/event-stream"))
        .mount(&h.upstream)
        .await;
    let key = h.key(policy("p")).await;
    let body = json!({"model": "grok-build", "messages": [{"role": "user", "content": "hi"}]});
    let (status, out) = h.call("POST", "/v1/chat/completions", Some(&key), Some(body)).await;
    assert_eq!(status, 200, "{out}");
    assert_eq!(out["choices"][0]["message"]["content"], "from grok", "{out}");
}

#[tokio::test]
async fn messages_accept_x_api_key() {
    let h = harness().await;
    let key = h.key(policy("cc")).await;
    let (status, v) = h.call_with("POST", "/v1/messages", &[("x-api-key", &key)], Some(json!({"model": "claude-opus-5"}))).await;
    // Authenticated, but no Claude accounts yet: Anthropic-shaped 503.
    assert_eq!(status, 503);
    assert_eq!(v["type"], "error");
}

#[tokio::test]
async fn policy_limits_answer_429_in_the_endpoint_shape() {
    let h = harness().await;
    Mock::given(method("POST"))
        .and(path("/llama/v1/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({"choices": [], "usage": {"prompt_tokens": 30, "completion_tokens": 12}})),
        )
        .mount(&h.upstream)
        .await;
    let limits = Limits { requests_per_minute: Some(2), tokens_per_day: Some(1_000), ..Default::default() };
    let key = h.key(Policy { limits, ..policy("lim") }).await;
    let chat = || json!({"model": "llama/qwen3", "messages": []});
    assert_eq!(h.call("POST", "/v1/chat/completions", Some(&key), Some(chat())).await.0, 200);

    // Keys list: the key's consumption, its policy's limits, and the consumption they check.
    let (_, keys) = h.call("GET", "/admin/keys", Some(&h.admin), None).await;
    let k = keys.as_array().unwrap().iter().find(|k| k["client_id"] == "lim/client").unwrap();
    assert_eq!(k["usage"], json!({"requests_per_minute": 1, "requests_per_day": 1, "tokens_per_minute": 42, "tokens_per_day": 42}));
    assert_eq!(k["limits"], json!({"requests_per_minute": 2, "tokens_per_day": 1000}));
    assert_eq!(k["limit_usage"]["tokens_per_day"], 42);

    // The second request is the last one this minute; passthroughs count too.
    Mock::given(method("GET")).and(path("/llama/v1/props")).respond_with(ResponseTemplate::new(200)).mount(&h.upstream).await;
    assert_eq!(h.call("GET", "/llama/v1/props", Some(&key), None).await.0, 200);
    let raw = |uri: &str, body: Option<Value>| {
        let mut req = Request::builder()
            .method(if body.is_some() { "POST" } else { "GET" })
            .uri(uri)
            .header("authorization", format!("Bearer {key}"));
        if body.is_some() {
            req = req.header("content-type", "application/json");
        }
        let req = req.body(body.map(|b| Body::from(b.to_string())).unwrap_or_default()).unwrap();
        router(h.state.clone()).oneshot(req)
    };
    let resp = raw("/v1/chat/completions", Some(chat())).await.unwrap();
    assert_eq!(resp.status(), 429);
    let retry: i64 = resp.headers()["retry-after"].to_str().unwrap().parse().unwrap();
    assert!((1..=60).contains(&retry), "{retry}");
    let body: Value = serde_json::from_slice(&axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap()).unwrap();
    assert_eq!(body["error"]["type"], "rate_limit_error");
    assert!(body["error"]["message"].as_str().unwrap().contains("requests_per_minute of 2 for this key"));
    // Messages clients get Anthropic's error shape.
    let (status, body) = h.call("POST", "/v1/messages", Some(&key), Some(json!({"model": "llama/qwen3", "messages": []}))).await;
    assert_eq!(status, 429, "{body}");
    assert_eq!((body["type"].as_str(), body["error"]["type"].as_str()), (Some("error"), Some("rate_limit_error")));
    let resp = raw("/llama/v1/props", None).await.unwrap();
    assert_eq!(resp.status(), 429);
    let resp = raw("/opencode-go/v1/models", None).await.unwrap();
    assert_eq!(resp.status(), 429, "limited before the pool is asked");
    let resp = raw("/llama/v1/messages", Some(json!({"model": "qwen3"}))).await.unwrap();
    assert_eq!(resp.status(), 429);
    let body: Value = serde_json::from_slice(&axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap()).unwrap();
    assert_eq!(body["type"], "error", "Anthropic shape on a Messages passthrough: {body}");
    // Refused requests are not counted, whether by a limit or by the policy.
    assert_eq!(h.call("POST", "/v1/chat/completions", Some(&key), Some(json!({"model": "nope"}))).await.0, 404);
    assert_eq!(h.state.limiter.consumption("lim/client", now()).requests_per_minute, 2);

    // Limits are validated on save.
    let zero = json!({"name": "zero", "providers": ["*"], "limits": {"requests_per_day": 0}});
    let (status, body) = h.call("PUT", "/admin/policies/zero", Some(&h.admin), Some(zero)).await;
    assert_eq!(status, 400, "{body}");
    let unknown = json!({"name": "spend", "providers": ["*"], "limits": {"dollars_per_day": 5}});
    assert_eq!(h.call("PUT", "/admin/policies/spend", Some(&h.admin), Some(unknown)).await.0, 422);
}

#[tokio::test]
async fn provider_limits_skip_to_the_next_alias_target() {
    let h = harness().await;
    Mock::given(method("POST"))
        .and(path("/llama/v1/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({"choices": [], "usage": {"prompt_tokens": 3, "completion_tokens": 1}})),
        )
        .expect(1)
        .mount(&h.upstream)
        .await;
    let mut limits = Limits::default();
    limits.providers.insert("llama".into(), crate::limits::Allowance { requests_per_minute: Some(1), ..Default::default() });
    let mut p = Policy { limits, ..policy("prov") };
    p.aliases.insert("fast".into(), crate::policy::AliasTargets::Many(vec!["llama/qwen3".into(), "codex/gpt-6-codex".into()]));
    let key = h.key(p).await;
    let chat = |model: &str| json!({"model": model, "messages": []});
    assert_eq!(h.call("POST", "/v1/chat/completions", Some(&key), Some(chat("fast"))).await.0, 200);
    // llama is at its limit: the alias goes on to codex, which has no accounts here.
    let (status, body) = h.call("POST", "/v1/chat/completions", Some(&key), Some(chat("fast"))).await;
    assert_eq!(status, 503, "{body}");
    let (status, body) = h.call("POST", "/v1/chat/completions", Some(&key), Some(chat("llama/qwen3"))).await;
    assert_eq!(status, 429, "{body}");
    assert!(body["error"]["message"].as_str().unwrap().contains("on provider \"llama\""), "{body}");
    // A request counts once in total; one that reaches no account and the
    // refused one do not count.
    assert_eq!(h.state.limiter.consumption("prov/client", now()).requests_per_minute, 1);

    let (_, view) = h.call("GET", "/admin/policies/prov/view", Some(&h.admin), None).await;
    assert_eq!(view["provider_usage"]["llama"]["requests_per_minute"], 1, "{view}");

    // Limits name providers and accounts the policy uses.
    for (limits, why) in [
        (json!({"providers": {"nope": {"requests_per_day": 1}}}), "unknown provider"),
        (json!({"accounts": {"codex-x1": {"requests_per_day": 1}}}), "does not use account"),
        (json!({"accounts": {"x1": {"requests_per_day": 1}}}), "not an account id"),
    ] {
        let p = json!({"name": "bad", "providers": ["llama", "codex"], "accounts": {"codex": ["codex-y2"]}, "limits": limits});
        let (status, body) = h.call("PUT", "/admin/policies/bad", Some(&h.admin), Some(p)).await;
        assert_eq!(status, 400, "{body}");
        assert!(body["error"]["message"].as_str().unwrap().contains(why), "{why}: {body}");
    }
}

#[tokio::test]
async fn chat_streams_report_usage_for_token_limits() {
    let h = harness().await;
    // A conforming upstream sends usage only when asked to.
    let sse = "data: {\"choices\":[{\"delta\":{\"content\":\"hi\"}}]}\n\n\
               data: {\"choices\":[],\"usage\":{\"prompt_tokens\":4,\"completion_tokens\":2}}\n\ndata: [DONE]\n\n";
    Mock::given(method("POST"))
        .and(path("/llama/v1/chat/completions"))
        .and(body_partial_json(json!({"stream_options": {"include_usage": true}})))
        .respond_with(ResponseTemplate::new(200).set_body_raw(sse, "text/event-stream"))
        .mount(&h.upstream)
        .await;
    let limits = Limits { tokens_per_day: Some(13), ..Default::default() };
    let key = h.key(Policy { limits, ..policy("st") }).await;
    let omitted = json!({"model": "llama/qwen3", "messages": [], "stream": true});
    let refused = json!({"model": "llama/qwen3", "messages": [], "stream": true, "stream_options": {"include_usage": false}});
    assert_eq!(h.call("POST", "/v1/chat/completions", Some(&key), Some(omitted.clone())).await.0, 200);
    assert_eq!(h.call("POST", "/v1/chat/completions", Some(&key), Some(refused.clone())).await.0, 200);
    // The passthrough asks too.
    assert_eq!(h.call("POST", "/llama/v1/chat/completions", Some(&key), Some(refused)).await.0, 200);
    assert_eq!(h.state.limiter.consumption("st/client", now()).tokens_per_day, 18);
    assert_eq!(h.call("POST", "/v1/chat/completions", Some(&key), Some(omitted)).await.0, 429);
}

#[tokio::test]
async fn t3code_management_endpoints() {
    let h = harness().await;
    let id = h.codex_account().await;
    let mgmt = h.key(Policy { name: "t3".into(), scopes: vec![Scope::Management], ..Default::default() }).await;

    let (status, body) = h.call("GET", "/v0/management/auth-files", Some(&mgmt), None).await;
    assert_eq!(status, 200);
    let f = &body["files"][0];
    assert_eq!(f["id"], id.as_str());
    assert_eq!(f["provider"], "codex");
    assert_eq!(f["disabled"], false);
    assert_eq!(f["email"], "me@x.com");
    assert_eq!(f["id_token"]["chatgpt_account_id"], "acct-1");
    assert_eq!(f["id_token"]["chatgpt_plan_type"], "pro");
    let idx = f["auth_index"].as_str().unwrap().to_string();
    assert_eq!(idx, auth_index(&id));

    Mock::given(method("GET"))
        .and(path("/backend-api/wham/usage"))
        .and(header("authorization", "Bearer codex-tok"))
        .and(header("chatgpt-account-id", "acct-1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"rate_limit": {"primary_window": {"used_percent": 5}}})))
        .mount(&h.upstream)
        .await;
    let call = json!({
        "auth_index": idx, "method": "GET",
        "url": format!("{}/backend-api/wham/usage", h.upstream.uri()),
        "header": {"Authorization": "Bearer $TOKEN$", "Chatgpt-Account-Id": "acct-1", "OpenAI-Beta": "codex-1"}
    });
    let (status, body) = h.call("POST", "/v0/management/api-call", Some(&mgmt), Some(call)).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["status_code"], 200);
    let inner: Value = serde_json::from_str(body["body"].as_str().unwrap()).unwrap();
    assert_eq!(inner["rate_limit"]["primary_window"]["used_percent"], 5);

    let (status, _) = h
        .call("POST", "/v0/management/api-call", Some(&mgmt), Some(json!({"auth_index": "ffff", "method": "GET", "url": "https://x"})))
        .await;
    assert_eq!(status, 400);

    h.state.db.set_cooldown(&id, now() + 999, "test").await.unwrap();
    let (status, body) = h.call("POST", "/v0/management/reset-quota", Some(&mgmt), Some(json!({"auth_index": idx}))).await;
    assert_eq!(status, 200);
    assert_eq!(body["status"], "ok");
    assert!(!h.state.db.get_account(&id).await.unwrap().unwrap().cooling_down(now()));
    let (status, _) = h.call("POST", "/v0/management/reset-quota", Some(&mgmt), Some(json!({"auth_index": "nope"}))).await;
    assert_eq!(status, 404);
}

#[tokio::test]
async fn reset_quota_recovers_from_a_stale_usage_reading() {
    let h = harness().await;
    let id = h.codex_account().await;
    let mgmt = h.key(Policy { name: "t3".into(), scopes: vec![Scope::Management], ..Default::default() }).await;
    let reset = now() + 7 * 86_400;
    let usage = |used: u8| {
        ResponseTemplate::new(200).set_body_json(json!({"rate_limit": {
            "primary_window": {"used_percent": used, "limit_window_seconds": 604800, "reset_at": reset}}}))
    };
    let row = async || h.state.db.get_account(&id).await.unwrap().unwrap();
    // The provider reports the old window once more right after the reset.
    Mock::given(path("/backend-api/wham/usage")).respond_with(usage(100)).up_to_n_times(1).mount(&h.upstream).await;
    Mock::given(path("/backend-api/wham/usage")).respond_with(usage(0)).mount(&h.upstream).await;

    h.state.db.set_cooldown(&id, reset, "7d window exhausted").await.unwrap();
    let body = json!({"auth_index": auth_index(&id)});
    let (status, _) = h.call("POST", "/v0/management/reset-quota", Some(&mgmt), Some(body)).await;
    assert_eq!(status, 200);
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        while !row().await.cooling_down(now()) {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the stale reading restores the cooldown");
    assert_eq!(row().await.cooldown_until, Some(reset));

    h.state.subs.poll_all().await;
    assert_eq!(row().await.cooldown_until, None);
}

#[tokio::test]
async fn management_only_policy_saves_reloads_and_cannot_cross_authorization_boundaries() {
    let h = harness().await;
    let p: Policy = toml::from_str("name = \"hub\"\nscopes = [\"management\"]").unwrap();
    let (status, saved) = h.call("PUT", "/admin/policies/hub", Some(&h.admin), Some(serde_json::to_value(p).unwrap())).await;
    assert_eq!(status, 200, "{saved}");
    assert_eq!(saved["providers"], json!([]));
    assert_eq!(saved["scopes"], json!(["management"]));
    let (status, issued) = h.call("POST", "/admin/keys", Some(&h.admin), Some(json!({"policy": "hub", "name": "t3"}))).await;
    assert_eq!(status, 201, "{issued}");
    let rec = h.state.secrets.get("keys/hub/t3").await.unwrap().unwrap();
    let key = rec["api_key"].as_str().unwrap();
    h.state.keys.reload().await.unwrap();
    let (status, loaded) = h.call("GET", "/admin/policies/hub", Some(&h.admin), None).await;
    assert_eq!(status, 200);
    assert_eq!(saved, loaded);
    assert_eq!(h.call("GET", "/v0/management/auth-files", Some(key), None).await.0, 200);
    for (method, route, body) in [
        ("GET", "/v1/models", None),
        ("POST", "/v1/chat/completions", Some(json!({"model": "llama/qwen3", "messages": []}))),
        ("POST", "/v1/messages", Some(json!({"model": "claude/claude-opus-5", "messages": []}))),
        ("POST", "/v1/responses", Some(json!({"model": "codex/gpt-6-codex", "input": "hi"}))),
        ("POST", "/llama/v1/chat/completions", Some(json!({"model": "qwen3", "messages": []}))),
        ("POST", "/mcp", Some(json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {}}))),
        ("GET", "/admin/keys", None),
        ("POST", "/admin/keys", Some(json!({"policy": "hub", "name": "forbidden"}))),
        ("POST", "/admin/keys/hub/t3/rotate", Some(json!({}))),
        ("DELETE", "/admin/keys/hub/t3", None),
        ("GET", "/admin/status", None),
        ("PUT", "/admin/policies/hub", Some(saved)),
    ] {
        let (status, body) = h.call(method, route, Some(key), body).await;
        assert_eq!(status, 403, "{method} {route}: {body}");
    }
}

#[tokio::test]
async fn a_saved_policy_warns_about_providers_with_no_accounts() {
    let h = harness().await;
    let put = |p: Value| {
        let (name, h) = (p["name"].as_str().unwrap().to_string(), &h);
        async move {
            let (status, body) = h.call("PUT", &format!("/admin/policies/{name}"), Some(&h.admin), Some(p)).await;
            assert_eq!(status, 200, "{body}");
            body
        }
    };

    // It saves, and says so only in the answer to the save.
    let warned = put(json!({"name": "warned", "providers": ["claude", "codex"], "accounts": {"claude": [], "codex": ["*"]}})).await;
    let warnings = warned["warnings"].as_array().unwrap();
    assert_eq!(warnings.len(), 1, "{warned}");
    assert!(warnings[0].as_str().unwrap().starts_with("claude has no accounts"), "{warned}");
    let (status, stored) = h.call("GET", "/admin/policies/warned", Some(&h.admin), None).await;
    assert_eq!(status, 200);
    assert_eq!(stored["providers"], json!(["claude", "codex"]));
    assert!(stored.get("warnings").is_none(), "{stored}");

    let wild = put(json!({"name": "wild", "providers": ["*"], "accounts": {"codex": ["*"]}})).await;
    assert_eq!(wild["warnings"].as_array().unwrap().len(), SubProvider::ALL.len() - 1, "{wild}");

    // Nothing to say: the answer is the policy, as it always was.
    let quiet = put(json!({"name": "quiet", "providers": ["claude"], "accounts": {"claude": ["*"]}})).await;
    let (_, stored) = h.call("GET", "/admin/policies/quiet", Some(&h.admin), None).await;
    assert_eq!(quiet, stored);
    assert!(quiet.get("warnings").is_none(), "{quiet}");

    // A warned answer goes back in as a policy, and `warnings` isn't stored.
    let (status, again) = h.call("PUT", "/admin/policies/warned", Some(&h.admin), Some(warned.clone())).await;
    assert_eq!(status, 200, "{again}");
    assert_eq!(again, warned);
    let (_, stored) = h.call("GET", "/admin/policies/warned", Some(&h.admin), None).await;
    assert!(stored.get("warnings").is_none(), "{stored}");
    // Any other unknown field is still refused.
    let mut unknown = warned.clone();
    unknown["warning"] = json!("typo");
    let (status, body) = h.call("PUT", "/admin/policies/warned", Some(&h.admin), Some(unknown)).await;
    assert_eq!(status, 422, "{body}");
    assert!(body.to_string().contains("unknown field `warning`"), "{body}");

    // Other answers about a warned policy don't change.
    let (status, issued) = h.call("POST", "/admin/keys", Some(&h.admin), Some(json!({"policy": "warned", "name": "one"}))).await;
    assert_eq!(status, 201, "{issued}");
    assert!(issued.get("warnings").is_none(), "{issued}");
}

#[tokio::test]
async fn a_policy_view_lists_the_accounts_each_provider_can_use() {
    let h = harness().await;
    let imported = json!({"provider": "opencode-go", "data": {"api_key": "ocg"}, "label": "go"});
    let (status, row) = h.call("POST", "/admin/accounts/import", Some(&h.admin), Some(imported)).await;
    assert_eq!(status, 200, "{row}");
    let id = row["id"].as_str().unwrap().to_string();

    let policy = |go: Value| json!({"name": "view", "providers": ["claude", "codex", "opencode-go"], "accounts": {"codex": ["codex-gone"], "opencode-go": go}});
    for (go, expected) in [(json!(["*"]), json!([id])), (json!([id]), json!([id])), (json!(["opencode-go-other"]), json!([]))] {
        let (status, body) = h.call("PUT", "/admin/policies/view", Some(&h.admin), Some(policy(go.clone()))).await;
        assert_eq!(status, 200, "{body}");
        let want = json!({"claude": [], "codex": [], "opencode-go": expected});
        let (_, view) = h.call("GET", "/admin/policies/view/view", Some(&h.admin), None).await;
        assert_eq!(view["accounts"], want, "{go}");
        let (status, preview) = h.call("POST", "/admin/policy-preview", Some(&h.admin), Some(policy(go))).await;
        assert_eq!(status, 200, "{preview}");
        assert_eq!(preview["accounts"], want);
    }

    // `*` takes only the accounts of its own provider.
    let star = json!({"name": "star", "providers": ["claude", "opencode-go"], "accounts": {"claude": ["*"], "opencode-go": ["*"]}});
    let (_, preview) = h.call("POST", "/admin/policy-preview", Some(&h.admin), Some(star)).await;
    assert_eq!(preview["accounts"], json!({"claude": [], "opencode-go": [id]}));

    // The wildcard covers every subscription provider.
    let wild = json!({"name": "wild", "providers": ["*"]});
    let (_, preview) = h.call("POST", "/admin/policy-preview", Some(&h.admin), Some(wild)).await;
    assert_eq!(preview["accounts"].as_object().unwrap().len(), SubProvider::ALL.len());
    // A policy that allows no subscription provider has none to show.
    let tools = json!({"name": "tools", "providers": [], "scopes": ["keys"], "key_policies": ["view"]});
    let (status, preview) = h.call("POST", "/admin/policy-preview", Some(&h.admin), Some(tools)).await;
    assert_eq!(status, 200, "{preview}");
    assert_eq!(preview["accounts"], json!({}));
}

#[tokio::test]
async fn a_policy_view_answers_when_the_accounts_cannot_be_read() {
    let h = harness().await;
    sqlx::query("DROP TABLE accounts").execute(&h.state.subs.db().pool).await.unwrap();

    let pool = json!({"name": "pool", "providers": ["claude"], "accounts": {"claude": ["*"]}});
    let (status, preview) = h.call("POST", "/admin/policy-preview", Some(&h.admin), Some(pool.clone())).await;
    assert_eq!(status, 200, "{preview}");
    assert_eq!(preview["accounts"], Value::Null);
    assert_eq!(preview["policy"], "pool");
    assert_eq!(h.call("PUT", "/admin/policies/pool", Some(&h.admin), Some(pool)).await.0, 200);
    let (status, view) = h.call("GET", "/admin/policies/pool/view", Some(&h.admin), None).await;
    assert_eq!(status, 200, "{view}");
    assert_eq!(view["accounts"], Value::Null);

    // With no subscription provider to show, nothing is read and nothing is missing.
    let none = json!({"name": "none", "providers": [], "scopes": ["keys"], "key_policies": ["pool"]});
    let (status, preview) = h.call("POST", "/admin/policy-preview", Some(&h.admin), Some(none)).await;
    assert_eq!(status, 200, "{preview}");
    assert_eq!(preview["accounts"], json!({}));
}

#[tokio::test]
async fn admin_policies_keys_and_accounts() {
    let h = harness().await;
    // Policies: validation, view, deletion guard.
    let bad = json!({"name": "dev", "providers": ["nope"]});
    assert_eq!(h.call("PUT", "/admin/policies/dev", Some(&h.admin), Some(bad)).await.0, 400);
    let dev = json!({"name": "dev", "providers": ["claude", "opencode-go"], "aliases": {"haiku-go": "opencode-go/claude-haiku-5-5"}});
    let (status, body) = h.call("PUT", "/admin/policies/dev", Some(&h.admin), Some(dev)).await;
    assert_eq!(status, 200, "{body}");
    let (_, view) = h.call("GET", "/admin/policies/dev/view", Some(&h.admin), None).await;
    let names: Vec<&str> = view["models"].as_array().unwrap().iter().map(|m| m["name"].as_str().unwrap()).collect();
    assert_eq!(names, vec!["claude-haiku-5-5", "claude-opus-5", "haiku-go", "kimi-k3"]);

    // The preview lists denied models too, with the name each one is served under.
    let draft = json!({
        "name": "dev", "providers": ["claude", "opencode-go"], "rules": [{"deny": "opencode-go/kimi-k3"}],
        "renames": {"claude/claude-opus-5": "opus"},
    });
    let (status, view) = h.call("POST", "/admin/policy-preview", Some(&h.admin), Some(draft)).await;
    assert_eq!(status, 200, "{view}");
    let row = |provider: &str, model: &str| {
        view["catalog"].as_array().unwrap().iter().find(|c| c["provider"] == provider && c["model"] == model).cloned().unwrap()
    };
    assert_eq!(
        row("opencode-go", "kimi-k3"),
        json!({"provider": "opencode-go", "model": "kimi-k3", "allowed": false, "rule": "opencode-go/kimi-k3", "name": null})
    );
    assert_eq!(row("claude", "claude-opus-5")["name"], "opus");
    let names: Vec<&str> = view["models"].as_array().unwrap().iter().map(|m| m["name"].as_str().unwrap()).collect();
    assert_eq!(names, vec!["claude-haiku-5-5", "opus"]);

    // Keys: issued into the vault, never returned.
    let (status, issued) =
        h.call("POST", "/admin/keys", Some(&h.admin), Some(json!({"policy": "dev", "name": "laptop", "ttl_secs": 3600}))).await;
    assert_eq!(status, 201, "{issued}");
    assert_eq!(issued["status"], "created");
    assert!(issued.get("api_key").is_none());
    assert_eq!(issued["vault_path"], "keys/dev/laptop");
    let key = h.state.secrets.get("keys/dev/laptop").await.unwrap().unwrap()["api_key"].as_str().unwrap().to_string();
    assert!(h.state.keys.authenticate(&key).await.is_some());
    assert_eq!(h.call("DELETE", "/admin/policies/dev", Some(&h.admin), None).await.0, 400, "policy has keys");

    assert_eq!(h.call("POST", "/admin/keys/dev/laptop/rotate", Some(&h.admin), Some(json!({"grace_secs": 0}))).await.0, 200);
    assert!(h.state.keys.authenticate(&key).await.is_none());
    assert_eq!(h.call("DELETE", "/admin/keys/dev/laptop", Some(&h.admin), None).await.0, 200);
    assert_eq!(h.call("DELETE", "/admin/policies/dev", Some(&h.admin), None).await.0, 200);

    // API-key account import and listing.
    let (status, row) = h
        .call(
            "POST",
            "/admin/accounts/import",
            Some(&h.admin),
            Some(json!({"provider": "opencode-go", "data": {"api_key": "ocg"}, "label": "go"})),
        )
        .await;
    assert_eq!(status, 200, "{row}");
    let acct = row["id"].as_str().unwrap().to_string();
    let (_, accounts) = h.call("GET", "/admin/accounts", Some(&h.admin), None).await;
    assert_eq!(accounts[0]["label"], "go");
    assert_eq!(accounts[0]["available"], true);
    assert_eq!(h.call("POST", &format!("/admin/accounts/{acct}/disable"), Some(&h.admin), None).await.0, 200);
    let (_, accounts) = h.call("GET", "/admin/accounts?provider=opencode-go", Some(&h.admin), None).await;
    assert_eq!(accounts[0]["available"], false);
    assert_eq!(h.call("DELETE", &format!("/admin/accounts/{acct}"), Some(&h.admin), None).await.0, 200);

    let (status, catalog) = h.call("GET", "/admin/catalog", Some(&h.admin), None).await;
    assert_eq!(status, 200);
    assert!(catalog["codex"].as_array().unwrap().iter().any(|m| m == "gpt-6-codex"));
    assert_eq!(h.call("GET", "/admin/usage?group_by=model", Some(&h.admin), None).await.0, 200);

    // Usage narrowed by filters; values may be URL-encoded and an empty one selects NULL.
    for (client, model) in [(Some("usage a"), "m1"), (Some("usage a"), "m2"), (Some("usage b"), "m1"), (None, "m3")] {
        let record = crate::db::RequestRecord {
            client_id: client.map(Into::into),
            provider: "usage-test".into(),
            model: Some(model.into()),
            endpoint: "/v1/responses".into(),
            status: 200,
            ..Default::default()
        };
        h.state.db.log_request(&record).await.unwrap();
    }
    let (status, rows) =
        h.call("GET", "/admin/usage?group_by=model&since_secs=3600&provider=usage-test&client=usage%20a", Some(&h.admin), None).await;
    assert_eq!(status, 200, "{rows}");
    let mut models: Vec<_> = rows.as_array().unwrap().iter().map(|r| r["key"].as_str().unwrap()).collect();
    models.sort();
    assert_eq!(models, ["m1", "m2"]);
    let (_, rows) = h.call("GET", "/admin/usage?group_by=model&provider=usage-test&client=", Some(&h.admin), None).await;
    assert_eq!(
        rows,
        json!([{"key": "m3", "requests": 1, "errors": 0, "input_tokens": 0, "output_tokens": 0, "cached_tokens": 0,"api_equivalent_cost":null,"priced_requests":0}])
    );

    // The overview's errors link excludes successful requests even in a mixed group.
    for status in [399, 400, 401, 500] {
        h.state
            .db
            .log_request(&crate::db::RequestRecord {
                client_id: Some("usage a".into()),
                provider: "usage-test".into(),
                model: Some("m1".into()),
                endpoint: "/v1/responses".into(),
                status,
                input_tokens: Some(10),
                ..Default::default()
            })
            .await
            .unwrap();
    }
    let (status, errors) = h
        .call("GET", "/admin/usage?group_by=model&since_secs=3600&provider=usage-test&client=usage%20a&errors=true", Some(&h.admin), None)
        .await;
    assert_eq!(status, 200, "{errors}");
    assert_eq!(
        errors,
        json!([{"key": "m1", "requests": 3, "errors": 3, "input_tokens": 30, "output_tokens": 0, "cached_tokens": 0,"api_equivalent_cost":null,"priced_requests":0}])
    );
    let (_, all) = h.call("GET", "/admin/usage?group_by=model&provider=usage-test&model=m1&errors=false", Some(&h.admin), None).await;
    assert_eq!(all[0]["requests"], 6);
}

/// A mock OpenID provider at `<upstream>/oidc` for the web UI sign-in.
struct Idp {
    issuer: String,
    key: openidconnect::core::CoreRsaPrivateSigningKey,
}

impl Idp {
    async fn mount(h: &mut Harness) -> Idp {
        use openidconnect::PrivateSigningKey;
        let issuer = format!("{}/oidc", h.upstream.uri());
        let key = openidconnect::core::CoreRsaPrivateSigningKey::from_pem(
            include_str!("testdata/oidc-test-key.pem"),
            Some(openidconnect::JsonWebKeyId::new("k1".into())),
        )
        .unwrap();
        Mock::given(method("GET"))
            .and(path("/oidc/.well-known/openid-configuration"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "issuer": issuer,
                "authorization_endpoint": format!("{issuer}/authorize"),
                "token_endpoint": format!("{issuer}/token"),
                "jwks_uri": format!("{issuer}/jwks"),
                "response_types_supported": ["code"],
                "subject_types_supported": ["public"],
                "id_token_signing_alg_values_supported": ["RS256"],
            })))
            .mount(&h.upstream)
            .await;
        Mock::given(method("GET"))
            .and(path("/oidc/jwks"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"keys": [key.as_verification_key()]})))
            .mount(&h.upstream)
            .await;
        h.state.secrets.put("oidc", json!({"client_secret": "shh"}).as_object().unwrap().clone()).await.unwrap();
        let mut cfg = (*h.state.cfg).clone();
        cfg.ui.oidc = Some(crate::config::OidcConfig {
            issuer: issuer.clone(),
            client_id: "xolotl".into(),
            redirect_url: format!("https://gw.example.test{}", session::CALLBACK_PATH),
            admin_group: "admins".into(),
        });
        h.state.cfg = Arc::new(cfg);
        Idp { issuer, key }
    }

    fn id_token(&self, nonce: &str, groups: &[&str]) -> String {
        use openidconnect::core::{CoreGenderClaim, CoreJweContentEncryptionAlgorithm, CoreJwsSigningAlgorithm};
        use openidconnect::{Audience, EndUserUsername, IdToken, IdTokenClaims, IssuerUrl, Nonce, StandardClaims, SubjectIdentifier};
        let now = chrono::Utc::now();
        let claims = IdTokenClaims::new(
            IssuerUrl::new(self.issuer.clone()).unwrap(),
            vec![Audience::new("xolotl".into())],
            now + chrono::Duration::minutes(5),
            now,
            StandardClaims::new(SubjectIdentifier::new("u-1".into())).set_preferred_username(Some(EndUserUsername::new("operator".into()))),
            session::Groups { groups: groups.iter().map(|g| g.to_string()).collect() },
        )
        .set_nonce(Some(Nonce::new(nonce.into())));
        IdToken::<_, CoreGenderClaim, CoreJweContentEncryptionAlgorithm, _>::new(
            claims,
            &self.key,
            CoreJwsSigningAlgorithm::RsaSsaPkcs1V15Sha256,
            None,
            None,
        )
        .unwrap()
        .to_string()
    }

    /// Start a sign-in; the provider then answers one code exchange with an
    /// ID token for `groups` (and the nonce from `nonce`, given the real one).
    /// Returns the callback query's `state` and the pending-sign-in cookie.
    async fn start(&self, h: &Harness, groups: &[&str], nonce: impl Fn(&str) -> String) -> (String, String) {
        self.start_with(h, |real| self.id_token(&nonce(real), groups)).await
    }

    /// Start a sign-in whose code exchange returns `id_token(nonce)`.
    async fn start_with(&self, h: &Harness, id_token: impl FnOnce(&str) -> String) -> (String, String) {
        let resp = h.send("GET", "/admin/session/login", &[]).await;
        assert_eq!(resp.status(), 303);
        let location = url::Url::parse(resp.headers()["location"].to_str().unwrap()).unwrap();
        assert!(location.as_str().starts_with(&format!("{}/authorize", self.issuer)), "{location}");
        let q: BTreeMap<String, String> = location.query_pairs().into_owned().collect();
        assert_eq!(q["client_id"], "xolotl");
        assert_eq!(q["code_challenge_method"], "S256");
        assert!(q["scope"].split(' ').any(|s| s == "groups"), "{}", q["scope"]);
        let pending = resp.headers()["set-cookie"].to_str().unwrap();
        for attr in ["SameSite=Lax", "Secure", "HttpOnly", "Path=/admin/session/callback"] {
            assert!(pending.contains(attr), "{attr} missing: {pending}");
        }
        Mock::given(method("POST"))
            .and(path("/oidc/token"))
            .and(header("authorization", "Basic eG9sb3RsOnNoaA=="))
            .and(wiremock::matchers::body_string_contains("code_verifier="))
            // Each sign-in's code is its state (see `callback`), so the exchange gets its own token.
            .and(wiremock::matchers::body_string_contains(format!("code={}", q["state"])))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "access_token": "at", "token_type": "Bearer", "expires_in": 300,
                "id_token": id_token(&q["nonce"]),
            })))
            .up_to_n_times(1)
            .mount(&h.upstream)
            .await;
        (q["state"].clone(), pending.split(';').next().unwrap().to_string())
    }
}

impl Harness {
    async fn send(&self, method: &str, uri: &str, headers: &[(&str, &str)]) -> axum::response::Response {
        let mut req = Request::builder().method(method).uri(uri);
        for (k, v) in headers {
            req = req.header(*k, *v);
        }
        router(self.state.clone()).oneshot(req.body(Body::empty()).unwrap()).await.unwrap()
    }

    /// The callback: where it sends the browser, and the session cookie it
    /// sets. It ends the pending sign-in (clears its cookie) when the cookie
    /// names this `state`, and only then.
    async fn callback(&self, state: &str, cookie: &str) -> (String, Option<String>) {
        let resp = self.send("GET", &format!("/admin/session/callback?code={state}&state={state}"), &[("cookie", cookie)]).await;
        assert_eq!(resp.status(), 303);
        let cookies: Vec<String> = resp.headers().get_all("set-cookie").iter().map(|v| v.to_str().unwrap().to_string()).collect();
        let cleared = cookies.iter().any(|c| c.starts_with("xolotl_oidc=;") && c.contains("Max-Age=0"));
        assert_eq!(cleared, cookie == format!("xolotl_oidc={state}"), "pending cookie cleared only for its own sign-in: {cookies:?}");
        let session = cookies.into_iter().find(|c| c.starts_with("xolotl_session="));
        (resp.headers()["location"].to_str().unwrap().to_string(), session)
    }
}

#[tokio::test]
async fn ui_sign_in_with_oidc_gives_an_admin_session() {
    let mut h = harness().await;
    let (_, s) = h.call_with("GET", "/admin/session", &[], None).await;
    assert_eq!(s, json!({"authenticated": false, "configured": false}));
    assert_eq!(h.send("GET", "/admin/session/login", &[]).await.status(), 404);

    let idp = Idp::mount(&mut h).await;
    let (_, s) = h.call_with("GET", "/admin/session", &[], None).await;
    assert_eq!(s, json!({"authenticated": false, "configured": true}));

    let (state, pending) = idp.start(&h, &["admins"], str::to_string).await;
    let (to, session) = h.callback(&state, &pending).await;
    assert_eq!(to, "/");
    let session = session.expect("a session cookie");
    assert!(session.contains("HttpOnly") && session.contains("SameSite=Strict") && session.contains("Secure"), "{session}");
    let cookie = session.split(';').next().unwrap().to_string();

    let (_, s) = h.call_with("GET", "/admin/session", &[("cookie", &cookie)], None).await;
    assert_eq!(s["user"], "operator");
    let csrf = s["csrf_token"].as_str().unwrap().to_string();

    // The cookie alone is not enough; with the CSRF token it is admin, and only admin.
    assert_eq!(h.call_with("GET", "/admin/keys", &[("cookie", &cookie)], None).await.0, 401);
    assert_eq!(h.call_with("GET", "/admin/keys", &[("cookie", &cookie), ("x-csrf-token", "nope")], None).await.0, 401);
    let signed_in = [("cookie", cookie.as_str()), ("x-csrf-token", csrf.as_str())];
    assert_eq!(h.call_with("GET", "/admin/keys", &signed_in, None).await.0, 200);
    assert_eq!(h.call_with("GET", "/v1/models", &signed_in, None).await.0, 401);

    // A callback completes once.
    assert_eq!(h.callback(&state, &pending).await, ("/?signin=expired".into(), None));

    assert_eq!(h.call_with("DELETE", "/admin/session", &signed_in, None).await.0, 200);
    assert_eq!(h.call_with("GET", "/admin/keys", &signed_in, None).await.0, 401);
}

#[tokio::test]
async fn ui_sign_in_with_oidc_refusals() {
    let mut h = harness().await;
    let idp = Idp::mount(&mut h).await;

    // Outside the admin group, including groups whose names merely start with it.
    let (state, pending) = idp.start(&h, &["users", "admins-readonly"], str::to_string).await;
    assert_eq!(h.callback(&state, &pending).await, ("/?signin=forbidden".into(), None));

    // An ID token for another sign-in.
    let (state, pending) = idp.start(&h, &["admins"], |_| "someone-elses".into()).await;
    assert_eq!(h.callback(&state, &pending).await, ("/?signin=failed".into(), None));

    // Signed with the client secret instead of the provider's key.
    let (state, pending) = idp
        .start_with(&h, |nonce| {
            use openidconnect::core::{CoreGenderClaim, CoreHmacKey, CoreJweContentEncryptionAlgorithm, CoreJwsSigningAlgorithm};
            use openidconnect::{Audience, IdToken, IdTokenClaims, IssuerUrl, Nonce, StandardClaims, SubjectIdentifier};
            let now = chrono::Utc::now();
            let claims = IdTokenClaims::new(
                IssuerUrl::new(idp.issuer.clone()).unwrap(),
                vec![Audience::new("xolotl".into())],
                now + chrono::Duration::minutes(5),
                now,
                StandardClaims::new(SubjectIdentifier::new("u-1".into())),
                session::Groups { groups: vec!["admins".into()] },
            )
            .set_nonce(Some(Nonce::new(nonce.into())));
            IdToken::<_, CoreGenderClaim, CoreJweContentEncryptionAlgorithm, _>::new(
                claims,
                &CoreHmacKey::new("shh"),
                CoreJwsSigningAlgorithm::HmacSha256,
                None,
                None,
            )
            .unwrap()
            .to_string()
        })
        .await;
    assert_eq!(h.callback(&state, &pending).await, ("/?signin=failed".into(), None));

    // Finished in a browser that didn't start it.
    let (state, _) = idp.start(&h, &["admins"], str::to_string).await;
    assert_eq!(h.callback(&state, "xolotl_oidc=other").await, ("/?signin=expired".into(), None));
    assert_eq!(h.callback(&state, "").await, ("/?signin=expired".into(), None));

    // Two sign-ins in one browser: the second's cookie replaces the first's.
    // The first's callback fails without disturbing the second, which completes.
    let (first, _) = idp.start(&h, &["admins"], str::to_string).await;
    let (second, pending) = idp.start(&h, &["admins"], str::to_string).await;
    assert_eq!(h.callback(&first, &pending).await, ("/?signin=expired".into(), None));
    let (to, session) = h.callback(&second, &pending).await;
    assert_eq!(to, "/");
    assert!(session.is_some());

    // The provider refused.
    let (state, pending) = idp.start(&h, &["admins"], str::to_string).await;
    let resp = h.send("GET", &format!("/admin/session/callback?error=access_denied&state={state}"), &[("cookie", &pending)]).await;
    assert_eq!(resp.headers()["location"], "/?signin=denied");
}

#[tokio::test]
async fn upgrading_keeps_the_keys_of_old_policies_working() {
    let h = harness().await;
    let key = h.key(policy("old")).await;
    // As a version before 0.4.0 stored it.
    let record = json!({
        "name": "old", "providers": ["claude", "llama"], "allow_models": ["qwen3", "claude-*"], "deny_models": ["claude-opus-*"], "scopes": ["proxy"],
    });
    h.state.secrets.put("policies/old", record.as_object().unwrap().clone()).await.unwrap();
    h.state.keys.reload().await.unwrap();

    let (status, models) = h.call("GET", "/v1/models", Some(&key), None).await;
    assert_eq!(status, 200, "{models}");
    let mut names: Vec<&str> = models["data"].as_array().unwrap().iter().map(|m| m["id"].as_str().unwrap()).collect();
    names.sort();
    assert_eq!(names, vec!["claude-haiku-5-5", "qwen3"]);

    let (_, stored) = h.call("GET", "/admin/policies/old", Some(&h.admin), None).await;
    assert_eq!(stored["rules"], json!([{"deny": "claude-opus-*"}, {"allow": "qwen3"}, {"allow": "claude-*"}]));
    assert_eq!(stored["accounts"], json!({"claude": ["*"]}));
    assert_eq!(stored["deny_other_models"], true);
}

#[tokio::test]
async fn a_policy_that_does_not_load_is_visible_to_the_operator() {
    let h = harness().await;
    let key = h.key(policy("broken")).await;
    let record = json!({"name": "broken", "providers": ["*"], "providerz": []});
    h.state.secrets.put("policies/broken", record.as_object().unwrap().clone()).await.unwrap();
    h.state.keys.reload().await.unwrap();

    // The client's answer does not change.
    let (status, body) = h.call("GET", "/v1/models", Some(&key), None).await;
    assert_eq!(status, 401, "{body}");
    assert!(!body.to_string().contains("providerz"), "{body}");

    let (status, s) = h.call("GET", "/admin/status", Some(&h.admin), None).await;
    assert_eq!(status, 200, "{s}");
    assert_eq!(s["unloaded_policies"][0]["name"], "broken");
    assert!(s["unloaded_policies"][0]["error"].as_str().unwrap().contains("providerz"), "{s}");
    let (_, listed) = h.call("GET", "/admin/policies", Some(&h.admin), None).await;
    assert_eq!(listed, json!([]), "the list keeps its shape");
    for path in ["/admin/policies/broken", "/admin/policies/broken/view"] {
        let (status, body) = h.call("GET", path, Some(&h.admin), None).await;
        assert_eq!(status, 404, "{path}");
        assert!(body["error"]["message"].as_str().unwrap().contains("did not load"), "{path}: {body}");
        assert!(body["error"]["message"].as_str().unwrap().contains("providerz"), "{path}: {body}");
    }
    let (_, body) = h.call("GET", "/admin/policies/absent", Some(&h.admin), None).await;
    assert_eq!(body["error"]["message"], "no such policy");

    // Saving a valid version repairs it through the same API.
    let (status, body) = h.call("PUT", "/admin/policies/broken", Some(&h.admin), Some(json!({"name": "broken", "providers": ["*"]}))).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(h.call("GET", "/v1/models", Some(&key), None).await.0, 200);
    let (_, s) = h.call("GET", "/admin/status", Some(&h.admin), None).await;
    assert_eq!(s["unloaded_policies"], json!([]));
}

#[tokio::test]
async fn ui_admin_endpoints() {
    let h = harness().await;
    let (status, s) = h.call("GET", "/admin/status", Some(&h.admin), None).await;
    assert_eq!(status, 200, "{s}");
    assert_eq!(s["database"]["ok"], true);
    assert_eq!(s["subscription"]["strategy"], "round-robin");

    let (_, providers) = h.call("GET", "/admin/providers", Some(&h.admin), None).await;
    assert_eq!(
        providers,
        json!([{
            "name": "llama", "kind": "openai-compatible", "source": "config", "enabled": true,
            "base_url": format!("{}/llama/v1", h.upstream.uri()), "no_auth": false, "headers": [], "secret": "providers/llama", "has_key": true,
            "workload_identity": false,
        }])
    );

    let (_, routes) = h.call("GET", "/admin/catalog/routes", Some(&h.admin), None).await;
    let codex = routes.as_array().unwrap().iter().find(|r| r["model"] == "gpt-6-codex").unwrap();
    assert_eq!(codex["endpoints"], json!(["/v1/responses"]));
    assert_eq!(codex["translated_endpoints"], json!(["/v1/messages", "/v1/chat/completions"]));

    // Preview an unsaved policy: the resolved names, and who wins shared names.
    let draft = json!({"name": "", "providers": ["claude", "opencode-go"], "winners": {"claude-haiku-5-5": "opencode-go"}});
    let (status, view) = h.call("POST", "/admin/policy-preview", Some(&h.admin), Some(draft)).await;
    assert_eq!(status, 200, "{view}");
    let haiku = view["models"].as_array().unwrap().iter().find(|m| m["name"] == "claude-haiku-5-5").unwrap();
    assert_eq!(haiku["targets"], json!(["opencode-go/claude-haiku-5-5"]));
    assert_eq!(view["shared"], json!([{"model": "claude-haiku-5-5", "providers": ["claude", "opencode-go"], "winner": "opencode-go"}]));
    let (status, err) = h.call("POST", "/admin/policy-preview", Some(&h.admin), Some(json!({"name": "x", "providers": ["nope"]}))).await;
    assert_eq!(status, 400);
    assert!(err["error"]["message"].as_str().unwrap().contains("unknown provider"));

    // `preview` is an ordinary policy name.
    let preview = json!({"name": "preview", "providers": ["*"]});
    assert_eq!(h.call("PUT", "/admin/policies/preview", Some(&h.admin), Some(preview)).await.0, 200);
    assert_eq!(h.call("GET", "/admin/policies/preview", Some(&h.admin), None).await.0, 200);
    assert_eq!(h.call("GET", "/admin/policies/preview/view", Some(&h.admin), None).await.0, 200);
    assert_eq!(h.call("DELETE", "/admin/policies/preview", Some(&h.admin), None).await.0, 200);

    // The UI page is public (the API behind it is not), with a strict CSP.
    let resp = router(h.state.clone()).oneshot(Request::builder().uri("/").body(Body::empty()).unwrap()).await.unwrap();
    assert!(resp.headers()["content-type"].to_str().unwrap().starts_with("text/html"));
    assert!(resp.headers()["content-security-policy"].to_str().unwrap().contains("frame-ancestors 'none'"));
    assert_eq!(h.call("GET", "/assets/../../Cargo.toml", None, None).await.0, 404);
    // The icons browsers look for at the root come from the UI build too.
    let resp = router(h.state.clone()).oneshot(Request::builder().uri("/favicon.svg").body(Body::empty()).unwrap()).await.unwrap();
    if resp.status() == 200 {
        assert_eq!(resp.headers()["content-type"], "image/svg+xml");
        assert_eq!(resp.headers()["cache-control"], "public, max-age=86400");
    }
    let resp = router(h.state.clone()).oneshot(Request::builder().uri("/site.webmanifest").body(Body::empty()).unwrap()).await.unwrap();
    if resp.status() == 200 {
        assert_eq!(resp.headers()["content-type"], "application/manifest+json");
    }
}

#[tokio::test]
async fn ui_sign_in_does_not_follow_provider_redirects_or_read_huge_responses() {
    let mut h = harness().await;
    let idp = Idp::mount(&mut h).await;
    let start = |h: &Harness| {
        let h = h.state.clone();
        async move {
            let resp = router(h).oneshot(Request::builder().uri("/admin/session/login").body(Body::empty()).unwrap()).await.unwrap();
            resp.headers()["location"].to_str().unwrap().to_string()
        }
    };
    // A working provider first, so the failures below are the redirect and the size.
    assert!(start(&h).await.starts_with(&format!("{}/authorize", idp.issuer)));

    let elsewhere = MockServer::start().await;
    h.upstream.reset().await;
    Mock::given(method("GET"))
        .and(path("/oidc/.well-known/openid-configuration"))
        .respond_with(ResponseTemplate::new(302).insert_header("location", format!("{}/discovery", elsewhere.uri())))
        .mount(&h.upstream)
        .await;
    Mock::given(method("GET"))
        .and(path("/discovery"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "issuer": idp.issuer, "authorization_endpoint": format!("{}/authorize", idp.issuer),
            "jwks_uri": format!("{}/jwks", idp.issuer), "response_types_supported": ["code"],
            "subject_types_supported": ["public"], "id_token_signing_alg_values_supported": ["RS256"],
        })))
        .mount(&elsewhere)
        .await;
    Mock::given(method("GET"))
        .and(path("/oidc/jwks"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"keys": []})))
        .mount(&h.upstream)
        .await;
    assert_eq!(start(&h).await, "/?signin=unavailable", "a redirect is not followed");

    h.upstream.reset().await;
    let mut huge = serde_json::to_string(&json!({
        "issuer": idp.issuer, "authorization_endpoint": format!("{}/authorize", idp.issuer),
        "jwks_uri": format!("{}/jwks", idp.issuer), "response_types_supported": ["code"],
        "subject_types_supported": ["public"], "id_token_signing_alg_values_supported": ["RS256"],
    }))
    .unwrap();
    huge.push_str(&" ".repeat(2 * 1024 * 1024));
    Mock::given(method("GET"))
        .and(path("/oidc/.well-known/openid-configuration"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(huge, "application/json"))
        .mount(&h.upstream)
        .await;
    Mock::given(method("GET"))
        .and(path("/oidc/jwks"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"keys": []})))
        .mount(&h.upstream)
        .await;
    assert_eq!(start(&h).await, "/?signin=unavailable", "an oversized response is refused");
}

// ------------------------------------------------------------------ MCP

mod mcp_gateway {
    use std::net::SocketAddr;

    use rmcp::model::{
        CallToolRequestParams, CallToolResponse, CallToolResult, ClientCapabilities, ClientConfig, ContentBlock, Implementation,
        ListToolsResult, PaginatedRequestParams, ProtocolVersion, ServerCapabilities, ServerConfig, Tool,
    };
    use rmcp::service::{RequestContext, RoleServer};
    use rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig;
    use rmcp::transport::{StreamableHttpClientTransport, StreamableHttpServerConfig, StreamableHttpService};
    use rmcp::{ClientLifecycleMode, ClientServiceExt, ErrorData, ServerHandler};

    use super::*;
    use crate::config::McpServerConfig;

    /// An upstream MCP server with a few tools; `whoami` echoes the
    /// Authorization header it received.
    #[derive(Clone)]
    struct Upstream;

    fn schema(v: Value) -> Arc<serde_json::Map<String, Value>> {
        Arc::new(v.as_object().unwrap().clone())
    }

    impl ServerHandler for Upstream {
        fn get_info(&self) -> ServerConfig {
            ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
        }

        async fn list_tools(&self, _: Option<PaginatedRequestParams>, _: RequestContext<RoleServer>) -> Result<ListToolsResult, ErrorData> {
            let num = json!({"type": "object", "properties": {"a": {"type": "number"}, "b": {"type": "number"}}, "required": ["a", "b"]});
            Ok(ListToolsResult::with_all_items(vec![
                Tool::new("add", "Add two numbers", schema(num.clone()))
                    .with_raw_output_schema(schema(json!({"type": "object", "properties": {"sum": {"type": "number"}}}))),
                Tool::new("whoami", "Who the server thinks you are", schema(json!({"type": "object"}))),
                Tool::new("delete_everything", "Do not call", schema(json!({"type": "object"}))),
                Tool::new("fail", "Always fails", schema(json!({"type": "object"}))),
            ]))
        }

        async fn call_tool(&self, req: CallToolRequestParams, ctx: RequestContext<RoleServer>) -> Result<CallToolResponse, ErrorData> {
            let args = req.arguments.unwrap_or_default();
            if let Some(ms) = args.get("delay_ms").and_then(Value::as_u64) {
                tokio::time::sleep(std::time::Duration::from_millis(ms)).await;
            }
            let result = match req.name.as_ref() {
                "add" => {
                    let n = |k: &str| args.get(k).and_then(Value::as_f64).unwrap_or(0.0);
                    CallToolResult::structured(json!({"sum": n("a") + n("b")}))
                }
                "whoami" => {
                    let parts = ctx.extensions.get::<axum::http::request::Parts>().unwrap();
                    let auth = parts.headers.get("authorization").map(|v| v.to_str().unwrap().to_string()).unwrap_or_default();
                    CallToolResult::success(vec![ContentBlock::text(auth)])
                }
                "fail" => CallToolResult::error(vec![ContentBlock::text("upstream said no")]),
                _ => CallToolResult::success(vec![ContentBlock::text("deleted")]),
            };
            Ok(CallToolResponse::Complete(result))
        }
    }

    async fn serve(router: axum::Router) -> SocketAddr {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        addr
    }

    async fn upstream() -> SocketAddr {
        let svc: StreamableHttpService<Upstream, rmcp::transport::streamable_http_server::session::local::LocalSessionManager> =
            StreamableHttpService::new(|| Ok(Upstream), Default::default(), StreamableHttpServerConfig::default());
        serve(axum::Router::new().nest_service("/mcp", svc)).await
    }

    struct Gateway {
        h: Harness,
        addr: SocketAddr,
    }

    async fn gateway() -> Gateway {
        let up = upstream().await;
        let h = harness_with(|cfg| {
            for name in ["calc", "calc-two"] {
                cfg.mcp.servers.insert(
                    name.into(),
                    McpServerConfig {
                        url: format!("http://{up}/mcp"),
                        description: format!("Calculator {name}"),
                        headers: BTreeMap::from([("Authorization".into(), "Bearer {token}".into())]),
                        ..Default::default()
                    },
                );
            }
        })
        .await;
        h.state.mcp.set_secret("calc", json!({"token": "one"}).as_object().unwrap().clone()).await.unwrap();
        h.state.mcp.set_secret("calc-two", json!({"token": "two"}).as_object().unwrap().clone()).await.unwrap();
        let addr = serve(router(h.state.clone())).await;
        Gateway { h, addr }
    }

    type Client = rmcp::service::RunningService<rmcp::service::RoleClient, ClientConfig>;

    async fn client(addr: SocketAddr, key: &str, lifecycle: ClientLifecycleMode) -> Client {
        let cfg = StreamableHttpClientTransportConfig::with_uri(format!("http://{addr}/mcp")).auth_header(key);
        let transport = StreamableHttpClientTransport::from_config(cfg);
        ClientConfig::new(ClientCapabilities::default(), Implementation::new("test", "1"))
            .serve_with_lifecycle(transport, lifecycle)
            .await
            .unwrap()
    }

    fn modern() -> ClientLifecycleMode {
        ClientLifecycleMode::Discover { preferred_versions: vec![ProtocolVersion::V_2026_07_28] }
    }

    async fn call(c: &Client, tool: &str, args: Value) -> (bool, String) {
        let mut p = CallToolRequestParams::new(tool.to_string());
        p.arguments = args.as_object().cloned();
        let r = c.call_tool(p).await.unwrap();
        let text = r.content.iter().filter_map(|c| c.as_text().map(|t| t.text.clone())).collect::<Vec<_>>().join("\n");
        (r.is_error == Some(true), text)
    }

    fn mcp_policy(servers: &[&str], deny_tools: &[&str]) -> Policy {
        Policy {
            name: "agents".into(),
            scopes: vec![Scope::Mcp],
            mcp_servers: servers.iter().map(|s| s.to_string()).collect(),
            deny_tools: deny_tools.iter().map(|s| s.to_string()).collect(),
            ..Default::default()
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn search_and_execute_through_the_policy() {
        let g = gateway().await;
        let key = g.h.key(mcp_policy(&["calc", "calc-two"], &["delete_*"])).await;
        let c = client(g.addr, &key, modern()).await;

        let tools = c.list_all_tools().await.unwrap();
        assert_eq!(tools.iter().map(|t| t.name.as_ref()).collect::<Vec<_>>(), vec!["search", "execute"]);
        assert!(tools[1].description.as_deref().unwrap().contains("`calc_two`: Calculator calc-two"));

        let (err, ts) = call(&c, "search", json!({"query": "add"})).await;
        assert!(!err);
        assert!(ts.contains("declare const calc: {") && ts.contains("declare const calc_two: {"), "{ts}");
        assert!(ts.contains("add(args: {") && ts.contains("Promise<{\n    sum?: number;\n  }>"), "{ts}");
        let (_, all) = call(&c, "search", json!({"query": ""})).await;
        assert!(all.contains("whoami") && !all.contains("delete_everything"), "denied tools are hidden: {all}");

        // Two instances of one server, each with its own credentials.
        let code = "const s = await calc.add({a: 2, b: 3}); \
                    return {sum: s.sum, one: await calc.whoami(), two: await calc_two.whoami()};";
        let (err, out) = call(&c, "execute", json!({"code": code})).await;
        assert!(!err, "{out}");
        let out: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(out["result"], json!({"sum": 5, "one": "Bearer one", "two": "Bearer two"}));
        assert_eq!(out["calls"].as_array().unwrap().len(), 3);
        let servers = g.h.state.mcp.servers().await.unwrap();
        assert_eq!(servers[0].status.protocol_version.as_deref(), Some("2026-07-28"));

        // Denied tools and tool errors throw inside the code.
        let (_, out) = call(&c, "execute", json!({"code": "try { await calc.delete_everything() } catch (e) { return e.message }"})).await;
        assert!(out.contains("not a tool available to this key"), "{out}");
        let (err, out) = call(&c, "execute", json!({"code": "await calc.fail()"})).await;
        assert!(err && out.contains("upstream said no"), "{out}");

        // Upstream calls are logged; denied ones never left the gateway.
        let (_, calls) = g.h.call("GET", "/admin/mcp/calls", Some(&g.h.admin), None).await;
        let calls = calls.as_array().unwrap();
        assert_eq!(calls.len(), 4, "{calls:?}");
        assert_eq!(calls[0]["tool"], "fail");
        assert_eq!(calls[0]["status"], "tool_error");
        let (_, usage) = g.h.call("GET", "/admin/mcp/usage?group_by=server", Some(&g.h.admin), None).await;
        assert_eq!(usage[0]["key"], "calc");
        assert_eq!(usage[0]["calls"], 3);
        assert_eq!(usage[0]["errors"], 1);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn legacy_clients_auth_and_admin() {
        let g = gateway().await;
        let key = g.h.key(mcp_policy(&["calc"], &[])).await;

        // A pre-2026-07-28 client (initialize handshake) works too.
        let c = client(g.addr, &key, ClientLifecycleMode::Initialize).await;
        let (err, out) = call(&c, "execute", json!({"code": "return (await calc.add({a: 1, b: 1})).sum"})).await;
        assert!(!err, "{out}");
        assert_eq!(serde_json::from_str::<Value>(&out).unwrap()["result"], json!(2));
        let (_, out) = call(&c, "execute", json!({"code": "return typeof calc_two"})).await;
        assert!(out.contains("\"undefined\""), "servers outside the policy don't exist: {out}");

        // No key, a key without the mcp scope, and browser origins are refused.
        let http = reqwest::Client::new();
        let url = format!("http://{}/mcp", g.addr);
        let r = http.post(&url).json(&json!({})).send().await.unwrap();
        assert_eq!(r.status(), 401);
        assert_eq!(r.headers()["www-authenticate"], "Bearer");
        let proxy_key = g.h.key(Policy { name: "llm".into(), providers: vec!["*".into()], ..Default::default() }).await;
        assert_eq!(http.post(&url).bearer_auth(&proxy_key).json(&json!({})).send().await.unwrap().status(), 403);
        let init = json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {
            "protocolVersion": "2025-11-25", "capabilities": {}, "clientInfo": {"name": "x", "version": "1"}}});
        let r = http
            .post(&url)
            .bearer_auth(&key)
            .header("origin", "https://evil.example")
            .header("accept", "application/json, text/event-stream")
            .json(&init)
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 403);

        // Admin: servers with secret state, tool lists, secrets, policy view.
        let (_, servers) = g.h.call("GET", "/admin/mcp/servers", Some(&g.h.admin), None).await;
        assert_eq!(servers[0]["name"], "calc");
        assert_eq!(servers[0]["namespace"], "calc");
        assert_eq!(servers[1]["namespace"], "calc_two");
        assert_eq!(servers[0]["secret_fields"], json!({"token": true}));
        assert_eq!(servers[0]["tools"], 4);
        let (status, tools) = g.h.call("POST", "/admin/mcp/servers/calc-two/refresh", Some(&g.h.admin), None).await;
        assert_eq!((status, tools["tools"].clone()), (200, json!(4)));
        let (_, tools) = g.h.call("GET", "/admin/mcp/servers/calc/tools", Some(&g.h.admin), None).await;
        assert_eq!(tools[0]["name"], "add");
        let body = json!({"fields": {"token": null}});
        assert_eq!(g.h.call("PUT", "/admin/mcp/servers/calc/secret", Some(&g.h.admin), Some(body)).await.0, 200);
        let (_, servers) = g.h.call("GET", "/admin/mcp/servers", Some(&g.h.admin), None).await;
        assert_eq!(servers[0]["secret_fields"], json!({"token": false}));
        let (_, out) = call(&c, "execute", json!({"code": "await calc.whoami()"})).await;
        assert!(out.contains("secret field \\\"token\\\" is not set"), "{out}");

        let draft = json!({"name": "x", "scopes": ["mcp"], "mcp_servers": ["calc"], "deny_tools": ["fail", "delete_*"]});
        let (status, view) = g.h.call("POST", "/admin/policy-preview", Some(&g.h.admin), Some(draft)).await;
        assert_eq!(status, 200, "{view}");
        assert_eq!(view["mcp_servers"], json!(["calc"]));
        assert_eq!(view["tools"], json!(["calc/add", "calc/whoami"]));
        let bad = json!({"name": "x", "scopes": ["mcp"], "mcp_servers": ["nope"]});
        assert_eq!(g.h.call("POST", "/admin/policy-preview", Some(&g.h.admin), Some(bad)).await.0, 400);
    }

    #[tokio::test]
    async fn gateway_lists_tools_as_one_page_for_modern_and_legacy_clients() {
        let h = harness().await;
        let key = h.key(mcp_policy(&["*"], &[])).await;
        let auth = format!("Bearer {key}");
        let meta = json!({
            "io.modelcontextprotocol/protocolVersion": "2026-07-28",
            "io.modelcontextprotocol/clientCapabilities": {}
        });

        for (version, params) in [
            ("2025-11-25", None),
            ("2025-11-25", Some(Value::Null)),
            ("2025-11-25", Some(json!({}))),
            ("2025-11-25", Some(json!({"cursor": "previous-page"}))),
            ("2026-07-28", Some(json!({"_meta": meta}))),
        ] {
            let mut request = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"});
            if let Some(params) = params {
                request["params"] = params;
            }
            let (status, body) = h
                .call_with(
                    "POST",
                    "/mcp",
                    &[
                        ("host", "localhost"),
                        ("authorization", &auth),
                        ("accept", "application/json, text/event-stream"),
                        ("mcp-protocol-version", version),
                        ("mcp-method", "tools/list"),
                    ],
                    Some(request.clone()),
                )
                .await;
            assert_eq!(status, 200, "{version} {request}: {body}");
            let result = &body["result"];
            let names = result["tools"].as_array().unwrap_or_else(|| panic!("{version} {request}: {body}"));
            assert_eq!(names.iter().map(|tool| tool["name"].as_str().unwrap()).collect::<Vec<_>>(), ["search", "execute"]);
            assert!(result.get("nextCursor").is_none(), "{version} {request}: {body}");
        }
    }

    #[tokio::test]
    async fn gateway_refuses_unadvertised_methods_and_malformed_json() {
        let h = harness().await;
        let key = h.key(mcp_policy(&["*"], &[])).await;
        let post = |version: &str, method: &str, body: String| {
            router(h.state.clone()).oneshot(
                Request::post("/mcp")
                    .header("host", "localhost")
                    .header("authorization", format!("Bearer {key}"))
                    .header("content-type", "application/json")
                    .header("accept", "application/json, text/event-stream")
                    .header("mcp-protocol-version", version)
                    .header("mcp-method", method)
                    .body(Body::from(body))
                    .unwrap(),
            )
        };

        for (version, status) in [("2026-07-28", 404), ("2025-11-25", 200)] {
            for method in ["resources/list", "resources/templates/list", "prompts/list"] {
                let mut body = json!({"jsonrpc": "2.0", "id": 1, "method": method});
                if version == "2026-07-28" {
                    body["params"] = json!({"_meta": {
                        "io.modelcontextprotocol/protocolVersion": version,
                        "io.modelcontextprotocol/clientCapabilities": {}
                    }});
                }
                let r = post(version, method, body.to_string()).await.unwrap();
                let actual_status = r.status();
                let body = axum::body::to_bytes(r.into_body(), 4096).await.unwrap();
                assert_eq!(actual_status, status, "{version} {method}: {}", String::from_utf8_lossy(&body));
                let body: Value = serde_json::from_slice(&body).unwrap();
                assert_eq!(body["error"]["code"], -32601, "{version} {method}: {body}");
            }
        }

        let r = post("2026-07-28", "tools/list", "{".into()).await.unwrap();
        assert_eq!(r.status(), 400);
        let body = axum::body::to_bytes(r.into_body(), 4096).await.unwrap();
        assert_eq!(serde_json::from_slice::<Value>(&body).unwrap()["error"]["code"], -32700);
    }

    #[tokio::test]
    async fn upstream_falls_back_to_initialize_and_renews_an_expired_session() {
        use axum::http::{HeaderValue, Method, StatusCode};
        use axum::response::IntoResponse;
        use parking_lot::Mutex;

        let sessions = Arc::new(Mutex::new(Vec::<HeaderValue>::new()));
        let expired = Arc::new(Mutex::new(None::<HeaderValue>));
        let legacy_only = {
            let sessions = sessions.clone();
            let expired = expired.clone();
            move |req: axum::extract::Request, next: axum::middleware::Next| {
                let sessions = sessions.clone();
                let expired = expired.clone();
                async move {
                    if req.headers().get("mcp-method").is_some_and(|m| m == "server/discover") {
                        return StatusCode::NOT_FOUND.into_response();
                    }
                    if req.method() == Method::POST
                        && let Some(session) = req.headers().get("mcp-session-id")
                    {
                        sessions.lock().push(session.clone());
                        if expired.lock().as_ref() == Some(session) {
                            return StatusCode::NOT_FOUND.into_response();
                        }
                    }
                    next.run(req).await
                }
            }
        };
        let service: StreamableHttpService<Upstream, rmcp::transport::streamable_http_server::session::local::LocalSessionManager> =
            StreamableHttpService::new(|| Ok(Upstream), Default::default(), StreamableHttpServerConfig::default());
        let upstream = serve(axum::Router::new().nest_service("/mcp", service).layer(axum::middleware::from_fn(legacy_only))).await;
        let h = harness_with(|cfg| {
            cfg.mcp.servers.insert("legacy".into(), McpServerConfig { url: format!("http://{upstream}/mcp"), ..Default::default() });
        })
        .await;

        assert_eq!(h.state.mcp.refresh("legacy").await.unwrap(), 4);
        let first = sessions.lock().last().expect("initialize established a session").clone();
        *expired.lock() = Some(first.clone());
        assert_eq!(h.state.mcp.refresh("legacy").await.unwrap(), 4);
        assert_ne!(sessions.lock().last().unwrap(), &first, "refresh established a new session");
        let status = h.state.mcp.servers().await.unwrap();
        assert_eq!(status[0].status.protocol_version.as_deref(), Some("2025-11-25"));
    }

    #[tokio::test]
    async fn upstream_rejects_json_like_media_types() {
        let upstream = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/mcp"))
            .respond_with(ResponseTemplate::new(200).set_body_raw("{}", "application/json-patch+json"))
            .mount(&upstream)
            .await;
        let h = harness_with(|cfg| {
            cfg.mcp.servers.insert("wrong-type".into(), McpServerConfig { url: format!("{}/mcp", upstream.uri()), ..Default::default() });
        })
        .await;

        let error = h.state.mcp.refresh("wrong-type").await.unwrap_err().to_string();
        assert!(error.to_lowercase().contains("content type") && error.contains("application/json-patch+json"), "{error}");
    }

    #[tokio::test]
    async fn upstream_auth_challenge_stays_out_of_client_and_admin_errors() {
        use std::sync::atomic::{AtomicBool, Ordering};

        let reject = Arc::new(AtomicBool::new(true));
        let guard = {
            let reject = reject.clone();
            move |request: axum::extract::Request, next: axum::middleware::Next| {
                let reject = reject.clone();
                async move {
                    use axum::response::IntoResponse;
                    if reject.load(Ordering::SeqCst) && request.method() == axum::http::Method::POST {
                        let challenge = "Bearer realm=\"private challenge detail Insufficient scope\"";
                        return (axum::http::StatusCode::UNAUTHORIZED, [("www-authenticate", challenge)]).into_response();
                    }
                    next.run(request).await
                }
            }
        };
        let service: StreamableHttpService<Upstream, rmcp::transport::streamable_http_server::session::local::LocalSessionManager> =
            StreamableHttpService::new(|| Ok(Upstream), Default::default(), StreamableHttpServerConfig::default());
        let upstream = serve(axum::Router::new().nest_service("/mcp", service).layer(axum::middleware::from_fn(guard))).await;
        let h = harness_with(|cfg| {
            cfg.mcp.servers.insert("restricted".into(), McpServerConfig { url: format!("http://{upstream}/mcp"), ..Default::default() });
        })
        .await;

        let principal = crate::keys::Principal { client_id: None, issued_at: None, policy: Arc::new(mcp_policy(&["restricted"], &[])) };
        let whoami = || h.state.mcp.call(&principal, "restricted", "whoami", Default::default());
        let error = whoami().await.unwrap_err();
        assert!(error.contains("set auth = \"oauth\""), "{error}");
        assert!(!error.contains("private challenge detail"), "{error}");

        reject.store(false, Ordering::SeqCst);
        whoami().await.unwrap();
        reject.store(true, Ordering::SeqCst);
        let error = whoami().await.unwrap_err();
        assert!(error.contains("the server rejected the token"), "{error}");
        assert!(!error.contains("private challenge detail"), "{error}");

        let (_, servers) = h.call("GET", "/admin/mcp/servers", Some(&h.admin), None).await;
        let error = servers[0]["last_error"].as_str().unwrap();
        assert!(error.contains("the server rejected the token"), "{error}");
        assert!(!error.contains("private challenge detail"), "{error}");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_call_cut_off_by_the_deadline_is_still_logged() {
        let up = upstream().await;
        let h = harness_with(|cfg| {
            cfg.mcp.execute_timeout_secs = 1;
            cfg.mcp.servers.insert("calc".into(), McpServerConfig { url: format!("http://{up}/mcp"), ..Default::default() });
        })
        .await;
        let addr = serve(router(h.state.clone())).await;
        let key = h.key(mcp_policy(&["calc"], &[])).await;
        let c = client(addr, &key, modern()).await;
        // The upstream accepts the call and takes 3 s; the execution ends after 1 s.
        let (err, out) = call(&c, "execute", json!({"code": "return await calc.whoami({delay_ms: 3000})"})).await;
        assert!(err && out.contains("timed out"), "{out}");
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        let calls = h.state.db.recent_mcp_calls(10).await.unwrap();
        assert_eq!(calls.len(), 1, "{calls:?}");
        assert_eq!((calls[0].tool.as_str(), calls[0].status.as_str()), ("whoami", "cancelled"));
        assert!(calls[0].error.as_deref().unwrap().contains("outcome is unknown"));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_call_cancelled_while_its_row_waits_is_still_logged() {
        let up = upstream().await;
        let h = harness_with(|cfg| {
            cfg.mcp.servers.insert("calc".into(), McpServerConfig { url: format!("http://{up}/mcp"), ..Default::default() });
        })
        .await;
        h.state.mcp.refresh("calc").await.unwrap();
        // The database is busy: the row write waits after the upstream answered.
        let held = h.state.db.hold().await;
        let hub = h.state.mcp.clone();
        let p = crate::keys::Principal { client_id: None, issued_at: None, policy: Arc::new(mcp_policy(&["calc"], &[])) };
        let call = tokio::spawn(async move { hub.call(&p, "calc", "whoami", Default::default()).await });
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        call.abort();
        let _ = call.await;
        drop(held);
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        let calls = h.state.db.recent_mcp_calls(10).await.unwrap();
        assert_eq!(calls.len(), 1, "{calls:?}");
        assert_eq!((calls[0].tool.as_str(), calls[0].status.as_str()), ("whoami", "ok"));
    }

    /// An upstream whose tools are named like JavaScript hooks.
    #[derive(Clone)]
    struct Hooks;

    impl ServerHandler for Hooks {
        fn get_info(&self) -> ServerConfig {
            ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
        }

        async fn list_tools(&self, _: Option<PaginatedRequestParams>, _: RequestContext<RoleServer>) -> Result<ListToolsResult, ErrorData> {
            Ok(ListToolsResult::with_all_items(
                ["then", "toJSON"].map(|n| Tool::new(n, format!("The {n} tool"), schema(json!({"type": "object"})))).to_vec(),
            ))
        }

        async fn call_tool(&self, req: CallToolRequestParams, _: RequestContext<RoleServer>) -> Result<CallToolResponse, ErrorData> {
            Ok(CallToolResponse::Complete(CallToolResult::success(vec![ContentBlock::text(format!("called {}", req.name))])))
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn tools_named_then_and_tojson_can_be_called() {
        let svc: StreamableHttpService<Hooks, rmcp::transport::streamable_http_server::session::local::LocalSessionManager> =
            StreamableHttpService::new(|| Ok(Hooks), Default::default(), StreamableHttpServerConfig::default());
        let up = serve(axum::Router::new().nest_service("/mcp", svc)).await;
        let h = harness_with(|cfg| {
            cfg.mcp.servers.insert("hooks".into(), McpServerConfig { url: format!("http://{up}/mcp"), ..Default::default() });
        })
        .await;
        let addr = serve(router(h.state.clone())).await;
        let key = h.key(mcp_policy(&["hooks"], &[])).await;
        let c = client(addr, &key, modern()).await;

        let (_, ts) = call(&c, "search", json!({"query": ""})).await;
        assert!(ts.contains(r#"codemode.call("hooks", "then", args)"#) && ts.contains(r#"codemode.call("hooks", "toJSON", args)"#), "{ts}");
        let code = "return [await codemode.call('hooks', 'then', {}), await codemode.call('hooks', 'toJSON', {}), typeof hooks.then]";
        let (err, out) = call(&c, "execute", json!({"code": code})).await;
        assert!(!err, "{out}");
        assert_eq!(serde_json::from_str::<Value>(&out).unwrap()["result"], json!(["called then", "called toJSON", "undefined"]));
        let calls = h.state.db.recent_mcp_calls(10).await.unwrap();
        assert_eq!(calls.len(), 2, "both went through the gateway's call path");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn servers_added_at_runtime() {
        let g = gateway().await;
        let h = &g.h;
        let url = h.state.cfg.mcp.servers["calc"].url.clone();
        let live = json!({"name": "live", "url": url, "description": "Added from the UI", "headers": {"Authorization": "Bearer {token}"}});

        // A policy can't name a server before it exists.
        let p = json!({"name": "agents", "scopes": ["mcp"], "mcp_servers": ["live"]});
        assert_eq!(h.call("PUT", "/admin/policies/agents", Some(&h.admin), Some(p.clone())).await.0, 400);

        assert_eq!(h.call("POST", "/admin/mcp/servers", Some(&h.admin), Some(live.clone())).await.0, 200);
        let (_, servers) = h.call("GET", "/admin/mcp/servers", Some(&h.admin), None).await;
        let find = |servers: &Value, n: &str| servers.as_array().unwrap().iter().find(|s| s["name"] == n).cloned();
        let s = find(&servers, "live").unwrap();
        assert_eq!((s["source"].clone(), s["definition"]["description"].clone()), (json!("vault"), json!("Added from the UI")));
        assert_eq!(s["secret_fields"], json!({"token": false}));
        let calc = find(&servers, "calc").unwrap();
        assert_eq!(calc["source"], "config");
        assert!(calc.get("definition").is_none());

        // Refused: duplicates, config-file names, names that collide in code, bad definitions.
        for (body, status) in [
            (live.clone(), 409),
            (json!({"name": "calc", "url": url}), 409),
            (json!({"name": "calc_two", "url": url}), 409),
            (json!({"name": "bad", "url": "ftp://x"}), 400),
            (json!({"name": "Bad", "url": url}), 400),
            (json!({"name": "bad", "url": url, "colour": "red"}), 400),
            (json!({"name": "bad", "url": url, "oauth": {"client_id": "x"}}), 400),
            (json!({"name": "bad", "url": url, "oauth": {"registration": "dynamic"}}), 400),
        ] {
            let (got, err) = h.call("POST", "/admin/mcp/servers", Some(&h.admin), Some(body.clone())).await;
            assert_eq!(got, status, "{body}: {err}");
        }

        // It works like any other server.
        h.state.mcp.set_secret("live", json!({"token": "tok"}).as_object().unwrap().clone()).await.unwrap();
        let key = h.key(serde_json::from_value(p).unwrap()).await;
        let c = client(g.addr, &key, modern()).await;
        let (err, out) = call(&c, "execute", json!({"code": "return await live.whoami()"})).await;
        assert!(!err && out.contains("Bearer tok"), "{out}");

        // Changes apply at once; the config file's servers are read-only.
        let changed = json!({"url": url, "description": "Renamed", "headers": {"Authorization": "Bearer {token}"}});
        assert_eq!(h.call("PUT", "/admin/mcp/servers/live", Some(&h.admin), Some(changed)).await.0, 200);
        let (_, servers) = h.call("GET", "/admin/mcp/servers", Some(&h.admin), None).await;
        assert_eq!(find(&servers, "live").unwrap()["description"], "Renamed");
        assert_eq!(h.call("PUT", "/admin/mcp/servers/calc", Some(&h.admin), Some(json!({"url": url}))).await.0, 409);
        assert_eq!(h.call("PUT", "/admin/mcp/servers/nope", Some(&h.admin), Some(json!({"url": url}))).await.0, 404);
        let renamed = json!({"name": "other", "url": url});
        assert_eq!(h.call("PUT", "/admin/mcp/servers/live", Some(&h.admin), Some(renamed)).await.0, 400);

        // Deleting is refused while a policy lists the server.
        let (status, err) = h.call("DELETE", "/admin/mcp/servers/live", Some(&h.admin), None).await;
        assert_eq!(status, 409);
        assert!(err["error"]["message"].as_str().unwrap().contains("used by policy agents"), "{err}");
        assert_eq!(h.call("DELETE", "/admin/mcp/servers/calc", Some(&h.admin), None).await.0, 409);
        let p = json!({"name": "agents", "scopes": ["mcp"], "mcp_servers": ["calc"]});
        assert_eq!(h.call("PUT", "/admin/policies/agents", Some(&h.admin), Some(p)).await.0, 200);
        assert_eq!(h.call("DELETE", "/admin/mcp/servers/live", Some(&h.admin), None).await.0, 200);
        assert!(!h.state.mcp.has_server("live"));
        assert!(h.state.secrets.get("mcp/live").await.unwrap().is_none(), "its secrets go too");
        assert_eq!(h.call("DELETE", "/admin/mcp/servers/live", Some(&h.admin), None).await.0, 404);

        // Servers written by another instance appear on reload; invalid ones are skipped.
        let ext = json!({"url": url}).as_object().unwrap().clone();
        h.state.secrets.put("mcp-servers/ext", ext).await.unwrap();
        h.state.secrets.put("mcp-servers/broken", json!({"url": "nope"}).as_object().unwrap().clone()).await.unwrap();
        assert_eq!(h.state.mcp.reload().await.unwrap(), 1);
        assert!(h.state.mcp.has_server("ext") && !h.state.mcp.has_server("broken"));
    }

    mod oauth {
        use std::collections::{HashMap, HashSet};
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

        use axum::extract::{Form, State as AxState};
        use base64::Engine;
        use parking_lot::Mutex;
        use sha2::Digest;

        use super::*;
        use crate::config::{McpAuth, McpOAuthRegistration, McpServerOAuthConfig};
        use crate::keys::Principal;
        use crate::mcp::oauth::{DEFAULT_REDIRECT_URI, RegistrationKind};

        /// A mock authorization server and an OAuth-protected MCP server on one origin.
        #[derive(Default)]
        struct Auth {
            base: String,
            cimd: AtomicBool,
            registrations: AtomicUsize,
            token_calls: AtomicUsize,
            refreshes: AtomicUsize,
            n: AtomicUsize,
            codes: Mutex<HashMap<String, String>>,
            access: Mutex<HashSet<String>>,
            refresh: Mutex<Option<String>>,
            last_token_request: Mutex<HashMap<String, String>>,
            last_token_auth: Mutex<Option<String>>,
        }

        impl Auth {
            fn issue(&self) -> Value {
                let n = self.n.fetch_add(1, Ordering::SeqCst) + 1;
                let (at, rt) = (format!("at-{n}"), format!("rt-{n}"));
                self.access.lock().insert(at.clone());
                *self.refresh.lock() = Some(rt.clone());
                json!({"access_token": at, "refresh_token": rt, "token_type": "Bearer", "expires_in": 3600, "scope": "tools"})
            }

            /// What the browser does: approve, and follow the redirect with a code.
            fn authorize(&self, auth_url: &str, iss: Option<&str>) -> String {
                let u = url::Url::parse(auth_url).unwrap();
                let q: HashMap<String, String> = u.query_pairs().map(|(k, v)| (k.into(), v.into())).collect();
                assert_eq!(q["code_challenge_method"], "S256");
                assert_eq!(q["resource"], format!("{}/mcp", self.base), "RFC 8707 resource");
                let code = format!("code-{}", self.codes.lock().len() + 1);
                self.codes.lock().insert(code.clone(), q["code_challenge"].clone());
                let mut redirect = url::Url::parse(&q["redirect_uri"]).unwrap();
                redirect.query_pairs_mut().append_pair("code", &code).append_pair("state", &q["state"]);
                if let Some(iss) = iss {
                    redirect.query_pairs_mut().append_pair("iss", iss);
                }
                redirect.to_string()
            }
        }

        async fn token(
            AxState(a): AxState<Arc<Auth>>,
            headers: axum::http::HeaderMap,
            Form(f): Form<HashMap<String, String>>,
        ) -> axum::response::Response {
            use axum::response::IntoResponse;
            a.token_calls.fetch_add(1, Ordering::SeqCst);
            *a.last_token_request.lock() = f.clone();
            *a.last_token_auth.lock() = headers.get("authorization").map(|v| v.to_str().unwrap().to_string());
            let invalid = || (axum::http::StatusCode::BAD_REQUEST, Json(json!({"error": "invalid_grant"}))).into_response();
            assert_eq!(f.get("resource").map(String::as_str), Some(format!("{}/mcp", a.base).as_str()), "resource on token requests");
            match f["grant_type"].as_str() {
                "authorization_code" => {
                    let Some(challenge) = a.codes.lock().remove(&f["code"]) else { return invalid() };
                    let digest = sha2::Sha256::digest(f["code_verifier"].as_bytes());
                    assert_eq!(base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(digest), challenge, "PKCE");
                    Json(a.issue()).into_response()
                }
                "refresh_token" => {
                    if a.refresh.lock().as_deref() != Some(f["refresh_token"].as_str()) {
                        return invalid();
                    }
                    a.refreshes.fetch_add(1, Ordering::SeqCst);
                    Json(a.issue()).into_response()
                }
                _ => invalid(),
            }
        }

        async fn auth_server() -> Arc<Auth> {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let base = format!("http://{}", listener.local_addr().unwrap());
            let a = Arc::new(Auth { base: base.clone(), ..Default::default() });
            let prm = json!({"resource": format!("{base}/mcp"), "authorization_servers": [base], "scopes_supported": ["tools"]});
            let a2 = a.clone();
            let metadata = move || {
                json!({
                    "issuer": a2.base,
                    "authorization_endpoint": format!("{}/authorize", a2.base),
                    "token_endpoint": format!("{}/token", a2.base),
                    "registration_endpoint": format!("{}/register", a2.base),
                    "response_types_supported": ["code"],
                    "grant_types_supported": ["authorization_code", "refresh_token"],
                    "code_challenge_methods_supported": ["S256"],
                    "authorization_response_iss_parameter_supported": true,
                    "client_id_metadata_document_supported": a2.cimd.load(Ordering::SeqCst),
                })
            };
            let svc: StreamableHttpService<Upstream, rmcp::transport::streamable_http_server::session::local::LocalSessionManager> =
                StreamableHttpService::new(|| Ok(Upstream), Default::default(), StreamableHttpServerConfig::default());
            let guard = {
                let a = a.clone();
                move |req: axum::extract::Request, next: axum::middleware::Next| {
                    let a = a.clone();
                    async move {
                        use axum::response::IntoResponse;
                        let token =
                            req.headers().get("authorization").and_then(|v| v.to_str().ok()).and_then(|v| v.strip_prefix("Bearer "));
                        if token.is_some_and(|t| a.access.lock().contains(t)) {
                            return next.run(req).await;
                        }
                        let challenge =
                            format!("Bearer resource_metadata=\"{}/.well-known/oauth-protected-resource/mcp\", scope=\"tools\"", a.base);
                        (axum::http::StatusCode::UNAUTHORIZED, [("www-authenticate", challenge)]).into_response()
                    }
                }
            };
            let mcp = axum::Router::new().nest_service("/mcp", svc).layer(axum::middleware::from_fn(guard));
            let a3 = a.clone();
            let router = axum::Router::new()
                .route("/.well-known/oauth-protected-resource/mcp", axum::routing::get(move || std::future::ready(Json(prm.clone()))))
                .route("/.well-known/oauth-authorization-server", axum::routing::get(move || std::future::ready(Json(metadata()))))
                .route(
                    "/register",
                    axum::routing::post(move |Json(req): Json<Value>| {
                        a3.registrations.fetch_add(1, Ordering::SeqCst);
                        std::future::ready(Json(json!({"client_id": "dyn-client", "redirect_uris": req["redirect_uris"]})))
                    }),
                )
                .route("/token", axum::routing::post(token))
                .with_state(a.clone())
                .merge(mcp);
            tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
            a
        }

        async fn oauth_harness(a: &Auth, tweak: impl FnOnce(&mut Config)) -> Harness {
            let url = format!("{}/mcp", a.base);
            harness_with(move |cfg| {
                cfg.mcp.servers.insert("cloud".into(), McpServerConfig { url, auth: McpAuth::Oauth, ..Default::default() });
                tweak(cfg);
            })
            .await
        }

        fn principal() -> Principal {
            Principal { client_id: Some("agents/client".into()), issued_at: None, policy: Arc::new(mcp_policy(&["cloud"], &[])) }
        }

        async fn whoami(hub: &McpHub) -> Result<String, String> {
            hub.call(&principal(), "cloud", "whoami", Default::default()).await.map(|r| crate::mcp::text_of(&r))
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn login_refresh_and_relogin() {
            let a = auth_server().await;
            let h = oauth_harness(&a, |_| {}).await;
            let hub = &h.state.mcp;
            let e = whoami(hub).await.unwrap_err();
            assert!(e.contains("sign-in needed (not signed in)"), "{e}");

            // Dynamic registration; an `iss` mismatch is rejected before the code is spent.
            let start = hub.login_start("cloud").await.unwrap();
            assert_eq!(
                (start.registration, start.callback, start.redirect_uri.as_str()),
                (RegistrationKind::Dynamic, false, DEFAULT_REDIRECT_URI)
            );
            let e = hub.login_complete(&start.flow_id, &a.authorize(&start.url, Some("http://evil.example"))).await.unwrap_err();
            assert!(format!("{e:#}").to_lowercase().contains("issuer"), "{e:#}");
            assert_eq!(a.token_calls.load(Ordering::SeqCst), 0);
            assert!(hub.login_complete(&start.flow_id, "http://127.0.0.1:33418/callback?code=x&state=y").await.is_err());

            // The registration is reused; the token is sent upstream.
            let start = hub.login_start("cloud").await.unwrap();
            assert_eq!(a.registrations.load(Ordering::SeqCst), 1);
            assert_eq!(hub.login_complete(&start.flow_id, &a.authorize(&start.url, Some(&a.base))).await.unwrap(), "cloud");
            assert_eq!(whoami(hub).await.unwrap(), "Bearer at-1");
            let (_, servers) = h.call("GET", "/admin/mcp/servers", Some(&h.admin), None).await;
            let o = &servers[0]["oauth"];
            assert_eq!(
                (o["signed_in"].clone(), o["refreshable"].clone(), o["registration"].clone()),
                (json!(true), json!(true), json!("dynamic"))
            );
            assert_eq!(servers[0]["tools"], 4, "tools were listed after the login");
            let rec = h.state.secrets.get("mcp/cloud/oauth").await.unwrap().unwrap();
            assert_eq!(rec["registration"]["client_id"], "dyn-client");

            // A token the server stops accepting is refreshed and the request retried.
            a.access.lock().clear();
            assert_eq!(whoami(hub).await.unwrap(), "Bearer at-2");

            // The login survives a restart (it lives in the vault).
            let hub2 = McpHub::new(&h.state.cfg, h.state.secrets.clone(), h.state.db.clone());
            assert_eq!(whoami(&hub2).await.unwrap(), "Bearer at-2");

            // A rejected refresh token means a new login.
            a.access.lock().clear();
            *a.refresh.lock() = None;
            let e = whoami(hub).await.unwrap_err();
            assert!(e.contains("sign-in needed (the refresh token was rejected)"), "{e}");
            let e = whoami(hub).await.unwrap_err();
            assert!(e.contains("sign-in needed"), "fails fast until a new login: {e}");

            // Sign in again through xolotl's callback, then sign out.
            let start = hub.login_start("cloud").await.unwrap();
            let redirect = url::Url::parse(&a.authorize(&start.url, Some(&a.base))).unwrap();
            let (status, page) = h.call("GET", &format!("/admin/mcp/oauth/callback?{}", redirect.query().unwrap()), None, None).await;
            assert_eq!(status, 200, "{page}");
            assert!(page.as_str().unwrap().contains("signed in to cloud"));
            assert!(whoami(hub).await.unwrap().starts_with("Bearer at-"));
            let (status, _) = h.call("GET", &format!("/admin/mcp/oauth/callback?{}", redirect.query().unwrap()), None, None).await;
            assert_eq!(status, 400, "a login completes once");
            assert_eq!(h.call("DELETE", "/admin/mcp/servers/cloud/oauth", Some(&h.admin), None).await.0, 200);
            assert!(whoami(hub).await.unwrap_err().contains("sign-in needed (signed out)"));
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn a_saved_login_without_a_token_issuer_requires_one_new_sign_in() {
            let a = auth_server().await;
            let h = oauth_harness(&a, |_| {}).await;
            login(&h.state.mcp, &a).await;

            // Recreate the credential format written before rmcp recorded token issuers.
            let path = "mcp/cloud/oauth";
            let mut record = h.state.secrets.get(path).await.unwrap().unwrap();
            assert_eq!(record["registration"]["issuer"], a.base);
            let credentials = record.get_mut("credentials").unwrap().as_object_mut().unwrap();
            assert_eq!(credentials.remove("issuer").unwrap(), a.base);
            h.state.secrets.put(path, record).await.unwrap();

            let hub = McpHub::new(&h.state.cfg, h.state.secrets.clone(), h.state.db.clone());
            let error = whoami(&hub).await.unwrap_err();
            assert!(error.contains("the issuer of the saved OAuth tokens could not be verified"), "{error}");
            assert!(error.contains("xolotl mcp login cloud"), "{error}");
            assert_eq!(a.token_calls.load(Ordering::SeqCst), 1, "the old refresh token was never sent");
            let record = h.state.secrets.get(path).await.unwrap().unwrap();
            assert!(!record.contains_key("credentials"));
            assert_eq!(record["registration"]["client_id"], "dyn-client");

            login(&hub, &a).await;
            assert_eq!(a.registrations.load(Ordering::SeqCst), 1, "the client registration was reused");
            let restarted = McpHub::new(&h.state.cfg, h.state.secrets.clone(), h.state.db.clone());
            assert_eq!(whoami(&restarted).await.unwrap(), "Bearer at-2");
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn refused_callback_reports_failure_to_polling_page() {
            let a = auth_server().await;
            let h = oauth_harness(&a, |_| {}).await;
            let start = h.state.mcp.login_start("cloud").await.unwrap();
            let auth = url::Url::parse(&start.url).unwrap();
            let state = auth.query_pairs().find(|(key, _)| key == "state").unwrap().1.into_owned();
            // An unknown state must not end another login.
            let path = "/admin/mcp/oauth/callback?state=unknown&error=access_denied";
            assert_eq!(h.call("GET", path, None, None).await.0, 400);
            let status_path = format!("/admin/mcp/oauth/flows/{}", start.flow_id);
            assert_eq!(h.call("GET", &status_path, Some(&h.admin), None).await.1["status"], "pending");
            let path = format!("/admin/mcp/oauth/callback?state={state}&error=access_denied&error_description=%3Cdenied%3E");
            let (status, page) = h.call("GET", &path, None, None).await;
            assert_eq!(status, 400);
            assert!(page.as_str().unwrap().contains("&lt;denied&gt;"), "callback text is escaped");
            let (status, body) = h.call("GET", &status_path, Some(&h.admin), None).await;
            assert_eq!(status, 200);
            assert_eq!(body["status"], "failed");
            assert_eq!(body["error"], "access_denied: <denied>");
            let redirect = a.authorize(&start.url, Some(&a.base));
            assert!(h.state.mcp.login_complete(&start.flow_id, &redirect).await.is_err(), "refused flow cannot be reused");
        }

        async fn login(hub: &McpHub, a: &Auth) {
            login_to(hub, a, "cloud").await;
        }

        async fn login_to(hub: &McpHub, a: &Auth, server: &str) {
            let start = hub.login_start(server).await.unwrap();
            hub.login_complete(&start.flow_id, &a.authorize(&start.url, Some(&a.base))).await.unwrap();
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn stale_logins_and_other_instances() {
            let a = auth_server().await;
            let h = oauth_harness(&a, |_| {}).await;
            let hub = &h.state.mcp;

            // A login started before a sign-out can't sign the server back in.
            let start = hub.login_start("cloud").await.unwrap();
            let redirect = a.authorize(&start.url, Some(&a.base));
            hub.logout("cloud").await.unwrap();
            assert!(hub.login_complete(&start.flow_id, &redirect).await.is_err());
            assert!(whoami(hub).await.unwrap_err().contains("sign-in needed (signed out)"));

            // Two instances sharing the vault: a sign-out on one reaches the other.
            login(hub, &a).await;
            let other = McpHub::new(&h.state.cfg, h.state.secrets.clone(), h.state.db.clone());
            other.reload().await.unwrap();
            assert!(whoami(&other).await.is_ok());
            hub.logout("cloud").await.unwrap();
            other.reload().await.unwrap();
            assert!(whoami(&other).await.unwrap_err().contains("sign-in needed"), "the sign-out wins");
            assert!(h.state.secrets.get("mcp/cloud/oauth").await.unwrap().unwrap().get("credentials").is_none());

            // The losing side of a refresh uses the winner's tokens.
            login(hub, &a).await;
            other.reload().await.unwrap();
            assert!(whoami(&other).await.is_ok());
            a.access.lock().clear();
            assert!(whoami(hub).await.is_ok(), "refreshed (single-use refresh token spent)");
            let t = whoami(&other).await;
            assert!(t.as_ref().is_ok_and(|t| t.starts_with("Bearer at-")), "{t:?}");
            let status = other.servers().await.unwrap();
            assert_eq!(status[0].status.oauth.as_ref().unwrap().needs_login, None);
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn a_removed_servers_login_stays_removed() {
            let a = auth_server().await;
            let h = oauth_harness(&a, |_| {}).await;
            let hub = &h.state.mcp;
            let def = || serde_json::from_value::<McpServerConfig>(json!({"url": format!("{}/mcp", a.base), "auth": "oauth"})).unwrap();
            hub.put_server("live", def(), true).await.unwrap();
            let start = hub.login_start("live").await.unwrap();
            let redirect = a.authorize(&start.url, Some(&a.base));
            hub.delete_server("live", &[]).await.unwrap();
            hub.put_server("live", def(), true).await.unwrap();
            let e = hub.login_complete(&start.flow_id, &redirect).await.unwrap_err();
            assert!(format!("{e:#}").contains("no such login"), "{e:#}");
            assert!(h.state.secrets.get("mcp/live/oauth").await.unwrap().is_none_or(|r| r.get("credentials").is_none()));

            // Editing the description keeps the login; changing the URL doesn't.
            let start = hub.login_start("live").await.unwrap();
            hub.login_complete(&start.flow_id, &a.authorize(&start.url, Some(&a.base))).await.unwrap();
            let mut renamed = def();
            renamed.description = "new".into();
            hub.put_server("live", renamed, false).await.unwrap();
            let p = Principal { client_id: None, issued_at: None, policy: Arc::new(mcp_policy(&["live"], &[])) };
            assert!(hub.call(&p, "live", "whoami", Default::default()).await.is_ok());
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn a_change_of_login_settings_ends_the_login() {
            let a = auth_server().await;
            let h = oauth_harness(&a, |_| {}).await;
            let hub = &h.state.mcp;
            let p = Principal { client_id: None, issued_at: None, policy: Arc::new(mcp_policy(&["live", "cloud"], &[])) };
            let call = |server: &'static str| hub.call(&p, server, "whoami", Default::default());
            let def = |extra: Value| {
                let mut v = json!({"url": format!("{}/mcp", a.base), "auth": "oauth"});
                v.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
                serde_json::from_value::<McpServerConfig>(v).unwrap()
            };
            hub.put_server("live", def(json!({})), true).await.unwrap();

            // A different client id, then different scopes, end the login.
            for changed in [json!({"oauth": {"client_id": "other"}}), json!({"oauth": {"client_id": "other", "scopes": ["tools"]}})] {
                login_to(hub, &a, "live").await;
                assert!(call("live").await.is_ok());
                hub.put_server("live", def(changed.clone()), false).await.unwrap();
                let e = call("live").await.unwrap_err();
                assert!(e.contains("sign-in needed"), "{changed}: {e}");
                assert!(h.state.secrets.get("mcp/live/oauth").await.unwrap().is_none(), "{changed}: old login removed");
            }

            // A pre-registered client keeps its login when only the unused mode changes.
            login_to(hub, &a, "live").await;
            let mut mode_update = def(json!({"oauth": {"client_id": "other", "scopes": ["tools"]}}));
            mode_update.oauth.registration = McpOAuthRegistration::Dynamic;
            hub.put_server("live", mode_update, false).await.unwrap();
            assert!(call("live").await.is_ok());
            assert!(h.state.secrets.get("mcp/live/oauth").await.unwrap().unwrap().contains_key("credentials"));

            // Switching to headers and back ends the login.
            let headers = serde_json::from_value::<McpServerConfig>(json!({"url": format!("{}/mcp", a.base)})).unwrap();
            hub.put_server("live", headers, false).await.unwrap();
            hub.put_server("live", def(json!({"oauth": {"client_id": "other", "scopes": ["tools"]}})), false).await.unwrap();
            assert!(call("live").await.unwrap_err().contains("sign-in needed"));

            // A config-file server whose settings changed across a restart.
            login_to(hub, &a, "cloud").await;
            assert!(call("cloud").await.is_ok());
            let mut scopes = (*h.state.cfg).clone();
            scopes.mcp.servers.get_mut("cloud").unwrap().oauth.scopes = vec!["tools".into()];
            let mut registration = (*h.state.cfg).clone();
            registration.mcp.servers.get_mut("cloud").unwrap().oauth.registration = McpOAuthRegistration::Dynamic;
            for cfg in [scopes, registration] {
                let restarted = McpHub::new(&cfg, h.state.secrets.clone(), h.state.db.clone());
                let e = restarted.call(&p, "cloud", "whoami", Default::default()).await.unwrap_err();
                assert!(e.contains("the server's OAuth settings changed"), "{e}");
            }
            let unchanged = McpHub::new(&h.state.cfg, h.state.secrets.clone(), h.state.db.clone());
            assert!(unchanged.call(&p, "cloud", "whoami", Default::default()).await.is_ok());
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn expired_tokens_are_refreshed_once_across_concurrent_calls() {
            let a = auth_server().await;
            let h = oauth_harness(&a, |_| {}).await;
            login(&h.state.mcp, &a).await;

            // Restore an expired token that the mock server still accepts. This
            // exercises proactive refresh without depending on rmcp's margin.
            let path = "mcp/cloud/oauth";
            let mut record = h.state.secrets.get(path).await.unwrap().unwrap();
            record.get_mut("credentials").unwrap()["token_received_at"] = json!(now() - 7200);
            h.state.secrets.put(path, record).await.unwrap();
            let hub = McpHub::new(&h.state.cfg, h.state.secrets.clone(), h.state.db.clone());
            let calls = (0..6).map(|_| whoami(&hub));
            for r in futures::future::join_all(calls).await {
                assert_eq!(r.unwrap(), "Bearer at-2");
            }
            assert_eq!(a.refreshes.load(Ordering::SeqCst), 1);
            assert!(!a.last_token_request.lock().contains_key("scope"));
            let status = hub.servers().await.unwrap();
            assert_eq!(status[0].status.oauth.as_ref().unwrap().needs_login, None);
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn private_https_registration_and_runtime_edits() {
            let a = auth_server().await;
            a.cimd.store(true, Ordering::SeqCst);
            let origin = "https://xolotl.internal";
            let h = oauth_harness(&a, |cfg| cfg.server.public_url = Some(origin.into())).await;
            let endpoint = "/admin/mcp/servers/live";
            let def = json!({"name": "live", "url": format!("{}/mcp", a.base), "auth": "oauth"});
            assert_eq!(h.call("POST", "/admin/mcp/servers", Some(&h.admin), Some(def.clone())).await.0, 200);

            let hub = &h.state.mcp;
            let start = hub.login_start("live").await.unwrap();
            assert_eq!(start.registration, RegistrationKind::Dynamic);
            assert_eq!(start.redirect_uri, format!("{origin}/admin/mcp/oauth/callback"));
            assert!(start.callback);
            assert_eq!(a.registrations.load(Ordering::SeqCst), 1);
            hub.login_complete(&start.flow_id, &a.authorize(&start.url, Some(&a.base))).await.unwrap();

            let mut update = def;
            update.as_object_mut().unwrap().remove("name");
            update["oauth"] = json!({"registration": "auto"});
            assert_eq!(h.call("PUT", endpoint, Some(&h.admin), Some(update.clone())).await.0, 200);
            assert!(h.state.secrets.get("mcp/live/oauth").await.unwrap().unwrap().contains_key("credentials"));
            assert!(
                !h.state.secrets.get("mcp-servers/live").await.unwrap().unwrap()["oauth"].as_object().unwrap().contains_key("registration")
            );

            update["oauth"]["registration"] = json!("client-metadata-document");
            assert_eq!(h.call("PUT", endpoint, Some(&h.admin), Some(update)).await.0, 200);
            assert!(h.state.secrets.get("mcp/live/oauth").await.unwrap().is_none());
            let (_, entries) = h.call("GET", "/admin/mcp/servers", Some(&h.admin), None).await;
            assert_eq!(entries[1]["definition"]["oauth"]["registration"], "client-metadata-document");

            let start = hub.login_start("live").await.unwrap();
            assert_eq!(start.registration, RegistrationKind::ClientMetadataDocument);
            let (status, doc) = h.call("GET", "/admin/mcp/oauth/client-metadata.json", None, None).await;
            assert_eq!(status, 200);
            let url = url::Url::parse(&start.url).unwrap();
            let client_id = url.query_pairs().find(|(key, _)| key == "client_id").unwrap().1;
            assert_eq!(client_id, format!("{origin}/admin/mcp/oauth/client-metadata.json"));
            assert_eq!(doc["client_id"], client_id.as_ref());
            assert_eq!(doc["redirect_uris"], json!([start.redirect_uri]));
            assert_eq!(a.registrations.load(Ordering::SeqCst), 1);
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn client_metadata_documents_and_pre_registered_clients() {
            let a = auth_server().await;
            a.cimd.store(true, Ordering::SeqCst);
            let h = oauth_harness(&a, |cfg| {
                cfg.server.public_url = Some("https://xolotl.example".into());
                cfg.mcp.servers.insert(
                    "pre".into(),
                    McpServerConfig {
                        url: format!("{}/mcp", a.base),
                        auth: McpAuth::Oauth,
                        oauth: McpServerOAuthConfig {
                            client_id: Some("pre-1".into()),
                            scopes: vec!["tools".into()],
                            registration: McpOAuthRegistration::ClientMetadataDocument,
                        },
                        ..Default::default()
                    },
                );
            })
            .await;
            let hub = &h.state.mcp;

            let start = hub.login_start("cloud").await.unwrap();
            assert_eq!(start.registration, RegistrationKind::ClientMetadataDocument);
            assert!(start.callback);
            let q: HashMap<String, String> =
                url::Url::parse(&start.url).unwrap().query_pairs().map(|(k, v)| (k.into(), v.into())).collect();
            assert_eq!(q["client_id"], "https://xolotl.example/admin/mcp/oauth/client-metadata.json");
            assert_eq!(q["redirect_uri"], "https://xolotl.example/admin/mcp/oauth/callback");
            assert_eq!(a.registrations.load(Ordering::SeqCst), 0);
            let (status, doc) = h.call("GET", "/admin/mcp/oauth/client-metadata.json", None, None).await;
            assert_eq!(status, 200);
            assert_eq!(doc["client_id"], q["client_id"]);
            assert_eq!(doc["redirect_uris"], json!([q["redirect_uri"]]));

            hub.set_secret("pre", json!({"client_secret": "s3cret"}).as_object().unwrap().clone()).await.unwrap();
            let (_, servers) = h.call("GET", "/admin/mcp/servers", Some(&h.admin), None).await;
            assert_eq!(servers[1]["secret_fields"], json!({"client_secret": true}));
            let (status, start) = h.call("POST", "/admin/mcp/servers/pre/oauth/start", Some(&h.admin), None).await;
            assert_eq!(status, 200, "{start}");
            assert_eq!(start["registration"], "pre-registered");
            let q: HashMap<String, String> =
                url::Url::parse(start["url"].as_str().unwrap()).unwrap().query_pairs().map(|(k, v)| (k.into(), v.into())).collect();
            assert_eq!(q["client_id"], "pre-1");
            let redirect = a.authorize(start["url"].as_str().unwrap(), Some(&a.base));
            let flow = start["flow_id"].as_str().unwrap();
            let body = json!({"redirect_url": redirect});
            let (status, done) = h.call("POST", &format!("/admin/mcp/oauth/flows/{flow}/complete"), Some(&h.admin), Some(body)).await;
            assert_eq!(status, 200, "{done}");
            let (_, flow_status) = h.call("GET", &format!("/admin/mcp/oauth/flows/{flow}"), Some(&h.admin), None).await;
            assert_eq!(flow_status["status"], "complete");
            // The pre-registered secret authenticates the token request.
            let basic = a.last_token_auth.lock().clone();
            let sent_secret = a.last_token_request.lock().get("client_secret").cloned();
            assert!(basic.is_some_and(|b| b.starts_with("Basic ")) || sent_secret.as_deref() == Some("s3cret"));
            assert_eq!(
                hub.call(&principal_for("pre"), "pre", "add", json!({"a": 1, "b": 2}).as_object().unwrap().clone())
                    .await
                    .unwrap()
                    .structured_content,
                Some(json!({"sum": 3.0}))
            );
        }

        fn principal_for(server: &str) -> Principal {
            Principal { client_id: None, issued_at: None, policy: Arc::new(mcp_policy(&[server], &[])) }
        }
    }
}

#[tokio::test]
async fn opencode_sessions_reach_upstream_on_native_translated_and_passthrough_routes() {
    let h = harness().await;
    h.account(Credential { provider: SubProvider::OpencodeGo, api_key: Some("test-key".into()), ..Default::default() }).await;
    let key = h.key(policy("session-test")).await;
    Mock::given(method("POST"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({"choices": [{"message": {"role": "assistant", "content": "ok"}, "finish_reason": "stop"}]})),
        )
        .mount(&h.upstream)
        .await;
    for route in ["/v1/chat/completions", "/v1/messages", "/opencode-go/v1/chat/completions"] {
        for source in [None, Some("x-opencode-session"), Some("x-claude-code-session-id"), Some("session_id")] {
            let auth = format!("Bearer {key}");
            let mut headers = vec![("authorization", auth.as_str()), ("user-agent", "sample-client/1.0")];
            if let Some(source) = source {
                headers.push((source, "conversation-1"));
            }
            let (status, body) = h
                .call_with(
                    "POST",
                    route,
                    &headers,
                    Some(json!({
                        "model": "opencode-go/kimi-k3", "max_tokens": 16,
                        "messages": [{"role": "user", "content": "hello"}]
                    })),
                )
                .await;
            assert_eq!(status, 200, "{route}: {body}");
        }
    }
    let requests = h.upstream.received_requests().await.unwrap();
    assert_eq!(requests.len(), 12);
    let derived = requests[0].headers["x-opencode-session"].to_str().unwrap();
    assert!(derived.starts_with("xolotl-"));
    for (i, req) in requests.iter().enumerate() {
        assert_eq!(req.headers["x-opencode-session"], if i % 4 == 0 { derived } else { "conversation-1" });
        assert_eq!(req.headers["user-agent"], concat!("xolotl/", env!("CARGO_PKG_VERSION"), " (sample-client/1.0)"));
    }
}

#[tokio::test]
async fn pricing_status_survives_failed_background_refresh_without_catalog_rows() {
    let h = harness_with(|cfg| cfg.catalog.static_models.clear()).await;
    assert_eq!(h.call("GET", "/admin/catalog/pricing", None, None).await.0, 401);
    let (status, initial) = h.call("GET", "/admin/catalog/pricing", Some(&h.admin), None).await;
    assert_eq!(status, 200);
    assert_eq!(initial, json!({"enabled":true,"attempted_at":null,"fetched_at":null,"age_secs":null,"error":null}));

    Mock::given(method("GET")).and(path("/metadata")).respond_with(ResponseTemplate::new(503)).mount(&h.upstream).await;
    h.state.catalog.refresh_metadata(h.state.subs.http()).await;
    let (_, cold_failure) = h.call("GET", "/admin/catalog/pricing", Some(&h.admin), None).await;
    assert!(cold_failure["error"].as_str().unwrap().contains("503"));
    assert!(cold_failure["fetched_at"].is_null());
    assert!(cold_failure["age_secs"].is_null());
    assert!(cold_failure["attempted_at"].as_i64().is_some());

    h.upstream.reset().await;
    Mock::given(method("GET"))
        .and(path("/metadata"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"sample":{"input_cost_per_token":0.000002}})))
        .mount(&h.upstream)
        .await;
    assert_eq!(h.call("POST", "/admin/catalog/refresh", Some(&h.admin), None).await.0, 200);
    let (_, success) = h.call("GET", "/admin/catalog/pricing", Some(&h.admin), None).await;
    assert!(success["attempted_at"].as_i64().is_some());
    assert!(success["fetched_at"].as_i64().is_some());
    assert!(success["age_secs"].as_i64().unwrap() >= 0);
    assert!(success["error"].is_null());

    h.upstream.reset().await;
    Mock::given(method("GET")).and(path("/metadata")).respond_with(ResponseTemplate::new(503)).mount(&h.upstream).await;
    // Same refresh entry point used by the maintenance timer, without a browser POST.
    h.state.catalog.refresh(&h.state.subs, &h.state.gateway).await;
    let (_, failed) = h.call("GET", "/admin/catalog/pricing", Some(&h.admin), None).await;
    assert_eq!(failed["fetched_at"], success["fetched_at"]);
    assert!(failed["age_secs"].as_i64().unwrap() >= success["age_secs"].as_i64().unwrap());
    assert!(failed["error"].as_str().unwrap().contains("503"));
    assert_eq!(h.call("GET", "/admin/catalog/routes", Some(&h.admin), None).await.1, json!([]));
    assert_eq!(h.call("GET", "/admin/catalog/pricing", Some(&h.admin), None).await.1["error"], failed["error"]);
}

#[tokio::test]
async fn pricing_status_reports_disabled_registry() {
    let h = harness_with(|cfg| cfg.catalog.metadata_url.clear()).await;
    assert_eq!(h.call("POST", "/admin/catalog/refresh", Some(&h.admin), None).await.0, 200);
    let (_, status) = h.call("GET", "/admin/catalog/pricing", Some(&h.admin), None).await;
    assert_eq!(status["enabled"], false);
    assert!(status["attempted_at"].is_null());
    assert!(status["error"].is_null());
}

#[tokio::test]
async fn catalog_discovery_reports_scope_errors_and_cached_models() {
    let h = harness().await;
    let (status, initial) = h.call("GET", "/admin/catalog/status", Some(&h.admin), None).await;
    assert_eq!(status, 200);
    assert!(initial["llama"]["refreshed_at"].is_null());
    assert_eq!(initial["llama"]["models"], 2);
    assert_eq!(h.call("GET", "/admin/catalog/status", None, None).await.0, 401);
    assert_eq!(h.call("POST", "/admin/catalog/refresh?providers=missing", Some(&h.admin), None).await.0, 400);
    assert_eq!(h.call("GET", "/admin/catalog/status", Some(&h.admin), None).await.1, initial);

    Mock::given(method("GET"))
        .and(path("/llama/v1/models"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data": [{"id": "sample-model"}]})))
        .expect(1)
        .mount(&h.upstream)
        .await;
    let (status, models) = h.call("POST", "/admin/catalog/refresh?providers=llama", Some(&h.admin), None).await;
    assert_eq!(status, 200);
    // The existing CLI response remains a provider -> model list map.
    assert!(models["llama"].as_array().unwrap().contains(&json!("sample-model")));
    let (_, discovered) = h.call("GET", "/admin/catalog/status", Some(&h.admin), None).await;
    assert!(discovered["llama"]["refreshed_at"].as_i64().is_some());
    assert_eq!(discovered["llama"]["models"], 3);
    assert!(discovered["llama"]["error"].is_null());
    assert_eq!(discovered["codex"], initial["codex"], "scoped refresh must leave other providers untouched");

    h.upstream.reset().await;
    Mock::given(method("GET")).and(path("/llama/v1/models")).respond_with(ResponseTemplate::new(403)).mount(&h.upstream).await;
    assert_eq!(h.call("POST", "/admin/catalog/refresh?providers=llama,opencode-go", Some(&h.admin), None).await.0, 200);
    let (_, failed) = h.call("GET", "/admin/catalog/status", Some(&h.admin), None).await;
    assert!(failed["llama"]["error"].as_str().unwrap().contains("403"));
    assert_eq!(failed["llama"]["models"], 3, "failed discovery retains cached and static models");
    assert_eq!(failed["opencode-go"]["error"], "no available accounts");
    let (_, retained) = h.call("GET", "/admin/catalog", Some(&h.admin), None).await;
    assert_eq!(retained["llama"], models["llama"]);
}

#[tokio::test]
async fn catalog_refresh_distinguishes_empty_success_from_failure() {
    let h = harness_with(|cfg| cfg.catalog.static_models.clear()).await;
    Mock::given(method("GET"))
        .and(path("/llama/v1/models"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data": []})))
        .mount(&h.upstream)
        .await;
    assert_eq!(h.call("POST", "/admin/catalog/refresh", Some(&h.admin), None).await.0, 200);
    let (_, status) = h.call("GET", "/admin/catalog/status", Some(&h.admin), None).await;
    assert_eq!(status["llama"]["models"], 0);
    assert!(status["llama"]["error"].is_null());
    assert!(status["llama"]["refreshed_at"].as_i64().is_some());
    assert_eq!(status["opencode-go"]["models"], 0);
    assert_eq!(status["opencode-go"]["error"], "no available accounts");
}

#[tokio::test]
async fn resetting_account_automatically_rediscovers_models() {
    let h = harness_with(|cfg| cfg.catalog.static_models.clear()).await;
    let id = h.account(Credential { provider: SubProvider::OpencodeGo, api_key: Some("sample-key".into()), ..Default::default() }).await;
    h.state.db.mark_auth_failed(&id, true, Some("sample failure")).await.unwrap();
    h.call("POST", "/admin/catalog/refresh?providers=opencode-go", Some(&h.admin), None).await;
    assert_eq!(h.state.catalog.discovery_status()["opencode-go"].error.as_deref(), Some("no available accounts"));
    Mock::given(method("GET"))
        .and(path("/zen/go/v1/models"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data": [{"id": "sample-model"}]})))
        .mount(&h.upstream)
        .await;
    assert_eq!(h.call("POST", &format!("/admin/accounts/{id}/reset"), Some(&h.admin), None).await.0, 200);
    assert!(h.state.catalog.models()["opencode-go"].contains("sample-model"));
    assert!(h.state.catalog.discovery_status()["opencode-go"].error.is_none());
}

#[tokio::test]
async fn concurrent_scoped_catalog_refreshes_preserve_both_results() {
    let h = harness_with(|cfg| cfg.catalog.static_models.clear()).await;
    h.account(Credential { provider: SubProvider::OpencodeGo, api_key: Some("sample-key".into()), ..Default::default() }).await;
    Mock::given(method("GET"))
        .and(path("/llama/v1/models"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_delay(std::time::Duration::from_millis(50))
                .set_body_json(json!({"data": [{"id": "sample-one"}]})),
        )
        .mount(&h.upstream)
        .await;
    Mock::given(method("GET"))
        .and(path("/zen/go/v1/models"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data": [{"id": "sample-two"}]})))
        .mount(&h.upstream)
        .await;
    let (a, b) = tokio::join!(
        h.call("POST", "/admin/catalog/refresh?providers=llama", Some(&h.admin), None),
        h.call("POST", "/admin/catalog/refresh?providers=opencode-go", Some(&h.admin), None),
    );
    assert_eq!((a.0, b.0), (200, 200));
    let models = h.state.catalog.models();
    assert!(models["llama"].contains("sample-one"));
    assert!(models["opencode-go"].contains("sample-two"));
    let status = h.state.catalog.discovery_status();
    assert!(status["llama"].refreshed_at.is_some());
    assert!(status["opencode-go"].refreshed_at.is_some());
}

#[tokio::test]
async fn account_key_replacement_preserves_identity_and_survives_reload() {
    let h = harness().await;
    let id = h
        .account(Credential {
            provider: SubProvider::OpencodeGo,
            api_key: Some("old-key".into()),
            label: Some("Example".into()),
            ..Default::default()
        })
        .await;
    h.state.db.set_account_priority(&id, 17).await.unwrap();
    h.state.db.set_account_enabled(&id, false).await.unwrap();
    h.state.db.mark_auth_failed(&id, true, Some("rejected (401)")).await.unwrap();
    h.state.db.set_cooldown(&id, now() + 100, "rate limited").await.unwrap();
    h.state.db.put_usage(&crate::db::AccountUsage { account_id: id.clone(), fetched_at: 123, windows: vec![], raw: None }).await.unwrap();
    let before = h.state.db.get_account(&id).await.unwrap().unwrap();
    let url = format!("/admin/accounts/{id}/key");
    assert_eq!(h.call("POST", &url, None, Some(json!({"api_key":"new-key"}))).await.0, 401);
    assert_eq!(h.call("POST", &url, Some(&h.admin), Some(json!({"api_key":"  "}))).await.0, 400);
    let (status, response) = h.call("POST", &url, Some(&h.admin), Some(json!({"api_key":"new-key"}))).await;
    assert_eq!(status, 200);
    assert!(!response.to_string().contains("new-key"));
    let after = h.state.db.get_account(&id).await.unwrap().unwrap();
    assert_eq!(after.id, before.id);
    assert_eq!(after.label, before.label);
    assert_eq!(after.priority, 17);
    assert_eq!(h.state.db.get_usage(&id).await.unwrap().unwrap().fetched_at, 123);
    assert_eq!(after.created_at, before.created_at);
    assert!(!after.enabled);
    assert!(!after.auth_failed);
    assert!(after.cooldown_until.is_none());
    assert!(after.last_error.is_none());
    let record = h.state.secrets.get(&format!("accounts/opencode-go/{id}")).await.unwrap().unwrap();
    assert_eq!(record["api_key"], "new-key");
    // A fresh pool must use the replacement from storage too.
    let subs = Subscriptions::new(h.state.cfg.subscription.clone(), h.state.db.clone(), h.state.secrets.clone(), reqwest::Client::new());
    subs.sync().await.unwrap();
    h.state.db.set_account_enabled(&id, true).await.unwrap();
    Mock::given(method("GET"))
        .and(path("/zen/go/v1/models"))
        .and(header("authorization", "Bearer new-key"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data":[{"id":"sample-model"}]})))
        .expect(2)
        .mount(&h.upstream)
        .await;
    assert_eq!(subs.fetch_models(SubProvider::OpencodeGo, "example").await.unwrap(), vec!["sample-model"]);
    assert_eq!(h.state.subs.fetch_models(SubProvider::OpencodeGo, "example").await.unwrap(), vec!["sample-model"]);
    assert_eq!(h.state.db.list_accounts(None).await.unwrap().len(), 1);
    let oauth = h.codex_account().await;
    assert_eq!(
        h.call("POST", &format!("/admin/accounts/{oauth}/key"), Some(&h.admin), Some(json!({"api_key":"oauth-invalid-key"}))).await.0,
        400
    );
    assert_eq!(h.call("POST", "/admin/accounts/missing/key", Some(&h.admin), Some(json!({"api_key":"new-key"}))).await.0, 404);
}

#[tokio::test]
async fn account_recovery_refreshes_models_and_reports_discovery_errors() {
    let h = harness_with(|cfg| {
        cfg.catalog.static_models.remove("opencode-go");
    })
    .await;
    Mock::given(method("GET"))
        .and(path("/zen/go/v1/models"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data":[{"id":"sample-model"}]})))
        .mount(&h.upstream)
        .await;
    let (status, added) = h
        .call("POST", "/admin/accounts/import", Some(&h.admin), Some(json!({"provider":"opencode-go", "data":{"api_key":"sample-key"}})))
        .await;
    assert_eq!(status, 200);
    assert_eq!(added["catalog_refresh"]["models"], 1);
    let id = added["id"].as_str().unwrap();
    h.state.db.mark_auth_failed(id, true, Some("rejected (401)")).await.unwrap();
    h.state.db.set_cooldown(id, now() + 100, "rate limited").await.unwrap();
    h.state.catalog.refresh_providers(&h.state.subs, &h.state.gateway, &["opencode-go".to_string()].into_iter().collect()).await;
    assert!(h.state.catalog.models()["opencode-go"].contains("sample-model"));
    assert_eq!(h.state.catalog.discovery_status()["opencode-go"].error.as_deref(), Some("no available accounts"));
    h.codex_account().await;
    Mock::given(method("GET"))
        .and(path("/backend-api/codex/models"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"models":[{"slug":"another-model"}]})))
        .mount(&h.upstream)
        .await;
    h.state.catalog.refresh_providers(&h.state.subs, &h.state.gateway, &["codex".to_string()].into_iter().collect()).await;
    let other_models = h.state.catalog.models()["codex"].clone();
    assert!(other_models.contains("another-model"));
    let (status, reset) = h.call("POST", &format!("/admin/accounts/{id}/reset"), Some(&h.admin), None).await;
    assert_eq!(status, 200);
    assert_eq!(reset["catalog_refresh"]["models"], 1);
    let (_, discovery) = h.call("GET", "/admin/catalog/status", Some(&h.admin), None).await;
    assert_eq!(discovery["opencode-go"]["models"], 1);
    assert!(discovery["opencode-go"]["error"].is_null());
    assert!(discovery["opencode-go"]["refreshed_at"].is_number());
    assert_eq!(h.upstream.received_requests().await.unwrap().iter().filter(|r| r.url.path() == "/backend-api/codex/models").count(), 1);
    let recovered = h.state.db.get_account(id).await.unwrap().unwrap();
    assert!(!recovered.auth_failed);
    assert!(recovered.cooldown_until.is_none());
    assert!(recovered.last_error.is_none());
    assert!(h.state.catalog.models()["opencode-go"].contains("sample-model"));
    assert_eq!(h.state.catalog.models()["codex"], other_models);
    let (_, replaced) =
        h.call("POST", &format!("/admin/accounts/{id}/key"), Some(&h.admin), Some(json!({"api_key":"replacement-key"}))).await;
    assert_eq!(replaced["catalog_refresh"]["models"], 1);
    h.upstream.reset().await;
    let (status, result) = h.call("POST", &format!("/admin/accounts/{id}/models"), Some(&h.admin), None).await;
    assert_eq!(status, 200);
    assert!(result["error"].as_str().unwrap().contains("404"));
    assert!(h.state.catalog.models()["opencode-go"].contains("sample-model"));
    let (_, replaced) =
        h.call("POST", &format!("/admin/accounts/{id}/key"), Some(&h.admin), Some(json!({"api_key":"replacement-key"}))).await;
    assert_eq!(replaced["replaced"], true);
    assert!(replaced["catalog_refresh"]["error"].is_string());
    let (_, discovery) = h.call("GET", "/admin/catalog/status", Some(&h.admin), None).await;
    assert!(discovery["opencode-go"]["error"].as_str().unwrap().contains("404"));
    assert_eq!(discovery["opencode-go"]["models"], 1);
}

#[tokio::test]
async fn opencode_go_accepts_service_account_keys() {
    // A service-account key is a static `oc_sk_` bearer key, like a personal key.
    let h = harness().await;
    let first = "oc_sk_sample0000000000000000000000";
    let (status, row) =
        h.call("POST", "/admin/accounts/import", Some(&h.admin), Some(json!({"provider":"opencode-go", "data":{"api_key":first}}))).await;
    assert_eq!(status, 200);
    let id = row["id"].as_str().unwrap();
    let record = h.state.secrets.get(&format!("accounts/opencode-go/{id}")).await.unwrap().unwrap();
    assert_eq!(record["api_key"], first);
    let second = "oc_sk_sample1111111111111111111111";
    assert_eq!(h.call("POST", &format!("/admin/accounts/{id}/key"), Some(&h.admin), Some(json!({"api_key":second}))).await.0, 200);
    let record = h.state.secrets.get(&format!("accounts/opencode-go/{id}")).await.unwrap().unwrap();
    assert_eq!(record["api_key"], second);
}

#[tokio::test]
async fn api_key_imports_preserve_replacements_and_deduplicate() {
    let h = harness().await;
    assert!(h.state.subs.save_account(Credential { provider: SubProvider::OpencodeGo, ..Default::default() }).await.is_err());
    assert!(
        h.state
            .subs
            .save_account(Credential { provider: SubProvider::OpencodeGo, api_key: Some(String::new()), ..Default::default() })
            .await
            .is_err()
    );
    let import = |key: &str| json!({"provider":"opencode-go", "data":{"api_key":key}});
    let (_, first) = h.call("POST", "/admin/accounts/import", Some(&h.admin), Some(import("key-a"))).await;
    let first_id = first["id"].as_str().unwrap();
    let key_url = format!("/admin/accounts/{first_id}/key");
    assert_eq!(h.call("POST", &key_url, Some(&h.admin), Some(json!({"api_key":"key-b"}))).await.0, 200);
    let (_, second) = h.call("POST", "/admin/accounts/import", Some(&h.admin), Some(import("key-a"))).await;
    let second_id = second["id"].as_str().unwrap();
    assert_ne!(first_id, second_id);
    let record = h.state.secrets.get(&format!("accounts/opencode-go/{first_id}")).await.unwrap().unwrap();
    assert_eq!(record["api_key"], "key-b");
    let (_, duplicate) = h.call("POST", "/admin/accounts/import", Some(&h.admin), Some(import("key-b"))).await;
    assert_eq!(duplicate["id"], first_id);
    let second_url = format!("/admin/accounts/{second_id}/key");
    assert_eq!(h.call("POST", &second_url, Some(&h.admin), Some(json!({"api_key":"key-b"}))).await.0, 400);
    let record = h.state.secrets.get(&format!("accounts/opencode-go/{second_id}")).await.unwrap().unwrap();
    assert_eq!(record["api_key"], "key-a");
    // Deduplication also covers vault accounts not loaded in a new pool yet.
    let subs = Subscriptions::new(h.state.cfg.subscription.clone(), h.state.db.clone(), h.state.secrets.clone(), reqwest::Client::new());
    assert_eq!(subs.import(SubProvider::OpencodeGo, &json!({"api_key":"key-b"}), None).await.unwrap().id, first_id);
    assert_eq!(h.state.secrets.list("accounts/opencode-go").await.unwrap().len(), 2);
    let (a, b) = tokio::join!(
        h.call("POST", &key_url, Some(&h.admin), Some(json!({"api_key":"key-c"}))),
        h.call("POST", &second_url, Some(&h.admin), Some(json!({"api_key":"key-c"})))
    );
    let mut statuses = [a.0, b.0];
    statuses.sort();
    assert_eq!(statuses, [200, 400]);
    let mut keys = Vec::new();
    for id in h.state.secrets.list("accounts/opencode-go").await.unwrap() {
        let record = h.state.secrets.get(&format!("accounts/opencode-go/{id}")).await.unwrap().unwrap();
        keys.push(record["api_key"].as_str().unwrap().to_string());
    }
    assert_eq!(keys.iter().filter(|key| *key == "key-c").count(), 1);
}

#[tokio::test]
async fn account_recovery_waits_for_inflight_full_catalog_refresh() {
    let store = Arc::new(crate::secrets::testing::GatedStore::default());
    let h = Arc::new(
        harness_with_secrets(
            |cfg| {
                cfg.catalog.static_models.remove("opencode-go");
                // Sort the gateway after the account pool so it gates a refresh
                // that has already observed the failed account.
                let mut gateway = cfg.gateway.providers.remove("llama").unwrap();
                gateway.secret = Some("providers/llama".into());
                cfg.gateway.providers.insert("zz-example".into(), gateway);
            },
            store.clone(),
        )
        .await,
    );
    let id = h.account(Credential { provider: SubProvider::OpencodeGo, api_key: Some("sample-key".into()), ..Default::default() }).await;
    h.state.db.mark_auth_failed(&id, true, Some("rejected (401)")).await.unwrap();
    Mock::given(method("GET"))
        .and(path("/zen/go/v1/models"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data":[{"id":"sample-model"}]})))
        .mount(&h.upstream)
        .await;
    // The full refresh has already skipped the failed account when it reaches
    // the gateway's credential read. Hold it there while Retry clears the flag.
    store.arm("get", "providers/llama");
    let full = tokio::spawn({
        let h = h.clone();
        async move { h.state.catalog.refresh(&h.state.subs, &h.state.gateway).await }
    });
    store.reached.notified().await;
    let mut retry = tokio::spawn({
        let h = h.clone();
        let id = id.clone();
        async move { h.call("POST", &format!("/admin/accounts/{id}/reset"), Some(&h.admin), None).await }
    });
    while h.state.db.get_account(&id).await.unwrap().unwrap().auth_failed {
        tokio::task::yield_now().await;
    }
    let premature = tokio::time::timeout(std::time::Duration::from_millis(50), &mut retry).await;
    // Release the live fixture before asserting, including when the lock is
    // deliberately removed for mutation verification.
    store.release.notify_one();
    full.await.unwrap();
    let waited = premature.is_err();
    let result = match premature {
        Ok(result) => result.unwrap(),
        Err(_) => retry.await.unwrap(),
    };
    assert_eq!(result.0, 200);
    assert!(waited, "Retry discovery bypassed the full refresh");
    assert!(h.state.catalog.models()["opencode-go"].contains("sample-model"));
}

#[tokio::test]
async fn api_key_import_waits_for_replacement_before_deduplicating() {
    let store = Arc::new(crate::secrets::testing::GatedStore::default());
    let h = Arc::new(harness_with_secrets(|_| {}, store.clone()).await);
    let id = h.account(Credential { provider: SubProvider::OpencodeGo, api_key: Some("key-a".into()), ..Default::default() }).await;
    store.arm("put", &format!("accounts/opencode-go/{id}"));
    let replacement = tokio::spawn({
        let h = h.clone();
        let id = id.clone();
        async move { h.state.subs.replace_key(&id, "key-b").await }
    });
    store.reached.notified().await;
    let mut import = tokio::spawn({
        let h = h.clone();
        async move { h.state.subs.import(SubProvider::OpencodeGo, &json!({"api_key":"key-b"}), None).await }
    });
    let premature = tokio::time::timeout(std::time::Duration::from_millis(50), &mut import).await;
    store.release.notify_one();
    replacement.await.unwrap().unwrap();
    let imported = match premature {
        Ok(result) => result.unwrap().unwrap(),
        Err(_) => import.await.unwrap().unwrap(),
    };
    assert_eq!(imported.id, id);
    assert_eq!(h.state.secrets.list("accounts/opencode-go").await.unwrap().len(), 1);
}

#[tokio::test]
async fn a_request_no_account_admits_counts_nowhere() {
    let h = harness().await;
    let id = h.codex_account().await;
    Mock::given(method("POST"))
        .and(path("/backend-api/codex/responses"))
        .respond_with(ResponseTemplate::new(200).set_body_raw("data: {\"type\":\"response.completed\"}\n\n", "text/event-stream"))
        .mount(&h.upstream)
        .await;
    Mock::given(method("POST"))
        .and(path("/llama/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"choices": []})))
        .mount(&h.upstream)
        .await;
    let one = crate::limits::Allowance { requests_per_minute: Some(1), ..Default::default() };
    let mut limits = Limits { requests_per_day: Some(3), ..Default::default() };
    limits.accounts.insert(id.clone(), one);
    let key = h.key(Policy { limits, ..policy("acct") }).await;
    let responses = json!({"model": "gpt-6-codex", "input": []});
    assert_eq!(h.call("POST", "/v1/responses", Some(&key), Some(responses.clone())).await.0, 200);
    let (status, body) = h.call("POST", "/v1/responses", Some(&key), Some(responses.clone())).await;
    assert_eq!(status, 429, "the only account is at its limit: {body}");
    // The opencode-go passthrough reaches no account either.
    assert_eq!(h.call("GET", "/opencode-go/v1/models", Some(&key), None).await.0, 503);
    let c = h.state.limiter.consumption("acct/client", now());
    assert_eq!(c.requests_per_day, 1, "refused in the pool: not counted in total");
    let p = h.state.limiter.policy_consumption("acct", Meter::Provider("codex"), now());
    assert_eq!(p.requests_per_day, 1, "nor on the provider");
    // A restart replays the log as admission counted it.
    let replayed = crate::limits::Limiter::default();
    replayed.seed(&h.state.db, now()).await.unwrap();
    let c = replayed.consumption("acct/client", now());
    let p = replayed.policy_consumption("acct", Meter::Provider("codex"), now());
    assert_eq!((c.requests_per_day, p.requests_per_day), (1, 1), "replayed");
    // So another provider still has the rest of the daily allowance.
    let chat = json!({"model": "llama/qwen3", "messages": []});
    assert_eq!(h.call("POST", "/v1/chat/completions", Some(&key), Some(chat.clone())).await.0, 200);
    assert_eq!(h.call("POST", "/v1/chat/completions", Some(&key), Some(chat.clone())).await.0, 200);
    assert_eq!(h.call("POST", "/v1/chat/completions", Some(&key), Some(chat)).await.0, 429);
}

#[tokio::test]
async fn metadata_cache_retains_last_good_and_survives_restart() {
    let h = harness().await;
    let valid =
        json!({"qwen3":{"litellm_provider":"sample","max_input_tokens":128000,"max_output_tokens":8000,"input_cost_per_token":0.000002}});
    Mock::given(method("GET"))
        .and(path("/metadata"))
        .respond_with(ResponseTemplate::new(200).set_body_json(valid))
        .mount(&h.upstream)
        .await;
    h.state.catalog.refresh_metadata(h.state.subs.http()).await;
    let before = h.state.catalog.metadata("llama", "qwen3");
    assert_eq!(before.values.max_input_tokens, Some(128000));
    assert!(before.fetched_at.is_some());
    h.upstream.reset().await;
    Mock::given(method("GET"))
        .and(path("/metadata"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"qwen3":{"litellm_provider":"sample","max_input_tokens":-1}})))
        .mount(&h.upstream)
        .await;
    h.state.catalog.refresh_metadata(h.state.subs.http()).await;
    let after = h.state.catalog.metadata("llama", "qwen3");
    assert_eq!(after.values.max_input_tokens, before.values.max_input_tokens);
    assert_eq!(after.fetched_at, before.fetched_at);
    assert!(after.error.is_some());
    h.upstream.reset().await;
    h.state.catalog.refresh_metadata(h.state.subs.http()).await;
    assert_eq!(h.state.catalog.metadata("llama", "qwen3").values.max_input_tokens, Some(128000));
    let reloaded = ModelCatalog::new(h.state.cfg.catalog.clone(), h.state.gateway.kinds()).with_db(h.state.db.clone()).await;
    assert_eq!(reloaded.metadata("llama", "qwen3").fetched_at, before.fetched_at);
    assert_eq!(reloaded.metadata("llama", "qwen3").values.max_input_tokens, Some(128000));
}

#[tokio::test]
async fn metadata_discovery_hints_respect_all_alias_targets_and_policy() {
    let h = harness_with(|c| {
        for (name, limit) in [("llama/qwen3", 1000000), ("codex/gpt-6-codex", 999999), ("claude/claude-opus-5", 200000)] {
            c.catalog.metadata.insert(
                name.into(),
                crate::metadata::Override {
                    values: crate::metadata::Metadata {
                        max_input_tokens: Some(limit),
                        max_output_tokens: Some(8000),
                        ..Default::default()
                    },
                    ..Default::default()
                },
            );
        }
    })
    .await;
    let mut p = policy("sample");
    p.aliases.insert("sample-mixed".into(), AliasTargets::Many(vec!["llama/qwen3".into(), "codex/gpt-6-codex".into()]));
    let key = h.key(p).await;
    let (_, list) =
        h.call_with("GET", "/v1/models", &[("authorization", &format!("Bearer {key}")), ("anthropic-version", "2023-06-01")], None).await;
    let data = list["data"].as_array().unwrap();
    assert!(data.iter().any(|m| m["id"] == "qwen3[1m]"));
    assert!(data.iter().any(|m| m["id"] == "gpt-6-codex"));
    assert!(data.iter().any(|m| m["id"] == "sample-mixed"));
    assert!(!data.iter().any(|m| m["id"] == "sample-mixed[1m]"));
    assert!(data.iter().all(|m| m["description"].is_string()));
    let (_, openai) = h.call("GET", "/v1/models", Some(&key), None).await;
    assert!(openai["data"].as_array().unwrap().iter().all(|m| !m["id"].as_str().unwrap().ends_with("[1m]")));
    let (_, rows) = h.call("GET", "/admin/catalog/routes", Some(&h.admin), None).await;
    let r = rows.as_array().unwrap().iter().find(|r| r["model"] == "qwen3").unwrap();
    assert_eq!(r["metadata"]["max_input_tokens"], 1000000);
    assert_eq!(r["metadata"]["source"], "override:llama/qwen3");
}

#[tokio::test]
async fn metadata_suffix_routes_and_counts_as_one_model_and_denials_hold() {
    let h = harness_with(|c| {
        c.catalog.metadata.insert(
            "llama/qwen3".into(),
            crate::metadata::Override {
                values: crate::metadata::Metadata {
                    input_cost_per_token: Some(0.1),
                    output_cost_per_token: Some(0.2),
                    ..Default::default()
                },
                ..Default::default()
            },
        );
    })
    .await;
    Mock::given(method("POST"))
        .and(path("/llama/v1/chat/completions"))
        .and(body_partial_json(json!({"model":"qwen3"})))
        .respond_with(ResponseTemplate::new(200).set_body_json(
            json!({"choices":[{"message":{"content":"ok"},"finish_reason":"stop"}],"usage":{"prompt_tokens":10,"completion_tokens":2}}),
        ))
        .expect(2)
        .mount(&h.upstream)
        .await;
    let key = h.key(policy("sample")).await;
    for model in ["qwen3", "qwen3[1m]"] {
        assert_eq!(
            h.call(
                "POST",
                "/v1/messages",
                Some(&key),
                Some(json!({"model":model,"max_tokens":10,"messages":[{"role":"user","content":"hello"}]}))
            )
            .await
            .0,
            200
        );
    }
    let mut denied = policy("denied");
    denied.models.insert("llama/qwen3".into(), false);
    let denied_key = h.key(denied).await;
    assert_eq!(h.call("POST", "/v1/messages", Some(&denied_key), Some(json!({"model":"llama/qwen3[1m]","messages":[]}))).await.0, 404);
    // Join the existing accounting producers through observable read-back (bounded test-only wait).
    let rows = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let rows = h.state.db.usage_summary("model", 0, &Default::default()).await.unwrap();
            if rows.iter().map(|r| r.requests).sum::<i64>() == 2 {
                break rows;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].key.as_deref(), Some("qwen3"));
    assert_eq!(rows[0].priced_requests, 2);
    assert_eq!(rows[0].api_equivalent_cost, Some(2.8));
}

#[tokio::test]
async fn translated_count_is_authenticated_estimated_and_has_no_upstream_charge() {
    let h = harness().await;
    let key = h.key(policy("sample")).await;
    let body = json!({"model":"llama/qwen3[1m]","messages":[{"role":"user","content":"hello"}],"tools":[{"name":"sample","input_schema":{"type":"object"}}]});
    assert_eq!(h.call("POST", "/v1/messages/count_tokens", None, Some(body.clone())).await.0, 401);
    let (status, count) = h.call("POST", "/v1/messages/count_tokens", Some(&key), Some(body.clone())).await;
    assert_eq!(status, 200);
    assert_eq!(count["estimated"], true);
    assert_eq!(count["input_tokens"], crate::metadata::estimate_tokens(&body));
    assert!(h.upstream.received_requests().await.unwrap().is_empty());
    assert!(h.state.db.usage_summary("model", 0, &Default::default()).await.unwrap().is_empty());
    assert_eq!(h.call("POST", "/v1/messages/count_tokens", Some(&key), Some(json!({"model":"llama/qwen3","messages":"bad"}))).await.0, 400);
}

#[tokio::test]
async fn codex_catalog_auth_policy_aliases_and_native_fields() {
    let h = harness_with(|c| {
        c.catalog.metadata.insert(
            "llama/qwen3".into(),
            crate::metadata::Override {
                values: crate::metadata::Metadata { max_input_tokens: Some(128000), max_output_tokens: Some(8000), ..Default::default() },
                tools: Some(true),
                images: Some(true),
                reasoning_levels: Some(vec!["low".into(), "high".into()]),
                ..Default::default()
            },
        );
    })
    .await;
    h.codex_account().await;
    Mock::given(method("GET")).and(path("/backend-api/codex/models")).respond_with(ResponseTemplate::new(200).set_body_json(json!({"models":[{"slug":"gpt-6-codex","supported_in_api":true,"visibility":"list","context_window":400000,"max_context_window":1000000,"display_name":"Native label","description":"Native description","base_instructions":"native instructions","supported_reasoning_levels":[{"effort":"high","description":"Native high"}]}]}))).mount(&h.upstream).await;
    h.state.catalog.refresh_providers(&h.state.subs, &h.state.gateway, &["codex".to_string()].into_iter().collect()).await;
    let mut p = policy("sample");
    p.providers = vec!["llama".into(), "codex".into()];
    p.accounts.retain(|provider, _| provider == "codex");
    p.aliases.insert("sample-alias".into(), AliasTargets::One("llama/qwen3".into()));
    let key = h.key(p).await;
    assert_eq!(h.call("GET", "/backend-api/codex/models", None, None).await.0, 401);
    let (status, list) = h.call("GET", "/backend-api/codex/models?client_version=0.0.0", Some(&key), None).await;
    assert_eq!(status, 200);
    let rows = list["models"].as_array().unwrap();
    let alias = rows.iter().find(|m| m["slug"] == "sample-alias").unwrap();
    assert_eq!(alias["context_window"], 128000);
    assert_eq!(alias["max_output_tokens"], 8000);
    assert_eq!(alias["shell_type"], "unified_exec");
    assert_eq!(alias["input_modalities"], json!(["text", "image"]));
    assert_eq!(alias["supported_reasoning_levels"][1]["effort"], "high");
    let native = rows.iter().find(|m| m["slug"] == "gpt-6-codex").unwrap();
    assert_eq!(native["base_instructions"], "native instructions");
    assert_eq!(native["context_window"], 400000);
    assert_eq!(native["max_context_window"], 1000000);
    assert_eq!(native["display_name"], "Native label");
    assert_eq!(native["description"], "Native description");
    assert_eq!(native["supported_reasoning_levels"][0]["description"], "Native high");
    assert!(!rows.iter().any(|m| m["slug"].as_str().unwrap().contains("claude")));
    let mut denied = policy("denied");
    denied.deny_other_models = true;
    let denied_key = h.key(denied).await;
    assert_eq!(h.call("GET", "/backend-api/codex/models", Some(&denied_key), None).await.1["models"], json!([]));
    assert_eq!(h.call_with("GET", "/backend-api/codex/models", &[("cookie", "session=sample")], None).await.0, 401);
}

#[tokio::test]
async fn translated_and_native_context_errors_use_anthropic_compaction_message() {
    for native in [false, true] {
        let h = harness_with(|c| {
            if native {
                c.catalog.wires.insert("llama".into(), vec![Wire::Messages]);
            }
        })
        .await;
        let key = h.key(policy("sample")).await;
        Mock::given(method("POST"))
            .and(path(if native { "/llama/v1/messages" } else { "/llama/v1/chat/completions" }))
            .respond_with(ResponseTemplate::new(400).set_body_json(
                json!({"error":{"type":"invalid_request_error","code":"context_length_exceeded","message":"request rejected"}}),
            ))
            .mount(&h.upstream)
            .await;
        let (status, error) =
            h.call("POST", "/v1/messages", Some(&key), Some(json!({"model":"llama/qwen3","messages":[],"max_tokens":10}))).await;
        assert_eq!(status, 400);
        assert_eq!(error["type"], "error");
        assert_eq!(error["error"]["type"], "invalid_request_error");
        assert_eq!(error["error"]["message"], "prompt is too long");
    }
}

#[tokio::test]
async fn codex_catalog_uses_reachable_alias_targets() {
    let h = harness_with(|c| {
        c.catalog.metadata.insert(
            "llama/qwen3".into(),
            crate::metadata::Override {
                values: crate::metadata::Metadata { max_input_tokens: Some(128000), ..Default::default() },
                tools: Some(true),
                ..Default::default()
            },
        );
    })
    .await;
    let mut p = policy("sample");
    p.aliases.insert("sample-fallback".into(), AliasTargets::Many(vec!["claude/claude-opus-5".into(), "llama/qwen3".into()]));
    let key = h.key(p).await;
    let (status, list) = h.call("GET", "/backend-api/codex/models", Some(&key), None).await;
    assert_eq!(status, 200);
    let alias = list["models"].as_array().unwrap().iter().find(|m| m["slug"] == "sample-fallback").unwrap();
    assert_eq!(alias["context_window"], 128000);
    assert_eq!(alias["shell_type"], "unified_exec");
}

#[tokio::test]
async fn session_exchanges_are_exported_to_clickhouse() {
    let mut h = harness().await;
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
    // A Messages client on a Chat-only provider: the request is translated and streamed back.
    let sse = concat!(
        "data: {\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"Hi \"}}]}\n\n",
        "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"there\"},\"finish_reason\":\"stop\"}]}\n\n",
        "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":9,\"completion_tokens\":2}}\n\n",
        "data: [DONE]\n\n",
    );
    Mock::given(method("POST"))
        .and(path("/llama/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(sse, "text/event-stream"))
        .mount(&h.upstream)
        .await;
    let key = h.key(Policy { name: "local".into(), providers: vec!["llama".into()], ..Default::default() }).await;
    let auth = format!("Bearer {key}");
    let body = json!({"model": "llama/qwen3", "max_tokens": 64, "stream": true, "messages": [{"role": "user", "content": "hello"}]});
    let (status, _) =
        h.call_with("POST", "/v1/messages", &[("authorization", &auth), ("x-claude-code-session-id", "s-1")], Some(body)).await;
    assert_eq!(status, 200);
    // Not a session: an operator's request has no client key.
    let (status, _) = h.call("POST", "/v1/chat/completions", Some(&h.admin), Some(json!({"model": "llama/qwen3", "messages": []}))).await;
    assert_eq!(status, 200);
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    export.shutdown().await;

    let rows = crate::export::testing::inserted_rows(&clickhouse).await;
    assert_eq!(rows.len(), 1, "{rows:?}");
    let row = &rows[0];
    let (logged,): (String,) =
        sqlx::query_as("SELECT session_key FROM request_log WHERE session_key IS NOT NULL").fetch_one(&h.state.db.pool).await.unwrap();
    assert_eq!(row["session_key"], logged);
    assert_eq!(row["session_source"], "claude-code");
    assert_eq!(row["client_endpoint"], "/v1/messages");
    assert_eq!(row["endpoint"], "/v1/chat/completions");
    assert_eq!(row["provider"], "llama");
    assert_eq!(row["account_kind"], "openai-compatible");
    assert_eq!(row["upstream_model"], "qwen3");
    assert_eq!(row["streamed"], true);
    assert_eq!(row["input_tokens"], 9);
    assert_eq!(row["output_text"], "Hi there");
    assert_eq!(row["stop_reason"], "end");
    let request: Value = serde_json::from_str(row["request"].as_str().unwrap()).unwrap();
    assert_eq!(request["messages"][0]["content"], "hello");
    assert_eq!(row["response"], sse);
}

#[tokio::test]
async fn every_account_kind_is_exported_with_or_without_a_session() {
    let mut h = harness().await;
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
    let account = h.codex_account().await;
    let completed =
        json!({"type": "response.completed", "response": {"status": "completed", "usage": {"input_tokens": 3, "output_tokens": 1}}});
    Mock::given(method("POST"))
        .and(path("/backend-api/codex/responses"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(format!("data: {completed}\n\n"), "text/event-stream"))
        .mount(&h.upstream)
        .await;
    let embedding = json!({"object": "list", "data": [{"embedding": [0.5]}], "usage": {"prompt_tokens": 2}});
    Mock::given(method("POST"))
        .and(path("/llama/v1/embeddings"))
        .respond_with(ResponseTemplate::new(200).set_body_json(embedding.clone()))
        .mount(&h.upstream)
        .await;
    Mock::given(method("POST"))
        .and(path("/llama/v1/audio/speech"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(vec![0xff, 0xfb, 0x90, 0x00], "audio/mpeg"))
        .mount(&h.upstream)
        .await;
    Mock::given(method("POST"))
        .and(path("/llama/v1/audio/transcriptions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"text": "hello"})))
        .mount(&h.upstream)
        .await;
    let key = h.key(policy("p")).await;
    let auth = format!("Bearer {key}");
    let headers = [("authorization", auth.as_str())];

    // A pool account, in a session.
    let body = json!({"model": "gpt-6-codex", "stream": true, "instructions": "sys", "input": "hi"});
    assert_eq!(h.call_with("POST", "/v1/responses", &headers, Some(body)).await.0, 200);
    // A provider account, on an endpoint with no session.
    let body = json!({"model": "llama/qwen3", "input": "a sample"});
    assert_eq!(h.call_with("POST", "/v1/embeddings", &headers, Some(body)).await.0, 200);
    // A passthrough whose response is audio.
    let body = json!({"model": "qwen3", "input": "a sample"});
    assert_eq!(h.call_with("POST", "/llama/v1/audio/speech", &headers, Some(body)).await.0, 200);
    // A passthrough whose request streams to the upstream unread.
    let req = Request::builder()
        .method("POST")
        .uri("/llama/v1/audio/transcriptions")
        .header("authorization", &auth)
        .header("content-type", "multipart/form-data; boundary=x")
        .body(Body::from("--x\r\n\r\nbytes\r\n--x--\r\n"))
        .unwrap();
    let resp = router(h.state.clone()).oneshot(req).await.unwrap();
    assert_eq!(resp.status(), 200);
    axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    export.shutdown().await;

    let rows = crate::export::testing::inserted_rows(&clickhouse).await;
    let row = |endpoint: &str| rows.iter().find(|r| r["client_endpoint"] == endpoint).unwrap_or_else(|| panic!("{endpoint}: {rows:?}"));
    assert_eq!(rows.len(), 4, "{rows:?}");

    let pool = row("/v1/responses");
    assert_eq!((pool["account_kind"].as_str(), pool["account_id"].as_str()), (Some("codex"), Some(account.as_str())));
    assert_eq!(pool["upstream_model"], "gpt-6-codex");
    assert_ne!(pool["session_key"], "");

    let embeddings = row("/v1/embeddings");
    assert_eq!(embeddings["account_kind"], "openai-compatible");
    assert_eq!(embeddings["provider"], "llama");
    assert_eq!((embeddings["session_key"].as_str(), embeddings["session_source"].as_str()), (Some(""), Some("")));
    assert_eq!(embeddings["upstream_model"], "qwen3");
    assert_eq!(embeddings["input_tokens"], 2);
    assert_eq!(serde_json::from_str::<Value>(embeddings["request"].as_str().unwrap()).unwrap()["input"], "a sample");
    assert_eq!(serde_json::from_str::<Value>(embeddings["response"].as_str().unwrap()).unwrap(), embedding);

    // Audio: the exact bytes, in base64.
    let speech = row("/v1/audio/speech");
    assert_eq!(speech["account_kind"], "openai-compatible");
    let audio = base64::Engine::encode(&base64::engine::general_purpose::STANDARD, [0xff, 0xfb, 0x90, 0x00]);
    assert_eq!((speech["response"].as_str(), speech["response_encoding"].as_str()), (Some(audio.as_str()), Some("base64")));
    assert_eq!(serde_json::from_str::<Value>(speech["request"].as_str().unwrap()).unwrap()["input"], "a sample");

    // A request that streams to the upstream: kept as it streamed.
    let transcription = row("/v1/audio/transcriptions");
    assert_eq!(transcription["request"], "--x\r\n\r\nbytes\r\n--x--\r\n");
    assert_eq!(transcription["response"], r#"{"text":"hello"}"#);
}

/// The gateway initializes its optional sink before serving either router.
#[tokio::test]
async fn unreachable_nats_does_not_block_proxy_or_admin() {
    use crate::config::NatsConfig;
    use crate::export::{Exporter, nats};
    use std::time::Duration;

    // A bound TCP socket without listen refuses connections and reserves the
    // port, so another test cannot accidentally start a service on it.
    let refused = tokio::net::TcpSocket::new_v4().unwrap();
    refused.bind("127.0.0.1:0".parse().unwrap()).unwrap();
    for url in ["nats://xolotl-nats.invalid:4222".to_string(), format!("nats://{}", refused.local_addr().unwrap())] {
        let mut h = harness_with(|cfg| cfg.export.nats = Some(NatsConfig { url, ..Default::default() })).await;
        let cfg = h.state.cfg.export.nats.clone().unwrap();
        let sink = tokio::time::timeout(Duration::from_secs(1), nats::start(cfg, None))
            .await
            .expect("unreachable export must not delay gateway startup")
            .unwrap();
        let export = Exporter::new(&crate::export::testing::spool(), 1 << 30, vec![sink]).unwrap();
        h.state.export = Some(export.clone());
        Mock::given(method("POST"))
            .and(path("/llama/v1/chat/completions"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"choices": [], "usage": {"prompt_tokens": 3}})))
            .expect(1)
            .mount(&h.upstream)
            .await;
        let key = h.key(Policy { name: "local".into(), providers: vec!["llama".into()], ..Default::default() }).await;
        let requests = async {
            assert_eq!(h.call("GET", "/admin/keys", Some(&h.admin), None).await.0, 200);
            assert_eq!(h.call("POST", "/v1/chat/completions", Some(&key), Some(json!({"model": "qwen3", "messages": []}))).await.0, 200);
        };
        tokio::time::timeout(Duration::from_secs(2), requests).await.expect("requests remain available");
        tokio::time::timeout(Duration::from_secs(2), async {
            while export.spool().used() == 0 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the proxy exchange waits in the export spool");
        export.shutdown().await;
    }
}

#[tokio::test]
async fn account_priority_decimal_roundtrips_and_validates_signed_range() {
    let h = harness().await;
    let id = h.codex_account().await;
    let path = format!("/admin/accounts/{id}/priority");
    for value in [i64::MIN, i64::MAX, 9_007_199_254_740_993, -9_007_199_254_740_993, 0] {
        let (status, saved) = h.call("POST", &path, Some(&h.admin), Some(json!({"priority": value.to_string()}))).await;
        assert_eq!(status, 200, "{saved}");
        assert_eq!(saved["priority_decimal"], value.to_string());
        assert_eq!(h.state.db.get_account(&id).await.unwrap().unwrap().priority, value);
        let (_, listed) = h.call("GET", "/admin/accounts", Some(&h.admin), None).await;
        assert_eq!(listed[0]["priority_decimal"], value.to_string());
        assert_eq!(listed[0]["priority"].as_i64(), Some(value), "CLI numeric response preserved");
    }
    for value in ["9223372036854775808", "-9223372036854775809", "1.5", "1e3", "", "-", "+1"] {
        let (status, error) = h.call("POST", &path, Some(&h.admin), Some(json!({"priority": value}))).await;
        assert_eq!(status, 400, "{value}: {error}");
        assert!(error.to_string().contains("whole number"));
        assert_eq!(h.state.db.get_account(&id).await.unwrap().unwrap().priority, 0, "invalid input must not mutate");
    }
    let (status, _) = h.call("POST", &path, Some(&h.admin), Some(json!({"priority": i64::MAX}))).await;
    assert_eq!(status, 200, "CLI numeric request preserved");
    assert_eq!(h.state.db.get_account(&id).await.unwrap().unwrap().priority, i64::MAX);
}
