//! Every figure in these tests is made up.

use serde_json::{Value, json};

use super::*;

pub(crate) fn aa_entry(id: &str, name: &str, slug: &str, maker: &str, index: f64, cost: f64) -> Value {
    json!({
        "id": id, "name": name, "slug": slug, "release_date": "2026-01-01",
        "model_creator": {"id": "c", "name": maker, "color": "#000000"},
        "evaluations": {
            "artificial_analysis_intelligence_index": index,
            "artificial_analysis_coding_index": null,
            "artificial_analysis_engineering_index": index + 1.0
        },
        "artificial_analysis_intelligence_index_cost": {"total_cost": 100.0, "cost_per_task": {"total_cost": cost}},
        "pricing": {"price_1m_input_tokens": 1.0, "price_1m_output_tokens": 2.0},
        "performance": {"median_output_tokens_per_second": null},
        "performance_v3": {"mean_output_tokens_per_second": 50.0}
    })
}

pub(crate) fn aa_page(entries: Vec<Value>, page: u32, has_more: bool, version: f64) -> Value {
    json!({
        "tier": "free", "intelligence_index_version": version,
        "pagination": {"page": page, "page_size": 200, "total_pages": 2, "has_more": has_more},
        "data": entries
    })
}

fn read(entries: Vec<Value>) -> Vec<ScoredModel> {
    let page = artificial_analysis::parse_page(aa_page(entries, 1, false, 7.2).to_string().as_bytes()).unwrap();
    artificial_analysis::models(page.data)
}

fn efforts(m: &ScoredModel) -> Vec<Option<&str>> {
    m.efforts.iter().map(|e| e.effort.as_deref()).collect()
}

#[test]
fn the_entries_of_a_model_become_its_efforts() {
    let models = read(vec![
        aa_entry("1", "Example Large (High, Default Fallback)", "example-large-high", "Example AI", 60.0, 0.5),
        aa_entry("2", "Example Large (Max)", "example-large", "Example AI", 70.0, 1.5),
        aa_entry("3", "Example Large (Non-reasoning)", "example-large-non-reasoning", "Example AI", 30.0, 0.1),
        aa_entry("4", "Example Small", "example-small", "Example AI", 20.0, 0.05),
    ]);
    assert_eq!(models.iter().map(|m| m.slug.as_str()).collect::<Vec<_>>(), ["example-large", "example-small"]);
    assert_eq!(efforts(&models[0]), [Some("high"), Some("max"), Some("none")]);
    assert_eq!(models[0].title, "Example Large");
    assert_eq!(models[0].maker.as_deref(), Some("example-ai"));
    assert_eq!(models[0].efforts[0].cost_per_task, Some(0.5));
    assert_eq!(models[0].efforts[0].scores.engineering_index, Some(61.0));
    assert_eq!(models[0].efforts[0].tokens_per_second, Some(50.0));
    assert_eq!(efforts(&models[1]), [None]);
}

#[test]
fn a_label_that_is_no_effort_stays_in_the_name() {
    let models = read(vec![
        aa_entry("1", "Example (Preview)", "example-preview", "Example AI", 1.0, 1.0),
        aa_entry("2", "Example (Blue Edition, max)", "example-blue-edition", "Example AI", 1.0, 1.0),
        aa_entry("3", "Example (Reasoning)", "example-reasoning", "Example AI", 1.0, 1.0),
    ]);
    let seen: Vec<(&str, &str)> = models.iter().map(|m| (m.slug.as_str(), m.title.as_str())).collect();
    assert_eq!(
        seen,
        [("example", "Example"), ("example-blue-edition", "Example (Blue Edition, max)"), ("example-preview", "Example (Preview)")]
    );
    assert_eq!(efforts(&models[0]), [None], "`Reasoning` is not something a client can ask for");
}

#[test]
fn a_figure_that_is_not_measured_stays_unknown() {
    let mut e = aa_entry("1", "Example (Low)", "example-low", "Example AI", 1.0, 1.0);
    e["evaluations"] = json!({"artificial_analysis_intelligence_index": null});
    e["artificial_analysis_intelligence_index_cost"] = Value::Null;
    e["performance_v3"] = Value::Null;
    e["model_creator"] = Value::Null;
    let model = read(vec![e]).remove(0);
    assert_eq!(model.maker, None);
    assert_eq!(model.efforts[0].scores, Indexes::default());
    assert_eq!((model.efforts[0].cost_per_task, model.efforts[0].tokens_per_second), (None, None));
    assert!(artificial_analysis::parse_page(br#"{"error": "no"}"#).is_err());
}

#[test]
fn openrouter_gives_one_set_of_figures_for_each_model() {
    let body = json!({
        "data": [
            {"source": "artificial-analysis", "model_permaslug": "example/large-20260101", "display_name": "Large",
             "intelligence_index": 61.0, "coding_agent_index": 55.0, "coding_agent_name": "Agent", "agentic_index": null, "pricing": {}},
            {"source": "design-arena", "model_permaslug": "example/large-20260101", "display_name": "Large", "arena": "models", "category": "website", "elo": 1200.5},
            {"source": "design-arena", "model_permaslug": "example/large-20260101", "display_name": "Large", "arena": "models", "category": "svg", "elo": 1100.0},
            {"source": "openrouter", "model_permaslug": "example/large-20260101", "display_name": "Large", "benchmark_type": "x", "accuracy": 0.5},
            {"source": "one-of-tomorrow", "anything": 1}
        ],
        "meta": {"as_of": "2026-01-01T00:00:00Z", "version": "v1"}
    });
    let models = openrouter::parse(body.to_string().as_bytes()).unwrap();
    assert_eq!(models.len(), 1);
    assert_eq!(models[0].id, "example/large-20260101");
    let best = &models[0].best_effort;
    assert_eq!((best.indexes.intelligence_index, best.coding_agent_index, best.cyber_index), (Some(61.0), Some(55.0), None));
    assert_eq!(best.design_arena, BTreeMap::from([("svg".into(), 1100.0), ("website".into(), 1200.5)]));
}

#[test]
fn names_are_compared_without_what_differs_between_services() {
    for (name, expected) in [
        ("gpt-6.2-sol", "gpt-6-2-sol"),
        ("moonshotai/kimi-k3", "kimi-k3"),
        ("anthropic/claude-opus-5.6-20261221", "claude-opus-5-6"),
        ("example-2026-01-31", "example"),
        ("Example-Large", "example-large"),
        ("mistral-small-2603", "mistral-small-2603"),
        ("20260101", "20260101"),
    ] {
        assert_eq!(comparable(name), expected, "{name}");
    }
}

#[test]
fn a_maker_is_told_by_the_namespace_then_the_family() {
    for (model, maker) in [
        ("claude-opus-5-6", Some("anthropic")),
        ("anthropic/claude-opus-5", Some("anthropic")),
        ("x-ai/grok-4.7", Some("xai")),
        ("grok-4.7", Some("xai")),
        ("qwen3.8-max", Some("alibaba")),
        ("openrouter/qwen/qwen3", Some("alibaba")),
        ("moonshotai/kimi-k3", Some("moonshotai")),
        ("gptastic", None),
        ("something-else", None),
    ] {
        assert_eq!(maker_of_name(model).as_deref(), maker, "{model}");
    }
    assert_eq!(maker_id("SpaceXAI"), "xai");
    assert_eq!(maker_id("Kimi"), "moonshotai");
}
