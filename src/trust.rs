// ---
// relationships:
//   implements: ../docs/design/model-trust.md
// ---
//! How far an owner trusts each model with each kind of work, and which models
//! that offers for a piece of work.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::str::FromStr;

use anyhow::{Context, Result};
use parking_lot::RwLock;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::Value;

use crate::config::Config;
use crate::scores::{BestEffort, Indexes, Source};
use crate::secrets::{Conflict, Secrets};
use crate::subscription::AccountView;

const PATH: &str = "trust";
/// The key of a model's row when it has no efforts.
pub const DEFAULT_EFFORT: &str = "default";
/// Efforts from the least to the most, for the order of a model's rows.
const EFFORTS: [&str; 8] = ["none", "minimal", "low", "medium", "high", "xhigh", "max", "persistent"];

/// How demanding a piece of work is, and the most that a model is trusted with.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Level {
    Low,
    Normal,
    High,
}

impl Level {
    pub const ALL: [Level; 3] = [Level::Low, Level::Normal, Level::High];
}

impl FromStr for Level {
    type Err = anyhow::Error;
    fn from_str(s: &str) -> Result<Self> {
        match s {
            "low" => Ok(Level::Low),
            "normal" => Ok(Level::Normal),
            "high" => Ok(Level::High),
            _ => anyhow::bail!("unknown level {s:?}: use low, normal or high"),
        }
    }
}

impl fmt::Display for Level {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Level::Low => "low",
            Level::Normal => "normal",
            Level::High => "high",
        })
    }
}

/// A kind of work.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkType {
    pub id: String,
    pub name: String,
}

/// The work types that always exist.
pub fn first_work_types() -> Vec<WorkType> {
    [("execute", "Execute"), ("review", "Review")].map(|(id, name)| WorkType { id: id.into(), name: name.into() }).into()
}

/// The ID that a work type gets from its name.
pub fn work_type_id(name: &str) -> String {
    let words: Vec<String> =
        name.to_ascii_lowercase().split(|c: char| !c.is_ascii_alphanumeric()).filter(|w| !w.is_empty()).map(str::to_string).collect();
    words.join("-")
}

/// Which of a source's models a model is, when an owner has said so.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Choice {
    /// `false`: the source doesn't have the model.
    NoMatch,
    Identity(String),
}

impl Serialize for Choice {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        match self {
            Choice::NoMatch => s.serialize_bool(false),
            Choice::Identity(id) => s.serialize_str(id),
        }
    }
}

impl<'de> Deserialize<'de> for Choice {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        match Value::deserialize(d)? {
            Value::Bool(false) => Ok(Choice::NoMatch),
            Value::String(id) if !id.is_empty() => Ok(Choice::Identity(id)),
            other => Err(serde::de::Error::custom(format!("a match is an identity at the source, or false for none, not {other}"))),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Matches {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub artificial_analysis: Option<Choice>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub openrouter: Option<Choice>,
}

impl Matches {
    pub fn of(&self, source: Source) -> Option<&Choice> {
        match source {
            Source::ArtificialAnalysis => self.artificial_analysis.as_ref(),
            Source::Openrouter => self.openrouter.as_ref(),
        }
    }
}

/// Work type -> the highest level an effort may do.
pub type EffortTrust = BTreeMap<String, Level>;

/// What an owner says about one model.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Entry {
    #[serde(skip_serializing_if = "String::is_empty")]
    pub note: String,
    #[serde(rename = "match", skip_serializing_if = "is_default")]
    pub matches: Matches,
    /// A model that xolotl doesn't route.
    #[serde(skip_serializing_if = "is_default")]
    pub outside: bool,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub efforts: BTreeMap<String, EffortTrust>,
}

fn is_default<T: Default + PartialEq>(v: &T) -> bool {
    *v == T::default()
}

/// The owner's decisions, as stored in OpenBao.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Document {
    /// The ones an owner added.
    pub work_types: Vec<WorkType>,
    /// The accounts whose new models are a reason to fetch scores.
    pub fetch_for: Vec<String>,
    /// `provider/model` -> what the owner says about it.
    pub models: BTreeMap<String, Entry>,
}

impl Document {
    /// Without entries and efforts that say nothing.
    fn normalize(&mut self) {
        for e in self.models.values_mut() {
            e.note = e.note.trim().to_string();
            e.efforts.retain(|_, trust| !trust.is_empty());
        }
        self.models.retain(|_, e| *e != Entry::default());
        let mut seen = BTreeSet::new();
        self.fetch_for.retain(|a| seen.insert(a.clone()));
    }
}

/// The provider and model of a key of [`Document::models`].
pub fn split_key(key: &str) -> Option<(&str, &str)> {
    key.split_once('/').filter(|(p, m)| !p.is_empty() && !m.is_empty())
}

/// What is wrong with an entry, beside its types.
fn check_entry(key: &str, e: &Entry, types: &BTreeSet<&str>) -> Result<()> {
    anyhow::ensure!(split_key(key).is_some(), "{key:?} is not <provider>/<model>");
    anyhow::ensure!(e.note.len() <= 4000, "{key}: the note is longer than 4000 bytes");
    for (effort, trust) in &e.efforts {
        let word = !effort.is_empty() && effort.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-');
        anyhow::ensure!(word, "{key}: effort {effort:?} must be lower case letters, digits and hyphens");
        for work in trust.keys() {
            anyhow::ensure!(types.contains(work.as_str()), "{key}: unknown work type {work:?}: {}", list(types));
        }
    }
    Ok(())
}

fn list(ids: &BTreeSet<&str>) -> String {
    format!("known are {}", ids.iter().copied().collect::<Vec<_>>().join(", "))
}

fn check_types(types: &[WorkType]) -> Result<()> {
    let mut seen: BTreeSet<String> = first_work_types().into_iter().map(|t| t.id).collect();
    for t in types {
        anyhow::ensure!(!t.id.is_empty() && t.id == work_type_id(&t.id), "work type ID {:?} must be lower case words with hyphens", t.id);
        anyhow::ensure!(!t.name.trim().is_empty() && t.name.len() <= 80, "work type {}: give it a name of at most 80 bytes", t.id);
        anyhow::ensure!(seen.insert(t.id.clone()), "work type {} is there already", t.id);
    }
    Ok(())
}

#[derive(Debug, thiserror::Error)]
pub enum SaveError {
    #[error("someone else has saved since you read this; read it again")]
    Conflict,
    #[error("{0:#}")]
    Invalid(anyhow::Error),
    #[error("{0:#}")]
    Store(anyhow::Error),
}

/// The stored document with the configuration over it.
pub struct Trust {
    secrets: Secrets,
    configured: Document,
    fetch_for: Option<Vec<String>>,
    stored: RwLock<(u64, Document)>,
    /// Held by a save and by a reload, so that a reload never puts back what a
    /// save has replaced since it was read.
    changes: tokio::sync::Mutex<()>,
}

/// What the configuration sets, which the page shows and doesn't edit.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Configured {
    pub work_types: Vec<String>,
    pub models: Vec<String>,
    pub fetch_for: bool,
}

/// Trust in the configuration names only work types that are there without the
/// stored document, so that nothing an owner removes can stop the next start.
pub fn validate_config(cfg: &Config) -> Result<()> {
    let types = configured_types(cfg);
    check_types(&types).context("catalog.work_types")?;
    let first = first_work_types();
    let ids: BTreeSet<&str> = first.iter().chain(&types).map(|t| t.id.as_str()).collect();
    for (key, entry) in &cfg.catalog.trust {
        check_entry(key, entry, &ids).context("catalog.trust")?;
    }
    Ok(())
}

fn configured_types(cfg: &Config) -> Vec<WorkType> {
    cfg.catalog.work_types.iter().map(|(id, name)| WorkType { id: id.clone(), name: name.clone() }).collect()
}

impl Trust {
    pub fn new(cfg: &Config, secrets: Secrets) -> Self {
        let configured = Document { work_types: configured_types(cfg), models: cfg.catalog.trust.clone(), ..Default::default() };
        Self { secrets, configured, fetch_for: cfg.scores.fetch_for.clone(), stored: Default::default(), changes: Default::default() }
    }

    pub async fn reload(&self) -> Result<()> {
        let _changes = self.changes.lock().await;
        self.reload_locked().await
    }

    async fn reload_locked(&self) -> Result<()> {
        let (data, version) = self.secrets.get_versioned(PATH).await?;
        let document = match data {
            Some(m) => serde_json::from_value(Value::Object(m)).context("the stored trust document can't be read")?,
            None => Document::default(),
        };
        *self.stored.write() = (version, document);
        Ok(())
    }

    /// The document as stored, and its version.
    pub fn stored(&self) -> (u64, Document) {
        self.stored.read().clone()
    }

    pub fn configured(&self) -> Configured {
        Configured {
            work_types: self.configured.work_types.iter().map(|t| t.id.clone()).collect(),
            models: self.configured.models.keys().cloned().collect(),
            fetch_for: self.fetch_for.is_some(),
        }
    }

    /// `document` as it takes effect: with every work type, and with what the
    /// configuration sets in the place of what is stored.
    pub fn effective(&self, document: &Document) -> Document {
        let mut out = document.clone();
        out.work_types.retain(|t| !self.configured.work_types.iter().any(|c| c.id == t.id));
        out.work_types.splice(0..0, first_work_types().into_iter().chain(self.configured.work_types.iter().cloned()));
        out.models.extend(self.configured.models.clone());
        if let Some(accounts) = &self.fetch_for {
            out.fetch_for = accounts.clone();
        }
        out
    }

    pub fn current(&self) -> Document {
        self.effective(&self.stored.read().1)
    }

    /// Check a document that someone wants to save, or see the effect of.
    /// `providers` are xolotl's.
    pub fn check(&self, document: &mut Document, providers: &BTreeSet<String>) -> Result<()> {
        document.normalize();
        // A type that the configuration has taken over may still be stored.
        let own: Vec<WorkType> =
            document.work_types.iter().filter(|t| !self.configured.work_types.iter().any(|c| c.id == t.id)).cloned().collect();
        check_types(&own)?;
        let first = first_work_types();
        let types: BTreeSet<&str> = first.iter().chain(&self.configured.work_types).chain(&own).map(|t| t.id.as_str()).collect();
        let stored = &self.stored.read().1;
        for (key, entry) in &document.models {
            check_entry(key, entry, &types)?;
            let provider = split_key(key).expect("checked").0;
            let known = entry.outside || providers.contains(provider) || stored.models.contains_key(key);
            anyhow::ensure!(known, "{key}: xolotl has no provider {provider:?}; mark a model that it doesn't route as outside");
        }
        Ok(())
    }

    /// Save a document in the place of version `version`.
    pub async fn save(&self, version: u64, mut document: Document, providers: &BTreeSet<String>) -> Result<(), SaveError> {
        self.check(&mut document, providers).map_err(SaveError::Invalid)?;
        let Value::Object(data) = serde_json::to_value(&document).map_err(|e| SaveError::Store(e.into()))? else {
            unreachable!("a document is an object")
        };
        let _changes = self.changes.lock().await;
        match self.secrets.put_cas(PATH, data, version).await {
            Ok(version) => {
                *self.stored.write() = (version, document);
                Ok(())
            }
            Err(e) if e.downcast_ref::<Conflict>().is_some() => {
                // The next read gives the caller what the other one saved.
                if let Err(e) = self.reload_locked().await {
                    tracing::warn!(error = %format!("{e:#}"), "could not reload the trust document");
                }
                Err(SaveError::Conflict)
            }
            Err(e) => Err(SaveError::Store(e)),
        }
    }
}

/// One effort of one model, as `GET /models` gives it.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Row {
    pub provider: String,
    pub model: String,
    /// What a client sends to reach the model.
    pub name: String,
    /// `None` for a model without efforts.
    pub effort: Option<String>,
    pub maker: Option<String>,
    pub trust: EffortTrust,
    pub note: Option<String>,
    pub input_cost_per_token: Option<f64>,
    pub output_cost_per_token: Option<f64>,
    pub cost_per_task: Option<f64>,
    pub scores: Option<Indexes>,
    pub tokens_per_second: Option<f64>,
    pub best_effort: Option<BestEffort>,
    /// `None`: xolotl doesn't route the model, so it doesn't know.
    pub reachable: Option<bool>,
    pub reachable_at: Option<i64>,
}

impl Row {
    fn index(&self) -> Option<f64> {
        self.scores.as_ref().and_then(|s| s.intelligence_index)
    }

    /// Cheapest first: by the known cost of a task, then by list price, then
    /// the ones without either.
    fn order(&self, other: &Row) -> std::cmp::Ordering {
        let known = |a: Option<f64>, b: Option<f64>| match (a, b) {
            (Some(a), Some(b)) => a.total_cmp(&b),
            (a, b) => b.is_some().cmp(&a.is_some()),
        };
        let price = |r: &Row| Some(r.input_cost_per_token? + r.output_cost_per_token?);
        known(self.cost_per_task, other.cost_per_task)
            .then_with(|| known(price(self), price(other)))
            .then_with(|| other.index().unwrap_or(-1.0).total_cmp(&self.index().unwrap_or(-1.0)))
            .then_with(|| {
                (&self.provider, &self.model, effort_rank(&self.effort)).cmp(&(&other.provider, &other.model, effort_rank(&other.effort)))
            })
    }
}

/// Where an effort stands among a model's.
pub fn effort_rank(effort: &Option<String>) -> (usize, Option<String>) {
    let known = effort.as_deref().map_or(0, |e| EFFORTS.iter().position(|k| *k == e).map_or(EFFORTS.len() + 1, |i| i + 1));
    (known, effort.clone())
}

/// A piece of work that someone looks for a model for.
#[derive(Debug, Clone, Default)]
pub struct Question {
    /// Every model, trusted or not, when there is none.
    pub work: Option<(String, Level)>,
    /// The maker whose models are left out.
    pub apart_from: Option<String>,
}

/// The rows that answer a question, in the order to try them.
pub fn offered(rows: &[Row], question: &Question) -> Vec<Row> {
    let trusted = |r: &Row| question.work.as_ref().is_none_or(|(work, level)| r.trust.get(work).is_some_and(|t| t >= level));
    // A maker that isn't known may be the one to leave out.
    let apart = |r: &Row| question.apart_from.as_ref().is_none_or(|maker| r.maker.as_ref().is_some_and(|m| m != maker));
    let mut out: Vec<Row> = rows.iter().filter(|r| trusted(r) && apart(r)).cloned().collect();
    out.sort_by(Row::order);
    out
}

/// The maker that `apart_from` means: of a model, of a subscription, or by its ID.
pub fn maker_apart(value: &str, rows: &[Row]) -> Result<String> {
    let known: BTreeSet<&str> = rows.iter().filter_map(|r| r.maker.as_deref()).collect();
    if let Some((provider, model)) = split_key(value) {
        let row = rows.iter().find(|r| r.provider == provider && r.model == model).and_then(|r| r.maker.clone());
        return row
            .or_else(|| crate::scores::maker_of_name(model))
            .with_context(|| format!("the maker of {value} is not known; give a maker: {}", list(&known)));
    }
    match value {
        "claude" => Ok("anthropic".into()),
        "codex" => Ok("openai".into()),
        "grok" => Ok("xai".into()),
        maker if known.contains(maker) => Ok(maker.to_string()),
        _ => anyhow::bail!("apart_from takes <provider>/<model>, claude, codex, grok or a maker: {}", list(&known)),
    }
}

/// When an account can serve a model.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Free {
    Now,
    At(i64),
    /// No time is known, or only a person can change it.
    Unknown,
}

/// When `account` can serve `model`: after a cooldown, and after every window
/// for the model's family that is used up has reset.
pub fn free(account: &AccountView, model: &str, now: i64) -> Free {
    let row = &account.row;
    if !row.enabled || row.auth_failed || (!account.available && !row.cooling_down(now)) {
        return Free::Unknown;
    }
    let mut free = Free::Now;
    if row.cooling_down(now) {
        free = free.max(row.cooldown_until.map_or(Free::Unknown, Free::At));
    }
    let model = model.to_ascii_lowercase();
    for w in account.usage.iter().flat_map(|u| &u.windows) {
        // `7d-fable` is for the models with that word in their name.
        let family = w.name.split_once('-').is_some_and(|(_, family)| model.split('-').any(|word| word == family));
        let reset = w.resets_at.is_some_and(|at| at <= now);
        if family && w.used_percent >= 100.0 && !reset {
            free = free.max(w.resets_at.map_or(Free::Unknown, Free::At));
        }
    }
    free
}

#[cfg(test)]
mod tests;
