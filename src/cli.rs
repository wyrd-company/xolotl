//! Command-line interface. `serve` runs the server; every other command talks
//! to a running server's admin API (`XOLOTL_URL`, `XOLOTL_ADMIN_TOKEN`).

use std::io::{IsTerminal, Read};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use clap::{Args, Parser, Subcommand};
use serde_json::{Value, json};

use crate::catalog::ModelCatalog;
use crate::config::Config;
use crate::db::Db;
use crate::gateway::Gateway;
use crate::keys::KeyManager;
use crate::limits::Limiter;
use crate::secrets::Secrets;
use crate::server::{self, AppState};
use crate::subscription::{SubProvider, Subscriptions};
use crate::telemetry;
use crate::vault::VaultClient;

#[derive(Parser)]
#[command(name = "xolotl", version, about = "LLM subscription proxy and AI gateway backed by OpenBao")]
pub struct Cli {
    #[command(subcommand)]
    pub command: Command,
}

#[derive(Args, Clone)]
pub struct Remote {
    /// Server base URL.
    #[arg(long, env = "XOLOTL_URL", default_value = "http://127.0.0.1:8317", global = true)]
    url: String,
    /// Admin token (the vault `admin` secret's token, or an admin-scoped key).
    #[arg(long, env = "XOLOTL_ADMIN_TOKEN", hide_env_values = true, global = true)]
    token: Option<String>,
    /// Print raw JSON.
    #[arg(long, global = true)]
    json: bool,
}

#[derive(Subcommand)]
pub enum Command {
    /// Run the proxy server.
    Serve {
        #[arg(long, short, env = "XOLOTL_CONFIG")]
        config: Option<PathBuf>,
    },
    /// Validate a configuration file and print it with credentials redacted.
    CheckConfig {
        #[arg(long, short, env = "XOLOTL_CONFIG")]
        config: Option<PathBuf>,
    },
    /// Manage downstream client keys.
    Keys {
        #[command(flatten)]
        remote: Remote,
        #[command(subcommand)]
        cmd: KeysCmd,
    },
    /// Manage client key policies (provider/model access, precedence, aliases).
    Policies {
        #[command(flatten)]
        remote: Remote,
        #[command(subcommand)]
        cmd: PoliciesCmd,
    },
    /// Show the model catalog discovered from all providers.
    Models {
        #[command(flatten)]
        remote: Remote,
        /// Re-discover before printing.
        #[arg(long)]
        refresh: bool,
        /// Include metadata in JSON output (default JSON stays provider -> model names).
        #[arg(long)]
        metadata: bool,
    },
    /// Manage subscription accounts.
    Accounts {
        #[command(flatten)]
        remote: Remote,
        #[command(subcommand)]
        cmd: AccountsCmd,
    },
    /// Log in subscription accounts.
    Auth {
        #[command(flatten)]
        remote: Remote,
        #[command(subcommand)]
        cmd: AuthCmd,
    },
    /// Manage gateway provider credentials.
    Providers {
        #[command(flatten)]
        remote: Remote,
        #[command(subcommand)]
        cmd: ProvidersCmd,
    },
    /// Inspect the MCP gateway's upstream servers and set their credentials.
    Mcp {
        #[command(flatten)]
        remote: Remote,
        #[command(subcommand)]
        cmd: McpCmd,
    },
    /// Show request/token usage from the request log.
    Usage {
        #[command(flatten)]
        remote: Remote,
        /// client, account, provider or model.
        #[arg(long, default_value = "client")]
        group_by: String,
        /// Look-back window, e.g. 1h, 24h, 7d.
        #[arg(long, default_value = "24h")]
        since: String,
        /// Only this client ("" for the admin token).
        #[arg(long)]
        client: Option<String>,
        /// Only this account ("" for gateway requests).
        #[arg(long)]
        account: Option<String>,
        /// Only this provider.
        #[arg(long)]
        provider: Option<String>,
        /// Only this model ("" for requests without one).
        #[arg(long)]
        model: Option<String>,
    },
    /// Reload keys and accounts from the vault.
    Reload {
        #[command(flatten)]
        remote: Remote,
    },
}

#[derive(Subcommand)]
pub enum KeysCmd {
    /// Issue a key into the vault at keys/<policy>/<name>. The key is never
    /// printed; the client reads it from the vault with its own Vault policy.
    /// A name with a live key reports that it exists and changes nothing.
    Issue {
        #[arg(long)]
        policy: String,
        #[arg(long)]
        name: String,
        #[arg(long, default_value = "")]
        description: String,
        /// Expire after this long, e.g. 30d.
        #[arg(long)]
        ttl: Option<String>,
    },
    List,
    /// Write a new key for `<policy>/<name>`.
    Rotate {
        id: String,
        /// Keep the old key valid this long, e.g. 1h.
        #[arg(long)]
        grace: Option<String>,
    },
    /// Revoke `<policy>/<name>`: writes a marker and destroys old versions.
    /// Safe to repeat on a key that is already revoked or gone.
    Revoke {
        id: String,
    },
    Enable {
        id: String,
    },
    Disable {
        id: String,
    },
}

#[derive(Subcommand)]
pub enum PoliciesCmd {
    List,
    Get {
        name: String,
    },
    /// Create or replace a policy from a JSON or TOML file.
    Put {
        file: PathBuf,
    },
    Delete {
        name: String,
    },
    /// Show the model names the policy exposes and where they route.
    View {
        name: String,
    },
}

#[derive(Subcommand)]
pub enum AccountsCmd {
    List {
        #[arg(long, value_enum)]
        provider: Option<SubProvider>,
    },
    Enable {
        id: String,
    },
    Disable {
        id: String,
    },
    /// Clear cooldown and auth-failure state.
    Reset {
        id: String,
    },
    Remove {
        id: String,
    },
    /// Higher priority accounts are used first.
    Priority {
        id: String,
        priority: i64,
    },
    /// Fetch usage from the provider now.
    Usage {
        id: String,
    },
    /// Import `~/.codex/auth.json` or `~/.claude/.credentials.json`. The local
    /// CLI should stop using that login afterwards (refresh tokens rotate).
    Import {
        #[arg(value_enum)]
        provider: SubProvider,
        file: PathBuf,
        #[arg(long)]
        label: Option<String>,
    },
    /// Add an API-key account (OpenCode Go). Reads the key from stdin.
    AddKey {
        #[arg(long, value_enum, default_value = "opencode-go")]
        provider: SubProvider,
        #[arg(long)]
        label: Option<String>,
    },
    /// Add a provider account: an API-key upstream that clients address as
    /// `<name>/<model>` and `/<name>/...`. Reads the key from stdin.
    AddProvider {
        name: String,
        #[arg(long, value_enum)]
        kind: ProviderKindArg,
        /// Required for openai-compatible.
        #[arg(long)]
        base_url: Option<String>,
        /// The server needs no key.
        #[arg(long)]
        no_auth: bool,
        /// Extra static header sent upstream, as `Name=value`. Repeatable.
        #[arg(long = "header", value_parser = parse_header)]
        headers: Vec<(String, String)>,
    },
    /// Remove a provider account added at runtime, with its key. Refused
    /// while a policy names the provider.
    RemoveProvider {
        name: String,
    },
}

#[derive(Clone, Copy, clap::ValueEnum)]
pub enum ProviderKindArg {
    Anthropic,
    Openai,
    Vercel,
    Mistral,
    OpenaiCompatible,
}

impl From<ProviderKindArg> for crate::accounts::AccountKind {
    fn from(k: ProviderKindArg) -> Self {
        match k {
            ProviderKindArg::Anthropic => Self::Anthropic,
            ProviderKindArg::Openai => Self::Openai,
            ProviderKindArg::Vercel => Self::Vercel,
            ProviderKindArg::Mistral => Self::Mistral,
            ProviderKindArg::OpenaiCompatible => Self::OpenaiCompatible,
        }
    }
}

fn parse_header(s: &str) -> Result<(String, String), String> {
    s.split_once('=')
        .map(|(k, v)| (k.trim().to_string(), v.to_string()))
        .filter(|(k, _)| !k.is_empty())
        .ok_or_else(|| "expected Name=value".into())
}

#[derive(Subcommand)]
pub enum AuthCmd {
    /// Log in a Codex (ChatGPT), Claude or Grok Build (xAI) subscription account.
    Login {
        #[arg(value_enum)]
        provider: SubProvider,
        /// Codex: use the browser/paste flow instead of the device code.
        #[arg(long)]
        browser: bool,
    },
}

#[derive(Subcommand)]
pub enum ProvidersCmd {
    /// Store a gateway provider API key in the vault. Reads the key from stdin.
    SetKey { name: String },
}

#[derive(Subcommand)]
pub enum McpCmd {
    /// List upstream MCP servers: connection, tool count, secret fields.
    Servers,
    /// Add or change a server stored in the vault, from a TOML or JSON file
    /// with `name` and the fields of a `[mcp.servers.<name>]` entry.
    ///
    /// For OAuth servers without a pre-registered client ID, set
    /// `oauth.registration` to auto (default), dynamic, or client-metadata-document.
    Put { file: PathBuf },
    /// Remove a server stored in the vault, with its secrets and login.
    /// Refused while a policy lists it.
    Remove { server: String },
    /// List one server's tools (unfiltered by any policy).
    Tools { server: String },
    /// Re-read tool lists from every server, or from one.
    Refresh { server: Option<String> },
    /// Store a field of a server's vault secret (`mcp/<server>`), used by its
    /// `{field}` header placeholders. Reads the value from stdin.
    SetSecret { server: String, field: String },
    /// Remove a field of a server's vault secret.
    UnsetSecret { server: String, field: String },
    /// Sign in to a server that uses OAuth (`auth = "oauth"`): open the URL
    /// printed, approve, then paste the URL the browser ends on (unless
    /// `server.public_url` lets xolotl finish the login itself).
    Login { server: String },
    /// Forget a server's OAuth tokens.
    Logout { server: String },
    /// Show MCP tool calls from the call log.
    Usage {
        /// client, server or tool.
        #[arg(long, default_value = "server")]
        group_by: String,
        /// Look-back window, e.g. 1h, 24h, 7d.
        #[arg(long, default_value = "24h")]
        since: String,
    },
}

pub async fn run(cli: Cli) -> Result<()> {
    match cli.command {
        Command::Serve { config } => serve(config).await,
        Command::CheckConfig { config } => {
            let cfg = Config::load(config.as_deref())?;
            println!("{}", toml::to_string_pretty(&cfg.redacted())?);
            Ok(())
        }
        Command::Keys { remote, cmd } => keys(Client::new(&remote)?, cmd).await,
        Command::Policies { remote, cmd } => policies(Client::new(&remote)?, cmd).await,
        Command::Models { remote, refresh, metadata } => {
            let c = Client::new(&remote)?;
            if refresh {
                c.post("/admin/catalog/refresh", json!({})).await?;
            }
            if c.json && !metadata {
                return c.print(c.get("/admin/catalog").await?);
            }
            let v = c.get("/admin/catalog/routes").await?;
            if c.json {
                return c.print(v);
            }
            for row in v.as_array().into_iter().flatten() {
                let m: crate::metadata::Resolved = serde_json::from_value(row["metadata"].clone())?;
                let provider = row["provider"].as_str().unwrap_or("?");
                println!("{}/{} · {}", provider, row["model"].as_str().unwrap_or("?"), m.description(provider));
                let age = m.age_secs.map(|s| format!("{s}s old")).unwrap_or_else(|| "config / no fetch".into());
                println!("  source: {} · {age}", m.source.as_deref().unwrap_or("unknown"));
                println!(
                    "  cache read/write per Mtok: {:?} / {:?}",
                    m.values.cache_read_input_token_cost.map(|p| p * 1e6),
                    m.values.cache_creation_input_token_cost.map(|p| p * 1e6)
                );
                if let Some(e) = m.error {
                    println!("  refresh failed (last good data retained): {e}");
                }
            }
            Ok(())
        }
        Command::Accounts { remote, cmd } => accounts(Client::new(&remote)?, cmd).await,
        Command::Auth { remote, cmd } => auth(Client::new(&remote)?, cmd).await,
        Command::Providers { remote, cmd } => {
            let c = Client::new(&remote)?;
            match cmd {
                ProvidersCmd::SetKey { name } => {
                    let key = read_secret(&format!("API key for {name}: "))?;
                    c.print(c.post(&format!("/admin/providers/{name}/key"), json!({"api_key": key})).await?)
                }
            }
        }
        Command::Mcp { remote, cmd } => mcp(Client::new(&remote)?, cmd).await,
        Command::Usage { remote, group_by, since, client, account, provider, model } => {
            let c = Client::new(&remote)?;
            let secs = parse_duration(&since)?;
            let mut query = form_urlencoded::Serializer::new(String::new());
            query.append_pair("group_by", &group_by).append_pair("since_secs", &secs.to_string());
            for (name, value) in [("client", client), ("account", account), ("provider", provider), ("model", model)] {
                if let Some(value) = value {
                    query.append_pair(name, &value);
                }
            }
            let v = c.get(&format!("/admin/usage?{}", query.finish())).await?;
            if c.json {
                return c.print(v);
            }
            println!("{:<40} {:>8} {:>7} {:>12} {:>12} {:>12}", group_by.to_uppercase(), "REQS", "ERRORS", "INPUT", "OUTPUT", "CACHED");
            for r in v.as_array().into_iter().flatten() {
                println!(
                    "{:<40} {:>8} {:>7} {:>12} {:>12} {:>12}",
                    r["key"].as_str().unwrap_or("-"),
                    r["requests"].as_i64().unwrap_or(0),
                    r["errors"].as_i64().unwrap_or(0),
                    r["input_tokens"].as_i64().unwrap_or(0),
                    r["output_tokens"].as_i64().unwrap_or(0),
                    r["cached_tokens"].as_i64().unwrap_or(0)
                );
            }
            Ok(())
        }
        Command::Reload { remote } => {
            let c = Client::new(&remote)?;
            c.print(c.post("/admin/reload", json!({})).await?)
        }
    }
}

async fn serve(config: Option<PathBuf>) -> Result<()> {
    let cfg = Config::load(config.as_deref())?;
    let vault = VaultClient::new(&cfg.vault)?;
    let secrets: Secrets = Arc::new(vault.clone());

    // OTLP headers (e.g. OpenObserve basic auth) may live in the vault.
    let extra_headers = match secrets.get("telemetry").await {
        Ok(Some(m)) => m.into_iter().filter_map(|(k, v)| v.as_str().map(|s| (k, s.to_string()))).collect(),
        Ok(None) => Default::default(),
        Err(e) => {
            eprintln!("warning: could not read telemetry secret from vault: {e:#}");
            Default::default()
        }
    };
    let guard = telemetry::init(&cfg.telemetry, extra_headers)?;

    let db = Db::open(&cfg.database.path).await?;
    let http = crate::proxy::upstream_client(Duration::from_secs(cfg.server.upstream_timeout_secs))?;

    let keys = Arc::new(KeyManager::new(secrets.clone()));
    let (policies, n) = keys.reload().await.context("loading policies and client keys from the vault")?;
    tracing::info!(policies, keys = n, "loaded policies and client keys");
    let limiter = Arc::new(Limiter::default());
    let n = limiter.seed(&db, crate::db::now()).await.context("loading rate limit counters from the request log")?;
    tracing::debug!(rows = n, "loaded rate limit counters");
    limiter.register_metrics();
    let gateway = Gateway::new(&cfg.gateway, secrets.clone(), http.clone(), db.clone()).with_limiter(limiter.clone());
    let n = gateway.reload().await.context("loading provider accounts from the vault")?;
    tracing::info!(config = cfg.gateway.providers.len(), vault = n, "loaded provider accounts");
    let catalog = Arc::new(ModelCatalog::new(cfg.catalog.clone(), gateway.kinds()).with_db(db.clone()).await);
    let gateway = Arc::new(gateway.with_catalog(catalog.clone()));
    let subs = Arc::new(
        Subscriptions::new(cfg.subscription.clone(), db.clone(), secrets.clone(), http.clone())
            .with_catalog(catalog.clone())
            .with_grok_client_version(cfg.catalog.grok_client_version.clone())
            .with_limiter(limiter.clone()),
    );
    let n = subs.sync().await.context("loading accounts from the vault")?;
    tracing::info!(accounts = n, "loaded subscription accounts");

    let mcp = Arc::new(crate::mcp::McpHub::new(&cfg, secrets.clone(), db.clone()));
    let n = mcp.reload().await.context("loading MCP servers from the vault")?;
    tracing::info!(config = cfg.mcp.servers.len(), vault = n, "loaded MCP servers");
    let mut sinks = Vec::new();
    if let Some(ch) = &cfg.export.clickhouse {
        let secret = secrets.get("clickhouse").await.context("reading the clickhouse secret from the vault")?.unwrap_or_default();
        let field = |k: &str| secret.get(k).and_then(|v| v.as_str()).map(str::to_string);
        sinks.push(crate::export::clickhouse::start(ch.clone(), field("user"), field("password"))?);
    }
    if let Some(n) = &cfg.export.nats {
        let secret = secrets.get("nats").await.context("reading the nats secret from the vault")?;
        sinks.push(crate::export::nats::start(n.clone(), secret).await.context("starting the NATS export")?);
    }
    for setting in cfg.export.ignored() {
        tracing::warn!(
            setting,
            "ignored: the export no longer cuts bodies or drops rows; exchanges wait in the export spool (export.spool_dir, export.spool_mb)"
        );
    }
    let export = if sinks.is_empty() {
        None
    } else {
        let dir = cfg.export.spool_dir(&cfg.database.path);
        let limit = cfg.export.spool_mb.saturating_mul(1024 * 1024);
        Some(crate::export::Exporter::new(&dir, limit, sinks).with_context(|| format!("opening the export spool {}", dir.display()))?)
    };
    let state = AppState {
        cfg: Arc::new(cfg),
        db,
        secrets,
        keys,
        subs,
        gateway,
        catalog,
        vault: Some(vault),
        sessions: Default::default(),
        mcp,
        limiter,
        export: export.clone(),
    };
    server::spawn_background(state.clone());
    let subs = state.subs.clone();
    let mcp = state.mcp.clone();
    let result = server::serve(state).await;
    if let Some(export) = export {
        export.shutdown().await;
    }
    // Last chance to save refreshed credentials whose vault write failed.
    if subs.unsaved_count() > 0 {
        let left = subs.flush_unsaved().await;
        if left > 0 {
            tracing::error!(
                accounts = left,
                "shutting down with refreshed credentials not saved to the vault; those accounts will need to log in again"
            );
        }
    }
    let left = mcp.flush_on_shutdown().await;
    if left > 0 {
        tracing::error!(
            servers = left,
            "shutting down with refreshed MCP OAuth credentials not saved to the vault; those servers will need to sign in again"
        );
    }
    guard.shutdown();
    result
}

fn key_path(id: &str) -> Result<String> {
    let (policy, name) = id.split_once('/').context("key id must be <policy>/<name>")?;
    Ok(format!("/admin/keys/{policy}/{name}"))
}

async fn keys(c: Client, cmd: KeysCmd) -> Result<()> {
    match cmd {
        KeysCmd::Issue { policy, name, description, ttl } => {
            let ttl_secs = ttl.as_deref().map(parse_duration).transpose()?;
            let v =
                c.post("/admin/keys", json!({"policy": policy, "name": name, "description": description, "ttl_secs": ttl_secs})).await?;
            if c.json {
                return c.print(v);
            }
            println!("{}", issue_summary(&v));
            println!("vault:  <mount>/<prefix>/{}  (field api_key)", v["vault_path"].as_str().unwrap_or(""));
            Ok(())
        }
        KeysCmd::List => {
            let v = c.get("/admin/keys").await?;
            if c.json {
                return c.print(v);
            }
            println!(
                "{:<36} {:<16} {:<9} {:<17} {:<17} {:<44} DESCRIPTION",
                "CLIENT", "POLICY", "STATE", "ROTATED", "EXPIRES", "USAGE (REQ/MIN REQ/DAY TOK/MIN TOK/DAY)"
            );
            for k in v.as_array().into_iter().flatten() {
                println!(
                    "{:<36} {:<16} {:<9} {:<17} {:<17} {:<44} {}",
                    k["client_id"].as_str().unwrap_or(""),
                    k["policy"].as_str().unwrap_or(""),
                    if k["disabled"].as_bool().unwrap_or(false) { "disabled" } else { "active" },
                    fmt_rfc3339(k.get("rotated_at").filter(|v| !v.is_null()).or(k.get("created_at"))),
                    fmt_rfc3339(k.get("expires_at")),
                    fmt_key_usage(k),
                    k["description"].as_str().unwrap_or("")
                );
            }
            Ok(())
        }
        KeysCmd::Rotate { id, grace } => {
            let grace_secs = grace.as_deref().map(parse_duration).transpose()?.unwrap_or(0);
            c.print(c.post(&format!("{}/rotate", key_path(&id)?), json!({"grace_secs": grace_secs})).await?)
        }
        KeysCmd::Revoke { id } => {
            let v = c.delete(&key_path(&id)?).await?;
            if c.json {
                return c.print(v);
            }
            println!("{}", revoke_summary(&v));
            Ok(())
        }
        KeysCmd::Enable { id } => c.print(c.post(&format!("{}/enable", key_path(&id)?), json!({})).await?),
        KeysCmd::Disable { id } => c.print(c.post(&format!("{}/disable", key_path(&id)?), json!({})).await?),
    }
}

fn issue_summary(v: &Value) -> String {
    let id = v["client_id"].as_str().unwrap_or("");
    match v["status"].as_str() {
        Some("exists") => format!("exists {id}: a live key has this name, and it was not changed"),
        _ => format!("issued {id}"),
    }
}

fn revoke_summary(v: &Value) -> String {
    let id = v["revoked"].as_str().unwrap_or("");
    match v["status"].as_str() {
        Some("already_revoked") => format!("already revoked {id}"),
        Some("absent") => format!("no key {id}"),
        _ => format!("revoked {id}"),
    }
}

/// A warning per stored policy that did not load, from the status response.
fn unloaded_policy_lines(status: &Value) -> Vec<String> {
    status["unloaded_policies"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|p| {
            format!(
                "warning: policy {} did not load, and its keys get 401: {}",
                p["name"].as_str().unwrap_or("?"),
                p["error"].as_str().unwrap_or("unknown error")
            )
        })
        .collect()
}

/// A line per warning in the answer to saving a policy.
fn warning_lines(saved: &Value) -> Vec<String> {
    saved["warnings"].as_array().into_iter().flatten().filter_map(Value::as_str).map(|w| format!("warning: {w}")).collect()
}

/// A line per subscription provider in a policy view, with the accounts it can use.
fn account_lines(view: &Value) -> Vec<String> {
    if view.get("accounts").is_some_and(Value::is_null) {
        return vec!["could not read the accounts".to_string()];
    }
    view["accounts"]
        .as_object()
        .into_iter()
        .flatten()
        .map(|(provider, ids)| {
            let ids: Vec<&str> = ids.as_array().into_iter().flatten().filter_map(Value::as_str).collect();
            format!("{provider:<14} {}", if ids.is_empty() { "no accounts".to_string() } else { ids.join(", ") })
        })
        .collect()
}

async fn policies(c: Client, cmd: PoliciesCmd) -> Result<()> {
    match cmd {
        PoliciesCmd::List => {
            let v = c.get("/admin/policies").await?;
            // On stderr, so `--json` keeps its shape and still shows them.
            match c.get("/admin/status").await {
                Ok(status) => unloaded_policy_lines(&status).iter().for_each(|line| eprintln!("{line}")),
                Err(e) => eprintln!("warning: could not check for policies that did not load: {e:#}"),
            }
            if c.json {
                return c.print(v);
            }
            println!("{:<20} {:<36} {:<24} DESCRIPTION", "NAME", "PROVIDERS", "SCOPES");
            for p in v.as_array().into_iter().flatten() {
                let join =
                    |k: &str| p[k].as_array().map(|a| a.iter().filter_map(Value::as_str).collect::<Vec<_>>().join(",")).unwrap_or_default();
                println!(
                    "{:<20} {:<36} {:<24} {}",
                    p["name"].as_str().unwrap_or(""),
                    join("providers"),
                    join("scopes"),
                    p["description"].as_str().unwrap_or("")
                );
            }
            Ok(())
        }
        PoliciesCmd::Get { name } => c.print(c.get(&format!("/admin/policies/{name}")).await?),
        PoliciesCmd::Put { file } => {
            let raw = std::fs::read_to_string(&file).with_context(|| format!("reading {}", file.display()))?;
            let policy: Value = if file.extension().is_some_and(|e| e == "toml") {
                serde_json::to_value(toml::from_str::<toml::Value>(&raw)?)?
            } else {
                serde_json::from_str(&raw)?
            };
            let name = policy["name"].as_str().context("policy needs a name")?.to_string();
            let saved = c.put(&format!("/admin/policies/{name}"), policy).await?;
            warning_lines(&saved).iter().for_each(|line| eprintln!("{line}"));
            c.print(saved)
        }
        PoliciesCmd::Delete { name } => c.print(c.delete(&format!("/admin/policies/{name}")).await?),
        PoliciesCmd::View { name } => {
            let v = c.get(&format!("/admin/policies/{name}/view")).await?;
            if c.json {
                return c.print(v);
            }
            println!("{:<44} {:<56} {:<36} TRANSLATED", "MODEL", "ROUTES TO", "NATIVE");
            for m in v["models"].as_array().into_iter().flatten() {
                let list = |k: &str| {
                    m[k].as_array().map(|a| a.iter().filter_map(Value::as_str).collect::<Vec<_>>().join(", ")).unwrap_or_default()
                };
                let name = if m["alias"].as_bool().unwrap_or(false) {
                    format!("{} (alias)", m["name"].as_str().unwrap_or(""))
                } else {
                    m["name"].as_str().unwrap_or("").to_string()
                };
                println!("{:<44} {:<56} {:<36} {}", name, list("targets"), list("endpoints"), list("translated_endpoints"));
            }
            let accounts = account_lines(&v);
            if !accounts.is_empty() {
                println!("\nACCOUNTS");
                accounts.iter().for_each(|line| println!("  {line}"));
            }
            let tools: Vec<&str> = v["tools"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
            if v["mcp_servers"].as_array().is_some_and(|a| !a.is_empty()) {
                println!("\nMCP TOOLS ({})", tools.len());
                for t in tools {
                    println!("  {t}");
                }
            }
            Ok(())
        }
    }
}

async fn mcp(c: Client, cmd: McpCmd) -> Result<()> {
    match cmd {
        McpCmd::Servers => {
            let v = c.get("/admin/mcp/servers").await?;
            if c.json {
                return c.print(v);
            }
            println!("{:<20} {:<20} {:<7} {:<10} {:>6} {:<24} URL", "NAME", "NAMESPACE", "SOURCE", "STATE", "TOOLS", "SECRET FIELDS");
            for s in v.as_array().into_iter().flatten() {
                let fields: Vec<String> = s["secret_fields"]
                    .as_object()
                    .into_iter()
                    .flatten()
                    .map(|(k, set)| if set.as_bool() == Some(true) { k.clone() } else { format!("{k} (unset)") })
                    .collect();
                let state = match (s["connected"].as_bool(), s["last_error"].is_string(), s["oauth"]["needs_login"].as_str()) {
                    (_, _, Some(_)) => "SIGN-IN",
                    (_, true, _) => "ERROR",
                    (Some(true), _, _) => "connected",
                    _ => "idle",
                };
                println!(
                    "{:<20} {:<20} {:<7} {:<10} {:>6} {:<24} {}",
                    s["name"].as_str().unwrap_or(""),
                    s["namespace"].as_str().unwrap_or(""),
                    s["source"].as_str().unwrap_or(""),
                    state,
                    s["tools"].as_u64().unwrap_or(0),
                    if fields.is_empty() { "-".to_string() } else { fields.join(",") },
                    s["url"].as_str().unwrap_or("")
                );
                if let Some(reason) = s["oauth"]["needs_login"].as_str() {
                    println!("    OAuth: {reason}; run `xolotl mcp login {}`", s["name"].as_str().unwrap_or(""));
                } else if let Some(e) = s["last_error"].as_str() {
                    println!("    {e}");
                }
            }
            Ok(())
        }
        McpCmd::Put { file } => {
            let raw = std::fs::read_to_string(&file).with_context(|| format!("reading {}", file.display()))?;
            let def: Value = if file.extension().is_some_and(|e| e == "toml") {
                serde_json::to_value(toml::from_str::<toml::Value>(&raw)?)?
            } else {
                serde_json::from_str(&raw)?
            };
            let name = def["name"].as_str().context("the server needs a name")?.to_string();
            let servers = c.get("/admin/mcp/servers").await?;
            let existing = servers.as_array().into_iter().flatten().find(|s| s["name"] == name.as_str());
            match existing.map(|s| s["source"].as_str().unwrap_or("")) {
                Some("config") => anyhow::bail!("{name} is defined in the config file; change it there"),
                Some(_) => c.print(c.put(&format!("/admin/mcp/servers/{name}"), def).await?),
                None => c.print(c.post("/admin/mcp/servers", def).await?),
            }
        }
        McpCmd::Remove { server } => c.print(c.delete(&format!("/admin/mcp/servers/{server}")).await?),
        McpCmd::Tools { server } => {
            let v = c.get(&format!("/admin/mcp/servers/{server}/tools")).await?;
            if c.json {
                return c.print(v);
            }
            for t in v.as_array().into_iter().flatten() {
                let desc = t["description"].as_str().unwrap_or("").lines().next().unwrap_or("");
                println!("{:<40} {desc}", t["name"].as_str().unwrap_or(""));
            }
            Ok(())
        }
        McpCmd::Refresh { server: Some(server) } => c.print(c.post(&format!("/admin/mcp/servers/{server}/refresh"), json!({})).await?),
        McpCmd::Refresh { server: None } => c.print(c.post("/admin/mcp/refresh", json!({})).await?),
        McpCmd::SetSecret { server, field } => {
            let value = read_secret(&format!("{field} for {server}: "))?;
            c.print(c.put(&format!("/admin/mcp/servers/{server}/secret"), json!({"fields": {field: value}})).await?)
        }
        McpCmd::UnsetSecret { server, field } => {
            c.print(c.put(&format!("/admin/mcp/servers/{server}/secret"), json!({"fields": {field: null}})).await?)
        }
        McpCmd::Login { server } => {
            let start = c.post(&format!("/admin/mcp/servers/{server}/oauth/start"), json!({})).await?;
            let flow_id = start["flow_id"].as_str().context("server returned no flow id")?.to_string();
            eprintln!("\nOpen this URL in a browser and approve access for xolotl:\n\n  {}\n", start["url"].as_str().unwrap_or(""));
            let done = if start["callback"].as_bool().unwrap_or(false) {
                eprintln!("Waiting for the browser to return to xolotl...");
                loop {
                    tokio::time::sleep(Duration::from_secs(2)).await;
                    let s = c.get(&format!("/admin/mcp/oauth/flows/{flow_id}")).await?;
                    match s["status"].as_str() {
                        Some("pending") => continue,
                        Some("complete") => break s,
                        _ => anyhow::bail!("login failed: {}", s["error"].as_str().unwrap_or("unknown error")),
                    }
                }
            } else {
                eprintln!("The browser then goes to {} and shows an error page;", start["redirect_uri"].as_str().unwrap_or("a local URL"));
                eprint!("paste that page's full URL here: ");
                let mut line = String::new();
                std::io::stdin().read_line(&mut line)?;
                c.post(&format!("/admin/mcp/oauth/flows/{flow_id}/complete"), json!({"redirect_url": line.trim()})).await?
            };
            if c.json {
                return c.print(done);
            }
            println!("Signed in to {server}");
            Ok(())
        }
        McpCmd::Logout { server } => c.print(c.delete(&format!("/admin/mcp/servers/{server}/oauth")).await?),
        McpCmd::Usage { group_by, since } => {
            let secs = parse_duration(&since)?;
            let v = c.get(&format!("/admin/mcp/usage?group_by={group_by}&since_secs={secs}")).await?;
            if c.json {
                return c.print(v);
            }
            println!("{:<50} {:>8} {:>7} {:>10}", group_by.to_uppercase(), "CALLS", "ERRORS", "AVG MS");
            for r in v.as_array().into_iter().flatten() {
                println!(
                    "{:<50} {:>8} {:>7} {:>10.0}",
                    r["key"].as_str().unwrap_or("-"),
                    r["calls"].as_i64().unwrap_or(0),
                    r["errors"].as_i64().unwrap_or(0),
                    r["avg_latency_ms"].as_f64().unwrap_or(0.0)
                );
            }
            Ok(())
        }
    }
}

async fn accounts(c: Client, cmd: AccountsCmd) -> Result<()> {
    match cmd {
        AccountsCmd::List { provider } => {
            let q = provider.map(|p| format!("?provider={p}")).unwrap_or_default();
            let v = c.get(&format!("/admin/accounts{q}")).await?;
            if c.json {
                return c.print(v);
            }
            println!("{:<24} {:<12} {:<30} {:<10} {:<4} {:<12} USAGE", "ID", "PROVIDER", "LABEL", "PLAN", "PRI", "STATE");
            for a in v.as_array().into_iter().flatten() {
                let state = if !a["enabled"].as_bool().unwrap_or(true) {
                    "disabled".to_string()
                } else if a["auth_failed"].as_bool().unwrap_or(false) {
                    "re-login".to_string()
                } else if a["unsaved"].as_bool().unwrap_or(false) {
                    "UNSAVED".to_string()
                } else if a["available"].as_bool().unwrap_or(false) {
                    "ok".to_string()
                } else {
                    format!("cool→{}", fmt_ts(a.get("cooldown_until")))
                };
                let usage = a["usage"]["windows"]
                    .as_array()
                    .map(|ws| {
                        ws.iter()
                            .map(|w| format!("{} {:.0}%", w["name"].as_str().unwrap_or("?"), w["used_percent"].as_f64().unwrap_or(0.0)))
                            .collect::<Vec<_>>()
                            .join(", ")
                    })
                    .unwrap_or_default();
                println!(
                    "{:<24} {:<12} {:<30} {:<10} {:<4} {:<12} {}",
                    a["id"].as_str().unwrap_or(""),
                    a["provider"].as_str().unwrap_or(""),
                    a["label"].as_str().unwrap_or(""),
                    a["plan"].as_str().unwrap_or("-"),
                    a["priority"].as_i64().unwrap_or(0),
                    state,
                    usage
                );
            }
            if provider.is_none() {
                let providers = c.get("/admin/providers").await?;
                println!("\n{:<24} {:<18} {:<8} STATE", "PROVIDER ACCOUNT", "KIND", "SOURCE");
                for p in providers.as_array().into_iter().flatten() {
                    let state = if !p["enabled"].as_bool().unwrap_or(true) {
                        "disabled"
                    } else if p["no_auth"].as_bool().unwrap_or(false) {
                        "ok (no key needed)"
                    } else if p["has_key"].as_bool().unwrap_or(false) {
                        "ok"
                    } else {
                        "no key"
                    };
                    println!(
                        "{:<24} {:<18} {:<8} {}",
                        p["name"].as_str().unwrap_or(""),
                        p["kind"].as_str().unwrap_or(""),
                        p["source"].as_str().unwrap_or(""),
                        state
                    );
                }
            }
            Ok(())
        }
        AccountsCmd::Enable { id } => c.print(c.post(&format!("/admin/accounts/{id}/enable"), json!({})).await?),
        AccountsCmd::Disable { id } => c.print(c.post(&format!("/admin/accounts/{id}/disable"), json!({})).await?),
        AccountsCmd::Reset { id } => c.print(c.post(&format!("/admin/accounts/{id}/reset"), json!({})).await?),
        AccountsCmd::Remove { id } => c.print(c.delete(&format!("/admin/accounts/{id}")).await?),
        AccountsCmd::Priority { id, priority } => {
            c.print(c.post(&format!("/admin/accounts/{id}/priority"), json!({"priority": priority})).await?)
        }
        AccountsCmd::Usage { id } => c.print(c.post(&format!("/admin/accounts/{id}/usage"), json!({})).await?),
        AccountsCmd::Import { provider, file, label } => {
            let raw = std::fs::read_to_string(&file).with_context(|| format!("reading {}", file.display()))?;
            let data: Value = serde_json::from_str(&raw).context("credential file is not JSON")?;
            c.print(c.post("/admin/accounts/import", json!({"provider": provider, "data": data, "label": label})).await?)
        }
        AccountsCmd::AddKey { provider, label } => {
            let key = read_secret(&format!("{provider} API key: "))?;
            c.print(c.post("/admin/accounts/import", json!({"provider": provider, "data": {"api_key": key}, "label": label})).await?)
        }
        AccountsCmd::AddProvider { name, kind, base_url, no_auth, headers } => {
            let api_key = if no_auth { None } else { Some(read_secret(&format!("API key for {name}: "))?) };
            let headers: serde_json::Map<String, Value> = headers.into_iter().map(|(k, v)| (k, Value::String(v))).collect();
            let kind = crate::accounts::AccountKind::from(kind);
            let body =
                json!({"kind": kind, "name": name, "api_key": api_key, "base_url": base_url, "no_auth": no_auth, "headers": headers});
            c.print(c.post("/admin/accounts", body).await?)
        }
        AccountsCmd::RemoveProvider { name } => c.print(c.delete(&format!("/admin/providers/{name}")).await?),
    }
}

async fn auth(c: Client, cmd: AuthCmd) -> Result<()> {
    let AuthCmd::Login { provider, browser } = cmd;
    let start = c.post(&format!("/admin/auth/{provider}/start"), json!({"device": !browser})).await?;
    let flow_id = start["flow_id"].as_str().context("server returned no flow id")?.to_string();
    eprintln!("\n{}\n", start["instructions"].as_str().unwrap_or(""));
    eprintln!("  {}\n", start["url"].as_str().unwrap_or(""));
    if let Some(code) = start["user_code"].as_str() {
        eprintln!("  code: {code}\n");
    }
    let account = if start["needs_code"].as_bool().unwrap_or(false) {
        eprint!("Paste here: ");
        let mut line = String::new();
        std::io::stdin().read_line(&mut line)?;
        c.post(&format!("/admin/auth/flows/{flow_id}/complete"), json!({"code": line.trim()})).await?
    } else {
        eprintln!("Waiting for authorization...");
        loop {
            tokio::time::sleep(Duration::from_secs(3)).await;
            let s = c.get(&format!("/admin/auth/flows/{flow_id}")).await?;
            match s["status"].as_str() {
                Some("pending") => continue,
                Some("complete") => break s,
                _ => anyhow::bail!("login failed: {}", s["error"].as_str().unwrap_or("unknown error")),
            }
        }
    };
    if c.json {
        return c.print(account);
    }
    let id = account["id"].as_str().or(account["account_id"].as_str()).unwrap_or("?");
    let email = account["email"].as_str().unwrap_or("");
    println!("Logged in {provider} account {id} {email}");
    Ok(())
}

fn read_secret(prompt: &str) -> Result<String> {
    let value = if std::io::stdin().is_terminal() {
        rpassword::prompt_password(prompt)?
    } else {
        let mut s = String::new();
        std::io::stdin().read_to_string(&mut s)?;
        s
    };
    let value = value.trim().to_string();
    anyhow::ensure!(!value.is_empty(), "no value provided");
    Ok(value)
}

/// `90`, `30s`, `15m`, `24h`, `7d`.
pub fn parse_duration(s: &str) -> Result<i64> {
    let s = s.trim();
    let (num, mult) = match s.chars().last() {
        Some('s') => (&s[..s.len() - 1], 1),
        Some('m') => (&s[..s.len() - 1], 60),
        Some('h') => (&s[..s.len() - 1], 3600),
        Some('d') => (&s[..s.len() - 1], 86_400),
        Some('w') => (&s[..s.len() - 1], 7 * 86_400),
        _ => (s, 1),
    };
    let n: i64 = num.parse().with_context(|| format!("invalid duration {s:?}"))?;
    Ok(n * mult)
}

fn fmt_rfc3339(v: Option<&Value>) -> String {
    v.and_then(Value::as_str)
        .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
        .map(|d| d.with_timezone(&chrono::Local).format("%Y-%m-%d %H:%M").to_string())
        .unwrap_or_else(|| "-".into())
}

/// A key's consumption per window, as `used/limit` where a limit is set.
/// Under `per = "policy"` the limited windows show the policy's total, marked `(policy)`.
fn fmt_key_usage(k: &Value) -> String {
    let limits = k.get("limits");
    let shared = limits.and_then(|l| l["per"].as_str()) == Some("policy");
    let windows = ["requests_per_minute", "requests_per_day", "tokens_per_minute", "tokens_per_day"];
    let mut parts: Vec<String> = windows
        .iter()
        .map(|w| match limits.and_then(|l| l[*w].as_u64()) {
            Some(limit) => format!("{}/{}", fmt_count(k["limit_usage"][*w].as_u64().unwrap_or(0)), fmt_count(limit)),
            None => fmt_count(k["usage"][*w].as_u64().unwrap_or(0)),
        })
        .collect();
    if shared {
        parts.push("(policy)".into());
    }
    parts.join(" ")
}

/// 1234 -> `1.2k`, 2500000 -> `2.5M`.
fn fmt_count(n: u64) -> String {
    match n {
        0..1_000 => n.to_string(),
        1_000..1_000_000 => format!("{:.1}k", n as f64 / 1e3).replace(".0k", "k"),
        _ => format!("{:.1}M", n as f64 / 1e6).replace(".0M", "M"),
    }
}

fn fmt_ts(v: Option<&Value>) -> String {
    v.and_then(Value::as_i64)
        .and_then(|t| chrono::DateTime::from_timestamp(t, 0))
        .map(|d| d.with_timezone(&chrono::Local).format("%Y-%m-%d %H:%M").to_string())
        .unwrap_or_else(|| "-".into())
}

struct Client {
    http: reqwest::Client,
    url: String,
    token: String,
    json: bool,
}

impl Client {
    fn new(r: &Remote) -> Result<Self> {
        let token = r.token.clone().filter(|t| !t.is_empty()).context("set XOLOTL_ADMIN_TOKEN or pass --token")?;
        Ok(Self {
            http: reqwest::Client::builder().timeout(Duration::from_secs(60)).build()?,
            url: r.url.trim_end_matches('/').to_string(),
            token,
            json: r.json,
        })
    }

    async fn send(&self, req: reqwest::RequestBuilder) -> Result<Value> {
        let resp = req.bearer_auth(&self.token).send().await.with_context(|| format!("connecting to {}", self.url))?;
        let status = resp.status();
        let body: Value = resp.json().await.unwrap_or(Value::Null);
        if !status.is_success() {
            let msg = body.pointer("/error/message").and_then(Value::as_str).map(str::to_string).unwrap_or_else(|| body.to_string());
            anyhow::bail!("{status}: {msg}");
        }
        Ok(body)
    }

    async fn get(&self, path: &str) -> Result<Value> {
        self.send(self.http.get(format!("{}{path}", self.url))).await
    }
    async fn post(&self, path: &str, body: Value) -> Result<Value> {
        self.send(self.http.post(format!("{}{path}", self.url)).json(&body)).await
    }
    async fn put(&self, path: &str, body: Value) -> Result<Value> {
        self.send(self.http.put(format!("{}{path}", self.url)).json(&body)).await
    }
    async fn delete(&self, path: &str) -> Result<Value> {
        self.send(self.http.delete(format!("{}{path}", self.url))).await
    }

    fn print(&self, v: Value) -> Result<()> {
        println!("{}", serde_json::to_string_pretty(&v)?);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn key_answers_say_what_happened() {
        assert_eq!(issue_summary(&json!({"client_id": "a/b", "status": "created"})), "issued a/b");
        assert_eq!(
            issue_summary(&json!({"client_id": "a/b", "status": "exists"})),
            "exists a/b: a live key has this name, and it was not changed"
        );
        assert_eq!(revoke_summary(&json!({"revoked": "a/b", "status": "revoked"})), "revoked a/b");
        assert_eq!(revoke_summary(&json!({"revoked": "a/b", "status": "already_revoked"})), "already revoked a/b");
        assert_eq!(revoke_summary(&json!({"revoked": "a/b", "status": "absent"})), "no key a/b");
    }

    #[test]
    fn unloaded_policies_become_warnings() {
        let status = json!({"unloaded_policies": [{"name": "dev", "error": "unknown field `x`"}, {"name": "ci", "error": "bad"}]});
        assert_eq!(
            unloaded_policy_lines(&status),
            vec![
                "warning: policy dev did not load, and its keys get 401: unknown field `x`",
                "warning: policy ci did not load, and its keys get 401: bad",
            ]
        );
        assert!(unloaded_policy_lines(&json!({"unloaded_policies": []})).is_empty());
        assert!(unloaded_policy_lines(&json!({"version": "older server"})).is_empty());
    }

    #[test]
    fn saved_policy_warnings_become_lines() {
        assert_eq!(warning_lines(&json!({"name": "dev", "warnings": ["one", "two"]})), vec!["warning: one", "warning: two"]);
        assert!(warning_lines(&json!({"name": "dev"})).is_empty());
    }

    #[test]
    fn view_accounts_say_where_there_are_none() {
        let view = json!({"accounts": {"claude": [], "codex": ["codex-a1", "codex-b2"]}});
        assert_eq!(account_lines(&view), vec!["claude         no accounts", "codex          codex-a1, codex-b2"]);
        assert!(account_lines(&json!({"accounts": {}})).is_empty());
        assert!(account_lines(&json!({"policy": "older server"})).is_empty());
        assert_eq!(account_lines(&json!({"accounts": null})), vec!["could not read the accounts"]);
    }

    #[test]
    fn key_usage_columns() {
        assert_eq!(fmt_count(999), "999");
        assert_eq!(fmt_count(1_000), "1k");
        assert_eq!(fmt_count(1_250), "1.2k");
        assert_eq!(fmt_count(2_500_000), "2.5M");
        let usage = json!({"requests_per_minute": 3, "requests_per_day": 40, "tokens_per_minute": 1500, "tokens_per_day": 9000});
        assert_eq!(fmt_key_usage(&json!({"usage": usage})), "3 40 1.5k 9k");
        let limited = json!({
            "usage": usage,
            "limits": {"per": "policy", "requests_per_minute": 60, "tokens_per_day": 2_000_000},
            "limit_usage": {"requests_per_minute": 7, "requests_per_day": 50, "tokens_per_minute": 2000, "tokens_per_day": 12000},
        });
        assert_eq!(fmt_key_usage(&limited), "7/60 40 1.5k 12k/2M (policy)");
    }

    #[test]
    fn durations() {
        assert_eq!(parse_duration("90").unwrap(), 90);
        assert_eq!(parse_duration("15m").unwrap(), 900);
        assert_eq!(parse_duration("7d").unwrap(), 604_800);
        assert!(parse_duration("abc").is_err());
    }

    #[test]
    fn cli_parses() {
        use clap::CommandFactory;
        Cli::command().debug_assert();
    }
}
