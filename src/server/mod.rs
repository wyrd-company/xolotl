//! HTTP server: routing, client authentication, and the LLM entry points.

// Handlers return ready-made error responses; boxing them buys nothing.
#![allow(clippy::result_large_err)]

mod admin;
mod budget;
mod management;
pub mod session;
mod trust;
mod ui;

use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use axum::body::{Body, Bytes};
use axum::extract::{DefaultBodyLimit, Path, Request, State};
use axum::http::{HeaderMap, Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{any, get};
use axum::{Json, Router};
use serde_json::{Value, json};
use tower_http::trace::TraceLayer;

use crate::catalog::{ModelCatalog, Wire};
use crate::config::Config;
use crate::context::models::SessionModels;
use crate::context::{RequestSession, reason};
use crate::db::Db;
use crate::export::Capture;
use crate::gateway::Gateway;
use crate::holds::{Holds, Refusal};
use crate::keys::{KeyManager, Principal, Scope};
use crate::limits::{Charge, Exceeded, Limiter, Meter};
use crate::mcp::McpHub;
use crate::policy::{Names, Refused, Target};
use crate::proxy::{self, Accounting, forward_request_headers};
use crate::secrets::Secrets;
use crate::subscription::{SubProvider, Subscriptions};
use crate::vault::VaultClient;

#[derive(Clone)]
pub struct AppState {
    pub cfg: Arc<Config>,
    pub db: Db,
    pub secrets: Secrets,
    pub keys: Arc<KeyManager>,
    pub subs: Arc<Subscriptions>,
    pub gateway: Arc<Gateway>,
    pub catalog: Arc<ModelCatalog>,
    pub vault: Option<VaultClient>,
    pub sessions: Arc<session::Sessions>,
    pub mcp: Arc<McpHub>,
    pub limiter: Arc<Limiter>,
    /// The conversations a budget service has on hold.
    pub holds: Arc<Holds>,
    /// Session exchanges exported for analysis, when configured.
    pub export: Option<Arc<crate::export::Exporter>>,
    /// Published scores of models.
    pub scores: Arc<crate::scores::Scores>,
    /// What the owner trusts each model with.
    pub trust: Arc<crate::trust::Trust>,
}

impl AppState {
    /// The target of a model requested on `provider`'s path, in a session that
    /// keeps the models in `kept`. The error is the status and message of the
    /// refusal.
    fn lookup(&self, p: &Principal, provider: &str, kept: &[Target], model: &str) -> Result<Target, (StatusCode, String)> {
        p.policy.lookup(provider, &self.catalog.models(), kept, model).map_err(|refused| match refused {
            Refused::NotHere => (StatusCode::NOT_FOUND, format!("model {model:?} is not a model of {provider}")),
            Refused::Denied => (StatusCode::FORBIDDEN, format!("model {model} is not allowed for this key")),
        })
    }
}

pub fn router(state: AppState) -> Router {
    let max_body = state.cfg.server.max_body_bytes;
    let mcp = Router::new().nest_service("/mcp", mcp_service(&state)).layer(axum::middleware::from_fn_with_state(state.clone(), mcp_auth));
    let mut router = Router::new().route("/", get(ui::index)).route("/assets/{*path}", get(ui::asset));
    for name in ui::ROOT_FILES {
        router = router.route(&format!("/{name}"), get(move || ui::root_file(name)));
    }
    router
        .route("/healthz", get(|| async { "ok" }))
        .route("/readyz", get(readyz))
        .nest("/v0/management", management::router())
        .nest("/admin", admin::router().merge(session::router()).merge(trust::router()))
        .route("/models", get(trust::models))
        .route("/{provider}/v1/models", get(models))
        .route("/codex/backend-api/codex/models", get(codex_models))
        .route("/{provider}/{*rest}", any(provider_path))
        .merge(mcp)
        .layer(DefaultBodyLimit::max(max_body))
        .layer(
            TraceLayer::new_for_http()
                .make_span_with(|req: &Request| tracing::info_span!("http", method = %req.method(), path = %req.uri().path())),
        )
        .with_state(state)
}

pub async fn serve(state: AppState) -> Result<()> {
    let listener = tokio::net::TcpListener::bind(state.cfg.server.listen).await?;
    let forward_proxy = crate::forward_proxy::Listener::bind(state.cfg.forward_proxy.as_ref(), state.vault.as_ref()).await?;
    let services = crate::forward_proxy::Services {
        keys: state.keys.clone(),
        idle_timeout: Duration::from_secs(state.cfg.server.upstream_timeout_secs),
        max_body_bytes: state.cfg.server.max_body_bytes,
        capture: state.export.clone().map(|export| {
            Arc::new(crate::forward_proxy::capture::LoggedCapture { export, db: state.db.clone(), catalog: state.catalog.clone() })
                as Arc<dyn crate::forward_proxy::capture::CaptureSink>
        }),
    };
    let shutdown = tokio_util::sync::CancellationToken::new();
    tracing::info!(addr = %state.cfg.server.listen, "xolotl listening");
    let main_shutdown = shutdown.clone();
    let main = async {
        axum::serve(listener, router(state))
            .with_graceful_shutdown(async move {
                shutdown_signal().await;
                main_shutdown.cancel();
            })
            .await?;
        anyhow::Ok(())
    };
    let forward = async {
        if let Some(listener) = forward_proxy {
            listener.run(services, shutdown.clone()).await?;
        }
        Ok(())
    };
    tokio::try_join!(main, forward)?;
    Ok(())
}

async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let term = async {
        if let Ok(mut s) = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            s.recv().await;
        }
    };
    #[cfg(not(unix))]
    let term = std::future::pending::<()>();
    tokio::select! { _ = ctrl_c => {}, _ = term => {} }
    tracing::info!("shutting down");
}

/// The code-mode MCP server. 2026-07-28 clients are served statelessly; older
/// clients get no session either (sessions are optional before 2026-07-28),
/// so any instance can serve any request.
fn mcp_service(
    state: &AppState,
) -> rmcp::transport::StreamableHttpService<
    crate::mcp::server::CodeModeServer,
    rmcp::transport::streamable_http_server::session::never::NeverSessionManager,
> {
    use rmcp::transport::StreamableHttpServerConfig;
    let hub = state.mcp.clone();
    let mut config = StreamableHttpServerConfig::default()
        .with_legacy_session_mode(false)
        .with_json_response(true)
        .with_max_request_body_bytes(state.cfg.server.max_body_bytes)
        // Clients authenticate with a key, not ambient credentials, so DNS
        // rebinding gains nothing; Origin checks still keep browsers out.
        .disable_allowed_hosts();
    config = if state.cfg.mcp.allowed_origins.is_empty() {
        config.enforce_origin_validation()
    } else {
        config.with_allowed_origins(state.cfg.mcp.allowed_origins.clone())
    };
    rmcp::transport::StreamableHttpService::new(
        move || Ok(crate::mcp::server::CodeModeServer::new(hub.clone())),
        Default::default(),
        config,
    )
}

/// Authenticate `/mcp` requests with a client key that has the `mcp` scope;
/// the principal travels to the MCP handler in the request's extensions.
async fn mcp_auth(State(state): State<AppState>, mut req: Request, next: axum::middleware::Next) -> Response {
    match authorize(&state, req.headers(), Scope::Mcp).await {
        Ok(p) => {
            req.extensions_mut().insert(p);
            next.run(req).await
        }
        Err(mut resp) => {
            if resp.status() == StatusCode::UNAUTHORIZED {
                resp.headers_mut().insert(header::WWW_AUTHENTICATE, header::HeaderValue::from_static("Bearer"));
            }
            resp
        }
    }
}

/// Background maintenance: reload keys and accounts, refresh the model
/// catalog and MCP tool lists, poll usage, prune logs.
pub fn spawn_background(state: AppState) {
    let s = state.clone();
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_secs(s.cfg.mcp.tools_refresh_secs.max(30)));
        loop {
            tick.tick().await;
            s.mcp.refresh_all().await;
        }
    });
    let s = state.clone();
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_secs(60));
        tick.tick().await;
        loop {
            tick.tick().await;
            if let Err(e) = s.keys.reload().await {
                tracing::warn!(error = %e, "client key reload failed");
            }
            if let Err(e) = s.subs.sync().await {
                tracing::warn!(error = %e, "account sync failed");
            }
            if let Err(e) = s.gateway.reload().await {
                tracing::warn!(error = %e, "provider account reload failed");
            }
            if let Err(e) = s.mcp.reload().await {
                tracing::warn!(error = %e, "MCP server reload failed");
            }
            if let Err(e) = s.trust.reload().await {
                tracing::warn!(error = %format!("{e:#}"), "trust reload failed");
            }
            if let Err(e) = s.scores.reload().await {
                tracing::warn!(error = %format!("{e:#}"), "reload of the keys for scores failed");
            }
            s.limiter.prune(crate::db::now());
            s.holds.prune();
        }
    });
    let s = state.clone();
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_secs(s.cfg.catalog.refresh_secs.max(60)));
        loop {
            tick.tick().await;
            s.catalog.refresh(&s.subs, &s.gateway).await;
            s.refresh_scores().await;
        }
    });
    // Retry vault writes of refreshed credentials that failed earlier.
    let s = state.clone();
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_secs(15));
        loop {
            tick.tick().await;
            if s.subs.unsaved_count() > 0 {
                s.subs.flush_unsaved().await;
            }
            if s.mcp.unsaved_count().await > 0 {
                s.mcp.flush_unsaved().await;
            }
        }
    });
    let poll = state.cfg.subscription.usage_poll_secs;
    if poll > 0 {
        let s = state.clone();
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(Duration::from_secs(poll));
            loop {
                tick.tick().await;
                s.subs.poll_all().await;
            }
        });
    }
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_secs(86_400));
        loop {
            tick.tick().await;
            match state.db.prune(state.cfg.database.retention_days).await {
                Ok(n) if n > 0 => tracing::info!(rows = n, "pruned request and MCP call logs"),
                Ok(_) => {}
                Err(e) => tracing::warn!(error = %e, "request log prune failed"),
            }
        }
    });
}

// ------------------------------------------------------------------ auth

/// The presented credential: `Authorization: Bearer`, a raw `Authorization`
/// value, `x-api-key` (Anthropic clients) or `x-management-key`.
pub fn presented_key(headers: &HeaderMap) -> Option<String> {
    if let Some(v) = headers.get(header::AUTHORIZATION).and_then(|v| v.to_str().ok()) {
        let v = v.trim();
        let token = match v.split_once(' ') {
            Some((scheme, rest)) if scheme.eq_ignore_ascii_case("bearer") => rest.trim(),
            _ => v,
        };
        if !token.is_empty() {
            return Some(token.to_string());
        }
    }
    ["x-api-key", "x-management-key"]
        .iter()
        .find_map(|h| headers.get(*h).and_then(|v| v.to_str().ok()).map(|v| v.trim().to_string()))
        .filter(|v| !v.is_empty())
}

/// Resolve the caller from its key. Without a key, an admin or key route also
/// accepts a web UI session (cookie plus CSRF header).
pub async fn authorize(state: &AppState, headers: &HeaderMap, scope: Scope) -> Result<Principal, Response> {
    let Some(key) = presented_key(headers) else {
        if matches!(scope, Scope::Admin | Scope::Keys | Scope::Budget)
            && let Some(p) = state.sessions.principal(headers)
        {
            return Ok(p);
        }
        return Err(json_error(StatusCode::UNAUTHORIZED, "missing API key"));
    };
    match state.keys.authenticate(&key).await {
        Some(p) if p.has_scope(scope) => Ok(p),
        // Names the key: whoever set up the budget service may have given it another one.
        Some(p) if scope == Scope::Budget => {
            let key = p.client_id().unwrap_or("admin");
            Err(json_error(StatusCode::FORBIDDEN, format!("key {key} lacks the budget scope")))
        }
        Some(_) => Err(json_error(StatusCode::FORBIDDEN, "key lacks the required scope")),
        None => Err(json_error(StatusCode::UNAUTHORIZED, "invalid API key")),
    }
}

pub fn json_error(status: StatusCode, msg: impl Into<String>) -> Response {
    let msg = msg.into();
    (status, Json(json!({"error": {"type": status_kind(status), "message": msg}}))).into_response()
}

/// Count a request against its policy's limits on every meter. A reached
/// limit answers 429 with `retry-after`, in the Anthropic error shape for
/// Messages clients.
fn admit(state: &AppState, principal: &Principal, meters: &[Meter], anthropic: bool) -> Result<(), Response> {
    let Some(client) = principal.client_id() else { return Ok(()) };
    state.limiter.admit(client, &principal.policy, meters, crate::db::now()).map_err(|e| limited(principal, &e, anthropic))
}

fn limited(principal: &Principal, e: &Exceeded, anthropic: bool) -> Response {
    let msg = e.message(&principal.policy.name);
    let mut resp = if anthropic {
        proxy::anthropic_error(StatusCode::TOO_MANY_REQUESTS, "rate_limit_error", msg)
    } else {
        proxy::error_response(StatusCode::TOO_MANY_REQUESTS, "rate_limit_error", msg)
    };
    resp.headers_mut().insert(header::RETRY_AFTER, e.retry_after.into());
    resp
}

fn status_kind(s: StatusCode) -> &'static str {
    match s.as_u16() {
        401 => "authentication_error",
        403 => "permission_error",
        404 => "not_found_error",
        429 => "rate_limit_error",
        400..=499 => "invalid_request_error",
        _ => "api_error",
    }
}

// --------------------------------------------------------------- handlers

async fn readyz(State(state): State<AppState>) -> Response {
    if let Err(e) = state.db.ping().await {
        return json_error(StatusCode::SERVICE_UNAVAILABLE, format!("database: {e}"));
    }
    if let Some(v) = &state.vault
        && let Err(e) = v.health().await
    {
        return json_error(StatusCode::SERVICE_UNAVAILABLE, format!("vault: {e:#}"));
    }
    (StatusCode::OK, "ready").into_response()
}

/// Codex's built-in provider tries a WebSocket first; 426 makes it fall back
/// to HTTP cleanly.
async fn websocket_unsupported() -> Response {
    json_error(StatusCode::UPGRADE_REQUIRED, "websocket transport is not supported; use HTTP")
}

fn pool(provider: &str) -> Option<SubProvider> {
    provider.parse().ok()
}

/// Send a JSON request on `provider`'s path to that provider: its `model` is
/// looked up there under the caller's policy, and it goes out in the format it
/// came in, with the query it had.
async fn route_json(
    state: &AppState,
    principal: Principal,
    provider: &str,
    path: &str,
    query: Option<&str>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let anthropic = path.starts_with("/v1/messages");
    let err = |status: StatusCode, kind: &str, msg: String| {
        if anthropic { proxy::anthropic_error(status, kind, msg) } else { proxy::error_response(status, kind, msg) }
    };
    if !principal.policy.allows_provider(provider) {
        return err(StatusCode::FORBIDDEN, "permission_error", format!("this key may not use {provider}"));
    }
    let json: Value = match serde_json::from_slice(&body) {
        Ok(v @ Value::Object(_)) => v,
        _ => return err(StatusCode::BAD_REQUEST, "invalid_request_error", "request body must be a JSON object".into()),
    };
    let Some(model) = json.get("model").and_then(Value::as_str).map(str::to_string) else {
        return err(StatusCode::BAD_REQUEST, "invalid_request_error", "missing `model`".into());
    };
    let model = if anthropic { model.strip_suffix("[1m]").unwrap_or(&model).to_string() } else { model };
    let session_models = session_models_for(state, &principal, path, &headers, &json);
    let kept = match &session_models {
        Some(c) => c.kept().await,
        None => Vec::new(),
    };
    let target = match state.lookup(&principal, provider, &kept, &model) {
        Ok(target) => target,
        Err((status, msg)) => return err(status, status_kind(status), msg),
    };

    let mut session = session_for(state, &principal, path, &headers, &json, &model).await;
    if let Some(s) = session.as_mut()
        && let Err(refusal) = s.admit(&state.holds, &headers)
    {
        return on_hold(state, &target, path, &model, s, &refusal, anthropic).await;
    }
    let capture = match capture_for(state, &principal, path, Some(&body)).await {
        Ok(c) => c,
        Err(msg) => return err(StatusCode::SERVICE_UNAVAILABLE, "api_error", msg),
    };
    if let Some(s) = session.as_ref().filter(|s| s.locks_requested_name())
        && let Some(lock) = s.lock()
    {
        let refused = match pool(&lock.provider) {
            Some(p) => !state.subs.can_use(p, &principal).await,
            None => false,
        };
        if refused {
            s.break_lock(reason::POLICY).await;
        } else if !s.holds(&target.provider, &target.model) {
            s.break_lock(reason::TARGET_UNAVAILABLE).await;
        }
    }
    let meters = [Meter::Total, Meter::Provider(&target.provider)];
    let pool = pool(&target.provider);
    // A pool counts the request with the account that serves it, so one no
    // account admits counts on nothing.
    if let Some(client) = principal.client_id() {
        let now = crate::db::now();
        let admitted = if pool.is_some() {
            state.limiter.check(client, &principal.policy, &meters, now)
        } else {
            state.limiter.admit(client, &principal.policy, &meters, now)
        };
        if let Err(e) = admitted {
            return limited(&principal, &e, anthropic);
        }
    }
    let mut charge = Charge::new(if pool.is_some() { &meters } else { &[] });
    let streams = json.get("stream").and_then(Value::as_bool).unwrap_or(false);
    let fwd = forward_request_headers(&headers);
    let resp = send(state, &target, path, query, fwd, json, &principal, &model, &mut charge, session.as_ref(), capture.as_ref()).await;
    let resp = if pool == Some(SubProvider::Grok) && Wire::for_path(path) == Some(Wire::Responses) && !streams {
        collect_grok(resp).await
    } else {
        resp
    };
    let status = resp.status().as_u16();
    // A pool counts failures on its locked account itself. A gateway target has no account.
    if let Some(s) =
        session.as_ref().filter(|s| pool.is_none() && (status == 429 || status >= 500) && s.holds(&target.provider, &target.model))
    {
        s.upstream_failure().await;
    }
    let resp = if anthropic && !resp.status().is_success() { normalize_messages_error(resp).await } else { resp };
    // Counting tokens is not a turn: it uses no model.
    match session_models.filter(|_| path != "/v1/messages/count_tokens") {
        Some(s) => s.uses(target, resp),
        None => resp,
    }
}

/// How long the answer to a refused request waits for the request log.
const REFUSAL_SAVED_WITHIN: Duration = Duration::from_secs(1);

/// Refuse a request whose conversation a budget service has on hold. It counts
/// against no limit and reaches no account. The answer goes out once the log
/// has the request with its hold, because the service recognizes the turn that
/// ends on it by that row. When the log can't take it, the conversation still
/// has to stop.
async fn on_hold(
    state: &AppState,
    target: &Target,
    path: &str,
    model: &str,
    session: &RequestSession,
    refusal: &Refusal,
    anthropic: bool,
) -> Response {
    let mut accounting = Accounting::new(state.db.clone(), &target.provider, path, Some(session.client()), Some(model))
        .with_session(Some(session.track(&target.model, None)));
    accounting.record.hold_id = Some(refusal.hold_id.clone());
    accounting.record.own_finished_ms = Some(crate::holds::now_ms());
    let saved = accounting.finish(StatusCode::TOO_MANY_REQUESTS.as_u16(), Default::default());
    if !matches!(tokio::time::timeout(REFUSAL_SAVED_WITHIN, saved).await, Ok(Ok(true))) {
        tracing::error!(
            hold = %refusal.hold_id,
            client = %session.client(),
            "answered a request on hold before it was saved; the budget service may not learn of it"
        );
    }
    refusal.response(anthropic, crate::db::now())
}

async fn normalize_messages_error(resp: Response) -> Response {
    let (mut parts, body) = resp.into_parts();
    let bytes = match axum::body::to_bytes(body, usize::MAX).await {
        Ok(bytes) => bytes,
        Err(e) => return proxy::anthropic_error(StatusCode::BAD_GATEWAY, "api_error", e.to_string()),
    };
    if let Ok(value) = serde_json::from_slice::<Value>(&bytes) {
        let error = value.get("error").unwrap_or(&value);
        let message = error.get("message").and_then(Value::as_str).unwrap_or("");
        if ["code", "type"].iter().any(|k| crate::metadata::too_long(error.get(*k).and_then(Value::as_str).unwrap_or(""), message)) {
            parts.headers.remove(header::CONTENT_LENGTH);
            parts.headers.insert(header::CONTENT_TYPE, "application/json".parse().unwrap());
            let body = json!({"type":"error", "error":{"type":"invalid_request_error", "message":"prompt is too long"}});
            return Response::from_parts(parts, Body::from(body.to_string()));
        }
    }
    Response::from_parts(parts, Body::from(bytes))
}

/// Grok's proxy only streams: answer a Responses client that didn't ask to
/// stream with the collected JSON body.
async fn collect_grok(resp: Response) -> Response {
    let sse = resp.headers().get(header::CONTENT_TYPE).and_then(|v| v.to_str().ok()).is_some_and(|ct| ct.starts_with("text/event-stream"));
    if !resp.status().is_success() || !sse {
        return resp;
    }
    let (mut parts, body) = resp.into_parts();
    let bytes = match axum::body::to_bytes(body, usize::MAX).await {
        Ok(b) => b,
        Err(e) => return proxy::error_response(StatusCode::BAD_GATEWAY, "api_error", format!("reading upstream stream: {e}")),
    };
    match crate::subscription::grok::collect_response(&bytes) {
        Ok(v) => {
            parts.headers.insert(header::CONTENT_TYPE, header::HeaderValue::from_static("application/json"));
            parts.headers.remove(header::CONTENT_LENGTH);
            Response::from_parts(parts, Body::from(v.to_string()))
        }
        Err(msg) => proxy::error_response(StatusCode::BAD_GATEWAY, "api_error", msg),
    }
}

/// The models an LLM request's session has used, which it keeps past a
/// policy that now excludes them ([`SessionModels`]). Only a client key's
/// requests on the wire formats have a session. Counting tokens reads them too.
fn session_models_for(state: &AppState, principal: &Principal, path: &str, headers: &HeaderMap, body: &Value) -> Option<SessionModels> {
    Wire::for_path(path)?;
    SessionModels::of(&state.db, principal.client_id()?, principal.issued_at, headers, body)
}

/// The session of an LLM request. Only a client key's requests on the wire
/// formats have one, and counting tokens is not a turn of the conversation.
async fn session_for(
    state: &AppState,
    principal: &Principal,
    path: &str,
    headers: &HeaderMap,
    body: &Value,
    requested: &str,
) -> Option<RequestSession> {
    if Wire::for_path(path).is_none() || path == "/v1/messages/count_tokens" {
        return None;
    }
    RequestSession::begin(&state.db, &state.cfg, principal.client_id()?, headers, body, requested).await
}

/// The export of a request ([`crate::export`]): every request of a client key
/// to an account, of any kind, with or without a session. Counting tokens is
/// not an exchange. `body` is the bytes the client sent, without serializing
/// them again, or `None` for a body that streams to the upstream through the
/// capture. `Err` is the message of a 503: the export can't keep the
/// exchange, so the request must not go on.
async fn capture_for(state: &AppState, principal: &Principal, path: &str, body: Option<&Bytes>) -> Result<Option<Arc<Capture>>, String> {
    let (Some(export), Some(client)) = (state.export.as_ref(), principal.client_id()) else { return Ok(None) };
    if path == "/v1/messages/count_tokens" {
        return Ok(None);
    }
    match export.capture(path, client, body).await {
        Ok(capture) => Ok(Some(capture)),
        Err(e) => Err(format!("xolotl can't keep this exchange for export, so it was not sent: {e}")),
    }
}

/// Send a JSON request to one target: a subscription pool or a gateway provider.
#[allow(clippy::too_many_arguments)]
async fn send(
    state: &AppState,
    target: &Target,
    path: &str,
    query: Option<&str>,
    headers: HeaderMap,
    mut body: Value,
    principal: &Principal,
    model: &str,
    charge: &mut Charge<'_>,
    session: Option<&RequestSession>,
    capture: Option<&Arc<Capture>>,
) -> Response {
    let client_id = principal.client_id();
    // Mistral and Grok drop `stream_options`; they report usage anyway.
    proxy::request_stream_usage(path, &mut body);
    let with_query = path_and_query(path, query);
    match pool(&target.provider) {
        Some(p) => {
            // The other pools serve fixed URLs.
            let path = if p == SubProvider::OpencodeGo { &with_query } else { path };
            body["model"] = Value::String(target.model.clone());
            let bytes = Bytes::from(serde_json::to_vec(&body).unwrap_or_default());
            state.subs.execute(p, Method::POST, path, headers, bytes, Some(principal), Some(model), charge, session, capture).await
        }
        None => state.gateway.execute(target, Method::POST, &with_query, headers, body, client_id, model, session, capture).await,
    }
}

async fn llm(state: AppState, req: Request, provider: &str, path: &str) -> Response {
    let (parts, body) = req.into_parts();
    let principal = match authorize(&state, &parts.headers, Scope::Proxy).await {
        Ok(p) => p,
        Err(r) => return r,
    };
    let body = match axum::body::to_bytes(body, state.cfg.server.max_body_bytes).await {
        Ok(b) => b,
        Err(_) => return json_error(StatusCode::PAYLOAD_TOO_LARGE, "request body too large"),
    };
    route_json(&state, principal, provider, path, parts.uri.query(), parts.headers, body).await
}

/// The names the caller's policy exposes on `provider`'s path.
async fn names(state: &AppState, headers: &HeaderMap, provider: &str) -> Result<Names, Response> {
    let principal = authorize(state, headers, Scope::Proxy).await?;
    if !principal.policy.allows_provider(provider) {
        return Err(json_error(StatusCode::FORBIDDEN, format!("this key may not use {provider}")));
    }
    Ok(principal.policy.names(provider, &state.catalog.models(), &[]))
}

/// Whether `/<provider>/...` is a path xolotl serves.
fn is_provider(state: &AppState, provider: &str) -> bool {
    pool(provider).is_some() || state.gateway.has_provider(provider)
}

/// The answer on a path that starts with no provider. A client still set up
/// for the endpoints that all providers once shared is told what to change.
fn not_a_provider(first: &str) -> Response {
    let message = match first {
        "v1" | "backend-api" => "this URL names no provider: add one to the base URL, such as /claude or /codex",
        _ => "not found",
    };
    json_error(StatusCode::NOT_FOUND, message)
}

/// The model list on a provider's path: in the Grok CLI's shape for
/// `grok-shell` clients, in Anthropic's shape when the request carries
/// `anthropic-version` (Claude Code). Each entry names the endpoints the model
/// is served on.
async fn models(State(state): State<AppState>, Path(provider): Path<String>, headers: HeaderMap) -> Response {
    if !is_provider(&state, &provider) {
        return not_a_provider(&provider);
    }
    let names = match names(&state, &headers, &provider).await {
        Ok(names) => names,
        Err(r) => return r,
    };
    if crate::subscription::grok::is_grok_shell(&headers) {
        let data: Vec<Value> = names
            .keys()
            .map(|name| json!({"id": name, "model": name, "name": name, "api_backend": "responses", "supported_in_api": true}))
            .collect();
        return Json(json!({"object": "list", "data": data})).into_response();
    }
    if headers.contains_key("anthropic-version") {
        let data: Vec<Value> = names
            .iter()
            .map(|(name, model)| {
                let metadata = state.catalog.metadata(&provider, model);
                let large = metadata.values.max_input_tokens.is_some_and(|n| n >= 1_000_000);
                let id = if large { format!("{name}[1m]") } else { name.clone() };
                json!({
                    "id": id, "type": "model", "display_name": name, "description": metadata.description(&provider), "metadata": metadata,
                    "created_at": "1970-01-01T00:00:00Z", "endpoints": state.catalog.endpoints(&provider, model),
                })
            })
            .collect();
        let first = data.first().map(|m| m["id"].clone()).unwrap_or(Value::Null);
        let last = data.last().map(|m| m["id"].clone()).unwrap_or(Value::Null);
        return Json(json!({"data": data, "has_more": false, "first_id": first, "last_id": last})).into_response();
    }
    let data: Vec<Value> = names
        .iter()
        .map(|(name, model)| {
            let metadata = state.catalog.metadata(&provider, model);
            json!({
                "id": name, "object": "model", "owned_by": provider, "endpoints": state.catalog.endpoints(&provider, model),
                "display_name": name, "description": metadata.description(&provider), "metadata": metadata,
            })
        })
        .collect();
    Json(json!({"object": "list", "data": data})).into_response()
}

/// The Codex pool's model list in Codex's own shape.
async fn codex_models(State(state): State<AppState>, headers: HeaderMap) -> Response {
    let names = match names(&state, &headers, SubProvider::Codex.as_str()).await {
        Ok(names) => names,
        Err(r) => return r,
    };
    let entries: Vec<Value> = names.iter().map(|(name, model)| state.catalog.codex_entry(name, model)).collect();
    let mut response = Json(json!({"models": entries})).into_response();
    response.headers_mut().insert(header::CACHE_CONTROL, "private, no-store".parse().unwrap());
    response
}

/// `/<provider>/<rest>`: a provider's path. The LLM endpoints go through
/// [`route_json`]. Anything else is passed through to a provider account or
/// OpenCode Go.
async fn provider_path(State(state): State<AppState>, Path((provider, rest)): Path<(String, String)>, req: Request) -> Response {
    if !is_provider(&state, &provider) {
        return not_a_provider(&provider);
    }
    let pool = pool(&provider);
    let mut path = format!("/{rest}");
    // chatgpt_base_url-style aliases used by some Codex setups.
    if pool == Some(SubProvider::Codex)
        && let Some(alias) = path.strip_prefix("/backend-api/codex/")
    {
        path = format!("/v1/{alias}");
    }
    match (req.method(), path.as_str()) {
        (&Method::POST, p) if Wire::for_path(p).is_some() => return llm(state, req, &provider, p).await,
        (&Method::GET, "/v1/responses") if pool == Some(SubProvider::Codex) => return websocket_unsupported().await,
        _ => {}
    }
    match pool {
        Some(SubProvider::OpencodeGo) => opencode_go_passthrough(state, rest, req).await,
        Some(_) => json_error(StatusCode::NOT_FOUND, format!("{provider} does not serve {path}")),
        None => passthrough(state, provider, rest, req).await,
    }
}

/// A passthrough's body: buffered bytes or a stream, and the `model` it names.
type PassthroughBody = (Option<Bytes>, Option<String>, Option<Body>);

/// Read a passthrough body: JSON bodies are buffered so their `model` can be
/// checked against the policy; anything else streams. A name the policy gives
/// a model is replaced with the provider's own.
async fn passthrough_body(
    state: &AppState,
    principal: &Principal,
    provider: &str,
    headers: &HeaderMap,
    body: Body,
) -> Result<PassthroughBody, Response> {
    let is_json = headers.get(header::CONTENT_TYPE).and_then(|v| v.to_str().ok()).is_some_and(|ct| ct.starts_with("application/json"));
    if !principal.policy.allows_provider(provider) {
        return Err(json_error(StatusCode::FORBIDDEN, format!("this key may not use {provider}")));
    }
    if !is_json {
        return Ok((None, None, Some(body)));
    }
    let bytes = axum::body::to_bytes(body, state.cfg.server.max_body_bytes)
        .await
        .map_err(|_| json_error(StatusCode::PAYLOAD_TOO_LARGE, "request body too large"))?;
    let json = serde_json::from_slice::<Value>(&bytes).ok();
    let Some(requested) = json.as_ref().and_then(|v| v.get("model")).and_then(Value::as_str).map(str::to_string) else {
        return Ok((Some(bytes), None, None));
    };
    let target = state.lookup(principal, provider, &[], &requested).map_err(|(status, msg)| json_error(status, msg))?;
    let bytes = match json {
        Some(mut v) if target.model != requested => {
            v["model"] = Value::String(target.model.clone());
            Bytes::from(serde_json::to_vec(&v).unwrap_or_default())
        }
        _ => bytes,
    };
    Ok((Some(bytes), Some(target.model), None))
}

fn path_and_query(path: &str, query: Option<&str>) -> String {
    match query {
        Some(q) => format!("{path}?{q}"),
        None => path.to_string(),
    }
}

/// Raw passthrough to a gateway provider.
async fn passthrough(state: AppState, provider: String, rest: String, req: Request) -> Response {
    let (parts, body) = req.into_parts();
    let principal = match authorize(&state, &parts.headers, Scope::Proxy).await {
        Ok(p) => p,
        Err(r) => return r,
    };
    let (bytes, model, stream) = match passthrough_body(&state, &principal, &provider, &parts.headers, body).await {
        Ok(x) => x,
        Err(r) => return r,
    };
    if let Err(resp) = admit(&state, &principal, &[Meter::Total, Meter::Provider(&provider)], rest.starts_with("v1/messages")) {
        return resp;
    }
    let path = path_and_query(&format!("/{rest}"), parts.uri.query());
    let fwd = forward_request_headers(&parts.headers);
    let label = model.map(|m| format!("{provider}/{m}"));
    let capture = match capture_for(&state, &principal, &format!("/{rest}"), bytes.as_ref()).await {
        Ok(c) => c,
        Err(msg) => return json_error(StatusCode::SERVICE_UNAVAILABLE, msg),
    };
    let upstream = match (bytes, stream, &capture) {
        (Some(b), _, _) => reqwest::Body::from(b),
        // Each chunk is spooled before it is sent on.
        (None, Some(s), Some(c)) if c.bodies() => reqwest::Body::wrap_stream(c.tee_request(s.into_data_stream())),
        (None, Some(s), _) => reqwest::Body::wrap_stream(s.into_data_stream()),
        (None, None, _) => reqwest::Body::from(Vec::new()),
    };
    state
        .gateway
        .passthrough(&provider, parts.method, &path, fwd, upstream, principal.client_id(), label.as_deref(), capture.as_ref())
        .await
}

/// Raw passthrough to the OpenCode Go API through the account pool (load
/// balancing, failover and usage tracking still apply).
async fn opencode_go_passthrough(state: AppState, rest: String, req: Request) -> Response {
    let (parts, body) = req.into_parts();
    let principal = match authorize(&state, &parts.headers, Scope::Proxy).await {
        Ok(p) => p,
        Err(r) => return r,
    };
    let provider = SubProvider::OpencodeGo.as_str();
    let (bytes, model, stream) = match passthrough_body(&state, &principal, provider, &parts.headers, body).await {
        Ok(x) => x,
        Err(r) => return r,
    };
    // Failover may resend the body, so it is always buffered here.
    let bytes = match (bytes, stream) {
        (Some(b), _) => b,
        (None, Some(s)) => match axum::body::to_bytes(s, state.cfg.server.max_body_bytes).await {
            Ok(b) => b,
            Err(_) => return json_error(StatusCode::PAYLOAD_TOO_LARGE, "request body too large"),
        },
        (None, None) => Bytes::new(),
    };
    let path = path_and_query(&format!("/{rest}"), parts.uri.query());
    let fwd = forward_request_headers(&parts.headers);
    let label = model.map(|m| format!("{provider}/{m}"));
    // The pool counts the request with the account that serves it.
    let meters = [Meter::Total, Meter::Provider(provider)];
    if let Some(client) = principal.client_id()
        && let Err(e) = state.limiter.check(client, &principal.policy, &meters, crate::db::now())
    {
        return limited(&principal, &e, rest.starts_with("v1/messages"));
    }
    let mut charge = Charge::new(&meters);
    let capture = match capture_for(&state, &principal, &format!("/{rest}"), Some(&bytes)).await {
        Ok(c) => c,
        Err(msg) => return json_error(StatusCode::SERVICE_UNAVAILABLE, msg),
    };
    state
        .subs
        .execute(
            SubProvider::OpencodeGo,
            parts.method,
            &path,
            fwd,
            bytes,
            Some(&principal),
            label.as_deref(),
            &mut charge,
            None,
            capture.as_ref(),
        )
        .await
}

#[cfg(test)]
pub(crate) mod tests;
