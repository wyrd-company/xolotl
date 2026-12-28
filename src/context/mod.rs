//! Session identity, context accounting and the context lock: which
//! conversation an LLM request belongs to, how full that conversation is, and
//! which account and model it stays on once its prompt cache is worth keeping.
// ---
// relationships:
//   implements: ../../docs/design/sessions.md
// ---
pub mod models;
mod store;
pub mod tools;

pub use store::{SessionRow, ToolUsageRow, Turn};

use std::sync::Arc;

use axum::http::HeaderMap;
use opentelemetry::KeyValue;
use parking_lot::Mutex;
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::config::Config;
use crate::db::Db;
use crate::holds::{Holds, InFlight, Refusal};
use crate::subscription::{claude, codex, grok, opencode_go};
use crate::telemetry::metrics;

/// Why a lock was released.
pub mod reason {
    /// The locked account is cooling down.
    pub const COOLDOWN: &str = "cooldown";
    /// The locked account was removed, disabled, needs a new login, or its credential is unavailable.
    pub const ACCOUNT_LOST: &str = "account_lost";
    /// The key's policy no longer allows the locked account.
    pub const POLICY: &str = "policy";
    /// The locked account or provider is at a limit of the key's policy.
    pub const LIMIT: &str = "limit";
    /// `subscription.max_attempts` consecutive failed requests on the lock.
    pub const UPSTREAM_ERRORS: &str = "upstream_errors";
    /// The key's policy or the catalog no longer offers the locked target for the requested name.
    pub const TARGET_UNAVAILABLE: &str = "target_unavailable";
}

/// A conversation's identity. `key` is a digest, so neither the value a client
/// sent nor its prompt is stored.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionId {
    pub key: String,
    /// What the key came from: `claude-code`, `codex`, `grok`, `opencode`,
    /// `prompt-cache-key` or `content`.
    pub source: &'static str,
}

impl SessionId {
    /// The session of an identifier a client sent, from `source`.
    pub(crate) fn sent(source: &'static str, value: &str) -> Self {
        Self::new(source, &[source.as_bytes(), value.as_bytes()])
    }

    fn new(source: &'static str, parts: &[&[u8]]) -> Self {
        let mut hash = Sha256::new();
        for part in parts {
            hash.update((part.len() as u64).to_be_bytes());
            hash.update(part);
        }
        Self { key: hex::encode(&hash.finalize()[..16]), source }
    }
}

/// What the OpenCode client sends its session in, to a provider configured
/// in it (OpenCode 1.19.6, measured). `x-opencode-session` is what OpenCode Go
/// reads.
const OPENCODE_CLIENT_HEADER: &str = "x-opencode-session-id";

/// The identity of an LLM request: what the client says, else a digest of the
/// system prompt and first user turn. `None` for a body with neither.
pub fn resolve(headers: &HeaderMap, body: &Value) -> Option<SessionId> {
    let sent = |source, value: String| Some(SessionId::sent(source, &value));
    if let Some(value) = claude::session_key(headers, body).filter(|v| !v.is_empty()) {
        return sent("claude-code", value);
    }
    let header =
        |names: &[&str]| names.iter().find_map(|h| headers.get(*h)?.to_str().ok().filter(|v| !v.trim().is_empty()).map(str::to_string));
    for (source, names) in [
        ("codex", codex::SESSION_HEADERS),
        ("grok", grok::SESSION_HEADERS),
        ("opencode", &[opencode_go::SESSION_HEADER, OPENCODE_CLIENT_HEADER]),
    ] {
        if let Some(value) = header(names) {
            return sent(source, value);
        }
    }
    if let Some(value) = body.get("prompt_cache_key").and_then(Value::as_str).filter(|v| !v.is_empty()) {
        return sent("prompt-cache-key", value.to_string());
    }
    let turns = body.get("messages").or_else(|| body.get("input"));
    let items = || turns.and_then(Value::as_array).into_iter().flatten();
    let role_is = |item: &&Value, roles: &[&str]| item.get("role").and_then(Value::as_str).is_some_and(|r| roles.contains(&r));
    let system = body.get("system").or_else(|| body.get("instructions")).or_else(|| items().find(|i| role_is(i, &["system", "developer"])));
    let first_user = turns.filter(|t| t.is_string()).or_else(|| items().find(|i| role_is(i, &["user"])));
    if system.is_none() && first_user.is_none() {
        return None;
    }
    let bytes = |v: Option<&Value>| v.map(|v| v.to_string().into_bytes()).unwrap_or_default();
    Some(SessionId::new("content", &[&bytes(system), &bytes(first_user)]))
}

/// Whether the request is one of its conversation's own, which a hold can
/// refuse. A subagent's is not: Claude Code names the subagent in a header, and
/// a Codex subagent has a thread of its own in its parent's session. Other
/// clients don't tell, so their conversations can't be held.
fn holdable(headers: &HeaderMap, source: &str) -> bool {
    match source {
        "claude-code" => !headers.contains_key(claude::AGENT_HEADER),
        "codex" => {
            let session = codex::SESSION_HEADERS.iter().find_map(|h| headers.get(*h).filter(|v| !v.is_empty()));
            headers.get(codex::THREAD_HEADER).is_none_or(|thread| session == Some(thread))
        }
        _ => false,
    }
}

/// The account and target a session is pinned to. A gateway target has no account.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Lock {
    /// Which formation of the session's lock this is. It changes each time a lock forms.
    pub generation: i64,
    /// The model name the client asked for. Another name is not pinned to the target.
    pub name: String,
    pub provider: String,
    pub model: String,
    pub account: Option<String>,
}

/// How a request relates to its session's locked account.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccountPin {
    pub account: String,
    /// The request is for the locked name and target, so losing the account
    /// breaks the lock. Otherwise the account is only preferred.
    pub held: bool,
}

/// The session state of one LLM request.
pub struct RequestSession {
    db: Db,
    client: String,
    id: SessionId,
    requested: String,
    estimate: i64,
    lock_tokens: u64,
    max_failures: i64,
    lock: Mutex<Option<Lock>>,
    /// Set once a request of the conversation's own is let through ([`Self::admit`]).
    in_flight: Option<Arc<InFlight>>,
}

impl RequestSession {
    /// Identify the request's session and read its lock. A database failure
    /// costs the lock, not the request.
    pub async fn begin(db: &Db, cfg: &Config, client: &str, headers: &HeaderMap, body: &Value, requested: &str) -> Option<Self> {
        let id = resolve(headers, body)?;
        let lock_tokens = cfg.sessions.lock_tokens;
        let lock = if lock_tokens == 0 {
            None
        } else {
            db.session_lock(client, &id.key).await.unwrap_or_else(|e| {
                tracing::warn!(error = %e, "failed to read the session lock");
                None
            })
        };
        Some(Self {
            db: db.clone(),
            client: client.to_string(),
            id,
            requested: requested.to_string(),
            estimate: crate::metadata::estimate_tokens(body) as i64,
            lock_tokens,
            max_failures: cfg.subscription.max_attempts as i64,
            lock: Mutex::new(lock),
            in_flight: None,
        })
    }

    /// Refuse the request while its conversation is on hold, or count it as in
    /// flight there. A request that is not [`holdable`] goes on and doesn't count.
    pub fn admit(&mut self, holds: &Arc<Holds>, headers: &HeaderMap) -> Result<(), Refusal> {
        if holdable(headers, self.id.source) {
            self.in_flight = Some(Arc::new(holds.admit(&self.client, &self.id.key)?));
        }
        Ok(())
    }

    /// The client key that sent the request.
    pub fn client(&self) -> &str {
        &self.client
    }

    /// The lock as the request sees it now.
    pub fn lock(&self) -> Option<Lock> {
        self.lock.lock().clone()
    }

    /// Whether the session holds a lock on the name this request asked for.
    pub fn locks_requested_name(&self) -> bool {
        self.lock.lock().as_ref().is_some_and(|l| l.name == self.requested)
    }

    /// Whether this request is pinned to the target by the session's lock.
    pub fn holds(&self, provider: &str, model: &str) -> bool {
        self.lock.lock().as_ref().is_some_and(|l| l.name == self.requested && l.provider == provider && l.model == model)
    }

    /// The account a request to this target stays on, if the session has one
    /// on its provider.
    pub fn account_pin(&self, provider: &str, model: &str) -> Option<AccountPin> {
        let lock = self.lock.lock();
        let lock = lock.as_ref().filter(|l| l.provider == provider)?;
        let account = lock.account.clone()?;
        let held = lock.name == self.requested && lock.model == model;
        // The locked name on another target isn't pinned; another name prefers the account.
        (held || lock.name != self.requested).then_some(AccountPin { account, held })
    }

    /// Release the lock for `reason` and record it.
    pub async fn break_lock(&self, reason: &'static str) {
        let Some(lock) = self.lock.lock().take() else { return };
        let released = self.db.break_lock(&self.client, &self.id.key, &lock, reason).await;
        match released {
            Ok(true) => {
                metrics().session_locks.add(
                    1,
                    &[KeyValue::new("event", "broken"), KeyValue::new("reason", reason), KeyValue::new("provider", lock.provider.clone())],
                );
                tracing::warn!(client = %self.client, session = %self.id.key, provider = %lock.provider, model = %lock.model, account = lock.account.as_deref().unwrap_or(""), reason, "context lock broken");
            }
            Ok(false) => {}
            Err(e) => tracing::warn!(error = %e, reason, "failed to record a broken context lock"),
        }
    }

    /// Count a failed request on the lock. At `subscription.max_attempts` in a
    /// row the lock breaks, and this returns false: the request may move on.
    pub async fn upstream_failure(&self) -> bool {
        let Some(lock) = self.lock() else { return false };
        match self.db.count_lock_failure(&self.client, &self.id.key, &lock).await {
            Ok(failures) if failures >= self.max_failures => {
                self.break_lock(reason::UPSTREAM_ERRORS).await;
                false
            }
            Ok(_) => true,
            Err(e) => {
                tracing::warn!(error = %e, "failed to count a context lock failure");
                true
            }
        }
    }

    /// What the request's accounting needs when its response finishes.
    pub fn track(&self, model: &str, window: Option<u64>) -> SessionTrack {
        SessionTrack {
            client: self.client.clone(),
            id: self.id.clone(),
            requested: self.requested.clone(),
            model: model.to_string(),
            window: window.map(|w| w as i64),
            estimate: self.estimate,
            lock_tokens: self.lock_tokens as i64,
            in_flight: self.in_flight.clone(),
            side: self.lock.lock().as_ref().is_some_and(|l| l.name != self.requested),
        }
    }
}

/// The session side of a request's accounting.
#[derive(Debug, Clone)]
pub struct SessionTrack {
    client: String,
    id: SessionId,
    requested: String,
    model: String,
    window: Option<i64>,
    estimate: i64,
    lock_tokens: i64,
    in_flight: Option<Arc<InFlight>>,
    side: bool,
}

impl SessionTrack {
    pub fn key(&self) -> &str {
        &self.id.key
    }

    /// What the key came from ([`SessionId::source`]).
    pub fn source(&self) -> &'static str {
        self.id.source
    }

    pub fn window(&self) -> Option<i64> {
        self.window
    }

    /// The request is over. For one of the conversation's own that was let
    /// through, returns when, in Unix milliseconds.
    pub fn end(&self) -> Option<i64> {
        self.in_flight.as_ref().map(|r| r.end())
    }

    /// The prompt's size: what the upstream reported, else the estimate.
    pub fn tokens(&self, reported: Option<i64>) -> i64 {
        reported.unwrap_or(self.estimate)
    }

    /// Record a successful request. It can form the session's lock on what served it.
    pub async fn record(self, db: &Db, provider: &str, account: Option<&str>, input: Option<i64>, cached: Option<i64>) {
        let turn = Turn {
            client_id: self.client.clone(),
            session_key: self.id.key.clone(),
            source: self.id.source.to_string(),
            tokens: self.tokens(input),
            reported: input.is_some(),
            side: self.side,
            prompt_tokens: input.unwrap_or(0),
            cached_tokens: cached.unwrap_or(0),
            window: self.window,
            provider: provider.to_string(),
            model: self.model.clone(),
            account: account.map(str::to_string),
        };
        let lock = Lock {
            generation: 0,
            name: self.requested,
            provider: provider.to_string(),
            model: self.model,
            account: account.map(str::to_string),
        };
        match db.finish_turn(&turn, &lock, self.lock_tokens).await {
            Ok(true) => {
                metrics().session_locks.add(1, &[KeyValue::new("event", "formed"), KeyValue::new("provider", lock.provider.clone())])
            }
            Ok(false) => {}
            Err(e) => tracing::warn!(error = %e, "failed to record the session"),
        }
    }
}

#[cfg(test)]
mod tests;
