// ---
// relationships:
//   implements: ../../docs/design/model-trust.md
// ---
//! Artificial Analysis: one entry for each effort of a model.

use anyhow::{Context, Result};
use serde::Deserialize;

use super::{EffortScores, Indexes, ScoredModel, maker_id};

/// One page of `GET /api/v2/language/models/free`, as far as it is used.
#[derive(Debug, Deserialize)]
pub(super) struct Page {
    pub intelligence_index_version: f64,
    pub pagination: Pagination,
    pub data: Vec<Entry>,
}

#[derive(Debug, Deserialize)]
pub(super) struct Pagination {
    pub has_more: bool,
}

#[derive(Debug, Deserialize)]
pub(super) struct Entry {
    id: String,
    name: String,
    slug: String,
    model_creator: Option<Creator>,
    #[serde(default)]
    evaluations: Evaluations,
    artificial_analysis_intelligence_index_cost: Option<IndexCost>,
    performance_v3: Option<Performance>,
}

#[derive(Debug, Deserialize)]
struct Creator {
    name: String,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct Evaluations {
    artificial_analysis_intelligence_index: Option<f64>,
    artificial_analysis_finance_and_accounting_index: Option<f64>,
    artificial_analysis_strategy_and_ops_index: Option<f64>,
    artificial_analysis_legal_index: Option<f64>,
    artificial_analysis_healthcare_and_medical_index: Option<f64>,
    artificial_analysis_engineering_index: Option<f64>,
    artificial_analysis_economics_index: Option<f64>,
}

#[derive(Debug, Deserialize)]
struct IndexCost {
    cost_per_task: Option<CostPerTask>,
}

#[derive(Debug, Deserialize)]
struct CostPerTask {
    total_cost: Option<f64>,
}

#[derive(Debug, Deserialize)]
struct Performance {
    mean_output_tokens_per_second: Option<f64>,
}

/// The labels an entry's name can end in, and the effort each one is to a
/// client. `None` is the row of a model without efforts.
const EFFORTS: &[(&str, Option<&str>)] = &[
    ("non-reasoning", Some("none")),
    ("reasoning", None),
    ("minimal", Some("minimal")),
    ("low", Some("low")),
    ("medium", Some("medium")),
    ("high", Some("high")),
    ("xhigh", Some("xhigh")),
    ("max", Some("max")),
    ("persistent", Some("persistent")),
];

/// The model an entry belongs to and its effort: `Example Large (High, …)` with
/// the slug `example-large-high` is `example-large` at `high`. The highest
/// effort of a model has the plain slug.
fn split<'a>(name: &'a str, slug: &'a str) -> (&'a str, &'a str, Option<&'static str>) {
    let labelled = name.trim_end().strip_suffix(')').and_then(|n| n.rsplit_once('('));
    let Some((title, label)) = labelled else { return (slug, name, None) };
    let label = label.split(',').next().unwrap_or("").trim().to_ascii_lowercase();
    let Some((label, effort)) = EFFORTS.iter().find(|(l, _)| *l == label) else { return (slug, name, None) };
    let model = slug.strip_suffix(label).and_then(|s| s.strip_suffix('-')).filter(|s| !s.is_empty()).unwrap_or(slug);
    (model, title.trim_end(), *effort)
}

pub(super) fn parse_page(body: &[u8]) -> Result<Page> {
    serde_json::from_slice(body).context("the answer is not the list of models that Artificial Analysis documents")
}

/// The entries of every page as models with their efforts.
pub(super) fn models(entries: Vec<Entry>) -> Vec<ScoredModel> {
    let finite = |n: Option<f64>| n.filter(|n| n.is_finite() && *n >= 0.0);
    let mut models: std::collections::BTreeMap<String, ScoredModel> = Default::default();
    for e in entries {
        let (slug, title, effort) = split(&e.name, &e.slug);
        let model = models.entry(slug.to_string()).or_insert_with(|| ScoredModel {
            slug: slug.to_string(),
            title: title.to_string(),
            maker: e.model_creator.as_ref().map(|c| maker_id(&c.name)),
            efforts: Vec::new(),
        });
        if model.efforts.iter().any(|x| x.effort.as_deref() == effort) {
            continue;
        }
        let v = &e.evaluations;
        model.efforts.push(EffortScores {
            effort: effort.map(str::to_string),
            scores: Indexes {
                intelligence_index: finite(v.artificial_analysis_intelligence_index),
                engineering_index: finite(v.artificial_analysis_engineering_index),
                strategy_and_ops_index: finite(v.artificial_analysis_strategy_and_ops_index),
                finance_and_accounting_index: finite(v.artificial_analysis_finance_and_accounting_index),
                economics_index: finite(v.artificial_analysis_economics_index),
                healthcare_and_medical_index: finite(v.artificial_analysis_healthcare_and_medical_index),
                legal_index: finite(v.artificial_analysis_legal_index),
            },
            cost_per_task: finite(e.artificial_analysis_intelligence_index_cost.and_then(|c| c.cost_per_task).and_then(|c| c.total_cost)),
            tokens_per_second: finite(e.performance_v3.and_then(|p| p.mean_output_tokens_per_second)),
            id: e.id,
        });
    }
    models.into_values().collect()
}
