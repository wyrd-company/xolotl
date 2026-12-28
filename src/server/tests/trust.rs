//! Every figure in these tests is made up.

use std::time::Duration;

use super::*;
use crate::db::{AccountUsage, UsageWindow};
use crate::policy::Rule;
use crate::scores::tests::{aa_entry, aa_page};

const LIST: &str = "/api/v2/language/models/free";

/// Entries of made-up models, by the names that the harness lists.
fn list() -> Value {
    aa_page(
        vec![
            aa_entry("o-high", "Claude Opus 5 (High)", "claude-opus-5", "Anthropic", 80.0, 3.0),
            aa_entry("o-low", "Claude Opus 5 (Low)", "claude-opus-5-low", "Anthropic", 60.0, 1.0),
            aa_entry("g-high", "GPT-6 Codex (High)", "gpt-6-codex", "OpenAI", 70.0, 0.5),
            aa_entry("q", "Qwen3", "qwen3", "Alibaba", 40.0, 0.1),
        ],
        1,
        false,
        7.2,
    )
}

struct Trusted {
    h: Harness,
}

impl Trusted {
    async fn new() -> Self {
        Self { h: harness().await }
    }

    /// With both sources answering, and their figures here.
    async fn with_scores() -> Self {
        let t = Self::new().await;
        let page = ResponseTemplate::new(200).insert_header("x-ratelimit-remaining", "95").set_body_json(list());
        Mock::given(path(LIST)).respond_with(page).mount(&t.h.upstream).await;
        let best = json!({"data": [{"source": "design-arena", "model_permaslug": "anthropic/claude-opus-5-20260101", "display_name": "Opus", "category": "website", "elo": 1200.0}]});
        Mock::given(path("/api/v1/benchmarks")).respond_with(ResponseTemplate::new(200).set_body_json(best)).mount(&t.h.upstream).await;
        for source in ["artificial-analysis", "openrouter"] {
            let saved = t.admin("PUT", &format!("/admin/scores/{source}/key"), json!({"api_key": "secret-1"})).await;
            assert_eq!(saved["fetching"], true);
            t.until(|v| v["sources"][source.replace('-', "_")]["fetched_at"].is_i64()).await;
        }
        t
    }

    async fn admin(&self, method: &str, uri: &str, body: Value) -> Value {
        let (status, answer) = self.h.call(method, uri, Some(&self.h.admin), (!body.is_null()).then_some(body)).await;
        assert_eq!(status, 200, "{method} {uri}: {answer}");
        answer
    }

    async fn read(&self) -> Value {
        self.admin("GET", "/admin/trust", Value::Null).await
    }

    async fn until(&self, done: impl Fn(&Value) -> bool) -> Value {
        for _ in 0..200 {
            let v = self.read().await;
            if done(&v) {
                return v;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("it did not happen: {}", self.read().await["sources"]);
    }

    async fn save(&self, document: Value) -> Value {
        let version = self.read().await["version"].clone();
        self.admin("PUT", "/admin/trust", json!({"version": version, "document": document})).await
    }

    async fn ask(&self, key: &str, query: &str) -> Value {
        let (status, answer) = self.h.call("GET", &format!("/models{query}"), Some(key), None).await;
        assert_eq!(status, 200, "{query}: {answer}");
        answer
    }

    /// `provider/model effort` of each entry of an answer.
    async fn offered(&self, key: &str, query: &str) -> Vec<String> {
        entries(&self.ask(key, query).await["models"])
    }
}

fn entries(models: &Value) -> Vec<String> {
    let name =
        |m: &Value| format!("{}/{} {}", m["provider"].as_str().unwrap(), m["model"].as_str().unwrap(), m["effort"].as_str().unwrap_or("-"));
    models.as_array().unwrap().iter().map(name).collect()
}

fn claude() -> Credential {
    Credential {
        provider: SubProvider::Claude,
        access_token: "claude-token".into(),
        expires_at: Some(now() + 3600),
        account_id: Some("claude-account".into()),
        ..Default::default()
    }
}

fn document() -> Value {
    json!({"models": {
        "claude/claude-opus-5": {"note": "For the hard ones.", "efforts": {"high": {"execute": "high", "review": "high"}, "low": {"execute": "normal"}}},
        "codex/gpt-6-codex": {"efforts": {"high": {"execute": "normal", "review": "normal"}}},
        "llama/qwen3": {"efforts": {"default": {"execute": "low"}}}
    }})
}

#[tokio::test]
async fn an_agent_gets_the_trusted_models_cheapest_first() {
    let t = Trusted::with_scores().await;
    t.h.codex_account().await;
    t.h.account(claude()).await;
    t.save(document()).await;
    let key = t.h.key(policy("dev")).await;

    let low = t.offered(&key, "?work=execute&level=low").await;
    assert_eq!(low, ["llama/qwen3 -", "codex/gpt-6-codex high", "claude/claude-opus-5 low", "claude/claude-opus-5 high"]);
    assert_eq!(t.offered(&key, "?work=execute&level=high").await, ["claude/claude-opus-5 high"]);
    assert_eq!(t.offered(&key, "?work=review&level=normal&apart_from=claude").await, ["codex/gpt-6-codex high"]);
    assert_eq!(t.offered(&key, "?work=review&level=normal&apart_from=codex/gpt-6-codex").await, ["claude/claude-opus-5 high"]);

    let answer = t.ask(&key, "?work=execute&level=high").await;
    let opus = &answer["models"][0];
    assert_eq!(opus["name"], "claude-opus-5");
    assert_eq!((&opus["maker"], &opus["note"]), (&json!("anthropic"), &json!("For the hard ones.")));
    assert_eq!((&opus["cost_per_task"], &opus["scores"]["intelligence_index"]), (&json!(3.0), &json!(80.0)));
    assert_eq!(opus["best_effort"]["design_arena"], json!({"website": 1200.0}));
    assert_eq!((&opus["reachable"], &opus["reachable_at"]), (&json!(true), &Value::Null));
    assert_eq!(answer["sources"]["artificial_analysis"]["index_version"], 7.2);
    assert_eq!(answer["sources"]["openrouter"]["name"], "OpenRouter");
    assert_eq!(answer["work_types"][0], json!({"id": "execute", "name": "Execute"}));

    let all = t.offered(&key, "").await;
    assert!(all.contains(&"claude/claude-haiku-5-5 -".to_string()), "without a question, also what nobody trusts: {all:?}");
    assert_eq!(
        t.h.upstream.received_requests().await.unwrap().iter().filter(|r| r.url.path() == LIST).count(),
        1,
        "asking fetches nothing"
    );
}

#[tokio::test]
async fn an_answer_is_of_one_moment_whatever_happens_to_a_source_meanwhile() {
    let asked =
        [("GET", "/models", None), ("GET", "/admin/trust", None), ("POST", "/admin/trust/preview", Some(json!({"document": document()})))];
    for (method, uri, body) in asked {
        for removed in [false, true] {
            let store = Arc::new(crate::secrets::testing::GatedStore::default());
            let t = Trusted { h: harness_with_secrets(|_| {}, store.clone()).await };
            let scores = &t.h.state.scores;
            let aa = crate::scores::Source::ArtificialAnalysis;
            let entry = |id: &str, name: &str, slug: &str, maker: &str, index: f64| aa_entry(id, name, slug, maker, index, 1.0);
            let list = |more: f64| {
                let opus = entry("o-high", "Claude Opus 5 (High)", "claude-opus-5", "Anthropic", 80.0 + more);
                aa_page(vec![opus, entry("q", "Qwen3", "qwen3", "Alibaba", 40.0 + more)], 1, false, 7.0 + more)
            };
            let answer = |more: f64| ResponseTemplate::new(200).set_body_json(list(more));
            Mock::given(path(LIST)).respond_with(answer(1.0)).up_to_n_times(1).mount(&t.h.upstream).await;
            Mock::given(path(LIST)).respond_with(answer(2.0)).mount(&t.h.upstream).await;
            scores.set_key(aa, "secret-1").await.unwrap();
            scores.fetch(aa, None).await.unwrap();
            let rated = serde_json::from_value(document()).unwrap();
            t.h.state.trust.save(0, rated, &["claude", "codex", "llama"].map(str::to_string).into()).await.unwrap();

            // The answer has been through Claude's models, and waits for the key of llama.
            store.arm("get", "providers/llama");
            let ((status, answer), ()) = tokio::join!(t.h.call(method, uri, Some(&t.h.admin), body.clone()), async {
                store.reached.notified().await;
                if removed {
                    scores.remove_key(aa).await.unwrap();
                } else {
                    scores.fetch(aa, None).await.unwrap();
                }
                store.release.notify_one();
            });
            assert_eq!(status, 200, "{uri}: {answer}");

            let of = |rows: &Value, model: &str| {
                let row = rows.as_array().unwrap().iter().find(|r| r["model"] == model && r["effort"] != "low").unwrap();
                row["scores"]["intelligence_index"].as_f64()
            };
            let (opus, qwen, version) = if removed { (None, None, None) } else { (Some(82.0), Some(42.0), Some(9.0)) };
            let lists = match uri {
                "/admin/trust/preview" => vec![&answer["models"], &answer["draft"]["execute"]["low"], &answer["saved"]["execute"]["low"]],
                _ => vec![&answer["models"]],
            };
            for rows in lists {
                assert_eq!((of(rows, "claude-opus-5"), of(rows, "qwen3")), (opus, qwen), "{uri}, removed: {removed}");
            }
            if uri != "/admin/trust/preview" {
                assert_eq!(answer["sources"]["artificial_analysis"]["index_version"].as_f64(), version, "{uri}, removed: {removed}");
            }
        }
    }
}

#[tokio::test]
async fn without_a_key_for_a_source_the_order_is_by_price() {
    let t = Trusted::new().await;
    let prices = json!({
        "gpt-6-codex": {"input_cost_per_token": 0.000005, "output_cost_per_token": 0.00002},
        "claude-opus-5": {"input_cost_per_token": 0.000001, "output_cost_per_token": 0.000002}
    });
    Mock::given(path("/metadata")).respond_with(ResponseTemplate::new(200).set_body_json(prices)).mount(&t.h.upstream).await;
    t.h.state.catalog.refresh_metadata(t.h.state.subs.http()).await;
    t.save(document()).await;
    let answer = t.ask(&t.h.admin.clone(), "?work=execute&level=normal").await;
    assert_eq!(entries(&answer["models"]), ["claude/claude-opus-5 low", "claude/claude-opus-5 high", "codex/gpt-6-codex high"]);
    let opus = &answer["models"][0];
    assert_eq!((&opus["input_cost_per_token"], &opus["cost_per_task"], &opus["scores"]), (&json!(0.000001), &Value::Null, &Value::Null));
    assert_eq!(answer["sources"], json!({"artificial_analysis": null, "openrouter": null}));
}

#[tokio::test]
async fn a_key_sees_only_what_its_policy_allows() {
    let t = Trusted::new().await;
    t.h.codex_account().await;
    let mut doc = document();
    doc["models"]["antigravity/gemini-pro"] = json!({"outside": true, "efforts": {"high": {"execute": "low"}}});
    doc["models"]["antigravity/claude-old"] = json!({"outside": true, "efforts": {"high": {"execute": "low"}}});
    t.save(doc).await;
    let ask = "?work=execute&level=low";
    let with = |name: &str, change: fn(&mut Policy)| {
        let mut p = policy(name);
        change(&mut p);
        p
    };
    for (policy, seen) in [
        // There is no Claude account, so that pool serves nobody.
        (with("all", |_| {}), vec!["codex/gpt-6-codex high", "llama/qwen3 -"]),
        (with("one", |p| (p.providers, p.accounts) = (vec!["llama".into()], BTreeMap::new())), vec!["llama/qwen3 -"]),
        (with("rules", |p| p.rules = vec![Rule::Deny("*codex*".into())]), vec!["llama/qwen3 -"]),
        (with("no-accounts", |p| p.accounts.clear()), vec!["llama/qwen3 -"]),
        (
            with("egress", |p| (p.scopes, p.providers, p.accounts) = (vec![Scope::Egress], vec![], BTreeMap::new())),
            vec!["antigravity/claude-old high", "antigravity/gemini-pro high"],
        ),
        (
            with("egress-rules", |p| {
                (p.scopes, p.providers, p.accounts) = (vec![Scope::Egress], vec![], BTreeMap::new());
                p.rules = vec![Rule::Deny("antigravity/claude-*".into())];
            }),
            vec!["antigravity/gemini-pro high"],
        ),
    ] {
        let name = policy.name.clone();
        let key = t.h.key(policy).await;
        let mut offered = t.offered(&key, ask).await;
        offered.sort();
        assert_eq!(offered, seen, "{name}");
    }
    let outside = t
        .ask(&t.h.key(with("tunnel", |p| (p.scopes, p.providers, p.accounts) = (vec![Scope::Egress], vec![], BTreeMap::new()))).await, ask)
        .await;
    assert_eq!((&outside["models"][0]["reachable"], &outside["models"][0]["reachable_at"]), (&Value::Null, &Value::Null));

    let (status, answer) =
        t.h.call(
            "GET",
            "/models",
            Some(&t.h.key(with("mcp", |p| (p.scopes, p.mcp_servers) = (vec![Scope::Mcp], vec!["*".into()]))).await),
            None,
        )
        .await;
    assert_eq!((status, answer["error"]["message"].as_str()), (403, Some("key lacks the required scope")));
    assert_eq!(t.h.call("GET", "/models", None, None).await.0, 401);
    assert_eq!(t.h.call("GET", "/models", Some("xol_nope"), None).await.0, 401);
}

#[tokio::test]
async fn an_entry_gives_the_name_that_reaches_its_model() {
    let t = Trusted::new().await;
    t.save(json!({"models": {
        "llama/qwen3": {"efforts": {"default": {"execute": "low"}}},
        "llama/busy": {"efforts": {"default": {"execute": "low"}}}
    }}))
    .await;
    let mut p = policy("renames");
    // `busy` takes the name of `qwen3`.
    p.renames = BTreeMap::from([("llama/busy".to_string(), "qwen3".to_string())]);
    let key = t.h.key(p.clone()).await;
    let answer = t.ask(&key, "?work=execute&level=low").await;
    let names: BTreeMap<&str, &str> =
        answer["models"].as_array().unwrap().iter().map(|m| (m["model"].as_str().unwrap(), m["name"].as_str().unwrap())).collect();
    assert_eq!(names, BTreeMap::from([("busy", "qwen3"), ("qwen3", "llama/qwen3")]));
    for (model, name) in names {
        assert_eq!(p.lookup("llama", &t.h.state.catalog.models(), &[], name).unwrap().model, model);
    }
}

#[tokio::test]
async fn an_entry_says_when_its_model_can_be_reached() {
    let t = Trusted::new().await;
    let codex = t.h.codex_account().await;
    let account = t.h.account(claude()).await;
    t.save(document()).await;
    let key = t.h.key(policy("dev")).await;
    let reach = async |model: &str| {
        let answer = t.ask(&key, "").await;
        let m = answer["models"].as_array().unwrap().iter().find(|m| m["model"] == model).unwrap().clone();
        (m["reachable"].clone(), m["reachable_at"].clone())
    };
    assert_eq!(reach("gpt-6-codex").await, (json!(true), Value::Null));

    let until = now() + 600;
    t.h.state.db.set_cooldown(&codex, until, "quota exhausted").await.unwrap();
    assert_eq!(reach("gpt-6-codex").await, (json!(false), json!(until)));

    let window = UsageWindow { name: "7d-opus".into(), used_percent: 100.0, resets_at: Some(until), window_secs: None };
    let usage = AccountUsage { account_id: account, fetched_at: now(), windows: vec![window], raw: None };
    t.h.state.db.put_usage(&usage).await.unwrap();
    assert_eq!(reach("claude-opus-5").await, (json!(false), json!(until)));
    assert_eq!(reach("claude-haiku-5-5").await, (json!(true), Value::Null));
}

#[tokio::test]
async fn a_question_that_means_nothing_is_refused() {
    let t = Trusted::new().await;
    t.save(document()).await;
    for (query, message) in [
        ("?work=design&level=low", "unknown work type \"design\": known are execute, review"),
        ("?work=execute&level=max", "unknown level \"max\""),
        ("?work=execute", "work and level go together"),
        ("?level=low", "work and level go together"),
        ("?work=execute&level=low&apart_from=vercel", "apart_from takes"),
        ("?works=execute", "unknown field `works`"),
    ] {
        let (status, answer) = t.h.call("GET", &format!("/models{query}"), Some(&t.h.admin), None).await;
        assert_eq!(status, 400, "{query}");
        assert!(answer["error"]["message"].as_str().unwrap().contains(message), "{query}: {answer}");
    }
}

#[tokio::test]
async fn a_save_does_not_undo_what_another_one_saved() {
    let t = Trusted::new().await;
    let put = async |version: u64, document: Value| {
        t.h.call("PUT", "/admin/trust", Some(&t.h.admin), Some(json!({"version": version, "document": document}))).await
    };
    let (status, first) = put(0, document()).await;
    assert_eq!((status, &first["document"]["models"]["llama/qwen3"]), (200, &document()["models"]["llama/qwen3"]));
    let (status, answer) = put(0, json!({})).await;
    assert_eq!((status, answer["error"]["message"].as_str()), (409, Some("someone else has saved since you read this; read it again")));
    assert_eq!(t.read().await["document"], first["document"]);

    let version = first["version"].as_u64().unwrap();
    for (document, message) in [
        (json!({"models": {"nobody/m": {"note": "x"}}}), "xolotl has no provider \"nobody\""),
        (json!({"models": {"codex/m": {"efforts": {"high": {"execute": "best"}}}}}), "unknown variant `best`"),
        (json!({"fetch_for": ["claude-0"]}), "fetch_for: no account \"claude-0\""),
    ] {
        let (status, answer) = put(version, document).await;
        assert_eq!(status, 400);
        assert!(answer["error"]["message"].as_str().unwrap().contains(message), "{answer}");
    }
    let key = t.h.key(policy("dev")).await;
    for (method, uri) in [
        ("GET", "/admin/trust"),
        ("PUT", "/admin/trust"),
        ("POST", "/admin/trust/preview"),
        ("PUT", "/admin/scores/openrouter/key"),
        ("DELETE", "/admin/scores/openrouter/key"),
        ("POST", "/admin/scores/openrouter/fetch"),
    ] {
        assert_eq!(t.h.call(method, uri, Some(&key), Some(json!({}))).await.0, 403, "{method} {uri}");
    }
}

#[tokio::test]
async fn a_preview_shows_what_a_draft_would_offer() {
    let t = Trusted::with_scores().await;
    t.save(document()).await;
    let mut draft = document();
    draft["work_types"] = json!([{"id": "triage", "name": "Triage"}]);
    draft["models"]["llama/qwen3"]["efforts"]["default"] = json!({"execute": "high", "triage": "low"});
    let v = t.admin("POST", "/admin/trust/preview", json!({"document": draft})).await;
    assert_eq!(entries(&v["draft"]["execute"]["high"]), ["llama/qwen3 -", "claude/claude-opus-5 high"]);
    assert_eq!(entries(&v["draft"]["triage"]["low"]), ["llama/qwen3 -"]);
    assert_eq!(entries(&v["saved"]["execute"]["high"]), ["claude/claude-opus-5 high"]);
    assert_eq!(v["saved"].get("triage"), None);
    draft["models"]["llama/qwen3"]["match"] = json!({"artificial_analysis": "g-high"});
    let matched = t.admin("POST", "/admin/trust/preview", json!({"document": draft})).await;
    assert_eq!(matched["matches"]["llama/qwen3"]["artificial_analysis"]["title"], "GPT-6 Codex");
    assert!(entries(&matched["models"]).contains(&"llama/qwen3 high".to_string()), "a draft shows the figures of its match");
    draft["models"]["llama/qwen3"].as_object_mut().unwrap().remove("match");
    let apart = t.admin("POST", "/admin/trust/preview", json!({"document": draft, "apart_from": "alibaba"})).await;
    assert_eq!(entries(&apart["draft"]["execute"]["high"]), ["claude/claude-opus-5 high"]);
    // The same draft, saved, is what an agent gets.
    t.save(draft).await;
    assert_eq!(t.offered(&t.h.admin.clone(), "?work=execute&level=high").await, ["llama/qwen3 -", "claude/claude-opus-5 high"]);
}

#[tokio::test]
async fn a_match_is_found_by_name_and_an_owner_can_say_otherwise() {
    let t = Trusted::with_scores().await;
    let v = t.read().await;
    assert_eq!(
        v["matches"]["codex/gpt-6-codex"]["artificial_analysis"],
        json!({"identity": "g-high", "title": "GPT-6 Codex", "chosen": false})
    );
    assert_eq!(v["matches"]["claude/claude-opus-5"]["openrouter"]["identity"], "anthropic/claude-opus-5-20260101");
    assert_eq!(v["matches"]["claude/claude-haiku-5-5"]["artificial_analysis"], Value::Null);
    assert_eq!(v["choices"]["artificial_analysis"].as_array().unwrap().len(), 3);

    let v = t
        .save(json!({"models": {
            "claude/claude-haiku-5-5": {"match": {"artificial_analysis": "o-low"}},
            "codex/gpt-6-codex": {"match": {"artificial_analysis": false}}
        }}))
        .await;
    assert_eq!(
        v["matches"]["claude/claude-haiku-5-5"]["artificial_analysis"],
        json!({"identity": "o-high", "title": "Claude Opus 5", "chosen": true})
    );
    assert_eq!(v["matches"]["codex/gpt-6-codex"]["artificial_analysis"], json!({"identity": null, "chosen": true}));
    let of = |model: &str| {
        v["models"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|m| m["model"] == model && m["provider"] != "opencode-go")
            .map(|m| (m["effort"].clone(), m["cost_per_task"].clone()))
            .collect::<Vec<_>>()
    };
    assert_eq!(of("claude-haiku-5-5"), [(json!("low"), json!(1.0)), (json!("high"), json!(3.0)),]);
    assert_eq!(of("gpt-6-codex"), [(Value::Null, Value::Null)]);
}

#[tokio::test]
async fn a_source_s_key_is_saved_tried_and_removed_and_never_served() {
    let t = Trusted::with_scores().await;
    let v = t.read().await;
    assert!(!v.to_string().contains("secret-1"));
    assert_eq!(v["accounts"], json!([{"id": "llama", "provider": "llama", "label": null}]), "only accounts that are set up can be chosen");
    assert_eq!(
        (&v["sources"]["artificial_analysis"]["key"], &v["sources"]["artificial_analysis"]["requests_left"]),
        (&json!(true), &json!(95))
    );
    let fetched = t.admin("POST", "/admin/scores/artificial-analysis/fetch", Value::Null).await;
    assert_eq!((&fetched["error"], &fetched["fetching"]), (&Value::Null, &json!(false)));

    let removed = t.admin("DELETE", "/admin/scores/artificial-analysis/key", Value::Null).await;
    assert_eq!((&removed["key"], &removed["fetched_at"]), (&json!(false), &Value::Null));
    assert!(t.read().await["models"].as_array().unwrap().iter().all(|m| m["scores"].is_null()));
    let (status, answer) = t.h.call("POST", "/admin/scores/artificial-analysis/fetch", Some(&t.h.admin), None).await;
    assert_eq!((status, answer["error"]["message"].as_str()), (409, Some("no key is set")));
    assert_eq!(t.h.call("POST", "/admin/scores/elsewhere/fetch", Some(&t.h.admin), None).await.0, 404);
    for bad in [json!({}), json!({"api_key": " "}), json!({"api_key": "two words"}), json!({"key": "x"})] {
        assert_eq!(t.h.call("PUT", "/admin/scores/openrouter/key", Some(&t.h.admin), Some(bad)).await.0, 400);
    }
}

#[tokio::test]
async fn a_key_saved_with_no_requests_left_says_so_and_sends_nothing() {
    let t = Trusted::new().await;
    let none_left = ResponseTemplate::new(200)
        .insert_header("x-ratelimit-remaining", "0")
        .insert_header("x-ratelimit-reset", (now() + 600).to_string())
        .set_body_json(list());
    Mock::given(path(LIST)).respond_with(none_left).mount(&t.h.upstream).await;
    let set = json!({"api_key": "secret-1"});
    t.admin("PUT", "/admin/scores/artificial-analysis/key", set.clone()).await;
    t.until(|v| v["sources"]["artificial_analysis"]["fetched_at"].is_i64()).await;
    let (status, _) = t.h.call("POST", "/admin/scores/artificial-analysis/fetch", Some(&t.h.admin), None).await;
    assert_eq!(status, 429);
    t.admin("DELETE", "/admin/scores/artificial-analysis/key", Value::Null).await;
    let again = t.admin("PUT", "/admin/scores/artificial-analysis/key", set).await;
    assert_eq!((&again["fetching"], &again["requests_left"]), (&json!(false), &json!(0)));
    assert!(again["resets_at"].as_i64().unwrap() > now());
    assert_eq!(t.h.upstream.received_requests().await.unwrap().iter().filter(|r| r.url.path() == LIST).count(), 1);
}

#[tokio::test]
async fn a_chosen_account_is_asked_for_its_own_list() {
    let t = Trusted::with_scores().await;
    let first = t.h.account(claude()).await;
    let second = Credential { access_token: "claude-second".into(), account_id: Some("another".into()), ..claude() };
    let second = t.h.account(second).await;
    t.save(json!({"fetch_for": [second]})).await;
    let models = |token: &str, ids: &[&str]| {
        let data: Vec<Value> = ids.iter().map(|id| json!({"id": id, "capabilities": {"effort": {"supported": true, "low": {"supported": true}, "high": {"supported": true}, "max": {"supported": false}}}})).collect();
        Mock::given(path("/v1/models"))
            .and(header("authorization", format!("Bearer {token}")))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data": data})))
    };
    let count = async || t.h.upstream.received_requests().await.unwrap().iter().filter(|r| r.url.path() == LIST).count();
    models("claude-token", &["claude-opus-5"]).up_to_n_times(100).mount(&t.h.upstream).await;
    models("claude-second", &["claude-opus-5"]).up_to_n_times(1).mount(&t.h.upstream).await;
    models("claude-second", &["claude-opus-5", "claude-next"]).mount(&t.h.upstream).await;
    t.h.state.refresh_scores().await;
    sqlx::query("UPDATE score_sources SET attempted_at = attempted_at - 172800").execute(&t.h.state.db.pool).await.unwrap();
    t.h.state.scores.load().await.unwrap();
    t.h.state.refresh_scores().await;
    assert_eq!(count().await, 2, "the second account lists a new model");
    assert_eq!(t.read().await["sources"]["artificial_analysis"]["reason"], "claude-next");
    assert_ne!(first, second);

    t.h.state.catalog.refresh_providers(&t.h.state.subs, &t.h.state.gateway, &["claude".to_string()].into()).await;
    let efforts = t.offered(&t.h.admin.clone(), "").await;
    assert!(efforts.contains(&"claude/claude-opus-5 low".to_string()) && efforts.contains(&"claude/claude-opus-5 high".to_string()));
    assert_eq!(efforts.iter().filter(|e| e.starts_with("claude/claude-opus-5 ")).count(), 2);
}

#[tokio::test]
async fn the_configuration_is_shown_and_not_edited() {
    let h = harness_with(|cfg| {
        cfg.catalog.work_types.insert("ui-design".into(), "UI design".into());
        cfg.catalog.trust.insert(
            "llama/qwen3".into(),
            serde_json::from_value(json!({"note": "From the file", "efforts": {"default": {"ui-design": "low"}}})).unwrap(),
        );
    })
    .await;
    let t = Trusted { h };
    let v = t.save(json!({"models": {"llama/qwen3": {"note": "From the page"}}})).await;
    assert_eq!(v["configured"], json!({"work_types": ["ui-design"], "models": ["llama/qwen3"], "fetch_for": false}));
    let answer = t.ask(&t.h.admin.clone(), "?work=ui-design&level=low").await;
    assert_eq!(answer["models"][0]["note"], "From the file");
}
