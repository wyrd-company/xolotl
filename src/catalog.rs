//! Model catalog: which models each provider serves, discovered from the
//! providers and merged with static entries from the config, plus which wire
//! formats (Anthropic Messages, OpenAI Responses, OpenAI Chat) a model speaks,
//! which the model lists report as endpoints.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::Instant;

use parking_lot::RwLock;
use serde::{Deserialize, Serialize};

use crate::config::{CatalogConfig, ProviderKind};
use crate::gateway::Gateway;
use crate::policy::Catalog;
use crate::subscription::{SubProvider, Subscriptions};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, PartialOrd, Ord)]
#[serde(rename_all = "lowercase")]
pub enum Wire {
    /// Anthropic `/v1/messages`.
    Messages,
    /// OpenAI `/v1/responses`.
    Responses,
    /// OpenAI `/v1/chat/completions`.
    Chat,
}

impl Wire {
    /// The wire format of an LLM endpoint; `None` for other endpoints
    /// (embeddings, OCR, ...), which are not format-checked.
    pub fn for_path(path: &str) -> Option<Wire> {
        match path {
            "/v1/messages" | "/v1/messages/count_tokens" => Some(Wire::Messages),
            "/v1/responses" | "/v1/responses/compact" => Some(Wire::Responses),
            "/v1/chat/completions" => Some(Wire::Chat),
            _ => None,
        }
    }

    pub fn path(self) -> &'static str {
        match self {
            Wire::Messages => "/v1/messages",
            Wire::Responses => "/v1/responses",
            Wire::Chat => "/v1/chat/completions",
        }
    }

    pub const ALL: [Wire; 3] = [Wire::Messages, Wire::Responses, Wire::Chat];
}

/// OpenCode Go serves each model over one format (from its documentation);
/// anything not listed uses chat completions.
const OPENCODE_GO_MESSAGES: &[&str] = &["claude-haiku-5-5", "minimax-m3", "minimax-m2.7", "qwen3.8-max", "qwen3.8-flash", "qwen3.7-plus"];
const OPENCODE_GO_RESPONSES: &[&str] =
    &["grok-4.7", "grok-4.6", "gpt-6-luna", "gpt-5.6-luna", "muse-spark-1.3-contributor", "muse-spark-1.2-contributor"];

/// A model as its provider lists it.
#[derive(Debug, Clone, PartialEq)]
pub struct Listed {
    pub id: String,
    /// The efforts the provider says it takes, lowest first. Empty when the
    /// provider doesn't say.
    pub efforts: Vec<String>,
}

/// The efforts in Anthropic's `capabilities.effort`, lowest first.
const ANTHROPIC_EFFORTS: [&str; 5] = ["low", "medium", "high", "xhigh", "max"];

/// The models of a `GET /v1/models` answer: `{"data": [{"id", …}]}`.
pub fn listed(body: &serde_json::Value) -> Vec<Listed> {
    let models = body.get("data").and_then(serde_json::Value::as_array).into_iter().flatten();
    models
        .filter_map(|m| {
            let effort = &m["capabilities"]["effort"];
            let efforts = ANTHROPIC_EFFORTS.iter().filter(|e| effort[**e]["supported"] == true).map(|e| e.to_string()).collect();
            Some(Listed { id: m.get("id")?.as_str()?.to_string(), efforts })
        })
        .collect()
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct DiscoveryStatus {
    pub refreshed_at: Option<i64>,
    pub models: usize,
    pub error: Option<String>,
}

/// Registry refresh feedback, even when discovery has no model rows.
#[derive(Debug, Clone, Serialize)]
pub struct PricingStatus {
    pub enabled: bool,
    pub attempted_at: Option<i64>,
    pub fetched_at: Option<i64>,
    pub age_secs: Option<i64>,
    pub error: Option<String>,
}

#[derive(Default)]
struct Snapshot {
    models: Catalog,
    refreshed: Option<Instant>,
    discovery: BTreeMap<String, DiscoveryStatus>,
}

pub struct ModelCatalog {
    refresh_lock: tokio::sync::Mutex<()>,
    cfg: CatalogConfig,
    /// Gateway provider name -> kind.
    gateway_kinds: RwLock<BTreeMap<String, ProviderKind>>,
    snapshot: RwLock<Arc<Snapshot>>,
    metadata: RwLock<crate::metadata::Registry>,
    pricing_attempted_at: RwLock<Option<i64>>,
    codex_entries: RwLock<BTreeMap<String, serde_json::Value>>,
    /// Provider -> model -> the efforts the provider reports.
    efforts: RwLock<BTreeMap<String, BTreeMap<String, Vec<String>>>>,
    db: Option<crate::db::Db>,
}

impl ModelCatalog {
    pub fn new(cfg: CatalogConfig, gateway_kinds: BTreeMap<String, ProviderKind>) -> Self {
        let me = Self {
            refresh_lock: tokio::sync::Mutex::new(()),
            cfg,
            gateway_kinds: RwLock::new(gateway_kinds),
            metadata: Default::default(),
            pricing_attempted_at: Default::default(),
            codex_entries: Default::default(),
            efforts: Default::default(),
            db: None,
            snapshot: RwLock::new(Arc::new(Snapshot::default())),
        };
        // Start with the static entries so routing works before discovery.
        let models = me.with_static(Catalog::new());
        *me.snapshot.write() = Arc::new(Snapshot { models, ..Default::default() });
        me
    }

    pub async fn with_db(mut self, db: crate::db::Db) -> Self {
        if let Ok(Some(body)) = db.metadata_cache().await
            && let Ok(cached) = serde_json::from_str::<crate::metadata::Registry>(&body)
            && cached.entries.values().all(|m| m.validate().is_ok())
        {
            *self.metadata.write() = cached;
        }
        self.db = Some(db);
        self
    }

    pub fn metadata(&self, provider: &str, model: &str) -> crate::metadata::Resolved {
        self.metadata.read().lookup(provider, model, self.cfg.metadata.get(&format!("{provider}/{model}")))
    }

    pub(crate) fn forward_proxy_metadata(&self, host: &str, model: &str) -> crate::metadata::Resolved {
        let gemini = model.starts_with("gemini-");
        let claude = model.starts_with("claude-");
        let family = if gemini { "gemini" } else { host };
        let registry = self.metadata.read();
        let lookup = |name: &str| registry.lookup_in_family(host, family, name, self.cfg.metadata.get(&format!("{host}/{name}")));
        let exact = lookup(model);
        if exact.source.is_none()
            && let Some((base, effort)) = model.rsplit_once('-')
            && match effort {
                "low" | "medium" | "high" => gemini || claude,
                "xhigh" => gemini,
                "max" => claude,
                _ => false,
            }
        {
            let base = if gemini { base.strip_suffix("-tiered").unwrap_or(base) } else { base };
            return lookup(base);
        }
        exact
    }

    pub fn pricing_status(&self) -> PricingStatus {
        let registry = self.metadata.read();
        PricingStatus {
            enabled: !self.cfg.metadata_url.is_empty(),
            attempted_at: *self.pricing_attempted_at.read(),
            fetched_at: registry.fetched_at,
            age_secs: registry.fetched_at.map(|at| (crate::db::now() - at).max(0)),
            error: registry.error.clone(),
        }
    }

    /// The efforts of a model: a configured override, else what its provider
    /// reports. Empty when neither says.
    pub fn efforts(&self, provider: &str, model: &str) -> Vec<String> {
        let configured = self.cfg.metadata.get(&format!("{provider}/{model}")).and_then(|o| o.reasoning_levels.clone());
        let reported = || self.efforts.read().get(provider).and_then(|models| models.get(model)).cloned();
        configured.filter(|levels| !levels.is_empty()).or_else(reported).unwrap_or_default()
    }

    /// The Codex client version that model lists are asked with.
    pub fn codex_client_version(&self) -> &str {
        &self.cfg.codex_client_version
    }

    /// The model's context window: a configured override, what Codex reports, else its metadata.
    pub fn context_window(&self, provider: &str, model: &str) -> Option<u64> {
        let configured = self.cfg.metadata.get(&format!("{provider}/{model}")).and_then(|o| o.values.max_input_tokens);
        let native =
            if provider == "codex" { self.codex_entries.read().get(model).and_then(|m| m["context_window"].as_u64()) } else { None };
        configured.or(native).or(self.metadata(provider, model).values.max_input_tokens)
    }

    pub async fn refresh_metadata(&self, http: &reqwest::Client) {
        let _guard = self.refresh_lock.lock().await;
        self.refresh_metadata_unlocked(http).await;
    }

    async fn refresh_metadata_unlocked(&self, http: &reqwest::Client) {
        if self.cfg.metadata_url.is_empty() {
            return;
        }
        let fetched: anyhow::Result<bytes::Bytes> = async {
            let resp = http.get(&self.cfg.metadata_url).send().await?.error_for_status()?;
            Ok(resp.bytes().await?)
        }
        .await;
        let (result, outcome) = match fetched {
            Ok(body) => {
                let registry = serde_json::from_slice(&body)
                    .map_err(anyhow::Error::from)
                    .and_then(|value| crate::metadata::Registry::parse(value, crate::db::now()));
                let outcome = if registry.is_ok() { "success" } else { "validation_error" };
                (registry, outcome)
            }
            Err(e) => (Err(e), "fetch_error"),
        };
        match result {
            Ok(registry) => {
                if let Some(db) = &self.db
                    && let Err(e) = db.save_metadata_cache(&serde_json::to_string(&registry).expect("valid registry")).await
                {
                    tracing::warn!(error = %e, "metadata cache persistence failed");
                }
                *self.metadata.write() = registry;
            }
            Err(e) => self.metadata.write().error = Some(format!("{e:#}")),
        }
        *self.pricing_attempted_at.write() = Some(crate::db::now());
        crate::telemetry::metrics().pricing_refreshes.add(1, &[opentelemetry::KeyValue::new("result", outcome)]);
    }

    /// Every provider name: subscription pools and gateway providers.
    pub fn known_providers(&self) -> BTreeSet<String> {
        SubProvider::ALL.iter().map(|p| p.as_str().to_string()).chain(self.gateway_kinds.read().keys().cloned()).collect()
    }

    /// Follow the gateway's providers as provider accounts come and go. A
    /// removed provider's models leave the catalog; a new one is listed with
    /// its static models until discovery runs.
    pub fn set_gateway_kinds(&self, kinds: BTreeMap<String, ProviderKind>) {
        let removed: Vec<String> = {
            let mut current = self.gateway_kinds.write();
            if *current == kinds {
                return;
            }
            let removed = current.keys().filter(|k| !kinds.contains_key(*k)).cloned().collect();
            *current = kinds;
            removed
        };
        let mut snapshot = self.snapshot.write();
        let mut models = snapshot.models.clone();
        let mut discovery = snapshot.discovery.clone();
        for name in &removed {
            models.remove(name);
            discovery.remove(name);
        }
        let models = self.with_static(models);
        *snapshot = Arc::new(Snapshot { models, refreshed: snapshot.refreshed, discovery });
    }

    pub fn models(&self) -> Catalog {
        self.snapshot.read().models.clone()
    }

    pub fn last_refresh(&self) -> Option<Instant> {
        self.snapshot.read().refreshed
    }

    fn with_static(&self, mut c: Catalog) -> Catalog {
        for p in self.known_providers() {
            c.entry(p).or_default();
        }
        for (p, models) in &self.cfg.static_models {
            c.entry(p.clone()).or_default().extend(models.iter().cloned());
        }
        c
    }

    /// Discovery results include failed attempts even when cached or static models remain.
    pub fn discovery_status(&self) -> BTreeMap<String, DiscoveryStatus> {
        let snapshot = self.snapshot.read();
        snapshot
            .models
            .iter()
            .map(|(provider, models)| {
                let mut status = snapshot.discovery.get(provider).cloned().unwrap_or_default();
                status.models = models.len();
                (provider.clone(), status)
            })
            .collect()
    }

    /// Re-discover all providers. Providers that fail keep their previous list.
    pub async fn refresh(&self, subs: &Subscriptions, gateway: &Gateway) {
        self.refresh_providers(subs, gateway, &self.known_providers()).await;
    }

    /// Serialize refreshes so a scoped refresh cannot overwrite another provider's result.
    pub async fn refresh_providers(&self, subs: &Subscriptions, gateway: &Gateway, providers: &BTreeSet<String>) {
        let _guard = self.refresh_lock.lock().await;
        self.refresh_metadata_unlocked(subs.http()).await;
        let mut fresh = self.models();
        let mut discovery = self.snapshot.read().discovery.clone();
        for name in providers {
            let result = match name.parse::<SubProvider>() {
                Ok(SubProvider::Codex) => match subs.fetch_codex_catalog(&self.cfg.codex_client_version).await {
                    Ok(body) => {
                        let models = crate::subscription::codex::parse_models(&body);
                        let entries = body["models"]
                            .as_array()
                            .into_iter()
                            .flatten()
                            .filter_map(|m| Some((m["slug"].as_str()?.to_string(), m.clone())))
                            .collect();
                        *self.codex_entries.write() = entries;
                        Ok(models)
                    }
                    Err(e) => Err(e),
                },
                Ok(provider) => subs.fetch_models(provider, &self.cfg.codex_client_version).await,
                Err(_) => gateway.fetch_models(name).await,
            };
            let error = match result {
                Ok(models) => {
                    let efforts = models.iter().filter(|m| !m.efforts.is_empty()).map(|m| (m.id.clone(), m.efforts.clone())).collect();
                    self.efforts.write().insert(name.clone(), efforts);
                    fresh.insert(name.clone(), models.into_iter().map(|m| m.id).collect());
                    None
                }
                Err(e) => {
                    tracing::debug!(provider = %name, error = %e, "model discovery failed");
                    Some(format!("{e:#}"))
                }
            };
            discovery.insert(name.clone(), DiscoveryStatus { refreshed_at: Some(crate::db::now()), error, models: 0 });
        }
        // A provider account removed during the refresh stays removed:
        // `set_gateway_kinds` changes the providers before it takes the
        // snapshot lock, so reading them under that lock sees the removal.
        let mut snapshot = self.snapshot.write();
        let known = self.known_providers();
        fresh.retain(|p, _| known.contains(p) || self.cfg.static_models.contains_key(p));
        discovery.retain(|p, _| known.contains(p));
        let models = self.with_static(fresh);
        let total: usize = models.values().map(BTreeSet::len).sum();
        *snapshot = Arc::new(Snapshot { models, discovery, refreshed: Some(Instant::now()) });
        drop(snapshot);
        tracing::info!(models = total, "model catalog refreshed");
    }

    /// A model of the Codex pool in Codex's own shape, under the name the
    /// policy gives it. Native Codex fields are retained.
    pub fn codex_entry(&self, name: &str, model: &str) -> serde_json::Value {
        use serde_json::json;
        let provider = SubProvider::Codex.as_str();
        let metadata = self.metadata(provider, model);
        let override_ = self.cfg.metadata.get(&format!("{provider}/{model}"));
        let mut entry = json!({
            "shell_type": "disabled", "visibility": "list", "supported_in_api": true, "priority": 0,
            "supported_reasoning_levels": [], "support_verbosity": false, "default_verbosity": null,
            "availability_nux": null, "upgrade": null, "apply_patch_tool_type": null,
            "truncation_policy": {"mode": "bytes", "limit": 10000}, "experimental_supported_tools": [],
            "input_modalities": ["text"], "supports_reasoning_summaries": false,
            "supports_reasoning_summary_parameter": false, "parallel_tool_calls": false,
            "base_instructions": "You are a coding assistant.", "effective_context_window_percent": 95
        });
        if let Some(native) = self.codex_entries.read().get(model).and_then(serde_json::Value::as_object) {
            entry.as_object_mut().unwrap().extend(native.clone());
        }
        entry["slug"] = json!(name);
        if entry.get("display_name").is_none() || name != model {
            entry["display_name"] = json!(name);
        }
        if entry.get("description").is_none() || entry["description"].is_null() {
            entry["description"] = json!(metadata.description(provider));
        }
        let configured = override_.and_then(|o| o.values.max_input_tokens).is_some();
        // Codex's own maximum and auto-compaction fields can describe a distinct supported window.
        if configured || entry["context_window"].as_u64().is_none() {
            if let Some(window) = self.context_window(provider, model) {
                entry["context_window"] = json!(window);
                entry["max_context_window"] = json!(window);
            } else {
                for key in ["context_window", "max_context_window", "auto_compact_token_limit"] {
                    entry.as_object_mut().unwrap().remove(key);
                }
            }
        }
        if let Some(max) = metadata.values.max_output_tokens {
            entry["max_output_tokens"] = json!(max);
        }
        if let Some(o) = override_ {
            if let Some(images) = o.images {
                entry["input_modalities"] = if images { json!(["text", "image"]) } else { json!(["text"]) };
            }
            if let Some(tools) = o.tools {
                entry["shell_type"] = json!(if tools { "unified_exec" } else { "disabled" });
            }
            if let Some(levels) = &o.reasoning_levels {
                entry["supported_reasoning_levels"] =
                    json!(levels.iter().map(|l| json!({"effort": l, "description": l})).collect::<Vec<_>>());
                entry["default_reasoning_level"] = levels.first().map(|l| json!(l)).unwrap_or(serde_json::Value::Null);
            }
        }
        entry
    }

    /// The wire formats `provider/model` speaks.
    pub fn wires(&self, provider: &str, model: &str) -> Vec<Wire> {
        // Claude subscription accounts speak only Messages; overrides don't apply.
        if provider == SubProvider::Claude.as_str() {
            return vec![Wire::Messages];
        }
        if let Some(w) = self.cfg.wires.get(&format!("{provider}/{model}")).or_else(|| self.cfg.wires.get(provider)) {
            return w.clone();
        }
        match provider {
            "codex" | "grok" => vec![Wire::Responses],
            "opencode-go" => {
                if OPENCODE_GO_MESSAGES.contains(&model) {
                    vec![Wire::Messages]
                } else if OPENCODE_GO_RESPONSES.contains(&model) {
                    vec![Wire::Responses]
                } else {
                    vec![Wire::Chat]
                }
            }
            other => match self.gateway_kinds.read().get(other) {
                Some(ProviderKind::Vercel) => vec![Wire::Chat, Wire::Responses, Wire::Messages],
                Some(ProviderKind::Anthropic) => vec![Wire::Messages],
                Some(ProviderKind::Openai) => vec![Wire::Responses, Wire::Chat],
                _ => vec![Wire::Chat],
            },
        }
    }

    /// The LLM endpoints that serve `provider/model`.
    pub fn endpoints(&self, provider: &str, model: &str) -> Vec<&'static str> {
        let wires = self.wires(provider, model);
        Wire::ALL.into_iter().filter(|w| wires.contains(w)).map(Wire::path).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use wiremock::{Mock, MockServer, ResponseTemplate, matchers::method};

    async fn pricing_catalog(server: &MockServer) -> ModelCatalog {
        let mut cfg = CatalogConfig { metadata_url: server.uri(), ..Default::default() };
        cfg.static_models.insert("codex".into(), vec!["configured".into()]);
        ModelCatalog::new(cfg, BTreeMap::new()).with_db(crate::db::Db::in_memory().await.unwrap()).await
    }

    #[test]
    fn forward_proxy_prices_exact_models_before_known_effort_aliases() {
        let host = "daily-cloudcode-pa.googleapis.com";
        let mut cfg = CatalogConfig::default();
        cfg.metadata.insert(
            format!("{host}/gemini-4-neon-xhigh"),
            crate::metadata::Override {
                values: crate::metadata::Metadata { input_cost_per_token: Some(0.03), ..Default::default() },
                ..Default::default()
            },
        );
        let catalog = ModelCatalog::new(cfg, BTreeMap::new());
        *catalog.metadata.write() = crate::metadata::Registry::parse(
            json!({
                "gemini/gemini-4-neon": {"input_cost_per_token": 0.01},
                "gemini/gemini-4-neon-medium": {"input_cost_per_token": 0.02},
                "claude-example": {"input_cost_per_token": 0.04},
                "claude-example-medium": {"input_cost_per_token": 0.05},
                "other-example": {"input_cost_per_token": 0.06}
            }),
            1,
        )
        .unwrap();

        for (model, expected) in [
            ("gemini-4-neon", Some(0.01)),
            ("gemini-4-neon-low", Some(0.01)),
            ("gemini-4-neon-high", Some(0.01)),
            ("gemini-4-neon-tiered-high", Some(0.01)),
            ("gemini-4-neon-medium", Some(0.02)),
            ("gemini-4-neon-xhigh", Some(0.03)),
            ("gemini-4-neon-preview", None),
            ("gemini-unknown-high", None),
            ("gemini-4-neon-max", None),
            ("claude-example-high", Some(0.04)),
            ("claude-example-max", Some(0.04)),
            ("claude-example-medium", Some(0.05)),
            ("claude-example-xhigh", None),
            ("other-example-high", None),
        ] {
            assert_eq!(catalog.forward_proxy_metadata(host, model).values.input_cost_per_token, expected, "{model}");
        }
        assert!(catalog.metadata(host, "gemini-4-neon-high").source.is_none(), "provider paths use exact model names");
        assert!(catalog.metadata(host, "claude-example-high").source.is_none(), "provider paths use exact model names");
    }

    #[tokio::test]
    async fn pricing_status_uses_last_good_cache_time_without_an_attempt() {
        let db = crate::db::Db::in_memory().await.unwrap();
        let fetched_at = crate::db::now() - 7200;
        let registry = crate::metadata::Registry::parse(json!({"sample":{"input_cost_per_token":0.000002}}), fetched_at).unwrap();
        db.save_metadata_cache(&serde_json::to_string(&registry).unwrap()).await.unwrap();
        let catalog = ModelCatalog::new(CatalogConfig::default(), BTreeMap::new()).with_db(db).await;
        let status = catalog.pricing_status();
        assert!(status.enabled);
        assert!(status.attempted_at.is_none());
        assert_eq!(status.fetched_at, Some(fetched_at));
        assert!((7200..=7201).contains(&status.age_secs.unwrap()));
        assert!(status.error.is_none());
    }

    #[tokio::test]
    async fn mixed_registry_refresh_prices_configured_models() {
        let server = MockServer::start().await;
        let catalog = pricing_catalog(&server).await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "openai/configured": {"input_cost_per_token":0.000002,"output_cost_per_token":0.000008},
                "valid": {"litellm_provider":"sample","input_cost_per_token":0.0},
                "invalid-rates": {"litellm_provider":"sample","input_cost_per_token":-1,"output_cost_per_token":"free",
                                  "cache_read_input_token_cost":-1,"cache_creation_input_token_cost":"bad","max_input_tokens":128000},
                "not-an-entry": []
            })))
            .mount(&server)
            .await;
        catalog.refresh_metadata(&reqwest::Client::new()).await;
        assert!(catalog.models()["codex"].contains("configured"));
        let resolved = catalog.metadata("codex", "configured");
        assert_eq!(resolved.values.input_cost_per_token, Some(0.000002));
        assert_eq!(resolved.values.output_cost_per_token, Some(0.000008));
        assert_eq!(resolved.source.as_deref(), Some("LiteLLM:openai/configured"));
        assert!(resolved.fetched_at.is_some());
        assert!(resolved.error.is_none());
        let invalid = catalog.metadata("sample", "invalid-rates");
        assert_eq!(invalid.values.max_input_tokens, Some(128000));
        assert_eq!(invalid.values.input_cost_per_token, None);
        assert_eq!(invalid.values.output_cost_per_token, None);
        assert_eq!(invalid.values.cache_read_input_token_cost, None);
        assert_eq!(invalid.values.cache_creation_input_token_cost, None);
        let restored = ModelCatalog::new(catalog.cfg.clone(), BTreeMap::new()).with_db(catalog.db.clone().unwrap()).await;
        assert_eq!(restored.metadata("codex", "configured").values.input_cost_per_token, Some(0.000002));
    }

    async fn assert_failed_pricing_refresh_retains_snapshot(failure: ResponseTemplate, expected_error: &str) {
        let server = MockServer::start().await;
        let catalog = pricing_catalog(&server).await;
        let http = reqwest::Client::new();
        let good = ResponseTemplate::new(200).set_body_json(json!({
            "openai/configured":{"litellm_provider":"openai","input_cost_per_token":0.000002,"output_cost_per_token":0.000008}
        }));
        Mock::given(method("GET")).respond_with(good.clone()).mount(&server).await;
        catalog.refresh_metadata(&http).await;
        let before = catalog.metadata("codex", "configured");
        let cached_before = catalog.db.as_ref().unwrap().metadata_cache().await.unwrap();
        assert!(before.fetched_at.is_some());
        assert_eq!(before.values.input_cost_per_token, Some(0.000002));
        server.reset().await;
        Mock::given(method("GET")).respond_with(failure).mount(&server).await;
        catalog.refresh_metadata(&http).await;
        let after = catalog.metadata("codex", "configured");
        assert_eq!(after.values.input_cost_per_token, before.values.input_cost_per_token);
        assert_eq!(after.values.output_cost_per_token, before.values.output_cost_per_token);
        assert_eq!(after.source, before.source);
        assert_eq!(after.fetched_at, before.fetched_at);
        assert!(after.error.as_deref().unwrap().contains(expected_error));
        assert_eq!(catalog.db.as_ref().unwrap().metadata_cache().await.unwrap(), cached_before);
        server.reset().await;
        Mock::given(method("GET")).respond_with(good).mount(&server).await;
        catalog.refresh_metadata(&http).await;
        assert!(catalog.metadata("codex", "configured").error.is_none());
    }

    #[tokio::test]
    async fn failed_pricing_download_retains_last_good_snapshot() {
        assert_failed_pricing_refresh_retains_snapshot(ResponseTemplate::new(503), "503").await;
    }

    #[tokio::test]
    async fn wholly_unusable_pricing_registry_retains_last_good_snapshot() {
        let unusable = json!({"m":{"litellm_provider":"openai","input_cost_per_token":-1,"output_cost_per_token":"free"},
                              "empty":{},"not-an-entry":[],"sample_spec":{"max_input_tokens":100}});
        assert_failed_pricing_refresh_retains_snapshot(ResponseTemplate::new(200).set_body_json(unusable), "no usable model metadata")
            .await;
    }

    #[test]
    fn wire_rules_and_overrides() {
        let mut cfg = CatalogConfig::default();
        cfg.wires.insert("llamacpp".into(), vec![Wire::Chat, Wire::Messages]);
        cfg.static_models.insert("codex".into(), vec!["gpt-6-codex".into()]);
        let kinds =
            BTreeMap::from([("vercel".to_string(), ProviderKind::Vercel), ("llamacpp".to_string(), ProviderKind::OpenaiCompatible)]);
        let c = ModelCatalog::new(cfg, kinds);
        assert_eq!(c.wires("claude", "x"), vec![Wire::Messages]);
        assert_eq!(c.wires("opencode-go", "minimax-m3"), vec![Wire::Messages]);
        assert_eq!(c.wires("opencode-go", "kimi-k3"), vec![Wire::Chat]);
        assert_eq!(c.wires("grok", "grok-build"), vec![Wire::Responses]);
        assert!(c.wires("vercel", "a/b").contains(&Wire::Messages));
        assert_eq!(c.wires("llamacpp", "q"), vec![Wire::Chat, Wire::Messages]);
        let models = c.models();
        assert!(models["codex"].contains("gpt-6-codex"));
        assert!(models.contains_key("vercel") && models.contains_key("opencode-go"));
        assert_eq!(Wire::for_path("/v1/messages/count_tokens"), Some(Wire::Messages));
        assert_eq!(Wire::for_path("/v1/embeddings"), None);
    }

    #[test]
    fn claude_accounts_ignore_wire_overrides() {
        let mut cfg = CatalogConfig::default();
        cfg.wires.insert("claude".into(), vec![Wire::Chat, Wire::Responses]);
        cfg.wires.insert("claude/m".into(), vec![Wire::Chat]);
        let c = ModelCatalog::new(cfg, BTreeMap::new());
        for model in ["m", "other"] {
            assert_eq!(c.endpoints("claude", model), ["/v1/messages"]);
        }
    }

    #[test]
    fn endpoints_are_those_of_the_formats_a_model_speaks() {
        let mut cfg = CatalogConfig::default();
        cfg.wires.insert("both".into(), vec![Wire::Chat, Wire::Messages]);
        let kinds = BTreeMap::from([("vercel".to_string(), ProviderKind::Vercel), ("both".to_string(), ProviderKind::OpenaiCompatible)]);
        let c = ModelCatalog::new(cfg, kinds);
        assert_eq!(c.endpoints("codex", "m"), ["/v1/responses"]);
        assert_eq!(c.endpoints("opencode-go", "minimax-m3"), ["/v1/messages"]);
        assert_eq!(c.endpoints("vercel", "a/b"), ["/v1/messages", "/v1/responses", "/v1/chat/completions"]);
        assert_eq!(c.endpoints("both", "m"), ["/v1/messages", "/v1/chat/completions"]);
    }
}
