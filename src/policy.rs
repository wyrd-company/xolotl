//! Client key policies: which providers and models a key may use, and the
//! names they go by.
//!
//! Every provider has its own path, so a name is only looked up among one
//! provider's models. `renames` gives a model another name there, which its
//! provider's model list shows instead of the model's own. The model's own
//! name keeps working.
//!
//! For a subscription provider, `accounts` names the accounts of its pool
//! that serve the policy's keys. A provider without an entry has none.
//!
//! Whether a model is allowed: the first matching entry of `rules` decides,
//! else the model's `models` switch; a model with neither is allowed unless
//! `deny_other_models` is set.
//!
//! [`from_stored`] reads a stored policy and brings one written by an earlier
//! release to this format.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::keys::{Scope, glob_match};
use crate::limits::Limits;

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
    /// `provider/model` -> the name keys see on the provider's path instead of
    /// the model's own.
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

/// A catalog model of an allowed provider, and what the policy does with it.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Candidate {
    pub provider: String,
    pub model: String,
    pub allowed: bool,
    /// The pattern of the rule that decided; `None` when none matched (the
    /// model's switch or `deny_other_models` decided).
    pub rule: Option<String>,
    /// The name the provider's model list shows it under: its rename, else its
    /// own. `None` if it is denied, or if its name was taken (`taken_by`).
    pub name: Option<String>,
    /// The provider's model that is renamed to the name this one would have had.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub taken_by: Option<String>,
}

/// Why a model can't be used on a provider's path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refused {
    /// The name belongs to another provider.
    NotHere,
    /// The policy doesn't allow the model.
    Denied,
}

/// The model names a policy exposes on one provider's path -> the provider's
/// own name for the model.
pub type Names = BTreeMap<String, String>;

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

/// A name a rename can give.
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

/// Read a stored policy, with what was changed in one that an earlier release
/// wrote: nothing for a current one. The record is not rewritten: a write
/// here could restore it over a newer one, and only saving the policy through
/// [`crate::keys::KeyManager::put_policy`] stores the current form.
pub fn from_stored(mut stored: Map<String, Value>) -> Result<(Policy, Vec<String>)> {
    let mut changes = Vec::new();
    // A record can predate both.
    upgrade_rules(&mut stored, &mut changes)?;
    upgrade_names(&mut stored, &mut changes)?;
    let mut policy: Policy = serde_json::from_value(Value::Object(stored))?;
    policy.normalize();
    policy.validate_egress()?;
    Ok((policy, changes))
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
fn upgrade_rules(stored: &mut Map<String, Value>, changes: &mut Vec<String>) -> Result<()> {
    if !stored.contains_key("allow_models") && !stored.contains_key("deny_models") {
        return Ok(());
    }
    changes.push("allow_models and deny_models are now rules, with accounts for its subscription providers".into());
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
    Ok(())
}

/// Rewrite a record from when providers shared one set of model names:
///
/// - `precedence` and `winners` chose the provider of a shared name, and have
///   no meaning now.
/// - An alias named one or more `provider/model` targets. It becomes a rename
///   of its first target on each provider. A model has one name, so an alias of a model that
///   already has a rename is dropped, and `changes` says so because requests
///   for that name stop working. An alias that is the model's own name gives
///   way to any other, as the model's own name works beside a rename.
fn upgrade_names(stored: &mut Map<String, Value>, changes: &mut Vec<String>) -> Result<()> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Targets {
        One(String),
        Many(Vec<String>),
    }
    if stored.remove("precedence").is_some() | stored.remove("winners").is_some() {
        changes.push("precedence and winners are dropped: a model name belongs to one provider".into());
    }
    let Some(aliases) = stored.remove("aliases") else { return Ok(()) };
    changes.push("aliases are now renames".into());
    let aliases: BTreeMap<String, Targets> = serde_json::from_value(aliases).context("aliases")?;
    let mut renames: BTreeMap<String, String> = match stored.remove("renames") {
        Some(renames) => serde_json::from_value(renames).context("renames")?,
        None => BTreeMap::new(),
    };
    let mut own_names = Vec::new();
    for (alias, targets) in aliases {
        let targets = match targets {
            Targets::One(target) => vec![target],
            Targets::Many(targets) => targets,
        };
        let mut providers = BTreeSet::new();
        for target in targets {
            let t = Target::parse(&target).with_context(|| format!("alias {alias:?}: target {target:?} must be provider/model"))?;
            let first = providers.insert(t.provider);
            if first && t.model == alias {
                own_names.push((target, alias.clone()));
                continue;
            }
            if first && !renames.contains_key(&target) {
                renames.insert(target, alias.clone());
            } else {
                changes
                    .push(format!("alias {alias:?} no longer reaches {target}: a model has one name, and a name one model of a provider"));
            }
        }
    }
    // A rename under any name keeps the model's own name working.
    for (target, alias) in own_names {
        renames.entry(target).or_insert(alias);
    }
    stored.insert("renames".into(), serde_json::to_value(renames)?);
    Ok(())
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

    /// Whether `providers` names the provider. It can't be removed while the
    /// policy exists.
    pub fn names_provider(&self, provider: &str) -> bool {
        self.providers.iter().any(|p| p == provider)
    }

    /// `known` lists every provider name the server knows, `mcp` every
    /// configured MCP server.
    pub fn validate(&self, known: &BTreeSet<String>, mcp: &BTreeSet<String>) -> Result<()> {
        anyhow::ensure!(valid_name(&self.name), "policy name must be lowercase letters, digits, '-' or '_' (max 63)");
        self.validate_egress()?;
        anyhow::ensure!(
            !self.providers.is_empty()
                || !self.mcp_servers.is_empty()
                || !self.key_policies.is_empty()
                || (!self.scopes.is_empty() && self.scopes.iter().all(|s| matches!(s, Scope::Management | Scope::Egress | Scope::Budget))),
            "policy must allow at least one provider or MCP server (use * for all), list key_policies, or use only the management, egress or budget scope"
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
        for p in &self.providers {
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
        let mut renamed = BTreeSet::new();
        for (target, name) in &self.renames {
            let t = Target::parse(target).ok_or_else(|| anyhow::anyhow!("rename {target:?} must be provider/model"))?;
            anyhow::ensure!(known.contains(&t.provider), "rename {target:?}: unknown provider {:?}", t.provider);
            anyhow::ensure!(self.allows_provider(&t.provider), "rename {target:?}: the policy does not allow provider {:?}", t.provider);
            anyhow::ensure!(valid_model_name(name), "rename {target:?}: {name:?} is not a valid name");
            anyhow::ensure!(renamed.insert((t.provider.clone(), name)), "two {} models are renamed to {name:?}", t.provider);
        }
        Ok(())
    }

    fn validate_egress(&self) -> Result<()> {
        anyhow::ensure!(
            !self.scopes.contains(&Scope::Egress) || self.grants_only_client_use(),
            "the egress scope cannot be combined with admin, management, keys or budget"
        );
        Ok(())
    }

    pub fn has_scope(&self, scope: Scope) -> bool {
        self.scopes.contains(&scope) || (scope != Scope::Egress && self.scopes.contains(&Scope::Admin))
    }

    /// Whether a `keys` key may manage this policy's keys, when it lists this
    /// policy. Its keys may use the LLM, MCP and forward proxy endpoints.
    /// `management` reaches accounts, `keys` could list wider policies, and
    /// `budget` reads every key's usage and holds its conversations.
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

    /// Whether the model rules allow `provider/model`, whatever `providers`
    /// says: for a model that is on no provider of xolotl's.
    pub fn allows_model_name(&self, provider: &str, model: &str) -> bool {
        self.model_rule(provider, model).0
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

    /// The names on `provider`'s path: each model's rename, else its own name.
    /// A rename takes the name of another model only while the provider lists
    /// the renamed one, so a model it retires gives the name back. A session's
    /// `kept` models are named as if the policy still allowed them.
    pub fn names(&self, provider: &str, catalog: &Catalog, kept: &[Target]) -> Names {
        let usable = |model: &str| self.allows_model_keeping(provider, model, kept);
        let own = catalog.get(provider).into_iter().flatten().filter(|m| usable(m) && self.rename(provider, m).is_none());
        let mut names: Names = own.map(|m| (m.clone(), m.clone())).collect();
        let renamed = self.renames.iter().filter_map(|(target, name)| Some((name, Target::parse(target)?)));
        let listed = |model: &String| catalog.get(provider).is_some_and(|models| models.contains(model));
        let renamed = renamed.filter(|(name, t)| t.provider == provider && usable(&t.model) && (listed(&t.model) || !listed(name)));
        names.extend(renamed.map(|(name, t)| (name.clone(), t.model)));
        names
    }

    /// Resolve a model requested on `provider`'s path: a name of
    /// [`Policy::names`], else the provider's own name for a model the policy
    /// allows or the session keeps, with or without `<provider>/` in front.
    /// The provider needn't list that model, but a name that belongs elsewhere
    /// is refused here rather than left to the provider: one another provider
    /// lists or has in front, or one the policy made up for a model that isn't
    /// here. A model the policy renames on this provider is here, listed or not.
    pub fn lookup(&self, provider: &str, catalog: &Catalog, kept: &[Target], requested: &str) -> Result<Target, Refused> {
        let target = |model: &str| Target { provider: provider.to_string(), model: model.to_string() };
        if let Some(model) = self.names(provider, catalog, kept).get(requested) {
            return Ok(target(model));
        }
        let own = requested.strip_prefix(provider).and_then(|m| m.strip_prefix('/'));
        let model = own.unwrap_or(requested);
        let here = catalog.get(provider).is_some_and(|models| models.contains(model)) || self.rename(provider, model).is_some();
        if own.is_none() && !here {
            let elsewhere = catalog
                .iter()
                .filter(|(p, _)| *p != provider)
                .any(|(p, models)| models.contains(model) || model.strip_prefix(p.as_str()).is_some_and(|m| m.starts_with('/')));
            if elsewhere || self.renames.values().any(|name| name == model) {
                return Err(Refused::NotHere);
            }
        }
        if !self.allows_model_keeping(provider, model, kept) {
            return Err(Refused::Denied);
        }
        Ok(target(model))
    }

    /// Every catalog model of an allowed provider, allowed or not, with the
    /// name its provider's model list shows it under.
    pub fn candidates(&self, catalog: &Catalog) -> Vec<Candidate> {
        let mut out = Vec::new();
        for (provider, models) in catalog.iter().filter(|(p, _)| self.allows_provider(p)) {
            let names = self.names(provider, catalog, &[]);
            for model in models {
                let (allowed, rule) = self.model_rule(provider, model);
                // The name this model asks for, and the model that has it.
                let wanted = self.rename(provider, model).unwrap_or(model);
                let holder = names.get(wanted).filter(|_| allowed);
                out.push(Candidate {
                    provider: provider.clone(),
                    model: model.clone(),
                    allowed,
                    rule: rule.map(str::to_string),
                    name: holder.filter(|m| *m == model).map(|_| wanted.to_string()),
                    taken_by: holder.filter(|m| *m != model).cloned(),
                });
            }
        }
        out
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

    fn names(p: &Policy, provider: &str) -> Vec<(String, String)> {
        p.names(provider, &catalog(), &[]).into_iter().collect()
    }

    fn pairs(list: &[(&str, &str)]) -> Vec<(String, String)> {
        list.iter().map(|(name, model)| (name.to_string(), model.to_string())).collect()
    }

    #[test]
    fn a_provider_has_the_names_of_its_own_allowed_models() {
        let mut p = policy();
        p.rules = vec![Rule::Deny("opencode-go/kimi-*".into())];
        assert_eq!(names(&p, "claude"), pairs(&[("claude-haiku-5-5", "claude-haiku-5-5"), ("claude-opus-5", "claude-opus-5")]));
        assert_eq!(names(&p, "opencode-go"), pairs(&[("claude-haiku-5-5", "claude-haiku-5-5"), ("minimax-m3", "minimax-m3")]));
        p.providers = vec!["claude".into()];
        assert!(names(&p, "opencode-go").is_empty(), "the policy doesn't allow the provider");
    }

    #[test]
    fn a_rename_is_the_models_name_on_its_provider_alone() {
        let mut p = policy();
        for (model, name) in
            [("vercel/kimi-k3", "kimi"), ("opencode-go/kimi-k3", "kimi"), ("vercel/anthropic/claude-opus-5", "claude-opus-5")]
        {
            p.renames.insert(model.into(), name.into());
        }
        p.validate(&known(), &BTreeSet::new()).unwrap();
        assert_eq!(names(&p, "vercel"), pairs(&[("claude-opus-5", "anthropic/claude-opus-5"), ("kimi", "kimi-k3")]));
        assert_eq!(names(&p, "opencode-go")[1], ("kimi".into(), "kimi-k3".into()));
        assert_eq!(names(&p, "claude")[1], ("claude-opus-5".into(), "claude-opus-5".into()));
        let model = |provider: &str, name: &str| p.lookup(provider, &catalog(), &[], name).map(|t| t.model);
        assert_eq!(model("vercel", "claude-opus-5"), Ok("anthropic/claude-opus-5".into()));
        assert_eq!(model("vercel", "anthropic/claude-opus-5"), Ok("anthropic/claude-opus-5".into()), "its own name keeps working");
        assert_eq!(model("claude", "claude-opus-5"), Ok("claude-opus-5".into()));
        assert_eq!(model("claude", "kimi"), Err(Refused::NotHere), "another provider's name");

        // A renamed model is the provider's, even if only another provider lists it.
        assert_eq!(model("claude", "minimax-m3"), Err(Refused::NotHere));
        p.renames.insert("claude/minimax-m3".into(), "mini".into());
        for name in ["mini", "minimax-m3"] {
            assert_eq!(p.lookup("claude", &catalog(), &[], name).map(|t| t.qualified()), Ok("claude/minimax-m3".into()), "{name}");
        }
        p.renames.remove("claude/minimax-m3");

        // A model the provider no longer lists takes no name from one it does.
        p.renames.insert("claude/retired".into(), "claude-haiku-5-5".into());
        p.renames.insert("claude/unlisted".into(), "new".into());
        let claude = p.names("claude", &catalog(), &[]);
        assert_eq!((claude["claude-haiku-5-5"].as_str(), claude["new"].as_str()), ("claude-haiku-5-5", "unlisted"));
        p.renames.insert("claude/claude-haiku-5-5".into(), "haiku".into());
        assert_eq!(
            p.lookup("claude", &catalog(), &[], "claude-haiku-5-5").map(|t| t.model),
            Ok("claude-haiku-5-5".into()),
            "nor the own name of a renamed one"
        );
        p.renames.remove("claude/claude-haiku-5-5");

        // A rename takes the name of another model, and allows nothing.
        p.renames.insert("opencode-go/minimax-m3".into(), "claude-haiku-5-5".into());
        let go = p.names("opencode-go", &catalog(), &[]);
        assert_eq!((go.len(), go["claude-haiku-5-5"].as_str()), (2, "minimax-m3"));
        p.rules = vec![Rule::Deny("minimax-*".into())];
        assert_eq!(p.names("opencode-go", &catalog(), &[])["claude-haiku-5-5"], "claude-haiku-5-5", "a denied model takes no name");
    }

    #[test]
    fn a_model_is_looked_up_on_one_provider() {
        let mut p = policy();
        p.rules = vec![Rule::Deny("claude-opus-*".into())];
        let find = |provider: &str, name: &str| p.lookup(provider, &catalog(), &[], name).map(|t| t.qualified());
        for name in ["claude-haiku-5-5", "claude/claude-haiku-5-5"] {
            assert_eq!(find("claude", name), Ok("claude/claude-haiku-5-5".into()));
        }
        assert_eq!(find("claude", "claude-new"), Ok("claude/claude-new".into()), "the provider needn't list it");
        assert_eq!(find("vercel", "vercel/openai/gpt-6"), Ok("vercel/openai/gpt-6".into()));
        for name in ["claude-opus-5", "claude/claude-opus-5"] {
            assert_eq!(find("claude", name), Err(Refused::Denied));
        }
        for name in ["gpt-6-codex", "codex/gpt-6-codex", "codex/unlisted", "kimi-k3"] {
            assert_eq!(find("claude", name), Err(Refused::NotHere), "{name}");
        }
    }

    #[test]
    fn candidates_say_what_happens_to_every_model() {
        let mut p = policy();
        p.providers = vec!["claude".into(), "opencode-go".into()];
        p.rules = vec![Rule::Allow("claude-*".into()), Rule::Allow("minimax-*".into()), Rule::Deny("opencode-go/kimi-*".into())];
        p.renames.insert("opencode-go/minimax-m3".into(), "claude-haiku-5-5".into());
        p.renames.insert("claude/claude-opus-5".into(), "opus".into());
        let candidates = p.candidates(&catalog());
        let rows: Vec<_> = candidates
            .iter()
            .map(|c| (c.provider.as_str(), c.model.as_str(), c.allowed, c.name.as_deref(), c.taken_by.as_deref()))
            .collect();
        assert_eq!(
            rows,
            [
                ("claude", "claude-haiku-5-5", true, Some("claude-haiku-5-5"), None),
                ("claude", "claude-opus-5", true, Some("opus"), None),
                ("opencode-go", "claude-haiku-5-5", true, None, Some("minimax-m3")),
                ("opencode-go", "kimi-k3", false, None, None),
                ("opencode-go", "minimax-m3", true, Some("claude-haiku-5-5"), None),
            ],
            "every model of the allowed providers, none of the others"
        );
        assert_eq!(candidates[3].rule.as_deref(), Some("opencode-go/kimi-*"));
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
        p.providers = vec!["nope".into()];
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
        p.validate(&k, &BTreeSet::new()).expect("a name on each provider");
        p.renames.insert("claude/claude-haiku-5-5".into(), "opus".into());
        assert!(p.validate(&k, &BTreeSet::new()).unwrap_err().to_string().contains("two claude models"));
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
                let (p, changes) =
                    from_stored(stored(json!({"name": "a", "providers": ["*"], "allow_models": allow, "deny_models": deny}))).unwrap();
                assert!(!changes.is_empty());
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
    fn names_from_before_providers_had_their_own_become_renames() {
        let (p, changes) = from_stored(stored(json!({
            "name": "a", "providers": ["*"], "precedence": ["vercel"], "winners": {"kimi-k3": "vercel"},
            "renames": {"claude/claude-opus-5": "opus"},
            "aliases": {
                "fast": ["codex/gpt-6-codex", "vercel/kimi-k3", "vercel/anthropic/claude-opus-5"],
                "go": "opencode-go/kimi-k3", "go-too": "opencode-go/kimi-k3", "big": "claude/claude-opus-5",
                "claude-haiku-5-5": "claude/claude-haiku-5-5", "small": "claude/claude-haiku-5-5",
                "minimax-m3": "vercel/minimax-m3",
            },
        })))
        .unwrap();
        assert!(!changes.is_empty());
        p.validate(&known(), &BTreeSet::new()).unwrap();
        let want = [
            ("claude/claude-haiku-5-5", "small"),
            ("claude/claude-opus-5", "opus"),
            ("codex/gpt-6-codex", "fast"),
            ("opencode-go/kimi-k3", "go"),
            ("vercel/kimi-k3", "fast"),
            ("vercel/minimax-m3", "minimax-m3"),
        ];
        // Vercel serves it without listing it, and another provider lists it.
        assert!(p.lookup("vercel", &catalog(), &[], "minimax-m3").is_ok());
        assert_eq!(p.renames, want.into_iter().map(|(m, n)| (m.to_string(), n.to_string())).collect(), "one name per model");

        for (record, why) in [
            (json!({"name": "a", "aliases": {"x": "gpt"}}), "must be provider/model"),
            (json!({"name": "a", "aliases": {"x": 1}}), "aliases"),
            (json!({"name": "a", "aliases": {}, "renames": []}), "renames"),
        ] {
            let err = format!("{:#}", from_stored(stored(record.clone())).unwrap_err());
            assert!(err.contains(why), "{record}: {err}");
        }
    }

    #[test]
    fn a_migrated_policy_passes_validation() {
        let (p, _) = from_stored(stored(json!({"name": "a", "providers": ["claude", "vercel"], "deny_models": ["x"]}))).unwrap();
        p.validate(&known(), &BTreeSet::new()).unwrap();
    }

    #[test]
    fn a_current_policy_is_read_as_it_is() {
        let record = json!({"name": "a", "providers": ["*"], "rules": [{"allow": "x"}], "deny_other_models": true});
        let (p, changes) = from_stored(stored(record)).unwrap();
        assert!(changes.is_empty());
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
    fn a_kept_model_outlasts_its_exclusion_under_its_name() {
        for (how, mut p) in excluding_opus() {
            p.renames.insert("claude/claude-opus-5".into(), "opus".into());
            let kept = [opus()];
            let find = |kept: &[Target], name: &str| p.lookup("claude", &catalog(), kept, name);
            for name in ["claude-opus-5", "claude/claude-opus-5"] {
                assert_eq!(find(&[], name), Err(Refused::Denied), "{how} excludes it");
                assert_eq!(find(&kept, name), Ok(opus()), "{how}: kept");
            }
            assert!(find(&[], "opus").is_err(), "{how}");
            assert_eq!(find(&kept, "opus"), Ok(opus()), "{how}: its rename");
            let mut names = p.names("claude", &catalog(), &kept);
            assert_eq!(names.remove("opus").as_deref(), Some("claude-opus-5"));
            assert_eq!(names, p.names("claude", &catalog(), &[]), "{how}: the other names are as they were");
        }
    }

    #[test]
    fn keeping_a_model_allows_nothing_else() {
        let mut p = policy();
        p.rules = vec![Rule::Deny("claude/*".into())];
        assert_eq!(p.lookup("claude", &catalog(), &[opus()], "claude-haiku-5-5"), Err(Refused::Denied), "another excluded model");
        assert!(!p.allows_model_keeping("claude", "claude-haiku-5-5", &[opus()]));
        p.providers = vec!["codex".into(), "opencode-go".into()];
        assert!(!p.allows_model_keeping("claude", "claude-opus-5", &[opus()]), "a provider the policy no longer allows is not kept");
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
            ("renames", json!({"codex/gpt": "fast"}), "does not allow"),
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
        assert_eq!(p.renames["vercel/moonshotai/kimi-k3"], "kimi-k3");
    }
}
