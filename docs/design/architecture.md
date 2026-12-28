# Architecture

Xolotl is a single Rust binary (`xolotl`). `xolotl serve` runs the HTTP server; every other subcommand is a CLI client of the server's `/admin` API. The server also serves a web UI at `/` that uses the same API ([Web UI](web-ui.md)).

```
clients (Claude Code, Codex CLI, SDKs, MCP clients, T3Code hubs, xolotl CLI, web UI)
        │  client key (Authorization / x-api-key), or a web UI session
        ▼
  axum router ── authorize (keys + policy) ──┬── subscription pools: codex, claude, grok, opencode-go
        │                                     ├── provider accounts: anthropic, openai, vercel, mistral, openai-compatible
        │                                     └── /mcp code mode ── upstream MCP servers
        ├── OpenBao (KV v2, AppRole): every secret
        ├── SQLite: runtime state, no secrets
        ├── OpenTelemetry (OTLP/HTTP): traces, logs, metrics
        └── ClickHouse (HTTP, optional): requests to accounts and their responses
```

## Accounts

Every upstream credential is an account of one kind ([Accounts and account kinds](accounts.md)). A kind places its accounts in one of two ways:

- **Subscription pools** (`claude`, `codex`, `grok`, `opencode-go`) hold several accounts per provider. Codex, Claude and Grok accounts use OAuth tokens; OpenCode Go accounts use API keys. A request goes to one account chosen by the pool, and fails over to another on quota, auth or transient errors. See [Subscription accounts](subscriptions.md).
- **Provider accounts** have a `kind`: `anthropic`, `openai`, `vercel`, `mistral` or `openai-compatible` (used for llama.cpp). Each is a provider of its own, named by the operator, with one API key in OpenBao at `providers/<name>`, `no_auth`, or (Anthropic and OpenAI in the config file) workload identity federation. They come from the config file (`[gateway.providers.<name>]`) or are added at runtime and stored in OpenBao. Provider names become model prefixes and path prefixes, so names like `v1`, `admin` or `claude` are rejected.

## MCP gateway

`/mcp` is an MCP server whose two tools, `search` and `execute`, give a client code-mode access to the upstream MCP servers in `[mcp.servers]`, limited by its policy. See [MCP gateway](mcp.md).

## Storage

| Store | Holds | Why |
|---|---|---|
| OpenBao, KV v2 under `secret/xolotl/` | admin token, telemetry headers, provider keys, account credentials, MCP servers added at runtime and their secrets, policies, client key records, [what models are trusted with](model-trust.md#trust), the keys of the sources of scores | Secrets stay off disk and out of env vars. Writes that can race use check-and-set. |
| ClickHouse (`export.clickhouse`, optional) | a row for each request of a client key to an account, of any kind: request log fields, the account kind, request and response bodies, the assembled output | Analysis of conversations. Off by default; see [Exchange export](export.md). |
| NATS JetStream (`export.nats`, optional) | the same rows, one message each or in parts, until ClickHouse loads them and the stream's age limit removes them | Rows survive ClickHouse maintenance, and other readers can consume them. Off by default; see [Exchange export](export.md). |
| Export spool (`export.spool_dir`, with an export) | each exchange, whole, from its first byte until every destination has stored it | The export's acceptance boundary: nothing passes xolotl that is not on disk. See [Exchange export](export.md#the-spool). |
| SQLite (`database.path`) | accounts index, cooldowns, usage snapshots, request log and MCP call log, sessions, tool counts and quota-window history (pruned after `retention_days`, default 90), and the last good [scores of models](model-trust.md#scores). An older quota reading can carry forward into retained intervals. | Cheap, frequently changing state. Holds no secrets and is rebuilt from OpenBao if lost. Rate limit counters and the end of each conversation's last request are rebuilt from the request log at startup. |

`src/vault.rs` is the OpenBao client: AppRole login, re-login on 403, KV v2 get/put/list/delete, versioned reads, check-and-set writes and version destroy. It implements the `SecretStore` trait (`src/secrets.rs`); tests use the in-memory `MemoryStore`.

## Request path

One router on one listener (`server.listen`) serves every route: the provider paths, `/models`, `/mcp`, `/v0/management`, `/admin` and the web UI. Access is split by key scope, not by port.

1. `authorize` takes the key from `Authorization` (Bearer or bare), `x-api-key` or `x-management-key`, and resolves it to a principal: client id plus policy. The bootstrap admin token resolves to an unrestricted policy. Without a key, an `/admin` route also accepts a web UI session.
2. The route checks the scope it needs (`proxy`, `mcp`, `management`, `keys`, `budget` or `admin`).
3. A [provider path](routing.md#provider-paths) checks the provider and resolves `model` through the policy, refuses it while its conversation is on [hold](holds.md), counts the request against the policy's [rate limits](limits.md) (429 when one is reached) and sends it to the pool or the provider account. Anything but an LLM request is passed through after the same checks (of `model` when the body is JSON).
4. Responses are relayed as they arrive. `TapStream` (`src/proxy.rs`) reads token usage from the upstream JSON or SSE body on the way through, and `Accounting` writes the request log row and metrics, counts the tokens against the rate limits, and updates the request's session and its key's tool counts, when the response finishes.

## Background tasks

Started by `server::spawn_background`:

| Every | Task |
|---|---|
| 60 s | Reload client keys, policies, provider accounts, MCP servers, the trust document and the keys of the sources of scores from OpenBao; sync accounts (picks up added and removed accounts; keeps the in-memory credentials of accounts it already holds); drop idle rate limit counters, ended holds and conversations quiet for a day |
| `catalog.refresh_secs` (600 s) | Re-discover models from every provider. Then ask the accounts chosen for it for their own lists, and fetch scores when [they are due](model-trust.md#scores) |
| `mcp.tools_refresh_secs` (300 s) | Re-read upstream MCP tool lists (only when MCP servers are configured) |
| 15 s | Retry OpenBao writes of refreshed OAuth credentials that failed: subscription accounts ([details](subscriptions.md#when-the-vault-write-fails)) and MCP server logins |
| `subscription.usage_poll_secs` (300 s) | Poll each enabled account's usage; this also keeps OAuth tokens fresh |
| 24 h | Prune the request log, the MCP call log, sessions, tool counts and quota-window history |

On graceful shutdown the server makes one last attempt to save unsaved credentials, of subscription accounts and of MCP server logins, and logs an error for any that remain.

## Telemetry

`src/telemetry.rs` sets up OTLP/HTTP export of traces, logs and metrics when `telemetry.otlp_endpoint` is set; header values come from OpenBao at `telemetry`. Metrics are listed in [Telemetry](../user/telemetry.md).

## Source layout

| Path | Contents |
|---|---|
| `src/main.rs`, `src/cli.rs` | CLI parsing; `serve` and the admin API client |
| `src/config.rs` | TOML config, defaults, validation |
| `src/server/mod.rs` | Router, auth, provider paths, background tasks |
| `src/server/admin.rs` | `/admin` API used by the CLI and the web UI |
| `src/server/session.rs`, `src/server/ui.rs` | Web UI sign-in and sessions; its static files |
| `ui/` | Web UI source (Vite, React, Tailwind, shadcn/ui) |
| `src/server/management.rs` | T3Code hubs endpoints (`/v0/management/*`) |
| `src/policy.rs` | Policies and model-name resolution |
| `src/holds.rs`, `src/server/budget.rs` | Conversations on hold, and the endpoints of the `budget` scope ([Budget holds](holds.md)) |
| `src/limits.rs` | Rate limits on policies and the consumption counters |
| `src/context/` | Session identity, context accounting, the context lock and tool counts ([Sessions and context](sessions.md)) |
| `src/catalog.rs` | Model catalog and the wire formats models speak |
| `src/trust.rs`, `src/server/trust.rs` | What models are trusted with, and `GET /models` ([Model trust](model-trust.md)) |
| `src/scores/` | Published scores of models: sources, copies, when to fetch, matching |
| `src/keys.rs` | Client keys and policy storage |
| `src/subscription/` | Account pools: `mod.rs` (selection, failover, refresh), `codex.rs`, `claude.rs`, `opencode_go.rs`, `oauth.rs` (PKCE, token errors) |
| `src/accounts.rs` | Account kinds: placement and add methods ([Accounts and account kinds](accounts.md)) |
| `src/gateway.rs` | Provider accounts: config-file and OpenBao sources, requests and passthroughs |
| `src/mcp/` | MCP gateway: `mod.rs` (servers, policy checks, call log), `upstream.rs` (client connections), `oauth.rs` (OAuth logins and token storage), `codemode.rs` (QuickJS sandbox, TypeScript declarations), `server.rs` (the `/mcp` server) |
| `src/proxy.rs` | Header filtering, streaming relay, token usage, error shapes |
| `src/decode/` | Reads whole Messages, Responses, Chat and Code Assist responses for the exchange export |
| `src/db.rs`, `migrations/` | SQLite |
| `src/vault.rs`, `src/secrets.rs` | OpenBao client and the `SecretStore` trait |
| `src/telemetry.rs` | OpenTelemetry setup and metrics |
| `src/export/` | Export of exchanges with accounts to ClickHouse and NATS JetStream ([Exchange export](export.md)) |
