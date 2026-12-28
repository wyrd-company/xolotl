//! Every figure in these tests is made up.

use serde_json::json;
use std::sync::Arc;

use super::*;
use crate::db::{AccountRow, AccountUsage, UsageWindow};
use crate::secrets::MemoryStore;

fn row(provider: &str, model: &str, effort: &str, trust: &[(&str, Level)], cost: Option<f64>) -> Row {
    Row {
        provider: provider.into(),
        model: model.into(),
        name: model.into(),
        effort: Some(effort.into()),
        maker: crate::scores::maker_of_name(model),
        trust: trust.iter().map(|(w, l)| (w.to_string(), *l)).collect(),
        note: None,
        input_cost_per_token: None,
        output_cost_per_token: None,
        cost_per_task: cost,
        scores: None,
        tokens_per_second: None,
        best_effort: None,
        reachable: Some(true),
        reachable_at: None,
    }
}

fn ask(work: &str, level: Level, apart: Option<&str>) -> Question {
    Question { work: Some((work.into(), level)), apart_from: apart.map(str::to_string) }
}

fn names(rows: &[Row]) -> Vec<String> {
    rows.iter().map(|r| format!("{} {}", r.model, r.effort.as_deref().unwrap_or("-"))).collect()
}

#[test]
fn trust_reaches_up_to_its_level_and_the_cheapest_is_first() {
    let rows = [
        row("claude", "claude-large", "high", &[("execute", Level::High)], Some(3.0)),
        row("codex", "gpt-mid", "high", &[("execute", Level::Normal), ("review", Level::High)], Some(0.5)),
        row("codex", "gpt-small", "low", &[("execute", Level::Low)], Some(0.1)),
        row("grok", "grok-1", "high", &[], Some(0.01)),
    ];
    assert_eq!(names(&offered(&rows, &ask("execute", Level::Low, None))), ["gpt-small low", "gpt-mid high", "claude-large high"]);
    assert_eq!(names(&offered(&rows, &ask("execute", Level::Normal, None))), ["gpt-mid high", "claude-large high"]);
    assert_eq!(names(&offered(&rows, &ask("execute", Level::High, None))), ["claude-large high"]);
    assert_eq!(names(&offered(&rows, &ask("ui-design", Level::Low, None))), [""; 0]);
    assert_eq!(offered(&rows, &Question::default()).len(), 4, "without a piece of work, also what nobody trusts");
}

#[test]
fn models_without_a_cost_follow_by_price() {
    let mut rows = vec![
        row("a", "unknown", "low", &[], None),
        row("a", "dear", "low", &[], None),
        row("a", "cheap", "low", &[], None),
        row("a", "known", "low", &[], Some(9.0)),
    ];
    for (i, price) in [(1, 0.00002), (2, 0.000001)] {
        rows[i].input_cost_per_token = Some(price);
        rows[i].output_cost_per_token = Some(price);
    }
    // A price that is known in part is not known.
    rows[0].input_cost_per_token = Some(0.0);
    assert_eq!(names(&offered(&rows, &Question::default())), ["known low", "cheap low", "dear low", "unknown low"]);
}

#[test]
fn a_maker_is_left_out_whoever_serves_it_and_so_is_an_unknown_one() {
    let all = [("execute", Level::High)];
    let rows = [
        row("claude", "claude-large", "high", &all, Some(1.0)),
        row("vercel", "anthropic/claude-large", "high", &all, Some(2.0)),
        row("antigravity", "claude-old", "high", &all, Some(3.0)),
        row("codex", "gpt-mid", "high", &all, Some(4.0)),
        row("llama", "homemade", "high", &all, Some(5.0)),
    ];
    for value in ["claude", "anthropic", "vercel/anthropic/claude-large", "antigravity/claude-old", "elsewhere/claude-new"] {
        let maker = maker_apart(value, &rows).unwrap();
        assert_eq!(names(&offered(&rows, &ask("execute", Level::High, Some(&maker)))), ["gpt-mid high"], "{value}");
    }
    assert_eq!(maker_apart("codex", &rows).unwrap(), "openai");
    for value in ["llama/homemade", "vercel", "nobody"] {
        assert!(maker_apart(value, &rows).unwrap_err().to_string().contains("anthropic, openai"), "{value}");
    }
}

fn account(change: impl FnOnce(&mut AccountRow), windows: Vec<(&str, f64, Option<i64>)>) -> AccountView {
    let mut row = AccountRow {
        id: "claude-1".into(),
        provider: "claude".into(),
        label: String::new(),
        email: None,
        external_id: None,
        plan: None,
        enabled: true,
        priority: 0,
        cooldown_until: None,
        cooldown_reason: None,
        auth_failed: false,
        last_error: None,
        last_used_at: None,
        created_at: 0,
    };
    change(&mut row);
    let windows = windows
        .into_iter()
        .map(|(name, used_percent, resets_at)| UsageWindow { name: name.into(), used_percent, resets_at, window_secs: None })
        .collect();
    AccountView {
        auth_index: String::new(),
        available: row.enabled && !row.auth_failed && !row.cooling_down(100),
        expires_at: None,
        unsaved: false,
        usage: Some(AccountUsage { account_id: "claude-1".into(), fetched_at: 0, windows, raw: None }),
        row,
    }
}

#[test]
fn an_account_is_free_when_its_last_blocker_ends() {
    let none = |_: &mut AccountRow| {};
    let cooling = |r: &mut AccountRow| r.cooldown_until = Some(200);
    for (what, account, expected) in [
        ("nothing in the way", account(none, vec![("5h", 99.0, None)]), Free::Now),
        ("cooling down", account(cooling, vec![]), Free::At(200)),
        ("its family's window is used up", account(none, vec![("7d-fable", 100.0, Some(300))]), Free::At(300)),
        ("both", account(cooling, vec![("7d-fable", 100.0, Some(300))]), Free::At(300)),
        ("both, the cooldown last", account(cooling, vec![("7d-fable", 100.0, Some(150))]), Free::At(200)),
        ("used up until nobody knows when", account(none, vec![("7d-fable", 100.0, None)]), Free::Unknown),
        ("it has reset since it was read", account(none, vec![("7d-fable", 100.0, Some(100))]), Free::Now),
        ("another family's window", account(none, vec![("7d-opus", 100.0, Some(300))]), Free::Now),
        ("logged out", account(|r| r.auth_failed = true, vec![]), Free::Unknown),
        ("disabled while it cools down", account(|r| (r.enabled, r.cooldown_until) = (false, Some(200)), vec![]), Free::Unknown),
    ] {
        assert_eq!(free(&account, "claude-fable-5", 100), expected, "{what}");
    }
}

fn trust(config: &str) -> Trust {
    let cfg: Config = toml::from_str(config).unwrap();
    cfg.validate().unwrap();
    Trust::new(&cfg, Arc::new(MemoryStore::default()))
}

fn document(v: Value) -> Document {
    serde_json::from_value(v).unwrap()
}

fn providers() -> BTreeSet<String> {
    ["claude", "codex"].map(str::to_string).into()
}

#[tokio::test]
async fn a_save_replaces_only_the_version_that_was_read() {
    let trust = trust("");
    let doc =
        |note: &str| document(json!({"models": {"codex/gpt-mid": {"note": note, "efforts": {"high": {"execute": "normal"}, "low": {}}}}}));
    trust.save(0, doc("one"), &providers()).await.unwrap();
    let (version, stored) = trust.stored();
    assert_eq!(
        serde_json::to_value(&stored.models).unwrap(),
        json!({"codex/gpt-mid": {"note": "one", "efforts": {"high": {"execute": "normal"}}}})
    );
    assert!(matches!(trust.save(0, doc("two"), &providers()).await, Err(SaveError::Conflict)));
    assert_eq!(trust.stored().1.models["codex/gpt-mid"].note, "one");
    trust.save(version, doc("two"), &providers()).await.unwrap();
    trust.reload().await.unwrap();
    assert_eq!(trust.stored().1.models["codex/gpt-mid"].note, "two");
}

#[tokio::test]
async fn a_reload_does_not_bring_back_what_a_save_replaced() {
    let store = Arc::new(crate::secrets::testing::GatedStore::default());
    let trust = Arc::new(Trust::new(&Config::default(), store.clone()));
    let rated = document(json!({"models": {"codex/gpt-mid": {"efforts": {"high": {"execute": "high"}}}}}));
    trust.save(0, rated, &providers()).await.unwrap();

    // A reload has read the rating, and a save removes it before the reload is done.
    store.arm("got", PATH);
    let reload = tokio::spawn({
        let trust = trust.clone();
        async move { trust.reload().await.unwrap() }
    });
    store.reached.notified().await;
    let save = tokio::spawn({
        let trust = trust.clone();
        async move { trust.save(1, Document::default(), &providers()).await.unwrap() }
    });
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    store.release.notify_one();
    reload.await.unwrap();
    save.await.unwrap();
    assert_eq!(trust.stored(), (2, Document::default()));
}

#[tokio::test]
async fn a_document_that_means_nothing_is_refused() {
    let trust = trust("");
    for (doc, message) in [
        (
            json!({"models": {"codex/m": {"efforts": {"high": {"design": "low"}}}}}),
            "unknown work type \"design\": known are execute, review",
        ),
        (json!({"models": {"other/m": {"note": "x"}}}), "xolotl has no provider \"other\""),
        (json!({"models": {"codex": {"note": "x"}}}), "is not <provider>/<model>"),
        (json!({"models": {"codex/m": {"efforts": {"Very High": {"execute": "low"}}}}}), "must be lower case"),
        (json!({"work_types": [{"id": "review", "name": "Again"}]}), "review is there already"),
        (json!({"work_types": [{"id": "UI design", "name": "UI design"}]}), "lower case words with hyphens"),
        (json!({"work_types": [{"id": "ui", "name": " "}]}), "give it a name"),
    ] {
        let error = trust.check(&mut document(doc), &providers()).unwrap_err();
        assert!(format!("{error:#}").contains(message), "{error:#}");
    }
    for bad in [
        json!({"models": {"codex/m": {"efforts": {"high": {"execute": "max"}}}}}),
        json!({"models": {"codex/m": {"match": {"openrouter": true}}}}),
        json!({"model": {}}),
    ] {
        assert!(serde_json::from_value::<Document>(bad).is_err());
    }
    let mut outside = document(json!({"models": {"other/m": {"outside": true, "efforts": {"default": {"execute": "low"}}}}}));
    trust.check(&mut outside, &providers()).unwrap();
}

#[tokio::test]
async fn a_provider_that_is_gone_does_not_stop_a_save() {
    let trust = trust("");
    trust.save(0, document(json!({"models": {"codex/m": {"note": "x"}}})), &providers()).await.unwrap();
    let (version, stored) = trust.stored();
    let left: BTreeSet<String> = ["claude".to_string()].into();
    trust.save(version, stored, &left).await.unwrap();
}

#[test]
fn the_configuration_takes_the_place_of_what_is_stored() {
    let trust = trust(
        r#"
        [scores]
        fetch_for = ["claude-1"]
        [catalog.work_types]
        ui-design = "UI design"
        [catalog.trust."codex/gpt-mid"]
        note = "From the file"
        match = { artificial_analysis = "gpt-mid", openrouter = false }
        [catalog.trust."codex/gpt-mid".efforts]
        high = { ui-design = "high" }
        "#,
    );
    let mut stored = document(json!({
        "work_types": [{"id": "ui-design", "name": "Old name"}, {"id": "triage", "name": "Triage"}],
        "fetch_for": ["codex-1"],
        "models": {"codex/gpt-mid": {"note": "stored", "efforts": {"low": {"execute": "low"}}}, "claude/claude-large": {"note": "stays"}}
    }));
    trust.check(&mut stored, &providers()).unwrap();
    let now = trust.effective(&stored);
    let types: Vec<(&str, &str)> = now.work_types.iter().map(|t| (t.id.as_str(), t.name.as_str())).collect();
    assert_eq!(types, [("execute", "Execute"), ("review", "Review"), ("ui-design", "UI design"), ("triage", "Triage")]);
    assert_eq!(now.fetch_for, ["claude-1"]);
    let mid = &now.models["codex/gpt-mid"];
    assert_eq!((mid.note.as_str(), mid.efforts.keys().map(String::as_str).collect::<Vec<_>>()), ("From the file", vec!["high"]));
    assert_eq!(mid.matches.openrouter, Some(Choice::NoMatch));
    assert_eq!(now.models["claude/claude-large"].note, "stays");
}

#[test]
fn a_configuration_can_not_lean_on_what_is_stored() {
    for (config, message) in [
        ("[catalog.trust.\"codex/m\".efforts]\nhigh = { triage = \"low\" }", "unknown work type \"triage\""),
        ("[catalog.work_types]\nreview = \"Again\"", "review is there already"),
        ("[catalog.trust.codex]\nnote = \"x\"", "is not <provider>/<model>"),
    ] {
        let cfg: Config = toml::from_str(config).unwrap();
        let error = format!("{:#}", cfg.validate().unwrap_err());
        assert!(error.contains(message), "{error}");
    }
    assert!(toml::from_str::<Config>("[catalog.trust.\"codex/m\".efforts]\nhigh = { execute = \"max\" }").is_err());
}

#[test]
fn a_work_type_gets_its_id_from_its_name() {
    for (name, id) in [("UI design", "ui-design"), ("  Write -- docs ", "write-docs"), ("!", "")] {
        assert_eq!(work_type_id(name), id);
    }
}
