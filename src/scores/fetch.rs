// ---
// relationships:
//   implements: ../../docs/design/model-trust.md
// ---
//! The copies of the sources, and when another one is fetched.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use parking_lot::RwLock;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use super::{BestEffortModel, ScoredModel, Source, artificial_analysis, comparable, openrouter};
use crate::config::ScoresConfig;
use crate::db::{Db, SourceRow, now};
use crate::secrets::Secrets;

const DAY: i64 = 86_400;
/// Far more than the list has. A source that never ends its list is broken.
const MAX_PAGES: u32 = 40;
const TIMEOUT: Duration = Duration::from_secs(60);

/// Everything xolotl keeps of one source's last good answer. Each source fills
/// its own part.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Copy {
    pub index_version: Option<f64>,
    #[serde(default)]
    pub models: Vec<ScoredModel>,
    #[serde(default)]
    pub best_effort: Vec<BestEffortModel>,
    #[serde(skip)]
    index: Index,
}

/// Where each identity and name is in a [`Copy`].
#[derive(Debug, Clone, Default, PartialEq)]
struct Index {
    entries: HashMap<String, usize>,
    slugs: HashMap<String, usize>,
    best: HashMap<String, usize>,
    /// When a source lists a model under several dates, the last one is it.
    best_names: HashMap<String, usize>,
}

impl Copy {
    fn new(index_version: Option<f64>, models: Vec<ScoredModel>, best_effort: Vec<BestEffortModel>) -> Self {
        let index = Index {
            entries: models.iter().enumerate().flat_map(|(i, m)| m.efforts.iter().map(move |e| (e.id.clone(), i))).collect(),
            slugs: models.iter().enumerate().map(|(i, m)| (m.slug.clone(), i)).collect(),
            best: best_effort.iter().enumerate().map(|(i, m)| (m.id.clone(), i)).collect(),
            best_names: best_effort.iter().enumerate().map(|(i, m)| (comparable(&m.id), i)).collect(),
        };
        Self { index_version, models, best_effort, index }
    }

    /// The scored model that `identity` is, or belongs to: an entry's ID, or a slug.
    pub fn scored(&self, identity: &str) -> Option<&ScoredModel> {
        self.index.entries.get(identity).or_else(|| self.index.slugs.get(identity)).map(|i| &self.models[*i])
    }

    pub fn best(&self, identity: &str) -> Option<&BestEffortModel> {
        self.index.best.get(identity).map(|i| &self.best_effort[*i])
    }

    fn has(&self, identity: &str) -> bool {
        self.index.entries.contains_key(identity) || self.index.best.contains_key(identity)
    }

    /// The identity of the model with this name.
    fn by_name(&self, model: &str) -> Option<String> {
        let name = comparable(model);
        let scored = self.index.slugs.get(&name).and_then(|i| self.models[*i].efforts.first()).map(|e| e.id.clone());
        scored.or_else(|| self.index.best_names.get(&name).map(|i| self.best_effort[*i].id.clone()))
    }
}

/// Why a fetch did not begin.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum NotFetched {
    #[error("no key is set")]
    NoKey,
    #[error("the source refused the key; replace it")]
    Refused,
    #[error("a fetch is running")]
    Running,
    #[error("no requests are left until the limit resets")]
    Limited { until: i64 },
}

#[derive(Default)]
struct Slot {
    key: Option<String>,
    /// Counts each time a key is saved or removed, also when it is the same one.
    installation: u64,
    copy: Option<Arc<Copy>>,
    row: SourceRow,
    fetching: bool,
}

/// A source as the page shows it.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct SourceView {
    pub name: &'static str,
    pub url: &'static str,
    pub key: bool,
    pub index_version: Option<f64>,
    pub fetched_at: Option<i64>,
    pub attempted_at: Option<i64>,
    pub error: Option<String>,
    pub requests_left: Option<i64>,
    pub resets_at: Option<i64>,
    pub reason: Option<String>,
    pub fetching: bool,
}

impl Slot {
    /// The copy, while there is a key.
    fn copy(&self) -> Option<Arc<Copy>> {
        self.copy.clone().filter(|_| self.key.is_some())
    }

    fn view(&self, source: Source) -> SourceView {
        let key = self.key.is_some();
        let row = if key { self.row.clone() } else { SourceRow::default() };
        SourceView {
            name: source.name(),
            url: source.url(),
            key,
            index_version: self.copy().and_then(|c| c.index_version),
            fetched_at: row.fetched_at,
            attempted_at: row.attempted_at,
            error: row.error,
            requests_left: row.requests_left,
            resets_at: row.resets_at,
            reason: row.reason,
            fetching: self.fetching,
        }
    }
}

/// (source, provider, model) -> the identity found by name.
type Matches = HashMap<(Source, String, String), String>;

/// What every source says at one moment. An answer is made from one of these,
/// so a fetch or the removal of a key changes all of it or none.
pub struct Snapshot {
    sources: HashMap<Source, (SourceView, Option<Arc<Copy>>)>,
    matches: Arc<Matches>,
}

impl Snapshot {
    pub fn view(&self, source: Source) -> &SourceView {
        &self.sources[&source].0
    }

    /// The copy of a source, while the source has a key.
    pub fn copy(&self, source: Source) -> Option<&Copy> {
        self.sources[&source].1.as_deref()
    }

    /// The identity that a model of the catalog has at a source, as found by name.
    pub fn matched(&self, source: Source, provider: &str, model: &str) -> Option<String> {
        let copy = self.copy(source)?;
        let kept = self.matches.get(&(source, provider.to_string(), model.to_string()));
        kept.filter(|id| copy.has(id)).cloned().or_else(|| copy.by_name(model))
    }
}

pub struct Scores {
    cfg: ScoresConfig,
    db: Db,
    secrets: Secrets,
    http: reqwest::Client,
    slots: RwLock<HashMap<Source, Slot>>,
    matches: RwLock<Arc<Matches>>,
    /// Held by whoever changes a source's key or stores its copy, so that a
    /// copy is never stored for a key that is gone.
    publish: HashMap<Source, tokio::sync::Mutex<()>>,
}

/// Whether xolotl fetches by itself now, and the new model it is for, if any.
/// `newest` is the model that a chosen account listed last.
fn due(row: &SourceRow, newest: Option<&(String, i64)>, fetch_days: u32, now: i64) -> Option<Option<String>> {
    let Some(attempted_at) = row.attempted_at else { return Some(None) };
    if now - attempted_at < DAY {
        return None;
    }
    if row.error.is_some() {
        return Some(row.reason.clone());
    }
    if let Some((model, at)) = newest
        && *at > attempted_at
    {
        return Some(Some(model.clone()));
    }
    let old = row.fetched_at.is_none_or(|at| now - at >= i64::from(fetch_days) * DAY);
    (fetch_days > 0 && old).then_some(None)
}

fn blocked(row: &SourceRow, now: i64) -> Option<NotFetched> {
    if row.refused {
        return Some(NotFetched::Refused);
    }
    match (row.requests_left, row.resets_at) {
        (Some(0), Some(until)) if until > now => Some(NotFetched::Limited { until }),
        _ => None,
    }
}

impl Scores {
    pub fn new(cfg: ScoresConfig, db: Db, secrets: Secrets, http: reqwest::Client) -> Self {
        let publish = Source::ALL.into_iter().map(|s| (s, tokio::sync::Mutex::new(()))).collect();
        Self { cfg, db, secrets, http, slots: Default::default(), matches: Default::default(), publish }
    }

    fn path(source: Source) -> String {
        format!("scores/{}", source.as_str())
    }

    async fn stored_key(&self, source: Source) -> Result<Option<String>> {
        let secret = self.secrets.get(&Self::path(source)).await?;
        Ok(secret.and_then(|m| m.get("api_key").and_then(Value::as_str).map(str::to_string)).filter(|k| !k.is_empty()))
    }

    /// Read the keys and copies at startup.
    pub async fn load(&self) -> Result<()> {
        for (row, body) in self.db.score_sources().await? {
            let Some(source) = Source::ALL.into_iter().find(|s| s.as_str() == row.source) else { continue };
            let copy = body.and_then(|b| serde_json::from_str::<Copy>(&b).ok());
            let copy = copy.map(|c| Arc::new(Copy::new(c.index_version, c.models, c.best_effort)));
            self.slots.write().insert(source, Slot { copy, row, ..Default::default() });
        }
        for (source, provider, model, identity) in self.db.score_matches().await? {
            if let Some(source) = Source::ALL.into_iter().find(|s| s.as_str() == source) {
                Arc::make_mut(&mut self.matches.write()).insert((source, provider, model), identity);
            }
        }
        self.reload().await
    }

    /// Follow the keys in OpenBao. A copy whose key is gone goes too.
    pub async fn reload(&self) -> Result<()> {
        for source in Source::ALL {
            let _publish = self.publish[&source].lock().await;
            let key = self.stored_key(source).await?;
            let orphan = {
                let mut slots = self.slots.write();
                let slot = slots.entry(source).or_default();
                if slot.key != key {
                    slot.installation += 1;
                    // At startup the key is not another one: it is read for the first time.
                    slot.row.refused &= slot.key.is_none();
                }
                slot.key = key;
                slot.key.is_none() && (slot.copy.is_some() || slot.row.attempted_at.is_some())
            };
            if orphan {
                self.forget(source).await?;
            }
        }
        Ok(())
    }

    /// Forget all that a key fetched. The limit stays: it is the organization's.
    async fn forget(&self, source: Source) -> Result<()> {
        let row = {
            let mut slots = self.slots.write();
            let slot = slots.entry(source).or_default();
            slot.copy = None;
            slot.row = limit_only(source, &slot.row);
            slot.row.clone()
        };
        Arc::make_mut(&mut self.matches.write()).retain(|(s, _, _), _| *s != source);
        self.db.reset_score_source(&row).await
    }

    /// Store a key. Whatever the source said about the last one is forgotten.
    pub async fn set_key(&self, source: Source, key: &str) -> Result<()> {
        let _publish = self.publish[&source].lock().await;
        self.secrets.put(&Self::path(source), Map::from_iter([("api_key".to_string(), Value::from(key))])).await?;
        let row = {
            let mut slots = self.slots.write();
            let slot = slots.entry(source).or_default();
            slot.key = Some(key.to_string());
            slot.installation += 1;
            slot.row = SourceRow { fetched_at: slot.row.fetched_at, ..limit_only(source, &slot.row) };
            slot.row.clone()
        };
        self.db.save_score_source(&row).await
    }

    /// Remove a key and all that it fetched.
    pub async fn remove_key(&self, source: Source) -> Result<()> {
        let _publish = self.publish[&source].lock().await;
        self.secrets.delete(&Self::path(source)).await?;
        {
            let mut slots = self.slots.write();
            let slot = slots.entry(source).or_default();
            slot.key = None;
            slot.installation += 1;
        }
        self.forget(source).await
    }

    pub fn snapshot(&self) -> Snapshot {
        let slots = self.slots.read();
        let empty = Slot::default();
        let of = |source: Source| {
            let slot = slots.get(&source).unwrap_or(&empty);
            (source, (slot.view(source), slot.copy()))
        };
        // A key's removal takes its copy before its matches, so while the slots
        // are held no copy is without the matches that belong to it.
        Snapshot { sources: Source::ALL.map(of).into(), matches: self.matches.read().clone() }
    }

    fn copy(&self, source: Source) -> Option<Arc<Copy>> {
        self.slots.read().get(&source).and_then(Slot::copy)
    }

    /// Whether no requests are left at a source for now.
    pub fn is_limited(&self, source: Source) -> bool {
        self.slots.read().get(&source).is_some_and(|s| blocked(&s.row, now()).is_some())
    }

    pub fn view(&self, source: Source) -> SourceView {
        self.slots.read().get(&source).unwrap_or(&Slot::default()).view(source)
    }

    /// Fetch what is due. xolotl calls this by itself, and nobody's question does.
    pub async fn fetch_due(&self) {
        let newest = match self.db.newest_account_model().await {
            Ok(newest) => newest,
            Err(e) => {
                tracing::warn!(error = %format!("{e:#}"), "could not read the models that accounts have listed");
                None
            }
        };
        for source in Source::ALL {
            let reason = {
                let slots = self.slots.read();
                slots.get(&source).filter(|s| s.key.is_some()).and_then(|s| due(&s.row, newest.as_ref(), self.cfg.fetch_days, now()))
            };
            if let Some(reason) = reason
                && let Err(e) = self.fetch(source, reason).await
            {
                tracing::debug!(source = source.as_str(), reason = %e, "scores were not fetched");
            }
        }
    }

    /// Fetch a source's list and replace its copy. A fetch that fails keeps
    /// the copy and leaves its error in the source's state.
    pub async fn fetch(&self, source: Source, reason: Option<String>) -> Result<(), NotFetched> {
        let by = {
            let mut slots = self.slots.write();
            let slot = slots.entry(source).or_default();
            let key = slot.key.clone().ok_or(NotFetched::NoKey)?;
            if slot.fetching {
                return Err(NotFetched::Running);
            }
            if let Some(why) = blocked(&slot.row, now()) {
                return Err(why);
            }
            slot.fetching = true;
            By { source, key, installation: slot.installation }
        };
        let _fetching = Fetching { scores: self, source };
        if let Err(e) = self.fetch_with(&by, reason).await {
            tracing::warn!(source = source.as_str(), error = %format!("{e:#}"), "fetching scores failed");
            self.update(&by, |row| row.error = Some(format!("{e:#}"))).await;
        }
        Ok(())
    }

    /// Change a source's state, in memory and in SQLite, while the fetch's key
    /// is installed.
    async fn update(&self, by: &By, change: impl FnOnce(&mut SourceRow)) {
        self.change(by.source, Some(by.installation), change).await;
    }

    async fn change(&self, source: Source, installation: Option<u64>, change: impl FnOnce(&mut SourceRow)) {
        let _publish = self.publish[&source].lock().await;
        let row = {
            let mut slots = self.slots.write();
            let slot = slots.entry(source).or_default();
            if installation.is_some_and(|i| i != slot.installation) {
                return;
            }
            slot.row.source = source.as_str().into();
            change(&mut slot.row);
            slot.row.clone()
        };
        if let Err(e) = self.db.save_score_source(&row).await {
            tracing::warn!(source = source.as_str(), error = %format!("{e:#}"), "could not save the state of a source of scores");
        }
    }

    async fn fetch_with(&self, by: &By, reason: Option<String>) -> Result<()> {
        // Before the first request: a process that keeps restarting must not keep fetching.
        self.update(by, |row| {
            row.attempted_at = Some(now());
            row.reason = reason;
            row.error = None;
        })
        .await;
        let copy = match by.source {
            Source::ArtificialAnalysis => {
                let mut entries = Vec::new();
                let mut version = None;
                for page in 1.. {
                    anyhow::ensure!(page <= MAX_PAGES, "the list has more than {MAX_PAGES} pages");
                    let url = format!("{}/api/v2/language/models/free?page={page}", self.cfg.endpoints.artificial_analysis);
                    let body = self.get(by, self.http.get(url).header("x-api-key", &by.key)).await?;
                    let answer = artificial_analysis::parse_page(&body)?;
                    let same = version.is_none_or(|v: f64| v == answer.intelligence_index_version);
                    anyhow::ensure!(same, "the index changed its version between two pages");
                    version = Some(answer.intelligence_index_version);
                    entries.extend(answer.data);
                    if !answer.pagination.has_more {
                        break;
                    }
                }
                Copy::new(version, artificial_analysis::models(entries), Vec::new())
            }
            Source::Openrouter => {
                let url = format!("{}/api/v1/benchmarks", self.cfg.endpoints.openrouter);
                let body = self.get(by, self.http.get(url).bearer_auth(&by.key)).await?;
                Copy::new(None, Vec::new(), openrouter::parse(&body)?)
            }
        };
        anyhow::ensure!(!copy.models.is_empty() || !copy.best_effort.is_empty(), "the list is empty");
        self.publish(by, copy).await
    }

    /// One request, with the limit that its response tells.
    async fn get(&self, by: &By, request: reqwest::RequestBuilder) -> Result<bytes::Bytes> {
        {
            let slots = self.slots.read();
            let slot = slots.get(&by.source).context("the source has no state")?;
            anyhow::ensure!(slot.installation == by.installation, "the key was removed or replaced");
            if let Some(why) = blocked(&slot.row, now()) {
                anyhow::bail!("{why}");
            }
        }
        let response = request.timeout(TIMEOUT).send().await.map_err(|e| e.without_url()).context("the source did not answer")?;
        let status = response.status();
        let number = |name: &str| response.headers().get(name).and_then(|v| v.to_str().ok()).and_then(|v| v.trim().parse::<i64>().ok());
        let limited = status == http::StatusCode::TOO_MANY_REQUESTS;
        let left = if limited { Some(0) } else { number("x-ratelimit-remaining") };
        // A reset in milliseconds is brought to seconds.
        let resets_at = number("x-ratelimit-reset").map(|t| if t > 100_000_000_000 { t / 1000 } else { t });
        let resets_at = resets_at.or_else(|| number("retry-after").map(|s| now() + s)).or_else(|| limited.then(|| now() + DAY));
        let refused = matches!(status, http::StatusCode::UNAUTHORIZED | http::StatusCode::FORBIDDEN);
        // The limit is the organization's, so it is noted whatever key is set
        // now. A response that doesn't tell it leaves what is known.
        if left.is_some() {
            self.change(by.source, None, |row| (row.requests_left, row.resets_at) = (left, resets_at)).await;
        }
        self.update(by, |row| row.refused = refused).await;
        anyhow::ensure!(!refused, "the source refused the key ({status})");
        anyhow::ensure!(!limited, "no requests are left ({status})");
        anyhow::ensure!(status.is_success(), "the source answered {status}");
        response.bytes().await.map_err(|e| e.without_url()).context("the answer broke off")
    }

    async fn publish(&self, by: &By, copy: Copy) -> Result<()> {
        let source = by.source;
        let _publish = self.publish[&source].lock().await;
        if self.slots.read().get(&source).is_none_or(|s| s.installation != by.installation) {
            tracing::info!(source = source.as_str(), "dropped fetched scores: their key was removed or replaced");
            return Ok(());
        }
        let at = now();
        self.db.save_score_copy(source.as_str(), &serde_json::to_string(&copy)?, at).await?;
        tracing::info!(source = source.as_str(), models = copy.models.len() + copy.best_effort.len(), "fetched scores");
        let mut slots = self.slots.write();
        let slot = slots.entry(source).or_default();
        slot.copy = Some(Arc::new(copy));
        slot.row.fetched_at = Some(at);
        slot.row.error = None;
        Ok(())
    }

    /// Find the models that have no match by name, and keep what is found by
    /// the source's own identity.
    pub async fn rematch(&self, models: impl IntoIterator<Item = (String, String)>) {
        let models: Vec<(String, String)> = models.into_iter().collect();
        for source in Source::ALL {
            let Some(copy) = self.copy(source) else { continue };
            let found: Vec<(String, String, String)> = {
                let matches = self.matches.read();
                let kept = |p: &str, m: &str| matches.get(&(source, p.to_string(), m.to_string())).is_some_and(|id| copy.has(id));
                models.iter().filter(|(p, m)| !kept(p, m)).filter_map(|(p, m)| Some((p.clone(), m.clone(), copy.by_name(m)?))).collect()
            };
            if found.is_empty() {
                continue;
            }
            if let Err(e) = self.db.save_score_matches(source.as_str(), &found).await {
                tracing::warn!(source = source.as_str(), error = %format!("{e:#}"), "could not save the matches of models");
            }
            Arc::make_mut(&mut self.matches.write()).extend(found.into_iter().map(|(p, m, id)| ((source, p, m), id)));
        }
    }

    /// Note what a chosen account lists now.
    pub async fn note_models(&self, account: &str, models: &[String]) {
        if let Err(e) = self.db.note_account_models(account, models, now()).await {
            tracing::warn!(account, error = %format!("{e:#}"), "could not note the models of an account");
        }
    }

    pub async fn keep_accounts(&self, chosen: &[String]) {
        if let Err(e) = self.db.keep_account_models(chosen).await {
            tracing::warn!(error = %format!("{e:#}"), "could not forget the models of accounts");
        }
    }
}

/// What a fetch began with. It changes nothing once another key is installed.
struct By {
    source: Source,
    key: String,
    installation: u64,
}

/// A source's state with nothing in it but the limit of its last response.
fn limit_only(source: Source, row: &SourceRow) -> SourceRow {
    SourceRow { source: source.as_str().into(), requests_left: row.requests_left, resets_at: row.resets_at, ..Default::default() }
}

/// Ends a fetch, also one whose request was dropped.
struct Fetching<'a> {
    scores: &'a Scores,
    source: Source,
}

impl Drop for Fetching<'_> {
    fn drop(&mut self) {
        self.scores.slots.write().entry(self.source).or_default().fetching = false;
    }
}

#[cfg(test)]
mod tests;
