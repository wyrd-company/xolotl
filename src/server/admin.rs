// ---
// relationships:
//   implements: ../../docs/user/web-ui.md
// ---
//! Admin API used by the `xolotl` CLI: client keys, accounts, logins, usage.

use std::collections::BTreeMap;

use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post, put};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{Value, json};

use super::{AppState, authorize, budget, json_error};
use crate::accounts::{AccountKind, AddMethod};
use crate::catalog::DiscoveryStatus;
use crate::config::{ProviderConfig, ProviderKind};
use crate::db::{INTERVAL_SECS, MAX_INTERVALS, UsageFilter, now};
use crate::gateway::{ProviderChangeError, ProviderEntry};
use crate::keys::{InvalidIssue, IssueRequest, Issued, NotPermitted, Principal, Revoked, Scope};
use crate::limits::Meter;
use crate::policy::Policy;
use crate::secrets::Conflict;
use crate::subscription::SubProvider;

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/policies", get(list_policies))
        .route("/policies/{name}", get(get_policy).put(put_policy).delete(delete_policy))
        .route("/policies/{name}/view", get(policy_view))
        // Not under /policies/: `preview` is a valid policy name.
        .route("/policy-preview", post(preview_policy))
        .route("/catalog", get(catalog))
        .route("/catalog/routes", get(catalog_routes))
        .route("/catalog/status", get(catalog_status))
        .route("/catalog/pricing", get(catalog_pricing))
        .route("/catalog/refresh", post(refresh_catalog))
        .route("/keys", get(list_keys).post(issue_key))
        .route("/keys/{policy}/{name}", delete(revoke_key))
        .route("/keys/{policy}/{name}/rotate", post(rotate_key))
        .route("/keys/{policy}/{name}/enable", post(|s, h, p| set_key_disabled(s, h, p, false)))
        .route("/keys/{policy}/{name}/disable", post(|s, h, p| set_key_disabled(s, h, p, true)))
        // Not under /keys/: any first segment there is a policy name.
        .route("/key-lookup/{sha256}", get(budget::key_lookup))
        .route("/account-kinds", get(account_kinds))
        .route("/accounts", get(list_accounts).post(add_account))
        .route("/accounts/import", post(import_account))
        .route("/accounts/{id}", delete(remove_account))
        .route("/accounts/{id}/enable", post(|s, h, p| set_account_enabled(s, h, p, true)))
        .route("/accounts/{id}/disable", post(|s, h, p| set_account_enabled(s, h, p, false)))
        .route("/accounts/{id}/reset", post(reset_account))
        .route("/accounts/{id}/priority", post(set_priority))
        .route("/accounts/{id}/usage", post(refresh_usage))
        .route("/accounts/{id}/key", post(replace_account_key))
        .route("/accounts/{id}/models", post(refresh_account_models))
        .route("/auth/{provider}/start", post(start_login))
        .route("/auth/flows/{id}", get(flow_status))
        .route("/auth/flows/{id}/complete", post(complete_login))
        .route("/providers", get(list_providers))
        .route("/providers/{name}", axum::routing::put(update_provider).delete(remove_provider))
        .route("/providers/{name}/key", post(set_provider_key))
        .route("/usage", get(usage))
        .route("/usage/intervals", get(usage_intervals))
        .route("/usage/accounts", get(budget::account_readings))
        .route("/holds", put(budget::replace_holds))
        .route("/holds/{id}", put(budget::put_hold).delete(budget::remove_hold))
        .route("/sessions", get(sessions))
        .route("/tools", get(tools))
        .route("/mcp/servers", get(mcp_servers).post(mcp_create_server))
        .route("/mcp/servers/{name}", axum::routing::put(mcp_update_server).delete(mcp_delete_server))
        .route("/mcp/servers/{name}/tools", get(mcp_tools))
        .route("/mcp/servers/{name}/refresh", post(mcp_refresh))
        .route("/mcp/servers/{name}/secret", axum::routing::put(mcp_set_secret))
        .route("/mcp/servers/{name}/oauth", delete(mcp_logout))
        .route("/mcp/servers/{name}/oauth/start", post(mcp_login_start))
        .route("/mcp/oauth/flows/{id}", get(mcp_login_status))
        .route("/mcp/oauth/flows/{id}/complete", post(mcp_login_complete))
        // Public: the authorization server redirects the browser here, and
        // authorization servers fetch the client metadata document.
        .route("/mcp/oauth/callback", get(mcp_login_callback))
        .route("/mcp/oauth/client-metadata.json", get(mcp_client_metadata))
        .route("/mcp/refresh", post(mcp_refresh_all))
        .route("/mcp/usage", get(mcp_usage))
        .route("/mcp/calls", get(mcp_calls))
        .route("/reload", post(reload))
        .route("/status", get(status))
}

pub(super) type Res = Result<Response, Response>;

async fn admin(state: &AppState, headers: &HeaderMap) -> Result<(), Response> {
    authorize(state, headers, Scope::Admin).await.map(|_| ())
}

pub(super) fn internal(e: anyhow::Error) -> Response {
    json_error(StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}"))
}

pub(super) fn bad(e: anyhow::Error) -> Response {
    json_error(StatusCode::BAD_REQUEST, format!("{e:#}"))
}

pub(super) fn ok(v: impl serde::Serialize) -> Res {
    Ok(Json(v).into_response())
}

// ---- policies

async fn list_policies(State(s): State<AppState>, h: HeaderMap) -> Res {
    admin(&s, &h).await?;
    ok(s.keys.policies().iter().map(|p| p.as_ref().clone()).collect::<Vec<_>>())
}

/// The answer for a policy that is not loaded: it may be stored but invalid.
fn no_policy(s: &AppState, name: &str) -> Response {
    let message = match s.keys.unloaded_policy(name) {
        Some(error) => format!("policy {name} is stored but did not load: {error}"),
        None => "no such policy".to_string(),
    };
    json_error(StatusCode::NOT_FOUND, message)
}

async fn get_policy(State(s): State<AppState>, h: HeaderMap, Path(name): Path<String>) -> Res {
    admin(&s, &h).await?;
    ok(s.keys.policy(&name).ok_or_else(|| no_policy(&s, &name))?.as_ref().clone())
}

async fn put_policy(State(s): State<AppState>, h: HeaderMap, Path(name): Path<String>, Json(mut body): Json<Value>) -> Res {
    admin(&s, &h).await?;
    // The answer to a save may have `warnings`, and that answer is a valid policy to send back.
    if let Some(fields) = body.as_object_mut() {
        fields.remove("warnings");
    }
    let bytes = serde_json::to_vec(&body).map_err(|e| internal(e.into()))?;
    let Json(mut policy) = Json::<Policy>::from_bytes(&bytes).map_err(IntoResponse::into_response)?;
    if policy.name.is_empty() {
        policy.name = name.clone();
    }
    if policy.name != name {
        return Err(json_error(StatusCode::BAD_REQUEST, "policy name must match the URL"));
    }
    let saved = s.keys.put_policy(policy, &s.catalog.known_providers(), &s.mcp.server_names()).await.map_err(bad)?;
    tracing::info!(policy = %saved.name, "saved policy");
    let warnings = saved.warnings();
    if warnings.is_empty() {
        return ok(saved.as_ref().clone());
    }
    let mut body = serde_json::to_value(saved.as_ref()).map_err(|e| internal(e.into()))?;
    body["warnings"] = json!(warnings);
    ok(body)
}

async fn delete_policy(State(s): State<AppState>, h: HeaderMap, Path(name): Path<String>) -> Res {
    admin(&s, &h).await?;
    s.keys.delete_policy(&name).await.map_err(bad)?;
    ok(json!({"deleted": name}))
}

/// The model names a policy exposes on each provider's path, and their endpoints.
async fn policy_view(State(s): State<AppState>, h: HeaderMap, Path(name): Path<String>) -> Res {
    admin(&s, &h).await?;
    let policy = s.keys.policy(&name).ok_or_else(|| no_policy(&s, &name))?;
    ok(view_json(&s, &policy).await)
}

/// The view of an unsaved policy, for editing. Invalid policies get a 400
/// naming the problem.
async fn preview_policy(State(s): State<AppState>, h: HeaderMap, Json(mut policy): Json<Policy>) -> Res {
    admin(&s, &h).await?;
    policy.normalize();
    if policy.name.is_empty() {
        policy.name = "preview".into();
    }
    policy.validate(&s.catalog.known_providers(), &s.mcp.server_names()).map_err(bad)?;
    ok(view_json(&s, &policy).await)
}

/// Every subscription provider the policy allows, with the accounts that exist
/// now. `None` when they can't be read: the rest of the view, and the editor's
/// save that depends on it, don't need them.
async fn view_accounts(s: &AppState, policy: &Policy) -> Option<BTreeMap<&'static str, Vec<String>>> {
    let allowed: Vec<&'static str> = SubProvider::ALL.iter().map(|p| p.as_str()).filter(|p| policy.allows_provider(p)).collect();
    if allowed.is_empty() {
        return Some(BTreeMap::new());
    }
    let rows = match s.subs.db().list_accounts(None).await {
        Ok(rows) => rows,
        Err(e) => {
            tracing::warn!(policy = %policy.name, error = %format!("{e:#}"), "could not read accounts for a policy view");
            return None;
        }
    };
    let usable = |p: &str| rows.iter().filter(|r| r.provider == p && policy.allows_account(p, &r.id)).map(|r| r.id.clone()).collect();
    Some(allowed.into_iter().map(|p| (p, usable(p))).collect())
}

async fn view_json(s: &AppState, policy: &Policy) -> Value {
    let accounts = view_accounts(s, policy).await;
    let catalog = s.catalog.models();
    let models: Vec<Value> = catalog
        .keys()
        .filter(|p| policy.allows_provider(p))
        .flat_map(|p| policy.names(p, &catalog, &[]).into_iter().map(move |(name, model)| (p, name, model)))
        .map(|(provider, name, model)| {
            json!({"provider": provider, "name": name, "model": model, "endpoints": s.catalog.endpoints(provider, &model)})
        })
        .collect();
    json!({
        "policy": policy.name,
        "models": models,
        "accounts": accounts,
        "catalog": policy.candidates(&catalog),
        "mcp_servers": s.mcp.allowed_servers(policy).into_iter().map(|(n, _)| n).collect::<Vec<_>>(),
        "tools": mcp_view_tools(s, policy),
        "usage": s.limiter.policy_consumption(&policy.name, Meter::Total, now()),
        "provider_usage": policy.limits.providers.keys()
            .map(|p| (p.clone(), s.limiter.policy_consumption(&policy.name, Meter::Provider(p), now())))
            .collect::<BTreeMap<_, _>>(),
        "account_usage": policy.limits.accounts.keys()
            .map(|id| (id.clone(), s.limiter.policy_consumption(&policy.name, Meter::Account(id), now())))
            .collect::<BTreeMap<_, _>>(),
    })
}

/// The `server/tool` names a policy allows, from the cached tool lists.
fn mcp_view_tools(s: &AppState, policy: &Policy) -> Vec<String> {
    s.mcp
        .allowed_servers(policy)
        .iter()
        .flat_map(|(server, _)| {
            s.mcp
                .server_tools(server)
                .into_iter()
                .flat_map(|tools| tools.iter().map(|t| t.name.to_string()).collect::<Vec<_>>())
                .filter(|t| policy.allows_tool(server, t))
                .map(|t| format!("{server}/{t}"))
                .collect::<Vec<_>>()
        })
        .collect()
}

// ---- catalog

async fn catalog(State(s): State<AppState>, h: HeaderMap) -> Res {
    admin(&s, &h).await?;
    ok(s.catalog.models())
}

/// Every catalog model with the endpoints it is served on.
async fn catalog_routes(State(s): State<AppState>, h: HeaderMap) -> Res {
    admin(&s, &h).await?;
    let rows: Vec<Value> = s
        .catalog
        .models()
        .iter()
        .flat_map(|(provider, models)| models.iter().map(move |m| (provider, m)))
        .map(|(provider, model)| {
            json!({"provider": provider, "model": model, "metadata": s.catalog.metadata(provider, model), "endpoints": s.catalog.endpoints(provider, model)})
        })
        .collect();
    ok(rows)
}

async fn catalog_status(State(s): State<AppState>, h: HeaderMap) -> Res {
    admin(&s, &h).await?;
    ok(s.catalog.discovery_status())
}

async fn catalog_pricing(State(s): State<AppState>, h: HeaderMap) -> Res {
    admin(&s, &h).await?;
    ok(s.catalog.pricing_status())
}

#[derive(Deserialize)]
struct CatalogRefreshQuery {
    /// Comma-separated provider names; omitted means the whole catalog.
    providers: Option<String>,
}

async fn refresh_catalog(State(s): State<AppState>, h: HeaderMap, Query(q): Query<CatalogRefreshQuery>) -> Res {
    admin(&s, &h).await?;
    let providers = match q.providers {
        None => s.catalog.known_providers(),
        Some(names) => names.split(',').filter(|name| !name.is_empty()).map(str::to_owned).collect(),
    };
    if !providers.is_subset(&s.catalog.known_providers()) {
        return Err(json_error(StatusCode::BAD_REQUEST, "unknown catalog provider"));
    }
    s.catalog.refresh_providers(&s.subs, &s.gateway, &providers).await;
    ok(s.catalog.models())
}

/// Accounts changed: re-discover models in the background.
fn refresh_catalog_later(s: &AppState) {
    let s = s.clone();
    tokio::spawn(async move { s.catalog.refresh(&s.subs, &s.gateway).await });
}

// ---- keys

/// Every key with its consumption (`usage`). Under a policy with limits,
/// also the `limits` and the consumption they are checked against
/// (`limit_usage`: the key's own, or the policy's total with `per = "policy"`).
async fn list_keys(State(s): State<AppState>, h: HeaderMap) -> Res {
    let caller = authorize(&s, &h, Scope::Keys).await?;
    let at = now();
    let keys: Vec<Value> = s
        .keys
        .list()
        .into_iter()
        .filter(|k| s.keys.may_manage(&caller, &k.policy))
        .map(|k| {
            let mut v = json!(k);
            v["usage"] = json!(s.limiter.consumption(&k.client_id, at));
            if let Some(p) = s.keys.policy(&k.policy).filter(|p| !p.limits.is_empty()) {
                v["limits"] = json!(p.limits);
                v["limit_usage"] = json!(s.limiter.counted(&k.client_id, &p, at));
            }
            v
        })
        .collect();
    ok(keys)
}

/// Who acted, for the log: a client key's id, or `admin` for the bootstrap
/// admin token and web UI sessions.
fn actor(caller: &Principal) -> &str {
    caller.client_id().unwrap_or("admin")
}

fn refused(caller: &Principal, policy: &str, action: &str) -> Response {
    tracing::warn!(actor = actor(caller), policy, action, "refused a client key request outside the key's key_policies");
    json_error(StatusCode::FORBIDDEN, format!("key may not manage keys of policy {policy:?}"))
}

/// The answer to a failed issue or revoke: whether sending it again can help.
fn key_error(caller: &Principal, policy: &str, action: &str, e: anyhow::Error) -> Response {
    if e.is::<NotPermitted>() {
        refused(caller, policy, action)
    } else if e.is::<InvalidIssue>() {
        bad(e)
    } else if e.is::<Conflict>() {
        json_error(StatusCode::CONFLICT, format!("{e:#}"))
    } else {
        internal(e)
    }
}

/// Issues a key into the vault. The key itself is never returned: the client
/// reads it from `vault_path` with its own Vault policy. A new key answers 201
/// with `status: created`. A name with a live key answers 200 with
/// `status: exists` and leaves the key as it is.
async fn issue_key(State(s): State<AppState>, h: HeaderMap, Json(req): Json<IssueRequest>) -> Res {
    let caller = authorize(&s, &h, Scope::Keys).await?;
    let policy = req.policy.clone();
    let issued = s.keys.issue_as(&caller, req).await.map_err(|e| key_error(&caller, &policy, "issue", e))?;
    let actor = actor(&caller);
    let (code, status) = match &issued {
        Issued::Created(info) => {
            tracing::info!(client = %info.client_id, actor, "issued client key");
            (StatusCode::CREATED, "created")
        }
        Issued::Exists(info) => {
            tracing::info!(client = %info.client_id, actor, "client key exists, not changed");
            (StatusCode::OK, "exists")
        }
    };
    let mut body = json!(issued.info());
    body["status"] = json!(status);
    Ok((code, Json(body)).into_response())
}

/// The vault path of a key named in a URL, where a name can hold any
/// character once it is decoded.
fn key_id(policy: &str, name: &str) -> Result<String, Response> {
    if !crate::keys::valid_name(policy) || !crate::keys::valid_name(name) {
        return Err(json_error(StatusCode::BAD_REQUEST, "policy and key names are lowercase letters, digits, '-' or '_' (max 63)"));
    }
    Ok(format!("{policy}/{name}"))
}

#[derive(Deserialize, Default)]
struct RotateReq {
    #[serde(default)]
    grace_secs: i64,
}

async fn rotate_key(
    State(s): State<AppState>,
    h: HeaderMap,
    Path((policy, name)): Path<(String, String)>,
    body: Option<Json<RotateReq>>,
) -> Res {
    let caller = authorize(&s, &h, Scope::Admin).await?;
    let id = key_id(&policy, &name)?;
    let grace = body.map(|b| b.0.grace_secs).unwrap_or(0);
    let info = s.keys.rotate(&id, grace).await.map_err(|e| json_error(StatusCode::NOT_FOUND, format!("{e:#}")))?;
    tracing::info!(client = %id, actor = actor(&caller), grace, "rotated client key");
    ok(info)
}

/// Safe to repeat: `status` says what was found. An error means a version in
/// the vault may still hold the key, so send it again.
async fn revoke_key(State(s): State<AppState>, h: HeaderMap, Path((policy, name)): Path<(String, String)>) -> Res {
    let caller = authorize(&s, &h, Scope::Keys).await?;
    let id = key_id(&policy, &name)?;
    let revoked = s.keys.revoke_as(&caller, &id).await.map_err(|e| key_error(&caller, &policy, "revoke", e))?;
    let status = match revoked {
        Revoked::Revoked => "revoked",
        Revoked::AlreadyRevoked => "already_revoked",
        Revoked::Absent => "absent",
    };
    tracing::info!(client = %id, actor = actor(&caller), status, "revoke of client key");
    ok(json!({"revoked": id, "status": status}))
}

/// Enabling stays with `admin`: a `keys` key must not undo a disable by an
/// operator.
async fn set_key_disabled(State(s): State<AppState>, h: HeaderMap, Path((policy, name)): Path<(String, String)>, disabled: bool) -> Res {
    let caller = authorize(&s, &h, if disabled { Scope::Keys } else { Scope::Admin }).await?;
    let id = key_id(&policy, &name)?;
    let info = s.keys.set_disabled_as(&caller, &id, disabled).await.map_err(|e| {
        if e.is::<NotPermitted>() { refused(&caller, &policy, "disable") } else { json_error(StatusCode::NOT_FOUND, format!("{e:#}")) }
    })?;
    tracing::info!(client = %id, actor = actor(&caller), disabled, "changed client key");
    ok(info)
}

// ---- accounts

#[derive(Deserialize)]
struct ProviderFilter {
    provider: Option<SubProvider>,
}

async fn list_accounts(State(s): State<AppState>, h: HeaderMap, Query(q): Query<ProviderFilter>) -> Res {
    admin(&s, &h).await?;
    let accounts = s.subs.accounts(q.provider).await.map_err(internal)?;
    let accounts: Vec<Value> = accounts
        .into_iter()
        .map(|account| {
            let priority = account.row.priority.to_string();
            let mut value = serde_json::to_value(account).expect("account serializes");
            // Keep the numeric field for CLI clients; browsers use the exact string.
            value["priority_decimal"] = json!(priority);
            value
        })
        .collect();
    ok(accounts)
}

async fn account_kinds(State(s): State<AppState>, h: HeaderMap) -> Res {
    admin(&s, &h).await?;
    ok(crate::accounts::kinds())
}

/// Add an account of any kind that is added with a request: an API key for
/// a pool, or a named provider. OAuth kinds log in through `/admin/auth`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AddAccountReq {
    kind: AccountKind,
    /// Provider kinds: the provider name clients address.
    #[serde(default)]
    name: Option<String>,
    /// Pool kinds: a label for the account.
    #[serde(default)]
    label: Option<String>,
    #[serde(default)]
    api_key: Option<String>,
    /// Provider kinds: the provider fields.
    #[serde(default)]
    enabled: Option<bool>,
    #[serde(default)]
    base_url: Option<String>,
    #[serde(default)]
    no_auth: bool,
    #[serde(default)]
    headers: BTreeMap<String, String>,
}

async fn add_account(State(s): State<AppState>, h: HeaderMap, Json(req): Json<AddAccountReq>) -> Res {
    admin(&s, &h).await?;
    let unsupported = || json_error(StatusCode::BAD_REQUEST, format!("{} accounts are not added this way", req.kind.info().label));
    if let Some(kind) = req.kind.provider_kind() {
        let name = req.name.clone().map(|n| n.trim().to_string()).filter(|n| !n.is_empty());
        let name = name.ok_or_else(|| json_error(StatusCode::BAD_REQUEST, "a provider account needs a name"))?;
        if req.label.is_some() {
            return Err(json_error(StatusCode::BAD_REQUEST, "a provider account has no label; its name is its label"));
        }
        let cfg = provider_config(kind, req.enabled, req.base_url, req.no_auth, req.headers);
        s.gateway.put_provider(&name, cfg, req.api_key, true).await.map_err(provider_change_error)?;
        tracing::info!(provider = %name, kind = ?req.kind, "added provider account");
        return provider_saved(&s, &name).await;
    }
    let provider = req.kind.sub_provider().ok_or_else(unsupported)?;
    if !req.kind.can_add(AddMethod::ApiKey) {
        return Err(unsupported());
    }
    if req.name.is_some() || req.enabled.is_some() || req.base_url.is_some() || req.no_auth || !req.headers.is_empty() {
        return Err(json_error(StatusCode::BAD_REQUEST, "a pool account takes only api_key and label"));
    }
    let key = req.api_key.map(|k| k.trim().to_string()).filter(|k| !k.is_empty());
    let key = key.ok_or_else(|| json_error(StatusCode::BAD_REQUEST, "api_key is required"))?;
    let row = s.subs.import(provider, &json!({"api_key": key}), req.label).await.map_err(bad)?;
    tracing::info!(account = %row.id, "added account");
    let discovery = account_models(&s, provider).await;
    let mut response = serde_json::to_value(row).map_err(|e| internal(e.into()))?;
    response["catalog_refresh"] = discovery;
    ok(response)
}

#[derive(Deserialize)]
struct ImportReq {
    provider: SubProvider,
    data: Value,
    label: Option<String>,
}

async fn import_account(State(s): State<AppState>, h: HeaderMap, Json(req): Json<ImportReq>) -> Res {
    admin(&s, &h).await?;
    let row = s.subs.import(req.provider, &req.data, req.label).await.map_err(bad)?;
    tracing::info!(account = %row.id, "imported account");
    let discovery = account_models(&s, req.provider).await;
    let mut response = serde_json::to_value(row).map_err(|e| internal(e.into()))?;
    response["catalog_refresh"] = discovery;
    ok(response)
}

async fn remove_account(State(s): State<AppState>, h: HeaderMap, Path(id): Path<String>) -> Res {
    admin(&s, &h).await?;
    if !s.subs.remove_account(&id).await.map_err(internal)? {
        return Err(json_error(StatusCode::NOT_FOUND, "no such account"));
    }
    refresh_catalog_later(&s);
    ok(json!({"removed": id}))
}

async fn set_account_enabled(State(s): State<AppState>, h: HeaderMap, Path(id): Path<String>, enabled: bool) -> Res {
    admin(&s, &h).await?;
    if !s.db.set_account_enabled(&id, enabled).await.map_err(internal)? {
        return Err(json_error(StatusCode::NOT_FOUND, "no such account"));
    }
    refresh_catalog_later(&s);
    ok(json!({"id": id, "enabled": enabled}))
}

async fn reset_account(State(s): State<AppState>, h: HeaderMap, Path(id): Path<String>) -> Res {
    admin(&s, &h).await?;
    if !s.db.clear_cooldown(&id).await.map_err(internal)? {
        return Err(json_error(StatusCode::NOT_FOUND, "no such account"));
    }
    s.db.mark_auth_failed(&id, false, None).await.map_err(internal)?;
    let row = s.db.get_account(&id).await.map_err(internal)?.ok_or_else(|| json_error(StatusCode::NOT_FOUND, "no such account"))?;
    let provider = row.provider.parse().map_err(internal)?;
    ok(json!({"id": id, "reset": true, "catalog_refresh": account_models(&s, provider).await}))
}

// Discovery failure must not hide a successful credential write or reset.
async fn account_models(s: &AppState, provider: SubProvider) -> Value {
    let providers = [provider.as_str().to_string()].into_iter().collect();
    s.catalog.refresh_providers(&s.subs, &s.gateway, &providers).await;
    let status = s.catalog.discovery_status().remove(provider.as_str()).expect("subscription provider is in catalog");
    match status.error {
        Some(error) => json!({"provider": provider, "error": error}),
        None => json!({"provider": provider, "models": status.models}),
    }
}

async fn refresh_account_models(State(s): State<AppState>, h: HeaderMap, Path(id): Path<String>) -> Res {
    admin(&s, &h).await?;
    let row = s.db.get_account(&id).await.map_err(internal)?.ok_or_else(|| json_error(StatusCode::NOT_FOUND, "no such account"))?;
    ok(account_models(&s, row.provider.parse().map_err(internal)?).await)
}

async fn replace_account_key(State(s): State<AppState>, h: HeaderMap, Path(id): Path<String>, Json(req): Json<ProviderKeyReq>) -> Res {
    admin(&s, &h).await?;
    let row = s.db.get_account(&id).await.map_err(internal)?.ok_or_else(|| json_error(StatusCode::NOT_FOUND, "no such account"))?;
    s.subs.replace_key(&id, &req.api_key).await.map_err(bad)?;
    ok(json!({"id": id, "replaced": true, "catalog_refresh": account_models(&s, row.provider.parse().map_err(internal)?).await}))
}

#[derive(Deserialize)]
struct PriorityReq {
    priority: PriorityInput,
}

/// Decimal strings avoid browser rounding; integers preserve the CLI contract.
#[derive(Deserialize)]
#[serde(untagged)]
enum PriorityInput {
    Decimal(String),
    Integer(i64),
}

impl PriorityInput {
    fn value(self) -> Result<i64, Response> {
        const ERROR: &str = "Enter a whole number from -9223372036854775808 to 9223372036854775807.";
        match self {
            Self::Integer(value) => Ok(value),
            Self::Decimal(value) => {
                let value = value.trim();
                let digits = value.strip_prefix('-').unwrap_or(value);
                if digits.is_empty() || !digits.bytes().all(|c| c.is_ascii_digit()) {
                    return Err(json_error(StatusCode::BAD_REQUEST, ERROR));
                }
                value.parse::<i64>().map_err(|_| json_error(StatusCode::BAD_REQUEST, ERROR))
            }
        }
    }
}

async fn set_priority(State(s): State<AppState>, h: HeaderMap, Path(id): Path<String>, Json(req): Json<PriorityReq>) -> Res {
    admin(&s, &h).await?;
    let priority = req.priority.value()?;
    if !s.db.set_account_priority(&id, priority).await.map_err(internal)? {
        return Err(json_error(StatusCode::NOT_FOUND, "no such account"));
    }
    ok(json!({"id": id, "priority": priority, "priority_decimal": priority.to_string()}))
}

async fn refresh_usage(State(s): State<AppState>, h: HeaderMap, Path(id): Path<String>) -> Res {
    admin(&s, &h).await?;
    ok(s.subs.poll_usage(&id).await.map_err(|e| json_error(StatusCode::BAD_GATEWAY, format!("{e:#}")))?)
}

// ---- login flows

#[derive(Deserialize, Default)]
struct StartReq {
    /// Codex only: use the device-code flow (default) or browser PKCE.
    #[serde(default = "yes")]
    device: bool,
}

fn yes() -> bool {
    true
}

async fn start_login(State(s): State<AppState>, h: HeaderMap, Path(provider): Path<String>, body: Option<Json<StartReq>>) -> Res {
    admin(&s, &h).await?;
    let provider: SubProvider = provider.parse().map_err(bad)?;
    let device = body.map(|b| b.0.device).unwrap_or(true);
    ok(s.subs.start_login(provider, device).await.map_err(|e| json_error(StatusCode::BAD_GATEWAY, format!("{e:#}")))?)
}

async fn flow_status(State(s): State<AppState>, h: HeaderMap, Path(id): Path<String>) -> Res {
    admin(&s, &h).await?;
    ok(s.subs.flow_status(&id).ok_or_else(|| json_error(StatusCode::NOT_FOUND, "unknown or expired flow"))?)
}

#[derive(Deserialize)]
struct CompleteReq {
    code: String,
}

async fn complete_login(State(s): State<AppState>, h: HeaderMap, Path(id): Path<String>, Json(req): Json<CompleteReq>) -> Res {
    admin(&s, &h).await?;
    let row = s.subs.complete_login(&id, &req.code).await.map_err(bad)?;
    tracing::info!(account = %row.id, "account logged in");
    refresh_catalog_later(&s);
    ok(row)
}

// ---- providers / usage / reload

#[derive(Deserialize)]
struct ProviderKeyReq {
    api_key: String,
}

/// Provider accounts, from the config file and the vault, and whether each
/// has a key in the vault.
async fn list_providers(State(s): State<AppState>, h: HeaderMap) -> Res {
    admin(&s, &h).await?;
    let mut out = Vec::new();
    for p in s.gateway.entries() {
        out.push(provider_view(&s, &p).await.map_err(internal)?);
    }
    ok(out)
}

async fn provider_view(s: &AppState, p: &ProviderEntry) -> anyhow::Result<Value> {
    Ok(json!({
        "name": p.name,
        "kind": p.cfg.kind,
        "source": p.source,
        "enabled": p.cfg.is_enabled(),
        "base_url": p.cfg.base_url,
        "no_auth": p.cfg.no_auth,
        "headers": p.cfg.headers.keys().collect::<Vec<_>>(),
        "secret": p.secret(),
        "has_key": s.gateway.has_key(p).await?,
        "workload_identity": p.cfg.workload_identity.is_some(),
    }))
}

fn provider_change_error(e: ProviderChangeError) -> Response {
    match e {
        ProviderChangeError::NotFound(_) => json_error(StatusCode::NOT_FOUND, e.to_string()),
        ProviderChangeError::Conflict(_) => json_error(StatusCode::CONFLICT, e.to_string()),
        ProviderChangeError::Invalid(_) => json_error(StatusCode::BAD_REQUEST, e.to_string()),
        ProviderChangeError::Store(e) => internal(e),
    }
}

async fn set_provider_key(State(s): State<AppState>, h: HeaderMap, Path(name): Path<String>, Json(req): Json<ProviderKeyReq>) -> Res {
    admin(&s, &h).await?;
    s.gateway.set_key(&name, &req.api_key).await.map_err(provider_change_error)?;
    tracing::info!(provider = %name, "stored provider key");
    ok(json!({"provider": name, "stored": true, "catalog_refresh": provider_models(&s, &name).await}))
}

/// A provider account's fields, as the admin API takes them.
fn provider_config(
    kind: ProviderKind,
    enabled: Option<bool>,
    base_url: Option<String>,
    no_auth: bool,
    headers: BTreeMap<String, String>,
) -> ProviderConfig {
    let base_url = base_url.map(|u| u.trim().to_string()).filter(|u| !u.is_empty());
    ProviderConfig { kind, enabled, base_url, secret: None, no_auth, headers, workload_identity: None }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct UpdateProviderReq {
    kind: AccountKind,
    #[serde(default)]
    enabled: Option<bool>,
    #[serde(default)]
    base_url: Option<String>,
    #[serde(default)]
    no_auth: bool,
    #[serde(default)]
    headers: BTreeMap<String, String>,
    #[serde(default)]
    api_key: Option<String>,
}

/// Change a provider account stored in the vault. Without `api_key`, the key is kept.
async fn update_provider(State(s): State<AppState>, h: HeaderMap, Path(name): Path<String>, Json(req): Json<UpdateProviderReq>) -> Res {
    admin(&s, &h).await?;
    let kind =
        req.kind.provider_kind().ok_or_else(|| json_error(StatusCode::BAD_REQUEST, format!("{:?} is not a provider kind", req.kind)))?;
    let cfg = provider_config(kind, req.enabled, req.base_url, req.no_auth, req.headers);
    s.gateway.put_provider(&name, cfg, req.api_key, false).await.map_err(provider_change_error)?;
    tracing::info!(provider = %name, "changed provider account");
    provider_saved(&s, &name).await
}

async fn remove_provider(State(s): State<AppState>, h: HeaderMap, Path(name): Path<String>) -> Res {
    admin(&s, &h).await?;
    if let Some(p) = s.keys.policies().iter().find(|p| p.names_provider(&name)) {
        return Err(json_error(StatusCode::CONFLICT, format!("policy {} names provider {name}; change the policy first", p.name)));
    }
    s.gateway.remove_provider(&name).await.map_err(provider_change_error)?;
    tracing::info!(provider = %name, "removed provider account");
    ok(json!({"removed": name}))
}

async fn provider_saved(s: &AppState, name: &str) -> Res {
    let entry = s
        .gateway
        .entries()
        .into_iter()
        .find(|p| p.name == name)
        .ok_or_else(|| internal(anyhow::anyhow!("saved provider {name} did not load")))?;
    let mut view = provider_view(s, &entry).await.map_err(internal)?;
    view["catalog_refresh"] = provider_models(s, name).await;
    ok(view)
}

/// Discover a provider's models now. Discovery failure must not hide a
/// successful write.
async fn provider_models(s: &AppState, name: &str) -> Value {
    if !s.gateway.has_provider(name) {
        return Value::Null;
    }
    let providers = [name.to_string()].into_iter().collect();
    s.catalog.refresh_providers(&s.subs, &s.gateway, &providers).await;
    match s.catalog.discovery_status().remove(name) {
        Some(DiscoveryStatus { error: Some(error), .. }) => json!({"provider": name, "error": error}),
        Some(status) => json!({"provider": name, "models": status.models}),
        None => Value::Null,
    }
}

#[derive(Deserialize)]
struct UsageQuery {
    #[serde(default = "default_group")]
    group_by: String,
    /// Seconds back from now (default 24h).
    #[serde(default = "default_since")]
    since_secs: i64,
    client: Option<String>,
    account: Option<String>,
    provider: Option<String>,
    model: Option<String>,
    #[serde(default)]
    errors: bool,
}

fn default_group() -> String {
    "client".into()
}
fn default_since() -> i64 {
    86_400
}

async fn usage(State(s): State<AppState>, h: HeaderMap, Query(q): Query<UsageQuery>) -> Res {
    admin(&s, &h).await?;
    // Not `#[serde(flatten)]`: URL-encoded queries can't flatten into the integer `since_secs`.
    let filter = UsageFilter { client: q.client, account: q.account, provider: q.provider, model: q.model, errors: q.errors };
    let mut rows = s.db.usage_summary(&q.group_by, now() - q.since_secs, &filter).await.map_err(bad)?;
    let _ = &mut rows;
    ok(rows)
}

#[derive(Deserialize)]
struct UsageIntervalsQuery {
    since: i64,
    limit: Option<u16>,
}

async fn usage_intervals(
    State(s): State<AppState>,
    h: HeaderMap,
    query: Result<Query<UsageIntervalsQuery>, axum::extract::rejection::QueryRejection>,
) -> Res {
    authorize(&s, &h, Scope::Budget).await?;
    let Query(q) = query.map_err(|e| bad(e.into()))?;
    if q.since < 0 || q.since % INTERVAL_SECS != 0 {
        return Err(json_error(StatusCode::BAD_REQUEST, "since must be a nonnegative Unix timestamp divisible by 300"));
    }
    let limit = q.limit.unwrap_or(MAX_INTERVALS);
    if !(1..=MAX_INTERVALS).contains(&limit) {
        return Err(json_error(StatusCode::BAD_REQUEST, format!("limit must be between 1 and {MAX_INTERVALS}")));
    }
    ok(s.db.usage_intervals(q.since, limit).await.map_err(internal)?)
}

#[derive(Deserialize)]
struct SessionsQuery {
    client: Option<String>,
    #[serde(default = "default_sessions_limit")]
    limit: i64,
}

fn default_sessions_limit() -> i64 {
    100
}

/// Sessions by most recent use, with their utilization and cache hit ratio.
async fn sessions(State(s): State<AppState>, h: HeaderMap, Query(q): Query<SessionsQuery>) -> Res {
    admin(&s, &h).await?;
    let rows = s.db.sessions(q.client.as_deref(), q.limit.clamp(1, 1000)).await.map_err(bad)?;
    let out: Vec<Value> = rows
        .into_iter()
        .map(|r| {
            let ratio = |n: i64, d: Option<i64>| d.filter(|d| *d > 0).map(|d| n as f64 / d as f64);
            let (utilization, peak) = (ratio(r.current_tokens, r.context_window), ratio(r.peak_tokens, r.context_window));
            let cache_hit_ratio = ratio(r.cached_tokens, Some(r.prompt_tokens));
            let mut v = json!(r);
            v["utilization"] = json!(utilization);
            v["peak_utilization"] = json!(peak);
            v["cache_hit_ratio"] = json!(cache_hit_ratio);
            v
        })
        .collect();
    ok(out)
}

#[derive(Deserialize)]
struct ToolsQuery {
    client: Option<String>,
}

/// Tool calls per client key, from LLM responses and from `/mcp`.
async fn tools(State(s): State<AppState>, h: HeaderMap, Query(q): Query<ToolsQuery>) -> Res {
    admin(&s, &h).await?;
    ok(s.db.tool_usage(q.client.as_deref()).await.map_err(bad)?)
}

// ---- MCP gateway

async fn mcp_servers(State(s): State<AppState>, h: HeaderMap) -> Res {
    admin(&s, &h).await?;
    ok(s.mcp.servers().await.map_err(internal)?)
}

/// A server definition from the admin API: the config file's fields plus its
/// name. Unknown fields are refused, as in the config file.
fn server_req(mut body: Value) -> Result<(Option<String>, crate::config::McpServerConfig), Response> {
    let name = match body.as_object_mut().and_then(|m| m.remove("name")) {
        None | Some(Value::Null) => None,
        Some(Value::String(n)) => Some(n.trim().to_string()),
        Some(_) => return Err(json_error(StatusCode::BAD_REQUEST, "name must be a string")),
    };
    let server = serde_json::from_value(body).map_err(|e| json_error(StatusCode::BAD_REQUEST, format!("invalid server: {e}")))?;
    Ok((name, server))
}

fn server_change_error(e: crate::mcp::ServerChangeError) -> Response {
    use crate::mcp::ServerChangeError as E;
    match e {
        E::NotFound(_) => json_error(StatusCode::NOT_FOUND, e.to_string()),
        E::Conflict(_) => json_error(StatusCode::CONFLICT, e.to_string()),
        E::Invalid(_) => json_error(StatusCode::BAD_REQUEST, e.to_string()),
        E::Store(e) => internal(e),
    }
}

async fn mcp_create_server(State(s): State<AppState>, h: HeaderMap, Json(body): Json<Value>) -> Res {
    admin(&s, &h).await?;
    let (name, server) = server_req(body)?;
    let name = name.unwrap_or_default();
    s.mcp.put_server(&name, server, true).await.map_err(server_change_error)?;
    tracing::info!(server = %name, "added MCP server");
    refresh_server_later(&s, &name);
    ok(json!({"server": name, "created": true}))
}

async fn mcp_update_server(State(s): State<AppState>, h: HeaderMap, Path(name): Path<String>, Json(body): Json<Value>) -> Res {
    admin(&s, &h).await?;
    let (body_name, server) = server_req(body)?;
    if body_name.is_some_and(|n| n != name) {
        return Err(json_error(StatusCode::BAD_REQUEST, "server name must match the URL; servers can't be renamed"));
    }
    s.mcp.put_server(&name, server, false).await.map_err(server_change_error)?;
    tracing::info!(server = %name, "changed MCP server");
    refresh_server_later(&s, &name);
    ok(json!({"server": name, "updated": true}))
}

async fn mcp_delete_server(State(s): State<AppState>, h: HeaderMap, Path(name): Path<String>) -> Res {
    admin(&s, &h).await?;
    s.mcp.delete_server(&name, &s.keys.policies()).await.map_err(server_change_error)?;
    tracing::info!(server = %name, "removed MCP server");
    ok(json!({"server": name, "deleted": true}))
}

/// Read a new or changed server's tools in the background, so saving doesn't
/// wait on the server (or on a login it still needs).
fn refresh_server_later(s: &AppState, name: &str) {
    let (hub, name) = (s.mcp.clone(), name.to_string());
    tokio::spawn(async move {
        if let Err(e) = hub.refresh(&name).await {
            tracing::info!(server = %name, error = %format!("{e:#}"), "listing a saved MCP server's tools failed");
        }
    });
}

async fn mcp_tools(State(s): State<AppState>, h: HeaderMap, Path(name): Path<String>) -> Res {
    admin(&s, &h).await?;
    ok(s.mcp.server_tools(&name).ok_or_else(|| json_error(StatusCode::NOT_FOUND, "no such MCP server"))?.as_ref().clone())
}

async fn mcp_refresh(State(s): State<AppState>, h: HeaderMap, Path(name): Path<String>) -> Res {
    admin(&s, &h).await?;
    if !s.mcp.has_server(&name) {
        return Err(json_error(StatusCode::NOT_FOUND, "no such MCP server"));
    }
    let tools = s.mcp.refresh(&name).await.map_err(|e| json_error(StatusCode::BAD_GATEWAY, format!("{e:#}")))?;
    ok(json!({"server": name, "tools": tools}))
}

async fn mcp_refresh_all(State(s): State<AppState>, h: HeaderMap) -> Res {
    admin(&s, &h).await?;
    s.mcp.refresh_all().await;
    ok(s.mcp.servers().await.map_err(internal)?)
}

#[derive(Deserialize)]
struct McpSecretReq {
    /// Field -> value; `null` removes the field.
    fields: serde_json::Map<String, Value>,
}

async fn mcp_set_secret(State(s): State<AppState>, h: HeaderMap, Path(name): Path<String>, Json(req): Json<McpSecretReq>) -> Res {
    admin(&s, &h).await?;
    if !s.mcp.has_server(&name) {
        return Err(json_error(StatusCode::NOT_FOUND, "no such MCP server"));
    }
    let fields: Vec<String> = req.fields.keys().cloned().collect();
    s.mcp.set_secret(&name, req.fields).await.map_err(bad)?;
    tracing::info!(server = %name, ?fields, "updated MCP server secret");
    ok(json!({"server": name, "updated": fields}))
}

async fn mcp_login_start(State(s): State<AppState>, h: HeaderMap, Path(name): Path<String>) -> Res {
    admin(&s, &h).await?;
    if !s.mcp.has_server(&name) {
        return Err(json_error(StatusCode::NOT_FOUND, "no such MCP server"));
    }
    ok(s.mcp.login_start(&name).await.map_err(|e| json_error(StatusCode::BAD_GATEWAY, format!("{e:#}")))?)
}

async fn mcp_login_status(State(s): State<AppState>, h: HeaderMap, Path(id): Path<String>) -> Res {
    admin(&s, &h).await?;
    let (server, status) = s.mcp.flows.status(&id).ok_or_else(|| json_error(StatusCode::NOT_FOUND, "no such login, or it expired"))?;
    let mut v = serde_json::to_value(status).map_err(|e| internal(e.into()))?;
    v["server"] = json!(server);
    ok(v)
}

#[derive(Deserialize)]
struct McpLoginComplete {
    /// The URL the browser ended on after consent.
    redirect_url: String,
}

async fn mcp_login_complete(State(s): State<AppState>, h: HeaderMap, Path(id): Path<String>, Json(req): Json<McpLoginComplete>) -> Res {
    admin(&s, &h).await?;
    let server = s.mcp.login_complete(&id, &req.redirect_url).await.map_err(bad)?;
    ok(json!({"server": server, "status": "complete"}))
}

#[derive(Deserialize)]
struct CallbackQuery {
    state: Option<String>,
    code: Option<String>,
    error: Option<String>,
    error_description: Option<String>,
}

/// The browser lands here after consent when `server.public_url` is set. The
/// unguessable `state` of a login an admin started is what authorizes it.
async fn mcp_login_callback(State(s): State<AppState>, uri: axum::http::Uri, Query(q): Query<CallbackQuery>) -> Response {
    let page = |status: StatusCode, title: &str, text: &str| {
        let html = format!(
            "<!doctype html><meta charset=utf-8><title>{title}</title>\
             <body style=\"font-family:sans-serif;max-width:36rem;margin:4rem auto\"><h1>{title}</h1><p>{text}</p>"
        );
        (
            status,
            [(axum::http::header::CONTENT_SECURITY_POLICY, "default-src 'none'; style-src 'unsafe-inline'")],
            axum::response::Html(html),
        )
            .into_response()
    };
    let Some(id) = q.state.as_deref().and_then(|st| s.mcp.flows.by_state(st)) else {
        return page(
            StatusCode::BAD_REQUEST,
            "Unknown login",
            "This sign-in link doesn't belong to a login in progress. Start again from xolotl.",
        );
    };
    if q.code.is_none() {
        let reason = match (q.error, q.error_description) {
            (Some(error), Some(description)) => format!("{error}: {description}"),
            (Some(error), None) => error,
            _ => "The authorization server did not grant access".into(),
        };
        s.mcp.flows.fail(&id, reason.clone());
        return page(StatusCode::BAD_REQUEST, "Sign-in refused", &html_escape(&format!("{reason}. Start again from xolotl.")));
    }
    // The redirect URL as the authorization server built it, so `iss` and `state` are checked as sent.
    let url = format!("http://callback{}", uri.path_and_query().map(|p| p.as_str()).unwrap_or(""));
    match s.mcp.login_complete(&id, &url).await {
        Ok(server) => page(StatusCode::OK, "Signed in", &format!("xolotl is signed in to {server}. You can close this tab.")),
        Err(e) => page(StatusCode::BAD_REQUEST, "Sign-in failed", &html_escape(&format!("{e:#}"))),
    }
}

fn html_escape(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}

async fn mcp_client_metadata(State(s): State<AppState>) -> Response {
    match s.mcp.client_metadata() {
        Some(doc) => Json(doc).into_response(),
        None => {
            json_error(StatusCode::NOT_FOUND, "no client metadata document: set server.public_url (https) or mcp.oauth.client_metadata_url")
        }
    }
}

async fn mcp_logout(State(s): State<AppState>, h: HeaderMap, Path(name): Path<String>) -> Res {
    admin(&s, &h).await?;
    if !s.mcp.has_server(&name) {
        return Err(json_error(StatusCode::NOT_FOUND, "no such MCP server"));
    }
    s.mcp.logout(&name).await.map_err(bad)?;
    tracing::info!(server = %name, "signed out of MCP server");
    ok(json!({"server": name, "signed_out": true}))
}

#[derive(Deserialize)]
struct McpUsageQuery {
    #[serde(default = "default_mcp_group")]
    group_by: String,
    #[serde(default = "default_since")]
    since_secs: i64,
}

fn default_mcp_group() -> String {
    "server".into()
}

async fn mcp_usage(State(s): State<AppState>, h: HeaderMap, Query(q): Query<McpUsageQuery>) -> Res {
    admin(&s, &h).await?;
    ok(s.db.mcp_usage_summary(&q.group_by, now() - q.since_secs).await.map_err(bad)?)
}

#[derive(Deserialize)]
struct McpCallsQuery {
    #[serde(default = "default_calls_limit")]
    limit: i64,
}

fn default_calls_limit() -> i64 {
    50
}

async fn mcp_calls(State(s): State<AppState>, h: HeaderMap, Query(q): Query<McpCallsQuery>) -> Res {
    admin(&s, &h).await?;
    ok(s.db.recent_mcp_calls(q.limit.clamp(1, 500)).await.map_err(internal)?)
}

/// Health and settings for the web UI's overview.
async fn status(State(s): State<AppState>, h: HeaderMap) -> Res {
    admin(&s, &h).await?;
    let database = match s.db.ping().await {
        Ok(()) => json!({"ok": true}),
        Err(e) => json!({"ok": false, "error": format!("{e:#}")}),
    };
    let vault = match &s.vault {
        Some(v) => match v.health().await {
            Ok(()) => json!({"ok": true}),
            Err(e) => json!({"ok": false, "error": format!("{e:#}")}),
        },
        None => json!({"ok": true, "note": "in-memory store"}),
    };
    let sub = &s.cfg.subscription;
    ok(json!({
        "version": env!("CARGO_PKG_VERSION"),
        "database": database,
        "vault": vault,
        "catalog_refreshed_secs_ago": s.catalog.last_refresh().map(|t| t.elapsed().as_secs()),
        "unsaved_credentials": s.subs.unsaved_count(),
        "unloaded_policies": s.keys.unloaded_policies(),
        "recent_errors": s.db.recent_errors(20).await.map_err(internal)?,
        "dashboard_url": s.cfg.telemetry.dashboard_url,
        // To show clients the full vault path of their key.
        "vault_mount": s.cfg.vault.mount,
        "vault_prefix": s.cfg.vault.prefix,
        "subscription": {
            "strategy": sub.strategy,
            "soft_limit_percent": sub.soft_limit_percent,
            "session_affinity_secs": sub.session_affinity_secs,
            "usage_poll_secs": sub.usage_poll_secs,
        },
    }))
}

async fn reload(State(s): State<AppState>, h: HeaderMap) -> Res {
    admin(&s, &h).await?;
    let (policies, keys) = s.keys.reload().await.map_err(internal)?;
    let accounts = s.subs.sync().await.map_err(internal)?;
    let providers = s.gateway.reload().await.map_err(internal)?;
    s.gateway.invalidate_keys();
    s.trust.reload().await.map_err(internal)?;
    s.scores.reload().await.map_err(internal)?;
    refresh_catalog_later(&s);
    ok(json!({"policies": policies, "keys": keys, "accounts": accounts, "provider_accounts": providers}))
}
