use std::time::Duration;

use super::budget::Gateway;
use super::*;
use crate::holds::{Holds, now_ms};

const CLAUDE: &str = "/claude/v1/messages";
const CODEX: &str = "/codex/v1/responses";
const LLAMA: &str = "/llama/v1/chat/completions";

/// The digest a budget service works out for a conversation's ID.
fn digest(header: &str, id: &str) -> String {
    let mut headers = HeaderMap::new();
    headers.insert(axum::http::HeaderName::from_bytes(header.as_bytes()).unwrap(), id.parse().unwrap());
    crate::context::resolve(&headers, &json!({})).unwrap().key
}

fn claude(id: &str) -> String {
    digest("x-claude-code-session-id", id)
}

fn codex(id: &str) -> String {
    digest("session-id", id)
}

fn hold(id: &str, session: &str) -> Value {
    json!({
        "id": id, "client_id": "dev/client", "session_key": session, "reason": "This epic has used its share",
        "reopens_at": now() + 3723, "quiet_since_ms": now_ms()
    })
}

/// A hold that a hook asks for before its turn has sent anything.
fn from_hook(id: &str, session: &str, until_ms: i64) -> Value {
    let mut hold = with(hold(id, session), "wait_until_ms", until_ms);
    hold.as_object_mut().unwrap().remove("quiet_since_ms");
    hold
}

fn with(mut hold: Value, field: &str, value: i64) -> Value {
    hold[field] = json!(value);
    hold
}

impl Gateway {
    /// Send one hold; returns what became of it.
    async fn put(&self, hold: Value) -> String {
        let uri = format!("/admin/holds/{}", hold["id"].as_str().unwrap());
        self.ask("PUT", &uri, Some(hold)).await["holds"][0]["status"].as_str().unwrap().to_string()
    }

    /// A model request with the headers a coding agent sends.
    async fn turn(&self, uri: &str, headers: &[(&str, &str)]) -> (u16, Value) {
        turn(&self.h.state, &self.agent, uri, headers).await
    }

    async fn upstream_requests(&self) -> usize {
        self.h.upstream.received_requests().await.unwrap().len()
    }

    async fn upstream_has(&self, n: usize) {
        until(async || self.upstream_requests().await >= n).await;
    }

    /// Keep the state in a file, where a writer blocks others and no reader.
    async fn on_disk(&mut self, dir: &std::path::Path) -> crate::db::Db {
        self.h.state.db = Db::open(&dir.join("state.db")).await.unwrap();
        self.h.state.db.clone()
    }

    async fn saved(&self) -> usize {
        self.h.state.db.refusals_after(0).await.unwrap().len()
    }

    /// Rows of the request log, which is written after the answer.
    async fn logged(&self, n: i64) {
        until(async || {
            let rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM request_log").fetch_one(&self.h.state.db.pool).await.unwrap();
            rows >= n
        })
        .await;
    }

    /// The gateway after a restart: only the database is left.
    async fn restart(&mut self) {
        self.h.state.holds = Arc::new(Holds::default());
        self.h.state.holds.seed(&self.h.state.db).await.unwrap();
    }
}

async fn turn(state: &AppState, key: &str, uri: &str, headers: &[(&str, &str)]) -> (u16, Value) {
    let model = match uri {
        CODEX => "gpt-6-codex",
        LLAMA => "qwen3",
        _ => "claude-opus-5",
    };
    let mut req = Request::builder().method("POST").uri(uri).header("authorization", format!("Bearer {key}"));
    for (k, v) in headers {
        req = req.header(*k, *v);
    }
    let body = json!({"model": model, "input": [], "messages": [{"role": "user", "content": "hello"}]});
    let resp = router(state.clone()).oneshot(req.body(Body::from(body.to_string())).unwrap()).await.unwrap();
    let mut answer = json!({"retry-after": resp.headers().get("retry-after").map(|v| v.to_str().unwrap())});
    let status = resp.status().as_u16();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    answer["body"] = serde_json::from_slice(&bytes).unwrap_or_default();
    (status, answer)
}

async fn until(mut done: impl AsyncFnMut() -> bool) {
    tokio::time::timeout(Duration::from_secs(10), async {
        while !done().await {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("within ten seconds");
}

#[tokio::test]
async fn only_the_budget_scope_changes_holds() {
    let g = Gateway::new(Duration::ZERO).await;
    g.needs_budget_scope("PUT", "/admin/holds", Some(json!({"holds": []}))).await;
    g.needs_budget_scope("PUT", "/admin/holds/a", Some(hold("a", &codex("conversation")))).await;
    g.needs_budget_scope("DELETE", "/admin/holds/a", None).await;
}

#[tokio::test]
async fn a_held_conversation_is_refused_and_the_others_on_the_key_are_served() {
    let g = Gateway::new(Duration::ZERO).await;
    for (uri, header, session, error) in [
        (CLAUDE, "x-claude-code-session-id", claude("conversation"), "rate_limit_error"),
        (CODEX, "session-id", codex("conversation"), "usage_limit_reached"),
    ] {
        let hold = hold(uri, &session);
        assert_eq!(g.ask("PUT", "/admin/holds", Some(json!({"holds": [hold]}))).await["holds"], json!([{"id": uri, "status": "held"}]));
        let before = g.upstream_requests().await;
        let (status, refused) = g.turn(uri, &[(header, "conversation")]).await;
        assert_eq!((status, refused["body"]["error"]["type"].as_str()), (429, Some(error)), "{refused}");
        assert!(refused["body"]["error"]["message"].as_str().unwrap().starts_with("This epic has used its share"));
        if uri == CLAUDE {
            let wait: i64 = refused["retry-after"].as_str().unwrap().parse().unwrap();
            assert!((3700..=3723).contains(&wait), "{refused}");
        } else {
            assert_eq!(refused["retry-after"], Value::Null, "Codex would wait in silence");
            assert_eq!(refused["body"]["error"]["resets_at"], hold["reopens_at"]);
        }
        assert_eq!(g.upstream_requests().await, before, "nothing was sent on");
        assert_eq!(g.turn(uri, &[(header, "another")]).await.0, 200);
        assert_eq!(g.upstream_requests().await, before + 1);
    }
    g.ask("DELETE", "/admin/holds/none", None).await;
    assert_eq!(g.turn(CODEX, &[("session-id", "conversation")]).await.0, 429, "removing another hold changes nothing");
    g.ask("PUT", "/admin/holds", Some(json!({"holds": []}))).await;
    assert_eq!(g.turn(CODEX, &[("session-id", "conversation")]).await.0, 200);
}

#[tokio::test]
async fn a_hold_that_crosses_a_request_in_flight_leaves_the_turn_alone() {
    let g = Gateway::new(Duration::from_millis(400)).await;
    let session = codex("conversation");
    let quiet = now_ms();
    let (state, key) = (g.h.state.clone(), g.agent.clone());
    let first =
        tokio::spawn(async move { turn(&state, &key, CODEX, &[("session-id", "conversation"), ("thread-id", "conversation")]).await });
    g.upstream_has(1).await;
    assert_eq!(g.put(with(hold("a", &session), "quiet_since_ms", quiet)).await, "busy", "a request is in flight");
    assert_eq!(first.await.unwrap().0, 200);
    assert_eq!(g.put(with(hold("a", &session), "quiet_since_ms", quiet)).await, "busy", "one finished after the quiet time");
    assert_eq!(g.turn(CODEX, &[("session-id", "conversation")]).await.0, 200, "the turn's second request");
    assert_eq!(g.put(with(hold("b", &session), "quiet_since_ms", now_ms())).await, "held", "the turn is over");
    assert_eq!(g.turn(CODEX, &[("session-id", "conversation")]).await.0, 429);
}

/// A Codex turn between two of its requests has nothing in flight.
#[tokio::test]
async fn a_hold_that_does_not_say_when_the_turn_began_is_refused() {
    let g = Gateway::new(Duration::ZERO).await;
    let own = [("session-id", "conversation")];
    assert_eq!(g.turn(CODEX, &own).await.0, 200);
    let mut neither = hold("a", &codex("conversation"));
    neither.as_object_mut().unwrap().remove("quiet_since_ms");
    for (uri, body) in [("/admin/holds/a", neither.clone()), ("/admin/holds", json!({"holds": [neither]}))] {
        let (status, answer) = g.h.call("PUT", uri, Some(&g.budget), Some(body)).await;
        let message = answer["error"]["message"].as_str().unwrap();
        assert!(status == 400 && message.contains("quiet_since_ms") && message.contains("wait_until_ms"), "{status} {answer}");
    }
    assert_eq!(g.turn(CODEX, &own).await.0, 200, "the turn's second request");
}

#[tokio::test]
async fn a_request_is_in_flight_until_its_answer_has_been_read() {
    let g = Gateway::new(Duration::ZERO).await;
    let req = Request::builder()
        .method("POST")
        .uri(CODEX)
        .header("authorization", format!("Bearer {}", g.agent))
        .header("session-id", "conversation")
        .body(Body::from(json!({"model": "gpt-6-codex", "input": []}).to_string()))
        .unwrap();
    let resp = router(g.h.state.clone()).oneshot(req).await.unwrap();
    assert_eq!(resp.status(), 200);
    assert_eq!(g.put(hold("a", &codex("conversation"))).await, "busy", "the headers are there and the answer is not");
    drop(resp);
    assert_eq!(g.put(hold("a", &codex("conversation"))).await, "held", "the client left");
}

#[tokio::test]
async fn subagents_keep_working_while_their_conversation_is_held() {
    let g = Gateway::new(Duration::from_millis(300)).await;
    let claude_child = [("x-claude-code-session-id", "conversation"), ("x-claude-code-agent-id", "child")];
    let codex_child = [("session-id", "conversation"), ("thread-id", "child"), ("x-codex-parent-thread-id", "conversation")];
    for (uri, session, child, own) in [
        (CLAUDE, claude("conversation"), &claude_child[..], &[("x-claude-code-session-id", "conversation")][..]),
        (CODEX, codex("conversation"), &codex_child[..], &[("session-id", "conversation"), ("thread-id", "conversation")][..]),
    ] {
        let quiet = now_ms();
        let (state, key) = (g.h.state.clone(), g.agent.clone());
        let before = g.upstream_requests().await;
        let child_headers: Vec<(&'static str, &'static str)> = child.to_vec();
        let running = tokio::spawn(async move { turn(&state, &key, uri, &child_headers).await });
        g.upstream_has(before + 1).await;
        assert_eq!(
            g.put(with(hold(uri.trim_start_matches('/').split('/').next().unwrap(), &session), "quiet_since_ms", quiet)).await,
            "held"
        );
        assert_eq!(running.await.unwrap().0, 200, "a child's request in flight neither counts nor stops");
        assert_eq!(g.turn(uri, child).await.0, 200, "a child's next request");
        assert_eq!(g.turn(uri, own).await.0, 429, "the conversation's own");
    }
}

/// Grok sends a session too, and doesn't tell its subagents from itself.
#[tokio::test]
async fn sessions_of_other_clients_are_not_held() {
    let g = Gateway::new(Duration::ZERO).await;
    let headers = [("x-grok-session-id", "conversation")];
    assert_eq!(g.put(hold("a", &digest("x-grok-session-id", "conversation"))).await, "held");
    assert_eq!(g.turn(CODEX, &headers).await.0, 200);
    g.logged(1).await;
    let ended: Option<i64> = sqlx::query_scalar("SELECT own_finished_ms FROM request_log").fetch_one(&g.h.state.db.pool).await.unwrap();
    assert_eq!(ended, None, "nor followed");
}

#[tokio::test]
async fn counting_tokens_is_not_a_turn() {
    let g = Gateway::new(Duration::ZERO).await;
    assert_eq!(g.put(hold("a", &claude("conversation"))).await, "held");
    assert_eq!(g.turn("/claude/v1/messages/count_tokens", &[("x-claude-code-session-id", "conversation")]).await.0, 200);
}

/// Claude Code drops the request that suggests a next message, and runs its
/// hook at once. Here the hook's hold reaches xolotl first.
#[tokio::test]
async fn a_hook_s_hold_is_taken_up_when_the_dropped_suggestion_is_seen_late() {
    let g = Gateway::new(Duration::from_secs(20)).await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let app = router(g.h.state.clone());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let request = reqwest::Client::new()
        .post(format!("{base}{CLAUDE}"))
        .bearer_auth(&g.agent)
        .header("x-claude-code-session-id", "conversation")
        .json(&json!({"model": "claude-opus-5", "messages": [{"role": "user", "content": "suggest"}]}));
    let suggestion = tokio::spawn(request.send());
    g.upstream_has(1).await;

    let hook_waits_until = now_ms() + 5_000;
    let from_hook = from_hook("a", &claude("conversation"), hook_waits_until);
    let drop_it = async {
        tokio::time::sleep(Duration::from_millis(200)).await;
        // Dropping the request closes its connection.
        suggestion.abort();
    };
    let (status, ()) = tokio::join!(g.put(from_hook), drop_it);
    assert_eq!(status, "held");
    assert!(now_ms() < hook_waits_until, "taken up before the hook stops waiting");
    assert_eq!(g.turn(CLAUDE, &[("x-claude-code-session-id", "conversation")]).await.0, 429, "the turn's first request");
}

#[tokio::test]
async fn a_hook_s_hold_that_still_waits_is_late_once_a_later_change_clears_it() {
    let g = Gateway::new(Duration::from_secs(20)).await;
    let session = claude("conversation");
    for (nth, clear) in ["DELETE", "PUT"].into_iter().enumerate() {
        let (state, key) = (g.h.state.clone(), g.agent.clone());
        let running = tokio::spawn(async move { turn(&state, &key, CLAUDE, &[("x-claude-code-session-id", "conversation")]).await });
        g.upstream_has(nth + 1).await;
        let later = async {
            tokio::time::sleep(Duration::from_millis(100)).await;
            match clear {
                "DELETE" => g.ask("DELETE", "/admin/holds/a", None).await,
                _ => g.ask("PUT", "/admin/holds", Some(json!({"holds": []}))).await,
            };
            running.abort();
        };
        let (status, ()) = tokio::join!(g.put(from_hook("a", &session, now_ms() + 5_000)), later);
        assert_eq!(status, "late", "cleared with {clear}");
        assert!(g.h.state.holds.admit("dev/client", &session).is_ok(), "the conversation goes on after {clear}");
    }
}

#[tokio::test]
async fn a_hook_s_hold_is_rejected_once_the_hook_stops_waiting_and_renewed_once_it_is_held() {
    let g = Gateway::new(Duration::ZERO).await;
    let session = codex("conversation");
    let own = [("session-id", "conversation")];
    assert_eq!(g.put(from_hook("late", &session, now_ms() - 1)).await, "late");
    assert_eq!(g.turn(CODEX, &own).await.0, 200, "the turn has gone ahead");
    let held = with(with(hold("a", &session), "quiet_since_ms", now_ms()), "wait_until_ms", now_ms() + 100);
    assert_eq!(g.put(held.clone()).await, "held");
    tokio::time::sleep(Duration::from_millis(120)).await;
    let set = json!({"holds": [held]});
    assert_eq!(g.ask("PUT", "/admin/holds", Some(set)).await["holds"], json!([{"id": "a", "status": "held"}]));
    assert_eq!(g.turn(CODEX, &own).await.0, 429);
}

#[tokio::test]
async fn each_refusal_is_reported_once_also_after_a_restart() {
    let mut g = Gateway::new(Duration::ZERO).await;
    let own = [("x-claude-code-session-id", "conversation")];
    let session = claude("conversation");
    let from = now_ms();
    assert_eq!(g.put(hold("a", &session)).await, "held");
    for _ in 0..2 {
        assert_eq!(g.turn(CLAUDE, &own).await.0, 429);
    }
    let refusals = g.ask("PUT", "/admin/holds", Some(json!({"holds": []}))).await["refusals"].as_array().unwrap().clone();
    assert_eq!(refusals.len(), 2, "both were saved before their answers");
    let id = refusals[1]["id"].as_i64().unwrap();
    assert!(refusals[0]["id"].as_i64().unwrap() < id, "oldest first");
    let at = refusals[1]["refused_at_ms"].as_i64().unwrap();
    assert!((from..=now_ms()).contains(&at));
    assert_eq!(
        refusals[1],
        json!({
            "id": id, "hold_id": "a", "client_id": "dev/client", "session_key": session,
            "provider": "claude", "model": "claude-opus-5", "refused_at_ms": at
        })
    );
    for uri in [format!("/admin/holds?refusals_after={id}"), "/admin/holds?refusals_after=0".into()] {
        let expected = if uri.ends_with("=0") { 2 } else { 0 };
        assert_eq!(g.ask("PUT", &uri, Some(json!({"holds": []}))).await["refusals"].as_array().unwrap().len(), expected);
    }

    // The service names the last one it has. What was refused since, it learns from either side of a restart.
    assert_eq!(g.put(hold("b", &session)).await, "held");
    assert_eq!(g.turn(CLAUDE, &own).await.0, 429);
    g.restart().await;
    assert_eq!(g.turn(CLAUDE, &own).await.0, 200, "a restart lets everything go");
    let answer = g.ask("DELETE", &format!("/admin/holds/b?refusals_after={id}"), None).await;
    assert_eq!((answer["holds"].clone(), answer["refusals"].as_array().unwrap().len()), (json!([]), 1));
    assert_eq!(answer["refusals"][0]["hold_id"], "b");
}

#[tokio::test]
async fn a_refusal_is_saved_before_the_client_has_its_answer() {
    let dir = tempfile::tempdir().unwrap();
    let mut g = Gateway::new(Duration::ZERO).await;
    let db = g.on_disk(dir.path()).await;
    assert_eq!(g.put(hold("a", &codex("conversation"))).await, "held");
    let writer = db.pool.begin_with("BEGIN IMMEDIATE").await.unwrap();
    let (state, key) = (g.h.state.clone(), g.agent.clone());
    let refused = tokio::spawn(async move { turn(&state, &key, CODEX, &[("session-id", "conversation")]).await });
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(!refused.is_finished(), "no answer while the refusal can't be saved");
    assert_eq!(g.saved().await, 0);
    writer.commit().await.unwrap();
    assert_eq!(refused.await.unwrap().0, 429);
    g.restart().await;
    let answer = g.ask("PUT", "/admin/holds?refusals_after=0", Some(json!({"holds": []}))).await;
    assert_eq!(answer["refusals"][0]["hold_id"], "a", "there as soon as the client has the answer, also after a restart");
}

#[tokio::test]
async fn a_held_conversation_stops_when_its_refusal_cannot_be_saved() {
    let dir = tempfile::tempdir().unwrap();
    let mut g = Gateway::new(Duration::ZERO).await;
    let db = g.on_disk(dir.path()).await;
    let own = [("session-id", "conversation")];
    assert_eq!(g.put(hold("a", &codex("conversation"))).await, "held");

    let writer = db.pool.begin_with("BEGIN IMMEDIATE").await.unwrap();
    let asked = std::time::Instant::now();
    assert_eq!(g.turn(CODEX, &own).await.0, 429);
    assert!((1.0..3.0).contains(&asked.elapsed().as_secs_f64()), "it waited {:?} for the blocked log", asked.elapsed());
    assert_eq!(g.saved().await, 0);
    writer.commit().await.unwrap();
    until(async || g.saved().await == 1).await;

    let full = "CREATE TRIGGER full BEFORE INSERT ON request_log BEGIN SELECT RAISE(ABORT, 'the disk is full'); END";
    sqlx::query(full).execute(&db.pool).await.unwrap();
    assert_eq!(g.turn(CODEX, &own).await.0, 429);
    assert_eq!(g.saved().await, 1);
}

#[tokio::test]
async fn a_restart_does_not_forget_which_conversations_have_begun_a_turn() {
    let mut g = Gateway::new(Duration::ZERO).await;
    let quiet = now_ms() - 1;
    assert_eq!(g.turn(CODEX, &[("session-id", "active")]).await.0, 200);
    assert_eq!(g.turn(CODEX, &[("session-id", "idle"), ("thread-id", "child")]).await.0, 200);
    assert_eq!(g.put(hold("a", &codex("refused"))).await, "held");
    assert_eq!(g.turn(CODEX, &[("session-id", "refused")]).await.0, 429);
    g.logged(3).await;
    g.restart().await;
    let since = |id: &str, session: &str| with(hold(id, &codex(session)), "quiet_since_ms", quiet);
    assert_eq!(g.put(since("a", "active")).await, "busy");
    assert_eq!(g.put(since("b", "idle")).await, "held", "a subagent's request does not count");
    assert_eq!(g.put(since("c", "refused")).await, "held", "nor does a refused one");
    assert_eq!(g.put(with(hold("d", &codex("active")), "quiet_since_ms", now_ms())).await, "held");
}

/// On a provider account, where a logged request counts without an account of a pool.
#[tokio::test]
async fn a_refusal_counts_in_reports_and_against_no_limit() {
    let mut g = Gateway::new(Duration::ZERO).await;
    Mock::given(path(LLAMA)).respond_with(ResponseTemplate::new(200).set_body_json(json!({"choices": []}))).mount(&g.h.upstream).await;
    g.h.save(Policy { limits: Limits { requests_per_day: Some(1), ..Default::default() }, ..policy("dev") }).await;
    let own = [("session-id", "conversation")];
    assert_eq!(g.put(hold("a", &codex("conversation"))).await, "held");
    for _ in 0..2 {
        assert_eq!(g.turn(LLAMA, &own).await.1["body"]["error"]["type"], "usage_limit_reached", "the hold, and not the limit");
    }
    g.logged(2).await;
    assert_eq!(g.h.state.limiter.consumption("dev/client", now()).requests_per_day, 0);
    let replayed = Limiter::default();
    replayed.seed(&g.h.state.db, now()).await.unwrap();
    assert_eq!(replayed.consumption("dev/client", now()).requests_per_day, 0, "nor after a restart");
    g.h.state.limiter = Arc::new(replayed);
    g.ask("DELETE", "/admin/holds/a", None).await;
    assert_eq!(g.turn(LLAMA, &own).await.0, 200);
    g.logged(3).await;
    let replayed = Limiter::default();
    replayed.seed(&g.h.state.db, now()).await.unwrap();
    assert_eq!(replayed.consumption("dev/client", now()).requests_per_day, 1, "the one that was served does");

    let errors = g.h.state.db.recent_errors(5).await.unwrap();
    assert_eq!(errors.iter().map(|e| e.hold_id.as_deref()).collect::<Vec<_>>(), [Some("a"), Some("a")]);
}

#[tokio::test]
async fn an_id_that_holds_another_conversation_is_a_conflict() {
    let g = Gateway::new(Duration::ZERO).await;
    let (first, second) = (hold("same", &codex("first")), hold("same", &codex("second")));
    assert_eq!(g.put(first).await, "held");
    for (uri, body) in [("/admin/holds/same", second.clone()), ("/admin/holds", json!({"holds": [second]}))] {
        let (status, answer) = g.h.call("PUT", uri, Some(&g.budget), Some(body)).await;
        assert_eq!(status, 409, "{uri}: {answer}");
        assert!(answer["error"]["message"].as_str().unwrap().contains("another conversation"), "{answer}");
        assert_eq!(g.turn(CODEX, &[("session-id", "first")]).await.0, 429, "its hold stands");
        assert_eq!(g.turn(CODEX, &[("session-id", "second")]).await.0, 200);
    }
}

#[tokio::test]
async fn holds_that_cannot_be_right_are_refused_and_change_nothing() {
    let g = Gateway::new(Duration::ZERO).await;
    let session = codex("conversation");
    assert_eq!(g.put(hold("a", &session)).await, "held");
    let twice = json!({"holds": [hold("b", &session), hold("c", &session)]});
    for (uri, body) in [
        ("/admin/holds", twice),
        ("/admin/holds", json!({"holds": [hold("b", "conversation")]})),
        ("/admin/holds/b", hold("c", &codex("other"))),
    ] {
        let (status, answer) = g.h.call("PUT", uri, Some(&g.budget), Some(body)).await;
        assert_eq!(status, 400, "{answer}");
        assert!(answer["error"]["message"].is_string());
    }
    let mut unknown = hold("b", &codex("other"));
    unknown["quiet_since"] = json!(1);
    assert_eq!(g.h.call("PUT", "/admin/holds/b", Some(&g.budget), Some(unknown)).await.0, 422, "a misspelled field is not ignored");
    assert_eq!(g.turn(CODEX, &[("session-id", "conversation")]).await.0, 429, "the hold there was still stands");
    let mut from_url = hold("b", &codex("other"));
    from_url.as_object_mut().unwrap().remove("id");
    assert_eq!(g.ask("PUT", "/admin/holds/b", Some(from_url)).await["holds"], json!([{"id": "b", "status": "held"}]));
}

#[tokio::test]
async fn every_holds_answer_carries_now_ms_taken_after_waiting_and_reading_refusals() {
    use std::sync::atomic::{AtomicI64, Ordering};

    let mut g = Gateway::new(Duration::ZERO).await;
    let clock = Arc::new(AtomicI64::new(1_700_000_000_000));
    let clock_fn = clock.clone();
    g.h.state.holds = Arc::new(Holds::with_clock(move || clock_fn.load(Ordering::SeqCst)));

    let session = claude("conversation");
    let put_one = g.ask("PUT", "/admin/holds/a", Some(with(hold("a", &session), "quiet_since_ms", 1_700_000_000_000))).await;
    assert_eq!(put_one["now_ms"], json!(1_700_000_000_000_i64));

    clock.store(1_700_000_001_234, Ordering::SeqCst);
    assert_eq!(g.turn(CLAUDE, &[("x-claude-code-session-id", "conversation")]).await.0, 429);

    clock.store(1_700_000_005_000, Ordering::SeqCst);
    let set_ans = g.ask("PUT", "/admin/holds?refusals_after=0", Some(json!({"holds": []}))).await;
    assert_eq!(set_ans["now_ms"], json!(1_700_000_005_000_i64));
    assert_eq!(set_ans["refusals"][0]["refused_at_ms"], json!(1_700_000_001_234_i64));

    // DELETE also returns now_ms (the safe way to take a first or post-failure clock reading).
    clock.store(1_700_000_009_000, Ordering::SeqCst);
    let del_ans = g.ask("DELETE", "/admin/holds/unused", None).await;
    assert_eq!(del_ans["now_ms"], json!(1_700_000_009_000_i64));

    // When PUT waits for an in-flight request, now_ms is taken after the wait finishes.
    let mut g_wait = Gateway::new(Duration::from_millis(200)).await;
    let wait_clock = Arc::new(AtomicI64::new(1_800_000_000_000));
    let wf = wait_clock.clone();
    g_wait.h.state.holds = Arc::new(Holds::with_clock(move || wf.load(Ordering::SeqCst)));
    let (state, key) = (g_wait.h.state.clone(), g_wait.agent.clone());
    let running = tokio::spawn(async move { turn(&state, &key, CLAUDE, &[("x-claude-code-session-id", "conversation")]).await });
    g_wait.upstream_has(1).await;
    wait_clock.store(1_800_000_000_100, Ordering::SeqCst);
    let advance = async {
        tokio::time::sleep(Duration::from_millis(50)).await;
        wait_clock.store(1_800_000_000_400, Ordering::SeqCst);
        assert_eq!(running.await.unwrap().0, 200);
    };
    let ((status, answer), ()) = tokio::join!(
        g_wait.h.call("PUT", "/admin/holds/w", Some(&g_wait.budget), Some(from_hook("w", &session, 1_800_000_005_000))),
        advance
    );
    assert_eq!(status, 200);
    assert_eq!(answer["holds"][0]["status"], "held");
    assert_eq!(answer["now_ms"], json!(1_800_000_000_400_i64), "now_ms is taken after the wait settles");

    // When the clock advances while the refusal query runs, now_ms reflects the time AFTER the query.
    let dir = tempfile::tempdir().unwrap();
    let db = g.on_disk(dir.path()).await;
    let max_conns = db.pool.options().get_max_connections();
    let mut held_conns = Vec::with_capacity(max_conns as usize);
    for _ in 0..max_conns {
        held_conns.push(db.pool.acquire().await.unwrap());
    }
    clock.store(1_700_000_010_000, Ordering::SeqCst);
    let release_after_advance = async {
        tokio::time::sleep(Duration::from_millis(50)).await;
        clock.store(1_700_000_010_500, Ordering::SeqCst);
        drop(held_conns);
    };
    let ((status, query_ans), ()) =
        tokio::join!(g.h.call("DELETE", "/admin/holds/unused?refusals_after=0", Some(&g.budget), None), release_after_advance);
    assert_eq!(status, 200);
    assert_eq!(query_ans["now_ms"], json!(1_700_000_010_500_i64), "now_ms is taken after reading refusals");
}

#[tokio::test]
async fn each_refusal_is_tied_to_its_turn_by_hold_id_across_turn_boundaries() {
    use std::sync::atomic::{AtomicI64, Ordering};

    // When a caller gives each turn its own hold and ends it with that turn, each refusal is
    // tied unambiguously to its turn by hold_id across a 10 ms boundary and a delayed poll.
    let mut g = Gateway::new(Duration::ZERO).await;
    let xolotl_clock = Arc::new(AtomicI64::new(1_700_000_000_000));
    let cf = xolotl_clock.clone();
    g.h.state.holds = Arc::new(Holds::with_clock(move || cf.load(Ordering::SeqCst)));
    let session = claude("conversation");
    let own = [("x-claude-code-session-id", "conversation")];

    // Turn 1 refused under hold "turn-1" at t = 100.
    xolotl_clock.store(1_700_000_000_100, Ordering::SeqCst);
    assert_eq!(g.put(with(hold("turn-1", &session), "quiet_since_ms", 1_700_000_000_100)).await, "held");
    assert_eq!(g.turn(CLAUDE, &own).await.0, 429);

    // Turn 2 begins 10 ms later and is refused under its own hold ID "turn-2" at t = 120.
    xolotl_clock.store(1_700_000_000_110, Ordering::SeqCst);
    let set = json!({"holds": [with(hold("turn-2", &session), "quiet_since_ms", 1_700_000_000_110)]});
    assert_eq!(g.ask("PUT", "/admin/holds?refusals_after=999999", Some(set)).await["holds"], json!([{"id": "turn-2", "status": "held"}]));
    xolotl_clock.store(1_700_000_000_120, Ordering::SeqCst);
    assert_eq!(g.turn(CLAUDE, &own).await.0, 429);

    // Poll runs 60 ms later: both refusals arrive together, ordered and tied to their turns by hold_id.
    xolotl_clock.store(1_700_000_000_180, Ordering::SeqCst);
    let ans = g.ask("DELETE", "/admin/holds/unused?refusals_after=0", None).await;
    let refusals = ans["refusals"].as_array().unwrap();
    assert_eq!(refusals.len(), 2);
    assert_eq!(refusals[0]["hold_id"], "turn-1");
    assert_eq!(refusals[1]["hold_id"], "turn-2");
    assert!(refusals[0]["id"].as_i64().unwrap() < refusals[1]["id"].as_i64().unwrap());
    assert_eq!(refusals[0]["refused_at_ms"], json!(1_700_000_000_100_i64));
    assert_eq!(refusals[1]["refused_at_ms"], json!(1_700_000_000_120_i64));
    assert_eq!(ans["now_ms"], json!(1_700_000_000_180_i64));
}

#[tokio::test]
async fn a_renewed_hold_reports_each_refused_turn_under_its_one_hold_id() {
    use std::sync::atomic::{AtomicI64, Ordering};

    let mut g = Gateway::new(Duration::ZERO).await;
    let xolotl_clock = Arc::new(AtomicI64::new(1_700_000_000_000));
    let cf = xolotl_clock.clone();
    g.h.state.holds = Arc::new(Holds::with_clock(move || cf.load(Ordering::SeqCst)));
    let session = claude("conversation");
    let own = [("x-claude-code-session-id", "conversation")];

    // One live hold refuses the first turn.
    xolotl_clock.store(1_700_000_000_100, Ordering::SeqCst);
    assert_eq!(g.put(with(hold("standing", &session), "quiet_since_ms", 1_700_000_000_100)).await, "held");
    assert_eq!(g.turn(CLAUDE, &own).await.0, 429);

    // The same hold is renewed by ID and refuses a second turn.
    xolotl_clock.store(1_700_000_005_000, Ordering::SeqCst);
    assert_eq!(
        g.ask(
            "PUT",
            "/admin/holds/standing?refusals_after=999999",
            Some(with(hold("standing", &session), "quiet_since_ms", 1_700_000_000_100))
        )
        .await["holds"],
        json!([{"id": "standing", "status": "held"}])
    );
    xolotl_clock.store(1_700_000_005_200, Ordering::SeqCst);
    assert_eq!(g.turn(CLAUDE, &own).await.0, 429);

    // Both refusals carry the same hold_id: two rows, one hold_id.
    xolotl_clock.store(1_700_000_006_000, Ordering::SeqCst);
    let ans = g.ask("DELETE", "/admin/holds/unused?refusals_after=0", None).await;
    let refusals = ans["refusals"].as_array().unwrap();
    assert_eq!(refusals.len(), 2);
    assert_eq!(refusals[0]["hold_id"], "standing");
    assert_eq!(refusals[1]["hold_id"], "standing");
    assert!(refusals[0]["id"].as_i64().unwrap() < refusals[1]["id"].as_i64().unwrap());
    assert_eq!(refusals[0]["refused_at_ms"], json!(1_700_000_000_100_i64));
    assert_eq!(refusals[1]["refused_at_ms"], json!(1_700_000_005_200_i64));
}

#[tokio::test]
async fn asked_at_ms_over_http_catches_started_turns_and_ignores_dropped_suggestions() {
    use std::sync::atomic::{AtomicI64, Ordering};

    let mut g = Gateway::new(Duration::ZERO).await;
    let clock = Arc::new(AtomicI64::new(1_700_000_000_000));
    let clock_fn = clock.clone();
    g.h.state.holds = Arc::new(Holds::with_clock(move || clock_fn.load(Ordering::SeqCst)));
    let session = claude("conversation");

    // Request starts at T0 + 50 (strictly before hook asks at T0 + 100), finishes at T0 + 200: ignored by asked_at_ms.
    clock.store(1_700_000_000_050, Ordering::SeqCst);
    let in_flight = g.h.state.holds.admit("dev/client", &session).unwrap();
    clock.store(1_700_000_000_200, Ordering::SeqCst);
    in_flight.end();
    let mut asked_only = hold("a", &session);
    asked_only.as_object_mut().unwrap().remove("quiet_since_ms");
    asked_only["asked_at_ms"] = json!(1_700_000_000_100_i64);
    assert_eq!(g.put(asked_only).await, "held");
    g.ask("DELETE", "/admin/holds/a", None).await;

    // Request starts at T0 + 250 (same millisecond as asked_at_ms = T0 + 250): busy.
    clock.store(1_700_000_000_250, Ordering::SeqCst);
    assert_eq!(g.turn(CLAUDE, &[("x-claude-code-session-id", "conversation")]).await.0, 200);
    clock.store(1_700_000_000_400, Ordering::SeqCst);
    let mut hook_hold = from_hook("b", &session, 1_700_000_005_000);
    hook_hold["asked_at_ms"] = json!(1_700_000_000_250_i64);
    assert_eq!(g.put(hook_hold).await, "busy");
    assert_eq!(g.turn(CLAUDE, &[("x-claude-code-session-id", "conversation")]).await.0, 200);
}

#[tokio::test]
async fn a_restart_answers_busy_for_asked_at_ms_before_startup_and_seeds_quiet_since_ms() {
    use std::sync::atomic::{AtomicI64, Ordering};

    let mut g = Gateway::new(Duration::ZERO).await;
    let before_restart = now_ms();
    assert_eq!(g.turn(CLAUDE, &[("x-claude-code-session-id", "active")]).await.0, 200);
    assert_eq!(g.turn(CLAUDE, &[("x-claude-code-session-id", "idle"), ("x-claude-code-agent-id", "child")]).await.0, 200);
    g.logged(2).await;

    // Simulate a restart at a later timestamp: Holds::seed restores quiet_since_ms only,
    // and any asked_at_ms not after the new Holds' startup time is busy (even for a
    // conversation whose cut-off or cancelled request left no row in request_log).
    let restarted_at = now_ms() + 500;
    let clock = Arc::new(AtomicI64::new(restarted_at));
    let cf = clock.clone();
    g.h.state.holds = Arc::new(Holds::with_clock(move || cf.load(Ordering::SeqCst)));
    g.h.state.holds.seed(&g.h.state.db).await.unwrap();
    clock.store(restarted_at + 100, Ordering::SeqCst);

    let with_asked = |id: &str, session: &str, at: i64| {
        let mut h = hold(id, &claude(session));
        h.as_object_mut().unwrap().remove("quiet_since_ms");
        h["asked_at_ms"] = json!(at);
        h
    };
    assert_eq!(g.put(with_asked("a", "active", before_restart)).await, "busy", "before restart");
    assert_eq!(g.put(with_asked("b", "never-logged", before_restart)).await, "busy", "unlogged request before restart");
    assert_eq!(g.put(with_asked("c", "never-logged", restarted_at)).await, "busy", "same ms as restart");
    assert_eq!(g.put(with_asked("d", "never-logged", restarted_at + 1)).await, "held", "asked after restart");

    // Re-sent hold after restart carries quiet_since_ms without asked_at_ms or wait_until_ms.
    assert_eq!(g.put(with(hold("q1", &claude("active")), "quiet_since_ms", before_restart - 1)).await, "busy");
    assert_eq!(g.put(with(hold("q2", &claude("idle")), "quiet_since_ms", before_restart - 1)).await, "held");
}

#[tokio::test]
async fn a_quiet_time_translated_once_stays_busy_across_a_forward_clock_restart() {
    use std::sync::atomic::{AtomicI64, Ordering};

    // Independent caller monotonic clock and two Xolotl process clocks across a +10 s restart jump.
    let base = now_ms();
    let mut g = Gateway::new(Duration::ZERO).await;
    let old_clock = Arc::new(AtomicI64::new(base + 100));
    let ocf = old_clock.clone();
    g.h.state.holds = Arc::new(Holds::with_clock(move || ocf.load(Ordering::SeqCst)));

    let active_session = claude("active");
    let active_hdr = [("x-claude-code-session-id", "active")];
    let tick = |dt: i64, caller: &mut i64, server: &AtomicI64| {
        *caller += dt;
        server.fetch_add(dt, Ordering::SeqCst);
    };

    // Caller samples old Xolotl at t = base + 100 with 10 ms return transit, establishes quiet,
    // and translates quiet_since_ms ONCE using that offset.
    let mut caller_mono: i64 = 50_000;
    let sample_old = g.ask("DELETE", "/admin/holds/unused", None).await["now_ms"].as_i64().unwrap();
    tick(10, &mut caller_mono, &old_clock); // 10 ms return transit
    let old_offset = sample_old - caller_mono;
    let saved_quiet_ms = caller_mono + old_offset;
    assert_eq!(saved_quiet_ms, base + 100);

    // Next turn's first request finishes at t = base + 200 on the old clock.
    tick(90, &mut caller_mono, &old_clock);
    assert_eq!(old_clock.load(Ordering::SeqCst), base + 200);
    assert_eq!(g.turn(CLAUDE, &active_hdr).await.0, 200);
    g.logged(1).await;

    // Xolotl restarts 100 ms later with its wall clock 10 seconds ahead (base + 10_300),
    // seeding own_finished_ms = base + 200 from request_log.
    tick(100, &mut caller_mono, &old_clock);
    let new_clock = Arc::new(AtomicI64::new(base + 10_300));
    let ncf = new_clock.clone();
    g.h.state.holds = Arc::new(Holds::with_clock(move || ncf.load(Ordering::SeqCst)));
    g.h.state.holds.seed(&g.h.state.db).await.unwrap();

    // Caller takes a fresh clock sample from the restarted Xolotl with 10 ms return transit.
    let sample_new = g.ask("DELETE", "/admin/holds/unused", None).await["now_ms"].as_i64().unwrap();
    assert_eq!(sample_new, base + 10_300);
    tick(10, &mut caller_mono, &new_clock); // 10 ms return transit (new_clock = base + 10_310)
    let new_offset = sample_new - caller_mono;

    // 1. Sending the already-translated quiet_since_ms (unchanged, never re-translated with
    // new_offset) compares on the old clock epoch and answers busy; the running turn continues.
    assert_eq!(g.put(with(hold("resend-quiet", &active_session), "quiet_since_ms", saved_quiet_ms)).await, "busy");
    assert_eq!(g.turn(CLAUDE, &active_hdr).await.0, 200);

    // 2. A new quiet time established AFTER the restart (translated with new_offset) is busy if
    // a request finishes after it, and holds once the conversation is quiet after the turn ends.
    tick(190, &mut caller_mono, &new_clock); // new_clock = base + 10_500
    let fresh_quiet_before_req = caller_mono + new_offset; // base + 10_490 (10 ms early)
    assert_eq!(fresh_quiet_before_req, base + 10_490);
    assert_eq!(g.turn(CLAUDE, &active_hdr).await.0, 200); // finishes at base + 10_500
    assert_eq!(
        g.put(with(hold("post-restart-busy", &active_session), "quiet_since_ms", fresh_quiet_before_req)).await,
        "busy",
        "request finished after the post-restart quiet point"
    );

    tick(100, &mut caller_mono, &new_clock); // new_clock = base + 10_600
    let fresh_quiet_after_req = caller_mono + new_offset; // base + 10_590 (> base + 10_500)
    assert_eq!(fresh_quiet_after_req, base + 10_590);
    assert_eq!(
        g.put(with(hold("post-restart-held", &active_session), "quiet_since_ms", fresh_quiet_after_req)).await,
        "held",
        "fresh quiet time established after the post-restart turn ends holds the conversation"
    );
    assert_eq!(g.turn(CLAUDE, &active_hdr).await.0, 429);
}
