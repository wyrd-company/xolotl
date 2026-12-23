#![cfg(unix)]

use serde_json::json;
use tokio::process::Command;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

async fn list(server: &MockServer, resource: &str, timezone: &str) -> String {
    let output = Command::new(env!("CARGO_BIN_EXE_xolotl"))
        .args([resource, "list", "--url", &server.uri(), "--token", "test"])
        .env("TZ", timezone)
        .env("TOKIO_WORKER_THREADS", "2")
        .output()
        .await
        .unwrap();
    assert!(output.status.success(), "{resource} list with TZ={timezone}: {}", String::from_utf8_lossy(&output.stderr));
    String::from_utf8(output.stdout).unwrap()
}

#[tokio::test]
async fn lists_rfc3339_and_unix_timestamps_in_the_cli_process_timezone() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/admin/keys"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([{
            "client_id": "dev/laptop",
            "policy": "dev",
            "created_at": "2026-01-01T01:02:03Z",
            "expires_at": "2026-07-01T01:02:03.456+00:00",
        }])))
        .expect(2)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/admin/accounts"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([{
            "id": "account",
            "cooldown_until": "2026-07-01T01:02:03Z".parse::<jiff::Timestamp>().unwrap().as_second(),
        }])))
        .expect(2)
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/admin/providers"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([])))
        .expect(2)
        .mount(&server)
        .await;

    for (timezone, rotated, expires) in
        [("UTC", "2026-01-01 01:02", "2026-07-01 01:02"), ("America/Los_Angeles", "2025-12-31 17:02", "2026-06-30 18:02")]
    {
        let keys = list(&server, "keys", timezone).await;
        assert!(keys.contains(rotated) && keys.contains(expires), "{timezone}: {keys}");
        let accounts = list(&server, "accounts", timezone).await;
        assert!(accounts.contains(&format!("cool→{expires}")), "{timezone}: {accounts}");
    }
}
