//! Client key policies: which providers and models a key may use, how model
//! names served by several providers resolve, and aliases.
//!
//! A plain model name served by more than one allowed provider belongs to a
//! single provider: the per-model `winners` entry if present, otherwise the
//! first provider in `precedence`, otherwise the built-in default order
//! (subscription pools first, then gateway providers alphabetically). The
//! other providers drop that plain name, but the explicit `provider/model`
//! form always works for any model the policy allows, and aliases can expose
//! a losing provider's model under any name. A renamed model is offered under
//! its new name instead of its plain name, and leaves the plain name to the
//! other providers.
//!
//! For a subscription provider, `accounts` names the accounts of its pool
//! that serve the policy's keys. A provider without an entry has none.
//!
//! Whether a model is allowed: the first matching entry of `rules` decides,
//! else the model's `models` switch; a model with neither is allowed unless
//! `deny_other_models` is set.
//!
//! [`from_stored`] reads a stored policy and brings one written before 0.4.0
//! to this format with the same effect.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::keys::{Scope, glob_match};
use crate::limits::Limits;

/// Default precedence before any gateway providers.
pub const DEFAULT_PRECEDENCE: &[&str] = &["claude", "codex", "grok", "opencode-go"];

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(deny_unknown_fields)]
pub struct Policy {
    pub name: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub description: String,
    /// Provider names (`claude`, `codex`, `grok`, `opencode-go`, gateway provider names); `*` allows all.
    #[serde(default)]
    pub providers: Vec<String>,
    /// Subscription provider -> the account ids of its pool keys may use; `*`
    /// allows all, also accounts added later. A provider without an entry
    /// has no accounts.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub accounts: BTreeMap<String, Vec<String>>,
    /// Allow and deny patterns, in order: the first one that matches a
    /// model decides. They win over `models`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub rules: Vec<Rule>,
    /// `provider/model` -> on or off, for a model no rule matches.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub models: BTreeMap<String, bool>,
    /// Deny a model that no rule matches and that has no switch. Without it,
    /// such a model is allowed.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub deny_other_models: bool,
    /// Provider order for model names served by several providers.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub precedence: Vec<String>,
    /// Per-model provider overrides for collisions.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub winners: BTreeMap<String, String>,
    /// Client-visible name -> `provider/model` target(s), tried in order.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub aliases: BTreeMap<String, AliasTargets>,
    /// `provider/model` -> the name keys see instead of its plain name.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub renames: BTreeMap<String, String>,
    /// What keys under this policy may do. Defaults to `proxy`.
    #[serde(default = "default_scopes")]
    pub scopes: Vec<Scope>,
    /// MCP servers (names from `[mcp.servers]`) keys may use through `/mcp`; `*` allows all.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub mcp_servers: Vec<String>,
    /// Globs matched against `tool` or `server/tool`. Empty allows every tool
    /// of the allowed servers.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub allow_tools: Vec<String>,
    /// Globs that remove tools; deny wins over allow.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub deny_tools: Vec<String>,
    /// With the `keys` scope: the policies whose client keys keys of this
    /// policy may manage. No wildcard: each one is named.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub key_policies: Vec<String>,
    /// Rate limits and token budgets of the LLM endpoints.
    #[serde(default, skip_serializing_if = "Limits::is_empty")]
    pub limits: Limits,
}

fn default_scopes() -> Vec<Scope> {
    vec![Scope::Proxy]
}

/// A model rule: a glob matched against `model` or `provider/model`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase", deny_unknown_fields)]
pub enum Rule {
    Allow(String),
    Deny(String),
}

impl Rule {
    pub fn pattern(&self) -> &str {
        match self {
            Rule::Allow(p) | Rule::Deny(p) => p,
        }
    }

    pub fn allows(&self) -> bool {
        matches!(self, Rule::Allow(_))
    }

    fn matches(&self, provider: &str, model: &str) -> bool {
        glob_match(self.pattern(), model) || glob_match(self.pattern(), &format!("{provider}/{model}"))
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(untagged)]
pub enum AliasTargets {
    One(String),
    Many(Vec<String>),
}

impl AliasTargets {
    pub fn list(&self) -> Vec<&str> {
        match self {
            AliasTargets::One(s) => vec![s.as_str()],
            AliasTargets::Many(v) => v.iter().map(String::as_str).collect(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, PartialOrd, Ord)]
pub struct Target {
    pub provider: String,
    pub model: String,
}

impl Target {
    pub fn parse(s: &str) -> Option<Self> {
        let (p, m) = s.split_once('/')?;
        (!p.is_empty() && !m.is_empty()).then(|| Target { provider: p.to_string(), model: m.to_string() })
    }
    pub fn qualified(&self) -> String {
        format!("{}/{}", self.provider, self.model)
    }
}

/// Provider name -> models it currently serves.
pub type Catalog = BTreeMap<String, BTreeSet<String>>;

/// A model name several providers serve.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct SharedName {
    pub model: String,
    /// In precedence order.
    pub providers: Vec<String>,
    pub winner: String,
}

/// A catalog model of an allowed provider, and what the policy does with it.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Candidate {
    pub provider: String,
    pub model: String,
    pub allowed: bool,
    /// The pattern of the rule that decided; `None` when none matched (the
    /// model's switch or `deny_other_models` decided).
    pub rule: Option<String>,
    /// The name keys see this model under: its rename, or its plain name if
    /// it won it. `None` if it is denied, lost its plain name, or its name
    /// was taken (`taken_by`).
    pub name: Option<String>,
    /// What serves the name this model would have had instead.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub taken_by: Option<TakenBy>,
}

/// What took a model's plain name.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum TakenBy {
    /// An alias of the same name.
    Alias,
    /// Another model renamed to it.
    Rename { target: String },
}

/// Why a model can't be used on a provider's own path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refused {
    /// The name belongs to another provider.
    NotHere,
    /// The policy doesn't allow the model.
    Denied,
}

/// The model names a policy exposes for a catalog.
#[derive(Debug, Clone, Default, Serialize)]
pub struct View {
    /// Plain names and aliases -> targets (aliases may have fallbacks).
    pub names: BTreeMap<String, Vec<Target>>,
    /// The models a session keeps ([`Policy::resolve_keeping`]), which its
    /// explicit `provider/model` form reaches too.
    #[serde(skip)]
    kept: Vec<Target>,
}

fn is_pool(provider: &str) -> bool {
    provider.parse::<crate::subscription::SubProvider>().is_ok()
}

/// The subscription provider of an account id: ids are `<provider>-<suffix>`.
pub fn account_provider(id: &str) -> Option<&'static str> {
    crate::subscription::SubProvider::ALL
        .into_iter()
        .map(|p| p.as_str())
        .find(|p| id.strip_prefix(p).is_some_and(|rest| rest.len() > 1 && rest.starts_with('-')))
}

/// A client-visible name: an alias or a rename.
fn valid_model_name(name: &str) -> bool {
    !name.is_empty() && !name.chars().any(char::is_whitespace)
}

fn valid_name(name: &str) -> bool {
    let b = name.as_bytes();
    !b.is_empty()
        && b.len() <= 63
        && b[0].is_ascii_alphanumeric()
        && b.iter().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'-' || *c == b'_')
}

/// Read a stored policy. The flag says whether it was in the format before
/// 0.4.0, and so differs from what is stored. The record is not rewritten: a
/// write here could restore it over a newer one, and only saving the policy
/// through [`crate::keys::KeyManager::put_policy`] stores the current form.
pub fn from_stored(mut stored: Map<String, Value>) -> Result<(Policy, bool)> {
    let upgraded = upgrade_stored(&mut stored)?;
    let mut policy: Policy = serde_json::from_value(Value::Object(stored))?;
    policy.normalize();
    policy.validate_egress()?;
    Ok((policy, upgraded))
}

/// Rewrite a record that has `allow_models` or `deny_models`, the fields that
/// `rules` replaced in 0.4.0, keeping what it meant then:
///
/// - A deny glob won over an allow glob, so denies come first under
///   first-match-wins.
/// - A model no glob matched was denied only when the allow list had entries.
/// - Every account of a pool served every policy that allowed its provider.
///
/// Those fields prove the record predates `accounts`. A record without them
/// proves nothing: no `accounts` is also how a current policy says "no
/// accounts", and granting them here would widen its access.
fn upgrade_stored(stored: &mut Map<String, Value>) -> Result<bool> {
    if !stored.contains_key("allow_models") && !stored.contains_key("deny_models") {
        return Ok(false);
    }
    // No release wrote these next to the old fields, so there is no earlier meaning to keep.
    for field in ["rules", "models", "deny_other_models"] {
        anyhow::ensure!(!stored.contains_key(field), "allow_models and deny_models can't be combined with {field}");
    }
    let mut globs = |field: &str| -> Result<Vec<String>> {
        let Some(value) = stored.remove(field) else { return Ok(Vec::new()) };
        let list: Vec<String> = serde_json::from_value(value).with_context(|| field.to_string())?;
        // As the normalizing of these fields did: a blank glob is no glob.
        Ok(list.iter().map(|g| g.trim()).filter(|g| !g.is_empty()).map(str::to_string).collect())
    };
    let deny = globs("deny_models")?;
    let allow = globs("allow_models")?;
    if !allow.is_empty() {
        stored.insert("deny_other_models".into(), Value::Bool(true));
    }
    let rules: Vec<Rule> = deny.into_iter().map(Rule::Deny).chain(allow.into_iter().map(Rule::Allow)).collect();
    stored.insert("rules".into(), serde_json::to_value(rules)?);
    if !stored.contains_key("accounts") {
        let providers: Vec<String> = stored.get("providers").and_then(|v| serde_json::from_value(v.clone()).ok()).unwrap_or_default();
        let providers: Vec<String> = providers.iter().map(|p| p.trim().to_ascii_lowercase()).collect();
        let every = vec![Value::String("*".into())];
        let accounts: Map<String, Value> = crate::subscription::SubProvider::ALL
            .into_iter()
            .map(|p| p.as_str())
            .filter(|p| providers.iter().any(|allowed| allowed == "*" || allowed == p))
            .map(|p| (p.to_string(), Value::Array(every.clone())))
            .collect();
        stored.insert("accounts".into(), Value::Object(accounts));
    }
    Ok(true)
}

impl Policy {
    /// The implicit policy of the bootstrap admin token.
    pub fn unrestricted() -> Self {
        Policy {
            name: "_admin".into(),
            providers: vec!["*".into()],
            accounts: crate::subscription::SubProvider::ALL.iter().map(|p| (p.as_str().to_string(), vec!["*".into()])).collect(),
            scopes: vec![Scope::Admin],
            mcp_servers: vec!["*".into()],
            ..Default::default()
        }
    }

    pub fn normalize(&mut self) {
        self.name = self.name.trim().to_string();
        self.description = self.description.trim().to_string();
        let lower = |v: &mut Vec<String>| {
            let mut seen = BTreeSet::new();
            v.retain_mut(|s| {
                *s = s.trim().to_ascii_lowercase();
                !s.is_empty() && seen.insert(s.clone())
            });
        };
        lower(&mut self.providers);
        lower(&mut self.precedence);
        self.accounts = std::mem::take(&mut self.accounts)
            .into_iter()
            .map(|(p, mut ids)| {
                let mut seen = BTreeSet::new();
                ids.retain_mut(|s| {
                    *s = s.trim().to_string();
                    !s.is_empty() && seen.insert(s.clone())
                });
                (p.trim().to_ascii_lowercase(), ids)
            })
            .filter(|(_, ids)| !ids.is_empty())
            .collect();
        self.models = std::mem::take(&mut self.models).into_iter().map(|(t, on)| (t.trim().to_string(), on)).collect();
        lower(&mut self.mcp_servers);
        lower(&mut self.key_policies);
        self.rules = std::mem::take(&mut self.rules)
            .into_iter()
            .map(|r| match r {
                Rule::Allow(p) => Rule::Allow(p.trim().to_string()),
                Rule::Deny(p) => Rule::Deny(p.trim().to_string()),
            })
            .filter(|r| !r.pattern().is_empty())
            .collect();
        for v in [&mut self.allow_tools, &mut self.deny_tools] {
            v.retain_mut(|s| {
                *s = s.trim().to_string();
                !s.is_empty()
            });
        }
        self.renames = std::mem::take(&mut self.renames)
            .into_iter()
            .map(|(t, n)| (t.trim().to_string(), n.trim().to_string()))
            .filter(|(_, n)| !n.is_empty())
            .collect();
        if self.scopes.is_empty() {
            self.scopes = default_scopes();
        }
    }

    /// `known` lists every provider name the server knows, `mcp` every
    /// configured MCP server.
    /// Whether the policy names the provider: in `providers`, `precedence` or
    /// a winner. Such a provider can't be removed while the policy exists.
    pub fn names_provider(&self, provider: &str) -> bool {
        self.providers.iter().chain(&self.precedence).chain(self.winners.values()).any(|p| p == provider)
    }

    pub fn validate(&self, known: &BTreeSet<String>, mcp: &BTreeSet<String>) -> Result<()> {
        anyhow::ensure!(valid_name(&self.name), "policy name must be lowercase letters, digits, '-' or '_' (max 63)");
        self.validate_egress()?;
        anyhow::ensure!(
            !self.providers.is_empty()
                || !self.mcp_servers.is_empty()
                || !self.key_policies.is_empty()
                || (!self.scopes.is_empty() && self.scopes.iter().all(|s| *s == Scope::Management || *s == Scope::Egress)),
            "policy must allow at least one provider or MCP server (use * for all), list key_policies, or use only the management or egress scope"
        );
        anyhow::ensure!(self.key_policies.is_empty() || self.has_scope(Scope::Keys), "key_policies needs the keys scope");
        anyhow::ensure!(!self.scopes.contains(&Scope::Keys) || !self.key_policies.is_empty(), "the keys scope needs key_policies");
        for p in &self.key_policies {
            anyhow::ensure!(valid_name(p), "key_policies: {p:?} is not a policy name");
            anyhow::ensure!(*p != self.name, "key_policies: a policy can't list itself");
        }
        for s in &self.mcp_servers {
            anyhow::ensure!(s == "*" || mcp.contains(s), "unknown MCP server {s:?}");
        }
        anyhow::ensure!(self.mcp_servers.is_empty() || self.has_scope(Scope::Mcp), "mcp_servers needs the mcp scope");
        self.limits.validate()?;
        for p in self.providers.iter().chain(&self.precedence).chain(self.winners.values()) {
            anyhow::ensure!(p == "*" || known.contains(p), "unknown provider {p:?}");
        }
        for (provider, ids) in &self.accounts {
            anyhow::ensure!(is_pool(provider), "accounts.{provider}: {provider:?} is not a subscription provider");
            anyhow::ensure!(self.allows_provider(provider), "accounts.{provider}: the policy does not allow provider {provider:?}");
            for id in ids {
                anyhow::ensure!(
                    id == "*" || account_provider(id) == Some(provider.as_str()),
                    "accounts.{provider}: {id:?} is not a {provider} account"
                );
            }
        }
        for target in self.models.keys() {
            anyhow::ensure!(Target::parse(target).is_some(), "models: {target:?} must be provider/model");
        }
        for p in self.limits.providers.keys() {
            anyhow::ensure!(known.contains(p), "limits.providers: unknown provider {p:?}");
            anyhow::ensure!(self.allows_provider(p), "limits.providers: the policy does not allow provider {p:?}");
        }
        for id in self.limits.accounts.keys() {
            let provider = account_provider(id).ok_or_else(|| anyhow::anyhow!("limits.accounts: {id:?} is not an account id"))?;
            anyhow::ensure!(self.allows_account(provider, id), "limits.accounts: the policy does not use account {id:?}");
        }
        for (model, p) in &self.winners {
            anyhow::ensure!(self.allows_provider(p), "winner for {model:?} is {p:?}, which the policy does not allow");
        }
        for (name, targets) in &self.aliases {
            anyhow::ensure!(valid_model_name(name), "alias {name:?} is not a valid name");
            anyhow::ensure!(!targets.list().is_empty(), "alias {name:?} has no targets");
            for t in targets.list() {
                let target = Target::parse(t).ok_or_else(|| anyhow::anyhow!("alias {name:?}: target {t:?} must be provider/model"))?;
                anyhow::ensure!(known.contains(&target.provider), "alias {name:?}: unknown provider {:?}", target.provider);
                anyhow::ensure!(
                    self.allows_provider(&target.provider),
                    "alias {name:?} targets provider {:?}, which the policy does not allow",
                    target.provider
                );
            }
        }
        let mut renamed = BTreeSet::new();
        for (target, name) in &self.renames {
            let t = Target::parse(target).ok_or_else(|| anyhow::anyhow!("rename {target:?} must be provider/model"))?;
            anyhow::ensure!(known.contains(&t.provider), "rename {target:?}: unknown provider {:?}", t.provider);
            anyhow::ensure!(self.allows_provider(&t.provider), "rename {target:?}: the policy does not allow provider {:?}", t.provider);
            anyhow::ensure!(valid_model_name(name), "rename {target:?}: {name:?} is not a valid name");
            anyhow::ensure!(!self.aliases.contains_key(name), "rename {target:?}: {name:?} is also an alias");
            anyhow::ensure!(renamed.insert(name), "two models are renamed to {name:?}");
        }
        Ok(())
    }

    fn validate_egress(&self) -> Result<()> {
        anyhow::ensure!(
            !self.scopes.contains(&Scope::Egress) || self.grants_only_client_use(),
            "the egress scope cannot be combined with admin, management or keys"
        );
        Ok(())
    }

    pub fn has_scope(&self, scope: Scope) -> bool {
        self.scopes.contains(&scope) || (scope != Scope::Egress && self.scopes.contains(&Scope::Admin))
    }

    /// Whether a `keys` key may manage this policy's keys, when it lists this
    /// policy. Its keys may use the LLM, MCP and forward proxy endpoints.
    /// `management` reaches accounts, and `keys` could list wider policies.
    pub fn grants_only_client_use(&self) -> bool {
        self.scopes.iter().all(|s| matches!(s, Scope::Proxy | Scope::Mcp | Scope::Egress))
    }

    pub fn allows_provider(&self, provider: &str) -> bool {
        self.providers.iter().any(|p| p == "*" || p == provider)
    }

    /// Whether keys may use a subscription account of `provider`.
    pub fn allows_account(&self, provider: &str, id: &str) -> bool {
        self.allows_provider(provider) && self.accounts.get(provider).is_some_and(|ids| ids.iter().any(|a| a == "*" || a == id))
    }

    /// What a saved policy should tell its author: one line per subscription
    /// provider it allows with no `accounts` entry, for a policy whose keys can
    /// call a provider at all. `["*"]` allows every subscription provider.
    pub fn warnings(&self) -> Vec<String> {
        if !self.has_scope(Scope::Proxy) {
            return Vec::new();
        }
        crate::subscription::SubProvider::ALL
            .iter()
            .map(|p| p.as_str())
            .filter(|p| self.allows_provider(p) && !self.accounts.contains_key(*p))
            .map(|p| format!("{p} has no accounts, so keys under this policy cannot use it. Add accounts.{p} with account IDs or \"*\", or stop allowing {p}."))
            .collect()
    }

    pub fn allows_model(&self, provider: &str, model: &str) -> bool {
        self.allows_provider(provider) && self.model_rule(provider, model).0
    }

    /// Whether keys may use `provider/model` in a session that keeps the
    /// models in `kept`. A kept model stays usable after a rule, its switch or
    /// `deny_other_models` excludes it; one whose provider the policy no
    /// longer allows does not.
    pub fn allows_model_keeping(&self, provider: &str, model: &str, kept: &[Target]) -> bool {
        self.allows_provider(provider)
            && (self.model_rule(provider, model).0 || kept.iter().any(|t| t.provider == provider && t.model == model))
    }

    /// Whether the policy allows `provider/model`, and the pattern of the
    /// first rule that matched. Without one, the model's switch decides, else
    /// `deny_other_models`.
    fn model_rule(&self, provider: &str, model: &str) -> (bool, Option<&str>) {
        if let Some(r) = self.rules.iter().find(|r| r.matches(provider, model)) {
            return (r.allows(), Some(r.pattern()));
        }
        (self.models.get(&format!("{provider}/{model}")).copied().unwrap_or(!self.deny_other_models), None)
    }

    /// The name a rename gives `provider/model`.
    fn rename(&self, provider: &str, model: &str) -> Option<&str> {
        self.renames.get(&format!("{provider}/{model}")).map(String::as_str)
    }

    pub fn allows_mcp_server(&self, server: &str) -> bool {
        self.mcp_servers.iter().any(|s| s == "*" || s == server)
    }

    pub fn allows_tool(&self, server: &str, tool: &str) -> bool {
        if !self.allows_mcp_server(server) {
            return false;
        }
        let qualified = format!("{server}/{tool}");
        let hit = |patterns: &[String]| patterns.iter().any(|p| glob_match(p, tool) || glob_match(p, &qualified));
        if hit(&self.deny_tools) {
            return false;
        }
        self.allow_tools.is_empty() || hit(&self.allow_tools)
    }

    fn rank(&self, provider: &str) -> (usize, usize, String) {
        if let Some(i) = self.precedence.iter().position(|p| p == provider) {
            return (0, i, String::new());
        }
        if let Some(i) = DEFAULT_PRECEDENCE.iter().position(|p| *p == provider) {
            return (1, i, String::new());
        }
        (2, 0, provider.to_string())
    }

    /// Every allowed model that keeps its plain name -> the allowed providers
    /// serving it, in precedence order. Renamed models are left out.
    fn by_model<'a>(&self, catalog: &'a Catalog, kept: &[Target]) -> BTreeMap<&'a str, Vec<&'a str>> {
        let mut by_model: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
        for (provider, models) in catalog {
            for m in models {
                if self.allows_model_keeping(provider, m, kept) && self.rename(provider, m).is_none() {
                    by_model.entry(m.as_str()).or_default().push(provider.as_str());
                }
            }
        }
        for providers in by_model.values_mut() {
            providers.sort_by_key(|p| self.rank(p));
        }
        by_model
    }

    /// The provider that serves a plain model name: its `winners` entry, else the first by precedence.
    fn winner<'a>(&self, model: &str, providers: &[&'a str]) -> &'a str {
        self.winners.get(model).and_then(|w| providers.iter().find(|p| **p == w.as_str())).copied().unwrap_or(providers[0])
    }

    /// Model names that several allowed providers serve, and which one wins each.
    pub fn shared_names(&self, catalog: &Catalog) -> Vec<SharedName> {
        self.by_model(catalog, &[])
            .into_iter()
            .filter(|(_, providers)| providers.len() > 1)
            .map(|(model, providers)| SharedName {
                model: model.to_string(),
                winner: self.winner(model, &providers).to_string(),
                providers: providers.into_iter().map(str::to_string).collect(),
            })
            .collect()
    }

    /// Resolve the client-visible model names for a catalog.
    pub fn resolve(&self, catalog: &Catalog) -> View {
        self.resolve_keeping(catalog, Vec::new())
    }

    /// Resolve the names a session sees: those of [`Policy::resolve`], as if
    /// the policy still allowed the models the session keeps. A kept model
    /// gets back a name the exclusion took from it, and the name keeps going
    /// to it rather than to another provider of the same model.
    pub fn resolve_keeping(&self, catalog: &Catalog, kept: Vec<Target>) -> View {
        self.resolve_targets(catalog, kept, |_| true)
    }

    /// Resolve the names on `provider`'s own path: its models under the names
    /// the policy gives them, and the aliases with a target on it. No other
    /// provider competes for a name there.
    pub fn resolve_on(&self, provider: &str, catalog: &Catalog, kept: Vec<Target>) -> View {
        let own = catalog.get_key_value(provider).map(|(p, models)| (p.clone(), models.clone())).into_iter().collect();
        self.resolve_targets(&own, kept, |p| p == provider)
    }

    /// Resolve a model requested on `provider`'s own path: a name of
    /// [`Policy::resolve_on`], else the provider's own name for a model the
    /// policy allows or the session keeps, with or without `<provider>/` in
    /// front. The provider needn't list that model, but a name that belongs
    /// elsewhere is refused here rather than left to the provider: one another
    /// provider lists or has in front, or one the policy made up for a model
    /// that isn't here.
    pub fn lookup_on(&self, provider: &str, catalog: &Catalog, kept: Vec<Target>, requested: &str) -> Result<Vec<Target>, Refused> {
        let mut view = self.resolve_on(provider, catalog, kept);
        if let Some(targets) = view.names.remove(requested) {
            return Ok(targets);
        }
        let own = requested.strip_prefix(provider).and_then(|m| m.strip_prefix('/'));
        let model = own.unwrap_or(requested);
        if own.is_none() && !catalog.get(provider).is_some_and(|models| models.contains(model)) {
            let elsewhere = catalog
                .iter()
                .filter(|(p, _)| *p != provider)
                .any(|(p, models)| models.contains(model) || model.strip_prefix(p.as_str()).is_some_and(|m| m.starts_with('/')));
            if elsewhere || self.aliases.contains_key(model) || self.renames.values().any(|name| name == model) {
                return Err(Refused::NotHere);
            }
        }
        if !self.allows_model_keeping(provider, model, &view.kept) {
            return Err(Refused::Denied);
        }
        Ok(vec![Target { provider: provider.to_string(), model: model.to_string() }])
    }

    fn resolve_targets(&self, catalog: &Catalog, kept: Vec<Target>, served: impl Fn(&str) -> bool) -> View {
        let mut view = View::default();
        for (model, providers) in self.by_model(catalog, &kept) {
            let winner = self.winner(model, &providers);
            view.names.insert(model.to_string(), vec![Target { provider: winner.into(), model: model.into() }]);
        }
        // Renamed models shadow plain names.
        for (provider, models) in catalog {
            for m in models {
                if let Some(name) = self.rename(provider, m).filter(|_| self.allows_model_keeping(provider, m, &kept)) {
                    view.names.insert(name.to_string(), vec![Target { provider: provider.clone(), model: m.clone() }]);
                }
            }
        }
        // Aliases are explicit grants and shadow catalog names.
        for (name, targets) in &self.aliases {
            let ts: Vec<Target> = targets
                .list()
                .into_iter()
                .filter_map(Target::parse)
                .filter(|t| self.allows_provider(&t.provider) && served(&t.provider))
                .collect();
            if !ts.is_empty() {
                view.names.insert(name.clone(), ts);
            }
        }
        view.kept = kept;
        view
    }

    /// Every catalog model of an allowed provider, allowed or not, with the
    /// name keys see it under in the resolved view.
    pub fn candidates(&self, catalog: &Catalog) -> Vec<Candidate> {
        let view = self.resolve(catalog);
        catalog
            .iter()
            .filter(|(provider, _)| self.allows_provider(provider))
            .flat_map(|(provider, models)| models.iter().map(move |m| (provider, m)))
            .map(|(provider, model)| {
                let (allowed, rule) = self.model_rule(provider, model);
                let me = Target { provider: provider.clone(), model: model.clone() };
                let renamed = self.rename(provider, model);
                // The name this model asks for, and what the view serves under it.
                let wanted = renamed.unwrap_or(model);
                let served = view.names.get(wanted).map(|ts| &ts[0]);
                let taken_by = if !allowed || served == Some(&me) {
                    None
                } else if self.aliases.contains_key(wanted) {
                    Some(TakenBy::Alias)
                } else {
                    // Another model renamed to this name; a plain winner on another provider is not "taken".
                    served.filter(|t| self.rename(&t.provider, &t.model) == Some(wanted)).map(|t| TakenBy::Rename { target: t.qualified() })
                };
                let name = (allowed && served == Some(&me)).then(|| wanted.to_string());
                Candidate { provider: provider.clone(), model: model.clone(), allowed, rule: rule.map(str::to_string), name, taken_by }
            })
            .collect()
    }
}

impl View {
    /// Resolve a requested model: an exposed name, or the explicit
    /// `provider/model` form for any model the policy allows or the view keeps.
    pub fn lookup(&self, policy: &Policy, known: &BTreeSet<String>, requested: &str) -> Option<Vec<Target>> {
        if let Some(t) = self.names.get(requested) {
            return Some(t.clone());
        }
        let t = Target::parse(requested)?;
        (known.contains(&t.provider) && policy.allows_model_keeping(&t.provider, &t.model, &self.kept)).then(|| vec![t])
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::subscription::SubProvider;

    fn catalog() -> Catalog {
        let mut c = Catalog::new();
        c.insert("claude".into(), ["claude-haiku-5-5", "claude-opus-5"].iter().map(|s| s.to_string()).collect());
        c.insert("codex".into(), ["gpt-6-codex"].iter().map(|s| s.to_string()).collect());
        c.insert("opencode-go".into(), ["claude-haiku-5-5", "kimi-k3", "minimax-m3"].iter().map(|s| s.to_string()).collect());
        c.insert("vercel".into(), ["anthropic/claude-opus-5", "kimi-k3"].iter().map(|s| s.to_string()).collect());
        c
    }

    fn known() -> BTreeSet<String> {
        catalog().keys().cloned().collect()
    }

    fn policy() -> Policy {
        Policy { name: "dev".into(), providers: vec!["*".into()], ..Default::default() }
    }

    #[test]
    fn default_precedence_prefers_subscriptions() {
        let v = policy().resolve(&catalog());
        assert_eq!(v.names["claude-haiku-5-5"][0].provider, "claude");
        assert_eq!(v.names["kimi-k3"][0].provider, "opencode-go", "subscription pool beats gateway");
        assert_eq!(v.names["minimax-m3"][0].provider, "opencode-go");
        assert_eq!(v.names["anthropic/claude-opus-5"][0].provider, "vercel");
    }

    #[test]
    fn precedence_and_winners() {
        let mut p = policy();
        p.precedence = vec!["vercel".into(), "opencode-go".into()];
        p.winners.insert("claude-haiku-5-5".into(), "opencode-go".into());
        let v = p.resolve(&catalog());
        assert_eq!(v.names["kimi-k3"][0].provider, "vercel");
        assert_eq!(v.names["claude-haiku-5-5"][0].provider, "opencode-go");
        assert_eq!(v.names["claude-opus-5"][0].provider, "claude", "unlisted providers keep default order");
        let shared = p.shared_names(&catalog());
        let haiku = shared.iter().find(|s| s.model == "claude-haiku-5-5").unwrap();
        assert_eq!(haiku.providers, ["opencode-go", "claude"]);
        assert_eq!(haiku.winner, "opencode-go");
        assert!(shared.iter().all(|s| s.model != "claude-opus-5"), "one provider is not shared");
    }

    #[test]
    fn explicit_prefix_reaches_losers_and_aliases_rename() {
        let mut p = policy();
        p.aliases.insert("haiku-go".into(), AliasTargets::One("opencode-go/claude-haiku-5-5".into()));
        p.aliases.insert("fast".into(), AliasTargets::Many(vec!["codex/gpt-6-codex".into(), "vercel/kimi-k3".into()]));
        let v = p.resolve(&catalog());
        let k = known();
        assert_eq!(v.lookup(&p, &k, "opencode-go/claude-haiku-5-5").unwrap()[0].provider, "opencode-go");
        assert_eq!(v.lookup(&p, &k, "haiku-go").unwrap()[0].model, "claude-haiku-5-5");
        assert_eq!(v.lookup(&p, &k, "fast").unwrap().len(), 2);
        // Explicit form works for models missing from the catalog, if allowed.
        assert!(v.lookup(&p, &k, "vercel/openai/gpt-6").is_some());
        assert!(v.lookup(&p, &k, "nope/x").is_none());
        assert!(v.lookup(&p, &k, "unknown-model").is_none());
    }

    #[test]
    fn allow_deny_and_providers() {
        let mut p = policy();
        p.providers = vec!["claude".into(), "opencode-go".into()];
        p.rules = vec![Rule::Deny("opencode-go/*".into()), Rule::Allow("claude-*".into()), Rule::Allow("kimi-*".into())];
        p.deny_other_models = true;
        let v = p.resolve(&catalog());
        assert_eq!(v.names.keys().cloned().collect::<Vec<_>>(), vec!["claude-haiku-5-5", "claude-opus-5"]);
        assert!(v.lookup(&p, &known(), "opencode-go/kimi-k3").is_none(), "the first rule wins");
        assert!(v.lookup(&p, &known(), "codex/gpt-6-codex").is_none(), "provider not allowed");
    }

    #[test]
    fn renames_replace_the_plain_name() {
        let mut p = policy();
        p.renames.insert("claude/claude-haiku-5-5".into(), "haiku".into());
        p.renames.insert("vercel/kimi-k3".into(), "kimi-vercel".into());
        let v = p.resolve(&catalog());
        let k = known();
        assert_eq!(v.names["haiku"], vec![Target { provider: "claude".into(), model: "claude-haiku-5-5".into() }]);
        assert_eq!(v.names["claude-haiku-5-5"][0].provider, "opencode-go", "the plain name goes to the next provider");
        assert_eq!(v.names["kimi-vercel"][0].provider, "vercel");
        assert_eq!(v.names["kimi-k3"][0].provider, "opencode-go");
        assert!(v.lookup(&p, &k, "claude/claude-haiku-5-5").is_some(), "explicit form still works");
        assert!(p.shared_names(&catalog()).iter().all(|s| s.model != "claude-haiku-5-5"), "a renamed model no longer shares the name");

        // A rename overrides a plain name of the same spelling.
        p.renames.insert("opencode-go/minimax-m3".into(), "claude-opus-5".into());
        assert_eq!(p.resolve(&catalog()).names["claude-opus-5"][0].provider, "opencode-go");

        // A denied model is not exposed under its new name.
        p.rules = vec![Rule::Deny("claude/*".into())];
        assert!(!p.resolve(&catalog()).names.contains_key("haiku"));
    }

    #[test]
    fn candidates_cover_denied_models() {
        let mut p = policy();
        p.providers = vec!["claude".into(), "opencode-go".into()];
        p.rules = vec![Rule::Deny("opencode-go/kimi-*".into())];
        p.renames.insert("opencode-go/minimax-m3".into(), "minimax".into());
        let c = p.candidates(&catalog());
        let get = |provider: &str, model: &str| c.iter().find(|x| x.provider == provider && x.model == model).unwrap().clone();
        assert_eq!(c.len(), 5, "every model of the allowed providers, none of the others");
        assert_eq!(get("claude", "claude-haiku-5-5").name.as_deref(), Some("claude-haiku-5-5"));
        assert_eq!(get("opencode-go", "claude-haiku-5-5").name, None, "lost the plain name");
        assert!(get("opencode-go", "claude-haiku-5-5").allowed);
        let kimi = get("opencode-go", "kimi-k3");
        assert_eq!((kimi.allowed, kimi.rule.as_deref(), kimi.name), (false, Some("opencode-go/kimi-*"), None));
        assert_eq!(get("opencode-go", "minimax-m3").name.as_deref(), Some("minimax"));

        p.rules = vec![Rule::Allow("claude-*".into())];
        p.deny_other_models = true;
        let c = p.candidates(&catalog());
        let minimax = c.iter().find(|x| x.model == "minimax-m3").unwrap();
        assert_eq!((minimax.allowed, minimax.rule.as_deref(), minimax.name.as_deref()), (false, None, None), "other models denied");
        let haiku = c.iter().find(|x| x.provider == "claude" && x.model == "claude-haiku-5-5").unwrap();
        assert_eq!(haiku.rule.as_deref(), Some("claude-*"));
    }

    #[test]
    fn candidate_names_follow_shadowing() {
        let mut p = policy();
        p.providers = vec!["codex".into(), "opencode-go".into()];
        // minimax-m3 is renamed onto kimi-k3's plain name; an alias takes gpt-6-codex.
        p.renames.insert("opencode-go/minimax-m3".into(), "kimi-k3".into());
        p.aliases.insert("gpt-6-codex".into(), AliasTargets::One("opencode-go/kimi-k3".into()));
        let c = p.candidates(&catalog());
        let get = |model: &str| c.iter().find(|x| x.model == model).unwrap().clone();
        let v = p.resolve(&catalog());
        assert_eq!(v.names["kimi-k3"][0].model, "minimax-m3", "the rename serves the name");
        assert_eq!(get("minimax-m3").name.as_deref(), Some("kimi-k3"));
        let kimi = get("kimi-k3");
        assert_eq!((kimi.name, kimi.taken_by), (None, Some(TakenBy::Rename { target: "opencode-go/minimax-m3".into() })));
        let codex = get("gpt-6-codex");
        assert_eq!((codex.name, codex.taken_by), (None, Some(TakenBy::Alias)));
        assert_eq!(get("claude-haiku-5-5").taken_by, None);

        // Every reported name is served by its own row.
        for x in &c {
            if let Some(n) = &x.name {
                assert_eq!(v.names[n], vec![Target { provider: x.provider.clone(), model: x.model.clone() }], "{n}");
            }
        }

        // A shared name taken by an alias is taken for the winner and the losers alike.
        let mut p = policy();
        p.aliases.insert("kimi-k3".into(), AliasTargets::One("codex/gpt-6-codex".into()));
        let c = p.candidates(&catalog());
        for provider in ["opencode-go", "vercel"] {
            let k = c.iter().find(|x| x.provider == provider && x.model == "kimi-k3").unwrap();
            assert_eq!((k.name.as_deref(), &k.taken_by), (None, &Some(TakenBy::Alias)), "{provider}");
        }
        let lost = c.iter().find(|x| x.provider == "opencode-go" && x.model == "claude-haiku-5-5").unwrap();
        assert_eq!((lost.name.as_deref(), &lost.taken_by), (None, &None), "lost to a plain winner, not taken");

        // An alias of the plain name that tries this model first keeps the name here.
        let mut p = policy();
        p.aliases.insert("gpt-6-codex".into(), AliasTargets::Many(vec!["codex/gpt-6-codex".into(), "vercel/kimi-k3".into()]));
        let c = p.candidates(&catalog());
        let codex = c.iter().find(|x| x.model == "gpt-6-codex").unwrap();
        assert_eq!((codex.name.as_deref(), &codex.taken_by), (Some("gpt-6-codex"), &None));
    }

    #[test]
    fn validation() {
        let k = known();
        let mut p = policy();
        p.normalize();
        p.validate(&k, &BTreeSet::new()).unwrap();
        p.name = "Bad Name".into();
        assert!(p.validate(&k, &BTreeSet::new()).is_err());
        let mut p = policy();
        p.providers = vec!["claude".into()];
        p.aliases.insert("x".into(), AliasTargets::One("codex/gpt".into()));
        assert!(p.validate(&k, &BTreeSet::new()).is_err(), "alias to disallowed provider");
        let mut p = policy();
        p.precedence = vec!["nope".into()];
        assert!(p.validate(&k, &BTreeSet::new()).is_err());
        let parsed: Policy = serde_json::from_str(r#"{"name":"a","providers":["*"]}"#).unwrap();
        assert_eq!(parsed.scopes, vec![Scope::Proxy]);

        let rename = |target: &str, name: &str| {
            let mut p = policy();
            p.providers = vec!["claude".into(), "codex".into()];
            p.renames.insert(target.into(), name.into());
            p
        };
        rename("claude/claude-opus-5", "opus").validate(&k, &BTreeSet::new()).unwrap();
        for (target, name, why) in [
            ("claude-opus-5", "opus", "must be provider/model"),
            ("nope/x", "opus", "unknown provider"),
            ("vercel/kimi-k3", "kimi", "does not allow"),
            ("claude/claude-opus-5", "my opus", "not a valid name"),
        ] {
            let err = rename(target, name).validate(&k, &BTreeSet::new()).unwrap_err().to_string();
            assert!(err.contains(why), "{target} -> {name}: {err}");
        }
        let mut p = rename("claude/claude-opus-5", "opus");
        p.renames.insert("codex/gpt-6-codex".into(), "opus".into());
        assert!(p.validate(&k, &BTreeSet::new()).unwrap_err().to_string().contains("two models"));
        let mut p = rename("claude/claude-opus-5", "opus");
        p.aliases.insert("opus".into(), AliasTargets::One("codex/gpt-6-codex".into()));
        assert!(p.validate(&k, &BTreeSet::new()).unwrap_err().to_string().contains("also an alias"));
        let mut p = rename(" claude/claude-opus-5 ", "  ");
        p.normalize();
        assert!(p.renames.is_empty(), "a blank name removes the rename");
    }

    /// How 0.3.0 decided a model: `model_rule` at the commit before `rules`.
    fn decided_before_rules(allow: &[&str], deny: &[&str], provider: &str, model: &str) -> bool {
        let qualified = format!("{provider}/{model}");
        let hit = |patterns: &[&str]| patterns.iter().any(|p| glob_match(p, model) || glob_match(p, &qualified));
        if hit(deny) {
            return false;
        }
        hit(allow) || allow.is_empty()
    }

    fn stored(value: serde_json::Value) -> Map<String, Value> {
        value.as_object().unwrap().clone()
    }

    #[test]
    fn an_old_policy_decides_every_model_as_it_did() {
        let lists: &[&[&str]] = &[
            &[],
            &["*"],
            &["claude-*"],
            &["claude-*", "kimi-*"],
            &["claude/claude-opus-5"],
            &["vercel/*/gpt-*"],
            &["openai/gpt-6"],
            &["kimi-k3", "claude-opus-*"],
        ];
        let models = [
            ("claude", "claude-opus-5"),
            ("claude", "claude-haiku-5-5"),
            ("opencode-go", "claude-haiku-5-5"),
            ("opencode-go", "kimi-k3"),
            ("vercel", "kimi-k3"),
            ("vercel", "openai/gpt-6"),
            ("codex", "gpt-6-codex"),
        ];
        let mut denied = 0;
        for allow in lists {
            for deny in lists {
                let (p, upgraded) =
                    from_stored(stored(json!({"name": "a", "providers": ["*"], "allow_models": allow, "deny_models": deny}))).unwrap();
                assert!(upgraded);
                for (provider, model) in models {
                    let before = decided_before_rules(allow, deny, provider, model);
                    denied += usize::from(!before);
                    assert_eq!(p.allows_model(provider, model), before, "allow {allow:?} deny {deny:?}: {provider}/{model}");
                }
            }
        }
        assert!(denied > 0 && denied < lists.len() * lists.len() * models.len(), "the corpus decides both ways");
    }

    #[test]
    fn an_old_policy_is_rewritten_deny_first() {
        let (p, _) = from_stored(stored(json!({
            "name": "a", "providers": ["claude"], "allow_models": ["claude-*"], "deny_models": ["claude-opus-*"],
        })))
        .unwrap();
        assert_eq!(p.rules, vec![Rule::Deny("claude-opus-*".into()), Rule::Allow("claude-*".into())]);
        assert!(p.deny_other_models);

        let (p, _) = from_stored(stored(json!({"name": "a", "providers": ["claude"], "deny_models": ["claude-opus-*"]}))).unwrap();
        assert_eq!(p.rules, vec![Rule::Deny("claude-opus-*".into())]);
        assert!(!p.deny_other_models, "no allow list: everything else stays allowed");

        let (p, _) = from_stored(stored(json!({"name": "a", "providers": ["claude"], "allow_models": [" ", ""]}))).unwrap();
        assert!(p.rules.is_empty());
        assert!(!p.deny_other_models, "a list of blanks was an empty list");
    }

    #[test]
    fn an_old_policy_gets_every_account_of_its_subscription_providers() {
        let accounts = |record: serde_json::Value| from_stored(stored(record)).unwrap().0.accounts;
        let every = vec!["*".to_string()];
        assert_eq!(
            accounts(json!({"name": "a", "providers": [" Claude ", "codex", "vercel"], "deny_models": ["x"]})),
            BTreeMap::from([("claude".to_string(), every.clone()), ("codex".to_string(), every.clone())]),
            "only subscription providers it allows"
        );
        assert_eq!(accounts(json!({"name": "a", "providers": ["*"], "allow_models": []})).len(), SubProvider::ALL.len());
        assert!(accounts(json!({"name": "a", "providers": ["vercel"], "deny_models": ["x"]})).is_empty());
        assert_eq!(
            accounts(json!({"name": "a", "providers": ["claude"], "deny_models": ["x"], "accounts": {"claude": ["claude-a1"]}})),
            BTreeMap::from([("claude".to_string(), vec!["claude-a1".to_string()])]),
            "accounts it names stay"
        );
    }

    #[test]
    fn a_migrated_policy_passes_validation() {
        let (p, _) = from_stored(stored(json!({"name": "a", "providers": ["claude", "vercel"], "deny_models": ["x"]}))).unwrap();
        p.validate(&known(), &BTreeSet::new()).unwrap();
    }

    #[test]
    fn a_current_policy_is_read_as_it_is() {
        let record = json!({"name": "a", "providers": ["*"], "rules": [{"allow": "x"}], "deny_other_models": true});
        let (p, upgraded) = from_stored(stored(record)).unwrap();
        assert!(!upgraded);
        assert!(p.accounts.is_empty(), "no accounts stays no accounts");
        assert_eq!(p.rules, vec![Rule::Allow("x".into())]);
    }

    #[test]
    fn a_record_that_is_not_an_old_policy_is_refused() {
        for (record, why) in [
            (json!({"name": "a", "deny_models": ["x"], "rules": []}), "combined with rules"),
            (json!({"name": "a", "deny_models": ["x"], "models": {}}), "combined with models"),
            (json!({"name": "a", "deny_models": ["x"], "deny_other_models": false}), "combined with deny_other_models"),
            (json!({"name": "a", "allow_models": "x"}), "allow_models"),
            (json!({"name": "a", "deny_models": [1]}), "deny_models"),
            (json!({"name": "a", "deny_models": ["x"], "providers": "claude"}), "invalid type"),
            (json!({"name": "a", "unknown": 1}), "unknown field"),
        ] {
            let err = format!("{:#}", from_stored(stored(record.clone())).unwrap_err());
            assert!(err.contains(why), "{record}: {err}");
        }
    }

    #[test]
    fn warnings_name_each_allowed_subscription_provider_with_no_accounts() {
        let warned = |record: serde_json::Value| {
            let mut p: Policy = serde_json::from_value(record).unwrap();
            p.normalize();
            let warnings = p.warnings();
            let named: Vec<&str> =
                SubProvider::ALL.iter().map(|s| s.as_str()).filter(|s| warnings.iter().any(|w| w.starts_with(&format!("{s} ")))).collect();
            assert_eq!(named.len(), warnings.len(), "one line per provider: {warnings:?}");
            named.join(" ")
        };
        assert_eq!(warned(json!({"name": "a", "providers": ["claude", "codex"], "accounts": {"codex": ["*"]}})), "claude");
        assert_eq!(warned(json!({"name": "a", "providers": ["claude"], "accounts": {"claude": []}})), "claude", "[] is no entry");
        assert_eq!(
            warned(json!({"name": "a", "providers": ["*"], "accounts": {"grok": ["grok-a1"]}})),
            "codex claude opencode-go",
            "* allows them all"
        );
        assert_eq!(warned(json!({"name": "a", "providers": ["llama"]})), "", "a gateway provider has no accounts to list");
        assert_eq!(
            warned(json!({"name": "a", "providers": ["claude"], "accounts": {"claude": ["claude-gone"]}})),
            "",
            "an entry is an entry"
        );
        assert_eq!(warned(json!({"name": "a", "providers": ["claude"], "scopes": ["admin"]})), "claude", "admin also calls providers");
        assert_eq!(warned(json!({"name": "a", "providers": ["claude"], "scopes": ["mcp"]})), "", "these keys call no provider");
        assert!(
            Policy { name: "a".into(), providers: vec!["claude".into()], scopes: vec![Scope::Proxy], ..Default::default() }.warnings()[0]
                .contains("accounts.claude"),
            "says what to add"
        );
    }

    #[test]
    fn accounts_narrow_the_pools() {
        let k = known();
        let mut p = policy();
        p.providers = vec!["codex".into(), "claude".into(), "vercel".into()];
        assert!(!p.allows_account("codex", "codex-a1"), "no entry: no account");
        p.accounts.insert(" Codex ".into(), vec![" codex-a1 ".into(), "codex-a1".into()]);
        p.accounts.insert("claude".into(), vec!["*".into()]);
        p.accounts.insert("grok".into(), vec![" ".into()]);
        p.normalize();
        assert!(!p.accounts.contains_key("grok"), "an empty list is no entry");
        p.validate(&k, &BTreeSet::new()).unwrap();
        assert_eq!(p.accounts["codex"], ["codex-a1"]);
        assert!(p.allows_account("codex", "codex-a1"));
        assert!(!p.allows_account("codex", "codex-b2"));
        assert!(p.allows_account("claude", "claude-new"), "* takes accounts added later");
        assert!(!p.allows_account("grok", "grok-a1"), "provider not allowed");
        assert_eq!(account_provider("opencode-go-a1"), Some("opencode-go"));
        assert_eq!(account_provider("codex-"), None);

        for (provider, ids, why) in [
            ("vercel", vec!["vercel-a1"], "not a subscription provider"),
            ("grok", vec!["grok-a1"], "does not allow"),
            ("codex", vec!["claude-a1"], "not a codex account"),
        ] {
            let mut bad = p.clone();
            bad.accounts.insert(provider.into(), ids.into_iter().map(str::to_string).collect());
            let err = bad.validate(&k, &BTreeSet::new()).unwrap_err().to_string();
            assert!(err.contains(why), "{provider}: {err}");
        }
    }

    #[test]
    fn the_first_matching_rule_wins_over_switches() {
        let mut p = policy();
        p.models.insert("claude/claude-opus-5".into(), false);
        p.models.insert("codex/gpt-6-codex".into(), true);
        assert!(!p.allows_model("claude", "claude-opus-5"), "switched off");
        assert!(p.allows_model("claude", "claude-haiku-5-5"), "other models: on");
        p.deny_other_models = true;
        assert!(!p.allows_model("claude", "claude-haiku-5-5"), "other models: off");
        assert!(p.allows_model("codex", "gpt-6-codex"), "switched on");
        p.rules = vec![Rule::Allow("claude-*".into())];
        assert!(p.allows_model("claude", "claude-opus-5"), "the rule wins over the switch");
        p.rules.push(Rule::Deny("*-opus-*".into()));
        assert!(p.allows_model("claude", "claude-opus-5"), "an earlier rule wins");
        p.rules.reverse();
        assert!(!p.allows_model("claude", "claude-opus-5"), "the deny rule is first now");
        assert!(p.allows_model("claude", "claude-haiku-5-5"));
        let c = p.candidates(&catalog());
        let opus = c.iter().find(|x| x.provider == "claude" && x.model == "claude-opus-5").unwrap();
        assert_eq!((opus.allowed, opus.rule.as_deref()), (false, Some("*-opus-*")));
        let codex = c.iter().find(|x| x.model == "gpt-6-codex").unwrap();
        assert_eq!((codex.allowed, codex.rule.as_deref()), (true, None));
        p.models.insert("nope".into(), true);
        assert!(p.validate(&known(), &BTreeSet::new()).unwrap_err().to_string().contains("provider/model"));

        let mut parsed: Policy = toml::from_str(
            r#"name = "a"
rules = [{ deny = "*-preview" }, { allow = " x " }, { allow = " " }]"#,
        )
        .unwrap();
        parsed.normalize();
        assert_eq!(parsed.rules, [Rule::Deny("*-preview".into()), Rule::Allow("x".into())]);
        assert!(toml::from_str::<Policy>("name = \"a\"\nrules = [{ allow = \"x\", deny = \"y\" }]").is_err());
    }

    fn opus() -> Target {
        Target { provider: "claude".into(), model: "claude-opus-5".into() }
    }

    /// Policies that exclude `claude/claude-opus-5` each way a policy can.
    fn excluding_opus() -> Vec<(&'static str, Policy)> {
        let mut rule = policy();
        rule.rules = vec![Rule::Deny("claude-opus-*".into())];
        let mut switch = policy();
        switch.models.insert("claude/claude-opus-5".into(), false);
        let mut others = policy();
        others.rules = vec![Rule::Allow("claude-haiku-*".into())];
        others.deny_other_models = true;
        vec![("a rule", rule), ("a switch", switch), ("deny_other_models", others)]
    }

    #[test]
    fn a_kept_model_outlasts_its_exclusion() {
        let k = known();
        for (how, p) in excluding_opus() {
            let plain = p.resolve(&catalog());
            assert!(plain.lookup(&p, &k, "claude-opus-5").is_none(), "{how} excludes it");
            assert!(plain.lookup(&p, &k, "claude/claude-opus-5").is_none(), "{how} excludes it");
            let kept = p.resolve_keeping(&catalog(), vec![opus()]);
            assert_eq!(kept.lookup(&p, &k, "claude-opus-5"), Some(vec![opus()]), "{how}: kept");
            assert_eq!(kept.lookup(&p, &k, "claude/claude-opus-5"), Some(vec![opus()]), "{how}: the explicit form");
            let names: Vec<&String> = kept.names.keys().filter(|n| *n != "claude-opus-5").collect();
            assert_eq!(names, plain.names.keys().collect::<Vec<_>>(), "{how}: the other names are as they were");
        }
    }

    #[test]
    fn a_kept_model_keeps_its_name_from_another_provider() {
        let haiku = Target { provider: "claude".into(), model: "claude-haiku-5-5".into() };
        let mut p = policy();
        p.rules = vec![Rule::Deny("claude/claude-haiku-*".into())];
        assert_eq!(p.resolve(&catalog()).names["claude-haiku-5-5"][0].provider, "opencode-go", "the name moves");
        assert_eq!(p.resolve_keeping(&catalog(), vec![haiku.clone()]).names["claude-haiku-5-5"], vec![haiku]);

        // A kept model keeps its rename too.
        let mut p = policy();
        p.renames.insert("claude/claude-opus-5".into(), "opus".into());
        p.models.insert("claude/claude-opus-5".into(), false);
        assert!(!p.resolve(&catalog()).names.contains_key("opus"));
        assert_eq!(p.resolve_keeping(&catalog(), vec![opus()]).names["opus"], vec![opus()]);
    }

    #[test]
    fn keeping_a_model_allows_nothing_else() {
        let k = known();
        let mut p = policy();
        p.rules = vec![Rule::Deny("claude/*".into())];
        let v = p.resolve_keeping(&catalog(), vec![opus()]);
        assert!(v.lookup(&p, &k, "claude/claude-haiku-5-5").is_none(), "another excluded model");
        assert!(!p.allows_model_keeping("claude", "claude-haiku-5-5", &[opus()]));

        // A provider the policy no longer allows is not kept.
        p.providers = vec!["codex".into(), "opencode-go".into()];
        let v = p.resolve_keeping(&catalog(), vec![opus()]);
        assert!(v.lookup(&p, &k, "claude-opus-5").is_none());
        assert!(v.lookup(&p, &k, "claude/claude-opus-5").is_none());
    }

    #[test]
    fn mcp_servers_and_tools() {
        let mcp: BTreeSet<String> = ["github-work", "linear"].iter().map(|s| s.to_string()).collect();
        let mut p: Policy = serde_json::from_str(r#"{"name":"agents","scopes":["mcp"],"mcp_servers":["github-work"]}"#).unwrap();
        p.normalize();
        p.validate(&known(), &mcp).unwrap();
        p.deny_tools = vec!["delete_*".into()];
        p.allow_tools = vec!["github-work/*".into()];
        assert!(p.allows_tool("github-work", "create_issue"));
        assert!(!p.allows_tool("github-work", "delete_repo"), "deny wins");
        assert!(!p.allows_tool("linear", "list_issues"), "server not allowed");
        assert!(!p.allows_model("claude", "claude-opus-5"), "no providers");

        p.mcp_servers = vec!["nope".into()];
        assert!(p.validate(&known(), &mcp).is_err(), "unknown server");
        p.mcp_servers = vec!["linear".into()];
        p.scopes = vec![Scope::Proxy];
        assert!(p.validate(&known(), &mcp).unwrap_err().to_string().contains("mcp scope"));
        p.mcp_servers.clear();
        assert!(p.validate(&known(), &mcp).is_err(), "nothing allowed");
    }

    #[test]
    fn management_only_needs_no_access_entries_but_keeps_other_validation() {
        let mut p: Policy = toml::from_str("name = \"hub\"\nscopes = [\"management\"]").unwrap();
        p.normalize();
        let none = BTreeSet::new();
        p.validate(&none, &none).unwrap();
        assert!(p.providers.is_empty() && p.mcp_servers.is_empty() && p.key_policies.is_empty());
        assert!(p.has_scope(Scope::Management));
        for scope in [Scope::Proxy, Scope::Mcp, Scope::Keys, Scope::Admin] {
            assert!(!p.has_scope(scope));
            let mut mixed = p.clone();
            mixed.scopes.push(scope);
            assert!(mixed.validate(&none, &none).is_err(), "management with {scope:?} still needs access entries");
            mixed.scopes = vec![scope];
            assert!(mixed.validate(&none, &none).is_err(), "{scope:?} still needs access entries");
        }
        for (field, value, why) in [
            ("name", json!("Bad/name"), "policy name"),
            ("providers", json!(["unknown"]), "unknown provider"),
            ("mcp_servers", json!(["unknown"]), "unknown MCP server"),
            ("key_policies", json!(["dev"]), "needs the keys scope"),
            ("accounts", json!({"codex": ["*"]}), "does not allow provider"),
            ("aliases", json!({"fast": "codex/gpt"}), "does not allow"),
            ("limits", json!({"requests_per_minute": 0}), "at least 1"),
        ] {
            let mut value_of_policy = serde_json::to_value(&p).unwrap();
            value_of_policy[field] = value;
            let bad: Policy = serde_json::from_value(value_of_policy).unwrap();
            let err = bad.validate(&known(), &none).unwrap_err().to_string();
            assert!(err.contains(why), "{field}: {err}");
        }
        p.scopes.clear();
        p.normalize();
        assert_eq!(p.scopes, vec![Scope::Proxy]);
        assert!(p.validate(&none, &none).is_err());
    }

    #[test]
    fn key_policies_need_the_scope_and_name_each_policy() {
        let none = BTreeSet::new();
        let issuer = |scopes: Vec<Scope>, list: &[&str]| Policy {
            name: "issuer".into(),
            scopes,
            key_policies: list.iter().map(|s| s.to_string()).collect(),
            ..Default::default()
        };
        issuer(vec![Scope::Keys], &["dev"]).validate(&known(), &none).expect("needs no provider or MCP server");
        for (policy, why) in [
            (issuer(vec![Scope::Proxy], &["dev"]), "needs the keys scope"),
            (issuer(vec![Scope::Keys], &[]), "at least one provider"),
            (issuer(vec![Scope::Keys], &["*"]), "not a policy name"),
            (issuer(vec![Scope::Keys], &["../dev"]), "not a policy name"),
            (issuer(vec![Scope::Keys], &["issuer"]), "can't list itself"),
        ] {
            assert!(policy.validate(&known(), &none).unwrap_err().to_string().contains(why), "{why}");
        }
        let with_provider = Policy { providers: vec!["claude".into()], ..issuer(vec![Scope::Keys], &[]) };
        assert!(with_provider.validate(&known(), &none).unwrap_err().to_string().contains("needs key_policies"));

        let mut parsed: Policy = serde_json::from_str(r#"{"name":"issuer","scopes":["keys"],"key_policies":[" Dev ","dev"]}"#).unwrap();
        parsed.normalize();
        assert_eq!(parsed.key_policies, vec!["dev"]);
        assert!(!serde_json::to_string(&Policy::default()).unwrap().contains("key_policies"), "absent from other policies");
    }

    #[test]
    fn only_client_use_can_be_managed_by_a_keys_key() {
        let with = |scopes: Vec<Scope>| Policy { scopes, ..Default::default() };
        assert!(with(vec![Scope::Proxy, Scope::Mcp]).grants_only_client_use());
        for scope in [Scope::Management, Scope::Keys, Scope::Admin] {
            assert!(!with(vec![Scope::Proxy, scope]).grants_only_client_use(), "{scope:?}");
        }
    }
}

#[cfg(test)]
mod example_tests {
    use super::*;

    #[test]
    fn example_policy_parses_and_validates() {
        let raw = include_str!("../examples/policies/devcontainer.toml");
        let mut p: Policy = toml::from_str(raw).unwrap();
        p.normalize();
        let known: BTreeSet<String> = ["claude", "codex", "grok", "opencode-go", "vercel"].iter().map(|s| s.to_string()).collect();
        p.validate(&known, &BTreeSet::new()).unwrap();
        assert_eq!(p.aliases["fast"].list().len(), 2);
    }
}
