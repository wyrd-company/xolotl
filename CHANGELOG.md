# Changelog

## 0.9.7

### Fixes

- Exported forward-proxy exchanges now fill `cost` and `context_window` from model metadata, matching the usage log. `cost` stays null when capture is incomplete or the model or a token category has no known rate. The export table already has both columns, and rows exported earlier keep them null.

## 0.9.6

### Features

- Each entry of `held_resets` in `GET /admin/usage/accounts` now has `refills`, the windows the reset refills by the names that `windows` uses, and `gives_back_weekly`, whether it gives back a part of the week. Both are `null` for a kind of reset that xolotl doesn't know. The account details in the web UI and `xolotl accounts list` show what each reset refills. See [Connect a budget service](https://wyrd.foo/docs/xolotl/budget-service).

## 0.9.5

### Features

- Added `now_ms` to every holds answer and optional `asked_at_ms` to `Hold` on a monotonic-anchored holds clock that never steps while xolotl runs, so a budget service can translate hold times onto xolotl's clock without comparing clocks across machines, reject a hold as `busy` when a request began at or after `asked_at_ms` (or when `asked_at_ms` is not after xolotl started) while ignoring strictly earlier requests, and wake only matching waiting holds on admission. See [Connect a budget service](https://wyrd.foo/docs/xolotl/budget-service).

## 0.9.4

### Fixes

- Reject gzip bodies with reserved header flags during forward-proxy capture. Export keeps the original bytes and reports a decode error. The proxy still forwards the response as sent.

## 0.9.3

### Features

- Added `GET /models`, which answers which models can do a piece of work, cheapest first. An owner says how far they trust each effort of a model with each work type, on the new **Trust** page under **Models**, with `xolotl models trust` or in `[catalog.trust]`, and can add work types. Scores and the cost of a task come from Artificial Analysis and OpenRouter with keys of your own, set on that page or with `xolotl scores set-key`. They are fetched once a week, and when an account you choose lists a new model. Without a key, models are ordered by list price. The model catalog has moved to **Models → Catalog**. `models` is now a reserved provider name: rename a provider account of that name before you upgrade, because xolotl skips it when it is in OpenBao and doesn't start when it is in the configuration file. See [Choose models for agents](https://wyrd.foo/docs/xolotl/choose-models).

## 0.9.2

### Features

- Added the `budget` scope for a service that divides subscription usage between conversations. A key with it reads the closed usage intervals and each account's latest windows and held resets with their expiry, asks which client key has a given SHA-256, and puts Claude Code and Codex conversations on hold. A held conversation's next request is refused with the reopening time in the form its client stops on. Turns in progress and subagents go on, and holds end 15 seconds after they were last sent. See [Connect a budget service](https://wyrd.foo/docs/xolotl/budget-service).

## 0.9.1

### Features

- Added an admin endpoint for closed five-minute usage intervals. It reports request, token and list-price totals by client key, session, model and pool, with the latest recorded quota window readings for each account at the interval boundary.
- Log intercepted forward-proxy model calls with their session digest, token counts and API list price. Usage totals include them in the Usage screen, `GET /admin/usage` and five-minute intervals, and failed requests can appear among recent errors.

### Fixes

- MCP OAuth sign-in now requires an issuer (`iss`) in the callback when the authorization endpoint and the issuer in its metadata use different origins. Configure the authorization server to return the issuer as specified by RFC 9207.

## 0.9.0

### Breaking

- An LLM request now always names its provider in the URL. The shared URL is gone: `/v1/...` and `/backend-api/codex/...` answer 404. Change the base URL of every client that uses it. 0.8.4 already serves the new paths, so you can do this before the upgrade; from an older release, upgrade to 0.8.4 first or change the URLs when you upgrade.
  
  - Claude Code: `ANTHROPIC_BASE_URL=<xolotl>/claude`.
  - Codex: `base_url = "<xolotl>/codex/v1"` and, if you set it, `model_catalog_url = "<xolotl>/codex/backend-api/codex/models"`.
  - A client set up with a ChatGPT base URL that ends in `/backend-api`: `<xolotl>/codex/backend-api`.
  - Grok: `base_url = "<xolotl>/grok/v1"`.
  - An Anthropic SDK: `<xolotl>/<provider>`, without `/v1`. The provider is `claude` for Claude subscriptions, or the name of a provider account.
  - An OpenAI SDK or an embeddings client: `<xolotl>/<provider>/v1`.
  
  `/mcp`, `/v0/management/` and the web UI stay where they are.
  
  xolotl no longer translates between the Anthropic Messages, OpenAI Responses and Chat Completions formats, and a request never moves to another provider. If a client relied on translation, point it at a provider that speaks its format, or change the format it uses.
  
  Policies name models with `renames` alone, and each rename belongs to its provider, so two providers can give a model the same name. `precedence`, `winners` and `aliases` are gone. Stored policies are converted when xolotl reads them, and an alias becomes a rename of its first target on each provider. Check policies that use aliases:
  
  - A model has one name. An alias is dropped, with a warning in the log, if its model already has a rename or another alias. An alias that only repeats its model's own name gives way without a warning, because that name still works.
  - A renamed model is listed under its new name only. Its own name still works in requests, unless another model on the same provider has been renamed to it. Then `<provider>/<model>` still reaches it.
  - An alias could reach a model that the policy's rules deny. A rename can't. The first rule that matches decides, so change the rule that denies the model, or put an allow rule for `<provider>/<model>` above it.
  - An alias could give the name of a model the provider lists to one it serves without listing it. A rename can't: the listed model keeps its name.
  - An alias no longer falls back to its other targets.
  
  `xolotl policies put` refuses a file that still has a removed field. `translated_endpoints` is gone from the model lists and the admin API. In a policy's view, each entry of `models` has a `provider`, a `name` and a `model` instead of `targets` and `alias`, `taken_by` is the name of a model, and `shared` is gone.

## 0.8.4

### Features

- Every provider now has its own path, such as `/claude`, `/codex` and `/grok`. A client pointed there sees and reaches only that provider's models, so Claude Code is no longer offered Claude models that Vercel resells. The shared URL works as before, and is going away in a later release.
  
  On the paths that already existed, `/opencode-go` and those of provider accounts such as `/vercel`, two things change. `GET /<provider>/v1/models` lists the models your policy allows instead of the provider's whole list. LLM requests there now follow the policy's renames and aliases, and are checked and re-encoded as on the shared URL instead of being forwarded byte for byte.

## 0.8.3

### Fixes

- Populate session keys for Antigravity requests so exchanges can be grouped by conversation.
- Update the `url` dependency to 2.5.9 (with `form_urlencoded` 1.2.3), fixing [RUSTSEC-2026-0592](https://rustsec.org/advisories/RUSTSEC-2026-0592.html) ([GHSA-hrj5-67jp-wqp9](https://github.com/advisories/GHSA-hrj5-67jp-wqp9)), a stack overflow in `Url::origin()` on nested `blob:` URLs.

## 0.8.2

### Fixes

- Fix the Homebrew formula so the tap accepts releases.
- Update the bundled SQLite to 3.54.1, which fixes [CVE-2026-119375](https://nvd.nist.gov/vuln/detail/CVE-2026-119375), and update other Rust and web UI dependencies. TLS connections now [prefer the hybrid post-quantum `X25519MLKEM768` key exchange, with P-384 as the first classical choice](https://github.com/rustls/rustls/releases/tag/v%2F0.23.48), and outbound TLS 1.3 connections [offer a P-384 key share alongside the post-quantum one](https://github.com/rustls/rustls/releases/tag/v%2F0.23.49).
- Building from source requires Rust 1.95, matching the locked dependencies.
- Replace Xolotl's direct use of the unmaintained Chrono date-time library with Jiff while preserving stored timestamps, export formats, and local time display in the CLI.
- A Codex, Claude or OpenCode Go account now returns to rotation on its own once a usage poll shows its quota is no longer exhausted. This fixes accounts that stayed blocked until the old reset time after a successful usage reset, unless an operator selected Retry. With usage polling on, this happens within one polling interval of the provider reporting the reset.

## 0.8.1

### Fixes

- MCP OAuth sign-in now defaults to dynamic registration on private HTTPS deployments when the authorization server supports it. To keep using a private Client ID Metadata Document for a server that can reach it, set `oauth.registration = "client-metadata-document"` for that server.
- NATS export now requires TLS whenever a private CA bundle is configured. For intentionally plaintext servers, remove the CA setting before upgrading. For TLS clusters, list each failover address in the export URL using the name or IP on its certificate.
- The MCP gateway now verifies the issuer of saved OAuth tokens. Sign in again if a server shows **Sign-in needed** because the issuer could not be verified.
- The export spool now frees space as soon as its last reference to a delivered request is removed. This fixes cases where files were gone but still counted toward the spool limit.

## 0.8.0

### Breaking

- The ClickHouse and NATS exports no longer lose request or response data. Every exchange is written to a spool on disk, `export.spool_dir` (by default `export-spool` beside the database), before any of it moves on, and stays there until each destination has stored it, through outages, retries and restarts. Bodies are no longer cut at 4 MiB, and audio, images and non-JSON uploads are kept; a body that is not UTF-8 is stored in base64, with the new `request_encoding` and `response_encoding` columns saying so. When the spool is full (`export.spool_mb`, 4096 by default) or failing, xolotl refuses new requests with 503 instead of losing them. ClickHouse batches are retried until stored instead of dropped after three tries. NATS sends a row too large for one message as parts, which a new ClickHouse part table and the `exchanges_all` view join back. `max_body_bytes` and `queue_mb` are now ignored with a warning. Upgrade note: add the encoding columns to an existing ClickHouse table and set its `non_replicated_deduplication_window`, so a retried batch isn't stored twice; until then xolotl holds the rows and logs the `ALTER TABLE` statements to run. For NATS, add the columns, the part table and the views from the NATS export page, then set `export.nats.schema = 2`; until then a row larger than a message or with a base64 body waits in the spool with an error. Give the spool persistent storage: the container image keeps it on the `/data` volume.

### Fixes

- The MCP gateway reports upstream authentication failures without exposing the upstream challenge. The MCP gateway guide covers method-not-found responses for unsupported capabilities and the Streamable HTTP media types and response limits.

## 0.7.0

### Breaking

- Excluding a model in a policy no longer stops sessions that already used it. To stop those sessions, remove the provider or account from the policy, or revoke and reissue the key; rotating the key keeps its sessions. The policy checks a model when a session first uses it. Once an answer from the model completes, the session keeps it: after a rule, its `models` switch or `deny_other_models` excludes the model, the session goes on using it in any way, with no error. That covers switching away and back, subagents, background requests and compactions, on the same provider and, once it holds a context lock, the same account. A session that never used the model can't use it. This was checked against Claude Code, Codex, Grok and OpenCode. Xolotl now also reads the session ID that the OpenCode client sends (`x-opencode-session-id`), so OpenCode conversations get their own session for the context lock too. A rotated key keeps its sessions; a key revoked and issued again starts with none. Removing a provider or an account from a policy still applies to every session at once. The Policies and client keys page explains it. Upgrade note: sessions running when you upgrade keep a model only from their first completed answer from it on the new version. Excluding a model right after upgrading refuses it to a session that hasn't used it since.
- The web UI Rotate dialog now defaults to no grace period instead of one hour: the old key stops immediately. To keep it working while clients pick up the new key, select a nonzero Grace period before rotating.

### Features

- Add an opt-in authenticated HTTPS forward proxy for Antigravity model traffic, with allowlisted interception, OpenBao-issued certificates and exchange export to NATS and ClickHouse. Other destinations remain encrypted tunnels. Configure the listener, trusted CA and restricted PKI role before enabling it; see the forward proxy documentation. OpenTelemetry reports connections, intercepted requests and certificate issuance through `xolotl.forward_proxy.connections`, `xolotl.forward_proxy.requests` and `xolotl.forward_proxy.certificates`.
- Expand web administration with client key lifecycle, account recovery and diagnostics, policy inspection, MCP server administration and usage, request usage queries, pricing refresh feedback, and deployment reload. Updated task guides include screenshots.
- Allow a management-only policy without model access entries, simplifying policy-based T3 Code hub access.
- Export model pricing refresh outcomes and request pricing misses through OpenTelemetry as `xolotl.pricing.refreshes` and `xolotl.pricing.misses`, distinguishing unmatched models from missing required token rates.

### Fixes

- Build release container images on native amd64 and arm64 runners and publish a verified multi-architecture manifest.
- Keep the gateway running and retry when NATS is unreachable at startup; invalid local configuration still fails fast. A missing stream or mismatched subjects now logs an error instead of stopping startup. The `xolotl.export.connected` gauge reports connection state, not stream validation; check logs for stream errors. Preserve usable model prices when unrelated registry entries are malformed.
- Show subscription login polling errors with recovery controls, and keep imported account identity and model discovery results visible with a discovery retry. Document the feedback and browser recovery steps.

## 0.6.1

### Features

- NATS export: with `[export.nats]`, xolotl publishes each exported exchange to a NATS JetStream stream, and ClickHouse loads the stream with its NATS table engine. Rows published while ClickHouse is down wait in the stream; rows waiting while NATS restarts are held in xolotl's queue and retried until NATS takes them. A row too large for a message has its bodies cut, or is refused and counted. Xolotl checks at startup that the stream exists and takes `xolotl.exchanges.>`. The new NATS export page gives the stream, consumer and table commands, permissions, sizing and alerts. The direct ClickHouse export is unchanged. Building from source needs Rust 1.89.
- Anthropic and OpenAI API accounts: the new provider kinds `anthropic` and `openai` take an API key (personal, project or service account) and serve the same endpoints as Claude and Codex subscription accounts, so a client can use either. An Anthropic account serves `/v1/messages` and `/v1/messages/count_tokens` natively, with the key in `x-api-key` and the subscription OAuth beta flag dropped, so Claude Code requests and their cache breakpoints reach the API unchanged; an OpenAI account serves `/v1/responses` and `/v1/chat/completions` natively. Alias a model to a subscription and an API account to move to the API account when the subscription is at its limit. In the config file, an Anthropic or OpenAI account can authenticate with workload identity federation (`workload_identity`) instead of a key: xolotl exchanges a JWT from a file for a service account access token and renews it before it expires. The Accounts page documents both.
- Provider accounts: a provider is now one more kind of account. Add and remove Vercel, Mistral and OpenAI-compatible providers at runtime, on the web UI's Add account screen or with `xolotl accounts add-provider`, without editing the config file. The Accounts screen lists provider accounts next to pool accounts; the Providers & models screen is now Models. Config-file providers and their stored keys keep working.
- The ClickHouse and NATS exports now cover every kind of account, not only the sessions of subscription accounts: provider accounts (Vercel, Mistral, OpenAI-compatible) and API key accounts are exported too, and so are requests without a session, such as embeddings, OCR and passthroughs. A new `account_kind` column names the kind of the account that served each row. Responses that are not text, such as audio, and passthrough uploads that are not JSON are exported without their bodies. A table made earlier keeps receiving rows without the new column; the ClickHouse and NATS export pages give the `ALTER TABLE` that adds it.

### Fixes

- Codex shows its usage limits when the Codex pool runs out. When every Codex account is cooling down, the 429 now carries the `x-codex-*` usage headers of the account that comes back first. A quota error at the start of a stream keeps the account's usage headers and uses the error shape Codex reads. Before, Codex showed no limits at that point. The Codex client guide explains where Codex gets its limits through xolotl, and why `/status` has none before the first turn.

## 0.6.0

### Breaking

- Let a tool issue client keys without the admin token. A policy with the new `keys` scope lists its `key_policies`; its keys can issue, revoke, disable and list keys under those policies, and reach nothing else. Each change to a key logs the key that acted.
  
  Issuing and revoking are now safe to repeat. `POST /admin/keys` on a name with a live key answers 200 with `status: exists` and no key, where it was a 400, and a new key answers 201 where it was 200, with `status: created`. `DELETE /admin/keys/<policy>/<name>` on a key that is missing or already revoked answers 200, where it was a 404, and its `status` says what it found. Vault failures on both answer 500, where issuing gave a 400 and revoking a 404.
  
  Upgrade note: a script that treats the 400 on a repeated issue, or the 404 on a repeated revoke, as a signal must read `status` instead.
- Track each conversation and keep long ones on the account that holds their prompt cache. Xolotl now identifies the session of every LLM request and records its size against the model's context window, its peak, its turns and its cache hit ratio. They are in the request log, in new metrics, at `GET /admin/sessions` and on the Usage screen. The tools each key calls are at `GET /admin/tools` and on the same screen.
  
  A session whose prompt reaches `sessions.lock_tokens` (default 60 000) now stays on its account and model, past the soft limit and ahead of alias order. The lock breaks on a cooldown, a lost account, a policy or limit change, or `subscription.max_attempts` failed requests in a row.
  
  Upgrade note: a locked session's client now sees a 5xx or a transport error from its account, up to that limit, where it used to fail over. Set `lock_tokens = 0` to keep the old failover.

### Features

- Warn when a policy allows a subscription provider with no accounts. Such a provider looks enabled, but its requests get a 403. `xolotl policies put` and `PUT /admin/policies/{name}` still save the policy and now name each such provider, and the web UI's policy editor shows the same warning. `xolotl policies view` and `GET /admin/policies/{name}/view` list the accounts each subscription provider can use, and say `no accounts` where there are none.
- Ship the binary for Linux arm64 and macOS arm64 as well as Linux x86_64, and install it with `brew install wyrd-company/tools/xolotl`.

### Fixes

- Publish the public docs from docs/user in the wyrd.foo format.
- Keep policies from before 0.4.0 working after an upgrade. Upgrading to 0.4.0 or 0.5.0 disabled every stored policy with `allow_models` or `deny_models`, and its keys got `401 invalid API key`. Such a policy now migrates to `rules` and `accounts` with the same effect when it loads. A stored policy that does not load now shows in `xolotl policies list`, `policies get`, `GET /admin/status` and the web UI, and a valid key refused because of it is logged with its client and policy.
  
  Upgrade note: a policy from before 0.4.0 with neither `allow_models` nor `deny_models` can't be told apart from a current policy that uses no accounts, so it is not migrated. Its keys get a 403 from each subscription provider. To restore access, add `accounts` to the policy, for example `"accounts": {"claude": ["*"]}`, and save it with `xolotl policies put`.

## 0.5.0

### Features

- Expose cached model context and price metadata with overrides, Claude Code context hints and token estimates, API-equivalent usage costs, and an authenticated Codex-native model catalog.

### Fixes

- Show Claude weekly model limits and available Claude and Codex resets; hide internal usage buckets.
- Focus Overview on actionable failures, configured provider health and 24-hour traffic, with account fixes and errors-only Usage links.
- Add a keyboard-accessible repository and issue-reporting link to the web UI sidebar.
- Keep policy and MCP server save actions visible while scrolling, and keep button labels readable before hover and while disabled in both themes.

## 0.4.0

### Features

- Policies choose the accounts each subscription provider may use; a provider without an entry has none. Model rules replace `allow_models` and `deny_models`: one ordered `rules` list of allow and deny globs where the first match decides. Turn single models on or off with the new `models` table; rules win over those switches, and `deny_other_models` sets the rest. Limit requests and tokens per provider and per account. The policy editor lists accounts per provider, edits the rules in order or shows the effective models with overrides, can hide denied models, keeps precedence in the model list, and folds each section.

## 0.3.0

### Features

- Policies can set rate limits: requests and tokens per minute and per day, counted per key or shared by the policy. A request over a limit gets 429 with retry-after in the endpoint's error shape. Consumption shows in `xolotl keys list`, the admin API, the web UI and metrics.
- Narrow usage by client, account, provider or model: `GET /admin/usage` and `xolotl usage` take filters, and selecting a row on the web UI's Usage page narrows the view to it, with the filters kept in the link.
- Show Codex reset credits on the overview and account details.
- The policy editor shows a policy's models as one list: allow or deny each model (or all shown models), filter by provider, sort, rename models inline, add more names with fallbacks, and pick who serves a shared name. Each route shows its provider's account count or key state, and providers without usable accounts are greyed out. Policies gain `renames` (`provider/model` → the name keys see instead of the plain name).
- Add the xolotl emblem: SVG masters and icon derivatives in `brand/`, the emblem in the web UI's sidebar and sign-in card, a favicon, Apple touch icon and web manifest served at the root, and a UI palette that takes its ink and rust from the emblem.
- The web UI has a dark theme. It follows the system color scheme, and a sidebar toggle can pick light or dark.

### Fixes

- Refresh model lists in place and show per-provider discovery status.
- Diagnose uncertain OAuth refreshes, back off retries, and refresh Claude imports with unknown expiry before use.
- Fix OpenCode Go session forwarding, request refusals, and account error diagnostics
- Make account recovery provider-aware, replace API keys in place, and refresh models after recovery.
- Add user documentation, published to wyrd.foo, with a demo of issuing a client key.

## 0.2.0

### Features

- Sign in to the web UI with OpenID Connect (tested with Pocket ID) instead of a password. Configure `[ui.oidc]` (issuer, client ID, redirect URL, admin group) and store the client secret in the vault secret `oidc`; only members of the admin group get a session. `xolotl ui set-password`, `PUT /admin/ui/password` and `POST /admin/session` are removed, and the `ui_password_hash` field of the `admin` secret is no longer read.
- Add an MCP gateway: upstream Streamable HTTP MCP servers from `[mcp.servers]` (several instances of one server with different credentials, header secrets in OpenBao) exposed to clients at `/mcp` as a code-mode MCP server with `search` and `execute` tools. Policies gain the `mcp` scope, `mcp_servers`, `allow_tools` and `deny_tools`. Includes an MCP call log, metrics, `xolotl mcp` commands and an MCP servers page in the web UI.
  
  Upstream servers can use OAuth logins (`auth = "oauth"`, `xolotl mcp login`): discovery, pre-registered clients, client metadata documents or dynamic registration, PKCE, token refresh, with a paste-back or `server.public_url` callback finish.
  
  MCP servers can also be added, changed and removed at runtime from the web UI or `xolotl mcp put` / `remove`; they are stored in OpenBao, and removal is refused while a policy lists the server.
- Add Grok Build (xAI) subscription accounts: `xolotl auth login grok` (device code), token refresh, a `grok` pool on the Responses wire with keepalive rewriting, and the Grok CLI's `/v1/models` shape.

### Fixes

- Fix concurrent AMD64 and ARM64 container builds by separating Cargo caches for each architecture.

## 0.1.0

### Features

- Add an admin web UI at `/`: accounts and logins, policies with a live preview of the names a key sees (including translated endpoints), client keys, provider keys and the model catalog, and usage. Sign in with one password, set with `xolotl ui set-password` and stored as an argon2id hash in OpenBao. New admin endpoints `GET /admin/status`, `GET /admin/providers`, `GET /admin/catalog/routes` and `POST /admin/policy-preview`, and `telemetry.dashboard_url` for the link to OpenObserve.
- First release of the Xolotl proxy gateway: Codex, Claude and OpenCode Go subscription pools with OAuth login, token refresh, load balancing, quota cooldowns and usage tracking; an AI gateway for Vercel AI Gateway, Mistral and OpenAI-compatible servers; policy-bound client keys in OpenBao with model precedence and aliases; T3Code hubs compatibility; and OpenTelemetry traces, logs and metrics.
- Translate between Anthropic Messages, OpenAI Responses and Chat Completions, so models are reachable on all three endpoints: Claude Code can use Codex and Chat-only models, and Codex CLI can use Anthropic models from Vercel or OpenCode Go. Claude subscription accounts stay on the Claude Code API path (`/v1/messages`) only. Requests, JSON and streamed responses, tool calls and results, reasoning, images, usage and errors are translated; `GET /v1/models` and `xolotl policies view` mark translated endpoints.
