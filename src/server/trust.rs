// ---
// relationships:
//   implements: ../../docs/design/model-trust.md
// ---
//! `GET /models`, which answers what models can do a piece of work, and the
//! routes for what an owner trusts them with and for the sources of scores.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use axum::extract::rejection::{JsonRejection, QueryRejection};
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post, put};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{Value, json};

use super::admin::{Res, bad, internal, ok};
use super::{AppState, authorize, json_error, presented_key};
use crate::db::now;
use crate::keys::{Principal, Scope};
use crate::policy::{Catalog, Policy};
use crate::scores::{EffortScores, NotFetched, Snapshot, Source};
use crate::subscription::{AccountView, SubProvider};
use crate::trust::{self, Choice, DEFAULT_EFFORT, Document, Free, Level, Question, Row, SaveError, split_key};

pub(super) fn router() -> Router<AppState> {
    Router::new()
        .route("/trust", get(read).put(save))
        .route("/trust/preview", post(preview))
        .route("/scores/{source}/key", put(set_key).delete(remove_key))
        .route("/scores/{source}/fetch", post(fetch))
}

/// Who asks: a client key sees what its policy allows, an owner everything. The
/// admin token is the owner's.
enum Viewer<'a> {
    Owner,
    Key(&'a Principal),
}

/// What decides whether the models of a provider can be reached.
enum Reach {
    /// The accounts of a pool that the viewer may use.
    Pool(Vec<AccountView>),
    Provider {
        ready: bool,
    },
    /// The provider is none of xolotl's.
    Outside,
}

struct Listed {
    provider: String,
    model: String,
    /// The provider is none of xolotl's.
    outside: bool,
}

/// The models that a viewer may see, and what decides whether each can be
/// reached. This is all of an answer that has to be waited for: the scores are
/// read after it, once, so that they are of one moment.
struct Seen {
    catalog: Catalog,
    models: Vec<Listed>,
    reach: HashMap<String, Reach>,
}

async fn seen(state: &AppState, document: &Document, viewer: &Viewer<'_>) -> anyhow::Result<Seen> {
    let catalog = state.catalog.models();
    let mut models: BTreeSet<(String, String)> =
        catalog.iter().flat_map(|(p, models)| models.iter().map(move |m| (p.clone(), m.clone()))).collect();
    models.extend(document.models.keys().filter_map(|k| split_key(k)).map(|(p, m)| (p.to_string(), m.to_string())));

    let mut reach: HashMap<String, Reach> = HashMap::new();
    let mut out = Vec::new();
    for (provider, model) in models {
        let entry = document.models.get(&format!("{provider}/{model}"));
        let outside = !state.is_known_provider(&provider) && entry.is_some_and(|e| e.outside);
        if let Viewer::Key(p) = viewer
            && !visible(p, &provider, &model, outside)
        {
            continue;
        }
        if !reach.contains_key(&provider) {
            reach.insert(provider.clone(), reach_of(state, &provider, viewer).await?);
        }
        if let (Viewer::Key(_), Reach::Pool(accounts)) = (viewer, &reach[&provider])
            && accounts.is_empty()
        {
            continue;
        }
        out.push(Listed { provider, model, outside });
    }
    Ok(Seen { catalog, models: out, reach })
}

/// Every model that was seen, each with its efforts.
fn rows(state: &AppState, scores: &Snapshot, document: &Document, viewer: &Viewer<'_>, seen: Seen) -> Vec<Row> {
    let Seen { catalog, models, reach } = seen;
    let mut names: HashMap<String, HashMap<String, String>> = HashMap::new();
    let mut out = Vec::new();
    for Listed { provider, model, outside } in models {
        let entry = document.models.get(&format!("{provider}/{model}"));
        let listed = catalog.get(&provider).is_some_and(|m| m.contains(&model));
        let name = match viewer {
            // A rename can take another model's own name; `<provider>/` in front
            // always means the model that the provider calls so.
            Viewer::Key(p) if !outside => {
                let names = names.entry(provider.clone()).or_insert_with(|| names_of(&p.policy, &provider, &catalog));
                names.get(&model).cloned().unwrap_or_else(|| format!("{provider}/{model}"))
            }
            _ => model.clone(),
        };
        let (reachable, reachable_at) = if outside { (None, None) } else { reachable(&reach[&provider], listed, &model) };

        // Prices of a model outside are looked up as the forward proxy does for its traffic.
        let metadata =
            if outside { state.catalog.forward_proxy_metadata(&provider, &model) } else { state.catalog.metadata(&provider, &model) };
        let identity = |source| match entry.and_then(|e| e.matches.of(source)) {
            Some(Choice::NoMatch) => None,
            Some(Choice::Identity(id)) => Some(id.clone()),
            None => scores.matched(source, &provider, &model),
        };
        let scored = scores.copy(Source::ArtificialAnalysis).zip(identity(Source::ArtificialAnalysis)).and_then(|(c, id)| c.scored(&id));
        let best = scores.copy(Source::Openrouter).zip(identity(Source::Openrouter)).and_then(|(c, id)| c.best(&id));
        let maker = crate::scores::maker_of_name(&model).or_else(|| scored.and_then(|s| s.maker.clone()));

        for effort in efforts(state, &provider, &model, entry, scored.map_or(&[], |s| s.efforts.as_slice())) {
            let figures = scored.and_then(|s| s.efforts.iter().find(|e| e.effort == effort));
            let key = effort.as_deref().unwrap_or(DEFAULT_EFFORT);
            out.push(Row {
                provider: provider.clone(),
                model: model.clone(),
                name: name.clone(),
                maker: maker.clone(),
                trust: entry.and_then(|e| e.efforts.get(key)).cloned().unwrap_or_default(),
                note: entry.map(|e| e.note.clone()).filter(|n| !n.is_empty()),
                input_cost_per_token: metadata.values.input_cost_per_token,
                output_cost_per_token: metadata.values.output_cost_per_token,
                cost_per_task: figures.and_then(|f| f.cost_per_task),
                scores: figures.map(|f| f.scores.clone()),
                tokens_per_second: figures.and_then(|f| f.tokens_per_second),
                best_effort: best.map(|b| b.best_effort.clone()),
                reachable,
                reachable_at,
                effort,
            });
        }
    }
    out
}

/// The efforts of a model: configured or reported by its provider, else the
/// ones with scores, and always the ones with trust. A model with none has one
/// row without an effort.
fn efforts(state: &AppState, provider: &str, model: &str, entry: Option<&trust::Entry>, scored: &[EffortScores]) -> Vec<Option<String>> {
    let mut out: Vec<Option<String>> = state.catalog.efforts(provider, model).into_iter().map(|e| Some(e.to_ascii_lowercase())).collect();
    if out.is_empty() {
        out = scored.iter().map(|e| e.effort.clone()).collect();
    }
    let trusted = entry.into_iter().flat_map(|e| e.efforts.keys()).map(|e| (e != DEFAULT_EFFORT).then(|| e.clone()));
    out.extend(trusted);
    if out.is_empty() {
        out.push(None);
    }
    out.sort_by_key(trust::effort_rank);
    out.dedup();
    out
}

fn visible(p: &Principal, provider: &str, model: &str, outside: bool) -> bool {
    if outside {
        // The forward proxy is the only way through xolotl to such a model. A
        // policy's `providers` are xolotl's own, so only its model rules apply.
        return p.has_scope(Scope::Egress) && p.policy.allows_model_name(provider, model);
    }
    p.has_scope(Scope::Proxy) && p.policy.allows_model(provider, model)
}

/// Model -> the name that a policy's keys see it under, on one provider's path.
fn names_of(policy: &Policy, provider: &str, catalog: &Catalog) -> HashMap<String, String> {
    policy.names(provider, catalog, &[]).into_iter().map(|(name, model)| (model, name)).collect()
}

async fn reach_of(state: &AppState, provider: &str, viewer: &Viewer<'_>) -> anyhow::Result<Reach> {
    if let Ok(pool) = provider.parse::<SubProvider>() {
        let mut accounts = state.subs.accounts(Some(pool)).await?;
        if let Viewer::Key(p) = viewer {
            accounts.retain(|a| p.policy.allows_account(provider, &a.row.id));
        }
        return Ok(Reach::Pool(accounts));
    }
    match state.gateway.entries().into_iter().find(|e| e.name == provider) {
        Some(entry) => Ok(Reach::Provider { ready: state.gateway.can_serve(&entry).await }),
        None => Ok(Reach::Outside),
    }
}

fn reachable(reach: &Reach, listed: bool, model: &str) -> (Option<bool>, Option<i64>) {
    match reach {
        _ if !listed => (Some(false), None),
        Reach::Pool(accounts) => match accounts.iter().map(|a| trust::free(a, model, now())).min() {
            Some(Free::Now) => (Some(true), None),
            Some(Free::At(at)) => (Some(false), Some(at)),
            Some(Free::Unknown) | None => (Some(false), None),
        },
        Reach::Provider { ready } => (Some(*ready), None),
        Reach::Outside => (Some(false), None),
    }
}

impl AppState {
    /// Whether xolotl has a provider of this name, also a disabled one.
    fn is_known_provider(&self, name: &str) -> bool {
        name.parse::<SubProvider>().is_ok() || self.gateway.entries().iter().any(|e| e.name == name)
    }

    fn provider_names(&self) -> BTreeSet<String> {
        let pools = SubProvider::ALL.iter().map(|p| p.as_str().to_string());
        pools.chain(self.gateway.entries().iter().map(|e| e.name.clone())).collect()
    }

    /// Match the models of the catalog, and the ones that an owner added.
    pub(super) async fn rematch_scores(&self) {
        let listed = self.catalog.models().into_iter().flat_map(|(p, models)| models.into_iter().map(move |m| (p.clone(), m)));
        let document = self.trust.current();
        let added = document.models.keys().filter_map(|k| split_key(k)).map(|(p, m)| (p.to_string(), m.to_string()));
        self.scores.rematch(listed.chain(added)).await;
    }

    /// Ask the accounts that an owner chose for their models, and fetch what is due.
    pub(super) async fn refresh_scores(&self) {
        let chosen = self.trust.current().fetch_for;
        self.scores.keep_accounts(&chosen).await;
        for account in &chosen {
            let listed = match self.db.get_account(account).await {
                Ok(Some(row)) if row.enabled && !row.auth_failed => {
                    self.subs.fetch_account_models(&row, self.catalog.codex_client_version()).await
                }
                Ok(None) if self.gateway.has_provider(account) => self.gateway.fetch_models(account).await,
                Ok(_) => continue,
                Err(e) => Err(e),
            };
            match listed {
                Ok(models) => {
                    let models: Vec<String> = models.into_iter().map(|m| m.id).collect();
                    self.scores.note_models(account, &models).await;
                }
                Err(e) => tracing::debug!(account, error = %format!("{e:#}"), "could not list the models of an account"),
            }
        }
        self.scores.fetch_due().await;
        self.rematch_scores().await;
    }
}

/// Who published the figures, for an answer to a client.
fn sources(scores: &Snapshot) -> Value {
    let source = |s: Source| {
        let copy = scores.copy(s)?;
        Some(json!({"name": s.name(), "url": s.url(), "index_version": copy.index_version, "fetched_at": scores.view(s).fetched_at}))
    };
    json!({"artificial_analysis": source(Source::ArtificialAnalysis), "openrouter": source(Source::Openrouter)})
}

// ---- the question

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Asked {
    work: Option<String>,
    level: Option<String>,
    apart_from: Option<String>,
}

impl Asked {
    fn question(&self, document: &Document, rows: &[Row]) -> anyhow::Result<Question> {
        let work = match (&self.work, &self.level) {
            (Some(work), Some(level)) => {
                let known: Vec<&str> = document.work_types.iter().map(|t| t.id.as_str()).collect();
                anyhow::ensure!(known.contains(&work.as_str()), "unknown work type {work:?}: known are {}", known.join(", "));
                Some((work.clone(), level.parse::<Level>()?))
            }
            (None, None) => None,
            _ => anyhow::bail!("work and level go together"),
        };
        let apart_from = self.apart_from.as_deref().map(|v| trust::maker_apart(v, rows)).transpose()?;
        Ok(Question { work, apart_from })
    }
}

/// `GET /models`: the models that can do a piece of work, cheapest first.
pub(super) async fn models(State(s): State<AppState>, h: HeaderMap, asked: Result<Query<Asked>, QueryRejection>) -> Res {
    let Some(key) = presented_key(&h) else { return Err(json_error(StatusCode::UNAUTHORIZED, "missing API key")) };
    let Some(principal) = s.keys.authenticate(&key).await else { return Err(json_error(StatusCode::UNAUTHORIZED, "invalid API key")) };
    if !principal.has_scope(Scope::Proxy) && !principal.has_scope(Scope::Egress) {
        return Err(json_error(StatusCode::FORBIDDEN, "key lacks the required scope"));
    }
    let Query(asked) = asked.map_err(|e| json_error(StatusCode::BAD_REQUEST, e.body_text()))?;
    let document = s.trust.current();
    let viewer = if principal.client_id().is_some() { Viewer::Key(&principal) } else { Viewer::Owner };
    let seen = seen(&s, &document, &viewer).await.map_err(internal)?;
    let scores = s.scores.snapshot();
    let rows = rows(&s, &scores, &document, &viewer, seen);
    let question = asked.question(&document, &rows).map_err(bad)?;
    let body = json!({"models": trust::offered(&rows, &question), "work_types": document.work_types, "sources": sources(&scores)});
    Ok(([(header::CACHE_CONTROL, HeaderValue::from_static("no-store"))], Json(body)).into_response())
}

// ---- administration

async fn admin(s: &AppState, h: &HeaderMap) -> Result<(), Response> {
    authorize(s, h, Scope::Admin).await.map(|_| ())
}

/// An account whose new models can be a reason to fetch.
async fn accounts(s: &AppState) -> anyhow::Result<Vec<Value>> {
    let mut out: Vec<Value> =
        s.db.list_accounts(None)
            .await?
            .into_iter()
            .map(|a| json!({"id": a.id, "provider": a.provider, "label": if a.label.is_empty() { a.email } else { Some(a.label) }}))
            .collect();
    for entry in s.gateway.entries() {
        if s.gateway.can_serve(&entry).await {
            out.push(json!({"id": entry.name, "provider": entry.name, "label": null}));
        }
    }
    Ok(out)
}

fn choices(scores: &Snapshot) -> Value {
    let scored = scores
        .copy(Source::ArtificialAnalysis)
        .into_iter()
        .flat_map(|c| &c.models)
        .filter_map(|m| Some(json!({"identity": m.efforts.first()?.id, "title": m.title, "slug": m.slug})));
    let best = scores
        .copy(Source::Openrouter)
        .into_iter()
        .flat_map(|c| &c.best_effort)
        .map(|m| json!({"identity": m.id, "title": m.title, "slug": m.id}));
    json!({"artificial_analysis": scored.collect::<Vec<_>>(), "openrouter": best.collect::<Vec<_>>()})
}

/// What each model is at each source now, chosen or found by name.
fn matches(scores: &Snapshot, document: &Document, rows: &[Row]) -> BTreeMap<String, Value> {
    rows.iter()
        .map(|r| {
            let key = format!("{}/{}", r.provider, r.model);
            let of = |source: Source| {
                let chosen = document.models.get(&key).and_then(|e| e.matches.of(source));
                let copy = scores.copy(source)?;
                let identity = match chosen {
                    Some(Choice::NoMatch) => return Some(json!({"identity": null, "chosen": true})),
                    Some(Choice::Identity(id)) => id.clone(),
                    None => scores.matched(source, &r.provider, &r.model)?,
                };
                // Every entry of a model stands for it. The page's list has the first.
                let (listed, title) = match source {
                    Source::ArtificialAnalysis => copy.scored(&identity).map(|m| (m.efforts[0].id.clone(), m.title.clone()))?,
                    Source::Openrouter => copy.best(&identity).map(|m| (m.id.clone(), m.title.clone()))?,
                };
                Some(json!({"identity": listed, "title": title, "chosen": chosen.is_some()}))
            };
            let v = json!({"artificial_analysis": of(Source::ArtificialAnalysis), "openrouter": of(Source::Openrouter)});
            (key, v)
        })
        .collect()
}

fn by_name(mut rows: Vec<Row>) -> Vec<Row> {
    rows.sort_by(|a, b| {
        (&a.provider, &a.model, trust::effort_rank(&a.effort)).cmp(&(&b.provider, &b.model, trust::effort_rank(&b.effort)))
    });
    rows
}

async fn view(s: &AppState) -> anyhow::Result<Value> {
    let (version, document) = s.trust.stored();
    let effective = s.trust.effective(&document);
    let seen = seen(s, &effective, &Viewer::Owner).await?;
    let accounts = accounts(s).await?;
    let scores = s.scores.snapshot();
    let rows = by_name(rows(s, &scores, &effective, &Viewer::Owner, seen));
    Ok(json!({
        "version": version,
        "document": document,
        "configured": s.trust.configured(),
        "work_types": effective.work_types,
        "fetch_for": effective.fetch_for,
        "matches": matches(&scores, &effective, &rows),
        "models": rows,
        "accounts": accounts,
        "sources": {
            "artificial_analysis": scores.view(Source::ArtificialAnalysis),
            "openrouter": scores.view(Source::Openrouter),
        },
        "choices": choices(&scores),
    }))
}

async fn read(State(s): State<AppState>, h: HeaderMap) -> Res {
    admin(&s, &h).await?;
    ok(view(&s).await.map_err(internal)?)
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Save {
    version: u64,
    document: Document,
}

fn body<T>(json: Result<Json<T>, JsonRejection>) -> Result<T, Response> {
    json.map(|Json(v)| v).map_err(|e| json_error(StatusCode::BAD_REQUEST, e.body_text()))
}

async fn save(State(s): State<AppState>, h: HeaderMap, json: Result<Json<Save>, JsonRejection>) -> Res {
    admin(&s, &h).await?;
    let Save { version, document } = body(json)?;
    let accounts: BTreeSet<String> =
        accounts(&s).await.map_err(internal)?.iter().filter_map(|a| a["id"].as_str().map(str::to_string)).collect();
    let stored = s.trust.stored().1.fetch_for;
    if let Some(unknown) = document.fetch_for.iter().find(|a| !accounts.contains(*a) && !stored.contains(a)) {
        return Err(json_error(StatusCode::BAD_REQUEST, format!("fetch_for: no account {unknown:?}")));
    }
    s.trust.save(version, document, &s.provider_names()).await.map_err(|e| {
        let status = match &e {
            SaveError::Conflict => StatusCode::CONFLICT,
            SaveError::Invalid(_) => StatusCode::BAD_REQUEST,
            SaveError::Store(_) => StatusCode::INTERNAL_SERVER_ERROR,
        };
        json_error(status, e.to_string())
    })?;
    tracing::info!("trust document saved");
    s.rematch_scores().await;
    ok(view(&s).await.map_err(internal)?)
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Preview {
    document: Document,
    apart_from: Option<String>,
}

/// What each work type and level is offered, for a draft and for what is saved,
/// and the draft's models with the figures that its matches give them.
async fn preview(State(s): State<AppState>, h: HeaderMap, json: Result<Json<Preview>, JsonRejection>) -> Res {
    admin(&s, &h).await?;
    let Preview { mut document, apart_from } = body(json)?;
    s.trust.check(&mut document, &s.provider_names()).map_err(bad)?;
    let (draft, saved) = (s.trust.effective(&document), s.trust.current());
    let seen_draft = seen(&s, &draft, &Viewer::Owner).await.map_err(internal)?;
    let seen_saved = seen(&s, &saved, &Viewer::Owner).await.map_err(internal)?;
    let scores = s.scores.snapshot();
    let mut out = serde_json::Map::new();
    for (key, document, seen) in [("draft", draft, seen_draft), ("saved", saved, seen_saved)] {
        let rows = rows(&s, &scores, &document, &Viewer::Owner, seen);
        let apart_from = apart_from.as_deref().map(|v| trust::maker_apart(v, &rows)).transpose().map_err(bad)?;
        let offers: BTreeMap<&str, BTreeMap<String, Vec<Row>>> = document
            .work_types
            .iter()
            .map(|t| {
                let of = |level: Level| {
                    let question = Question { work: Some((t.id.clone(), level)), apart_from: apart_from.clone() };
                    (level.to_string(), trust::offered(&rows, &question))
                };
                (t.id.as_str(), Level::ALL.into_iter().map(of).collect())
            })
            .collect();
        out.insert(key.into(), json!(offers));
        if key == "draft" {
            out.insert("matches".into(), json!(matches(&scores, &document, &rows)));
            out.insert("models".into(), json!(by_name(rows)));
        }
    }
    ok(out)
}

// ---- the sources of scores

fn source(name: &str) -> Result<Source, Response> {
    let known = Source::ALL.into_iter().find(|s| s.as_str() == name);
    known.ok_or_else(|| json_error(StatusCode::NOT_FOUND, format!("no source {name:?}: known are artificial-analysis and openrouter")))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Key {
    api_key: String,
}

async fn set_key(State(s): State<AppState>, h: HeaderMap, Path(name): Path<String>, json: Result<Json<Key>, JsonRejection>) -> Res {
    admin(&s, &h).await?;
    let source = source(&name)?;
    let key = body(json)?.api_key.trim().to_string();
    // It goes into a header.
    if key.is_empty() || !key.bytes().all(|b| b.is_ascii_graphic()) {
        return Err(json_error(StatusCode::BAD_REQUEST, "api_key must be the key, without spaces"));
    }
    s.scores.set_key(source, &key).await.map_err(internal)?;
    tracing::info!(source = source.as_str(), "key for scores set");
    let state = s.clone();
    let mut view = s.scores.view(source);
    view.fetching = !s.scores.is_limited(source);
    tokio::spawn(async move {
        // A fetch with the old key may still run. It stores nothing, and this one waits for its end.
        while let Err(NotFetched::Running) = state.scores.fetch(source, None).await {
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        }
        state.rematch_scores().await;
    });
    ok(view)
}

async fn remove_key(State(s): State<AppState>, h: HeaderMap, Path(name): Path<String>) -> Res {
    admin(&s, &h).await?;
    let source = source(&name)?;
    s.scores.remove_key(source).await.map_err(internal)?;
    tracing::info!(source = source.as_str(), "key for scores removed, with its figures");
    ok(s.scores.view(source))
}

async fn fetch(State(s): State<AppState>, h: HeaderMap, Path(name): Path<String>) -> Res {
    admin(&s, &h).await?;
    let source = source(&name)?;
    // On its own, so that a page that is closed doesn't break it off.
    let state = s.clone();
    let fetched = tokio::spawn(async move { state.scores.fetch(source, None).await }).await.map_err(|e| internal(e.into()))?;
    if let Err(why) = fetched {
        let mut response = json_error(
            match why {
                NotFetched::Limited { .. } => StatusCode::TOO_MANY_REQUESTS,
                NotFetched::NoKey | NotFetched::Refused | NotFetched::Running => StatusCode::CONFLICT,
            },
            why.to_string(),
        );
        if let NotFetched::Limited { until } = why {
            response.headers_mut().insert(header::RETRY_AFTER, HeaderValue::from((until - now()).max(1)));
        }
        return Err(response);
    }
    s.rematch_scores().await;
    ok(s.scores.view(source))
}
