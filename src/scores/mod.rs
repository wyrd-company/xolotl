// ---
// relationships:
//   implements: ../../docs/design/model-trust.md
// ---
//! Published scores of models: what xolotl keeps of each source, when it
//! fetches, and which of a source's models a model of the catalog is.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

pub use fetch::{Copy, NotFetched, Scores, Snapshot, SourceView};

mod artificial_analysis;
mod fetch;
mod openrouter;
#[cfg(test)]
pub(crate) mod tests;

/// A service that publishes scores.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "kebab-case")]
pub enum Source {
    ArtificialAnalysis,
    Openrouter,
}

impl Source {
    pub const ALL: [Source; 2] = [Source::ArtificialAnalysis, Source::Openrouter];

    pub fn as_str(self) -> &'static str {
        match self {
            Source::ArtificialAnalysis => "artificial-analysis",
            Source::Openrouter => "openrouter",
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Source::ArtificialAnalysis => "Artificial Analysis",
            Source::Openrouter => "OpenRouter",
        }
    }

    pub fn url(self) -> &'static str {
        match self {
            Source::ArtificialAnalysis => "https://artificialanalysis.ai",
            Source::Openrouter => "https://openrouter.ai",
        }
    }
}

/// The indexes that both sources have. `None` is not measured.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Indexes {
    pub intelligence_index: Option<f64>,
    pub engineering_index: Option<f64>,
    pub strategy_and_ops_index: Option<f64>,
    pub finance_and_accounting_index: Option<f64>,
    pub economics_index: Option<f64>,
    pub healthcare_and_medical_index: Option<f64>,
    pub legal_index: Option<f64>,
}

/// One effort of a model on Artificial Analysis.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EffortScores {
    /// The source's own ID of this entry, which outlives its name and slug.
    pub id: String,
    /// `None` for a model that is listed without efforts.
    pub effort: Option<String>,
    pub scores: Indexes,
    /// US dollars for each task of the Intelligence Index.
    pub cost_per_task: Option<f64>,
    pub tokens_per_second: Option<f64>,
}

/// A model on Artificial Analysis.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ScoredModel {
    pub slug: String,
    pub title: String,
    pub maker: Option<String>,
    pub efforts: Vec<EffortScores>,
}

/// A model on OpenRouter, whose figures are at its best effort.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BestEffortModel {
    pub id: String,
    pub title: String,
    pub best_effort: BestEffort,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct BestEffort {
    #[serde(flatten)]
    pub indexes: Indexes,
    pub coding_agent_index: Option<f64>,
    pub cyber_index: Option<f64>,
    pub decision_index: Option<f64>,
    pub multilingual_index: Option<f64>,
    pub openness_index: Option<f64>,
    /// Category -> Elo rating.
    pub design_arena: BTreeMap<String, f64>,
}

/// A name in the form that names are compared in: the last path segment, in
/// lower case, with hyphens for dots and without a date at the end.
pub fn comparable(name: &str) -> String {
    let last = name.rsplit('/').next().unwrap_or(name).to_ascii_lowercase().replace('.', "-");
    let digits = |s: &str, n: usize| s.len() == n && s.bytes().all(|b| b.is_ascii_digit());
    let parts: Vec<&str> = last.split('-').collect();
    let keep = match parts.as_slice() {
        [head @ .., y, m, d] if !head.is_empty() && digits(y, 4) && y.starts_with("20") && digits(m, 2) && digits(d, 2) => head.len(),
        [head @ .., date] if !head.is_empty() && digits(date, 8) && date.starts_with("20") => head.len(),
        all => all.len(),
    };
    parts[..keep].join("-")
}

/// Model families whose names tell their maker.
const FAMILIES: &[(&str, &str)] = &[
    ("claude", "anthropic"),
    ("gpt", "openai"),
    ("codex", "openai"),
    ("gemini", "google"),
    ("gemma", "google"),
    ("grok", "xai"),
    ("kimi", "moonshotai"),
    ("qwen", "alibaba"),
    ("minimax", "minimax"),
    ("glm", "zai"),
    ("deepseek", "deepseek"),
    ("mistral", "mistral"),
    ("codestral", "mistral"),
    ("devstral", "mistral"),
    ("magistral", "mistral"),
    ("llama", "meta"),
    ("muse", "meta"),
];

/// Other ways that namespaces and sources write a maker.
const MAKER_NAMES: &[(&str, &str)] = &[
    ("x-ai", "xai"),
    ("spacexai", "xai"),
    ("kimi", "moonshotai"),
    ("moonshot-ai", "moonshotai"),
    ("mistralai", "mistral"),
    ("meta-llama", "meta"),
    ("qwen", "alibaba"),
    ("z-ai", "zai"),
    ("zhipu", "zai"),
];

/// The ID of a maker, from a namespace or from the name a source gives it.
pub fn maker_id(name: &str) -> String {
    let id = name.trim().to_ascii_lowercase().replace([' ', '.'], "-");
    MAKER_NAMES.iter().find(|(n, _)| *n == id).map_or(id, |(_, m)| m.to_string())
}

/// The maker that a model's name tells: its namespace, else its family.
pub fn maker_of_name(model: &str) -> Option<String> {
    let (namespace, last) = match model.rsplit_once('/') {
        Some((n, last)) => (n.rsplit('/').next(), last),
        None => (None, model),
    };
    if let Some(n) = namespace.filter(|n| !n.is_empty()) {
        return Some(maker_id(n));
    }
    let last = last.to_ascii_lowercase();
    // `qwen3.8-max` and `gpt-6`: the family ends where a digit or a hyphen begins.
    FAMILIES
        .iter()
        .find(|(family, _)| {
            last.strip_prefix(family).is_some_and(|rest| rest.is_empty() || rest.starts_with(|c: char| c == '-' || c.is_ascii_digit()))
        })
        .map(|(_, maker)| maker.to_string())
}
