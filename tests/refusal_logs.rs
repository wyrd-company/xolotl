//! What the operator reads when the request log can't take the refusal of a
//! held conversation. This file is its own process with one test, so that its
//! global subscriber sees every event; see `policy_logs.rs`.

#[path = "common/gateway.rs"]
mod gateway;

use std::collections::BTreeMap;
use std::sync::Arc;

use axum::body::Body;
use axum::http::Request;
use serde_json::{Value, json};
use tower::ServiceExt;
use xolotl::config::Config;
use xolotl::db::Db;
use xolotl::keys::IssueRequest;
use xolotl::policy::Policy;
use xolotl::secrets::{MemoryStore, Secrets};
use xolotl::server::router;

#[tokio::test]
async fn the_log_names_a_refusal_that_could_not_be_saved() {
    let logs = gateway::Logs::capture();
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("state.db");
    let secrets: Secrets = Arc::new(MemoryStore::default());
    secrets.put("admin", json!({"token": "boot"}).as_object().unwrap().clone()).await.unwrap();
    let mut cfg = Config::default();
    cfg.catalog.static_models = BTreeMap::from([("codex".to_string(), vec!["gpt-6-codex".to_string()])]);
    let s = gateway::state(cfg, secrets.clone(), Db::open(&file).await.unwrap()).await;
    s.keys.reload().await.unwrap();
    let dev = Policy { name: "dev".into(), providers: vec!["codex".into()], ..Default::default() };
    s.keys.put_policy(dev, &s.catalog.known_providers(), &Default::default()).await.unwrap();
    s.keys.issue(IssueRequest { policy: "dev".into(), name: "agents".into(), ..Default::default() }).await.unwrap();
    let key = secrets.get("keys/dev/agents").await.unwrap().unwrap()["api_key"].as_str().unwrap().to_string();

    let call = async |method: &str, uri: &str, key: &str, body: Value| {
        let req = Request::builder().method(method).uri(uri).header("authorization", format!("Bearer {key}"));
        let req = req.header("content-type", "application/json").header("session-id", "conversation");
        router(s.clone()).oneshot(req.body(Body::from(body.to_string())).unwrap()).await.unwrap().status().as_u16()
    };
    let mut headers = axum::http::HeaderMap::new();
    headers.insert("session-id", "conversation".parse().unwrap());
    let session = xolotl::context::resolve(&headers, &json!({})).unwrap().key;
    let hold = json!({
        "client_id": "dev/agents", "session_key": session, "reason": "Held by budget", "reopens_at": 2_000_000_000,
        "quiet_since_ms": xolotl::holds::now_ms()
    });
    assert_eq!(call("PUT", "/admin/holds/a", "boot", hold).await, 200);

    let disk = sqlx::SqlitePool::connect(&format!("sqlite://{}", file.display())).await.unwrap();
    let full = "CREATE TRIGGER full BEFORE INSERT ON request_log BEGIN SELECT RAISE(ABORT, 'the disk is full'); END";
    sqlx::query(full).execute(&disk).await.unwrap();
    assert_eq!(call("POST", "/codex/v1/responses", &key, json!({"model": "gpt-6-codex", "input": []})).await, 429, "it stops all the same");
    let line = logs.line("before it was saved");
    assert!(line.contains("ERROR") && line.contains("hold=a") && line.contains("client=dev/agents"), "{line}");
}
