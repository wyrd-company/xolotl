// ---
// relationships:
//   implements: ../../docs/design/model-trust.md
// ---
//! OpenRouter: one entry for each model and benchmark, at the model's best effort.

use std::collections::BTreeMap;

use anyhow::{Context, Result};
use serde::Deserialize;

use super::{BestEffort, BestEffortModel, Indexes};

#[derive(Debug, Deserialize)]
struct Answer {
    data: Vec<Item>,
}

/// An item of `GET /api/v1/benchmarks`. A source that is not known, or that
/// has no figure for a model as a whole, is passed over.
#[derive(Debug, Deserialize)]
#[serde(tag = "source", rename_all = "kebab-case")]
enum Item {
    ArtificialAnalysis(Box<Scored>),
    DesignArena {
        model_permaslug: String,
        display_name: String,
        category: String,
        elo: f64,
    },
    #[serde(other)]
    Other,
}

#[derive(Debug, Deserialize)]
struct Scored {
    model_permaslug: String,
    display_name: String,
    #[serde(flatten)]
    indexes: Indexes,
    #[serde(default)]
    coding_agent_index: Option<f64>,
    #[serde(default)]
    cyber_index: Option<f64>,
    #[serde(default)]
    decision_index: Option<f64>,
    #[serde(default)]
    multilingual_index: Option<f64>,
    #[serde(default)]
    openness_index: Option<f64>,
}

pub(super) fn parse(body: &[u8]) -> Result<Vec<BestEffortModel>> {
    let answer: Answer = serde_json::from_slice(body).context("the answer is not the list of benchmarks that OpenRouter documents")?;
    let mut models: BTreeMap<String, BestEffortModel> = BTreeMap::new();
    let entry = |models: &mut BTreeMap<String, BestEffortModel>, id: String, title: String, f: &dyn Fn(&mut BestEffort)| {
        let model = models.entry(id.clone()).or_insert_with(|| BestEffortModel { id, title, best_effort: BestEffort::default() });
        f(&mut model.best_effort);
    };
    for item in answer.data {
        match item {
            Item::ArtificialAnalysis(s) => entry(&mut models, s.model_permaslug.clone(), s.display_name.clone(), &|b| {
                b.indexes = s.indexes.clone();
                b.coding_agent_index = s.coding_agent_index;
                b.cyber_index = s.cyber_index;
                b.decision_index = s.decision_index;
                b.multilingual_index = s.multilingual_index;
                b.openness_index = s.openness_index;
            }),
            Item::DesignArena { model_permaslug, display_name, category, elo } => entry(&mut models, model_permaslug, display_name, &|b| {
                b.design_arena.insert(category.clone(), elo);
            }),
            Item::Other => {}
        }
    }
    Ok(models.into_values().collect())
}
