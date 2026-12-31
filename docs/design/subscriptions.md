# Subscription accounts

`src/subscription/` manages the pools for `codex`, `claude` and `grok` (OAuth accounts from consumer subscriptions) and `opencode-go` (API-key accounts).

## Accounts

- **Storage:** credentials live in OpenBao at `accounts/<provider>/<id>`.
  - OAuth account IDs are `<provider>-` followed by the first 10 hex characters of a SHA-256 of the external identity (ChatGPT account id, Anthropic account uuid, xAI `sub`, or email). Logging in to the same account twice updates it instead of adding a duplicate.
  - An API-key account keeps its ID when its key is replaced. Adding a key already stored on an account updates that account. A new key starts with an ID derived from its hash; if that ID belongs to another key after replacement, it gets a new random ID. Replacing a key with one stored on another account is rejected so one key cannot occupy two pool slots.
  - SQLite holds an index row per account: label, email, plan, enabled, priority, cooldown, "re-login needed" flag, last error.
- **Adding accounts:**
  - **Codex, device code** (default): `xolotl auth login codex`. The server starts the flow and polls the token endpoint in the background; the CLI polls `/admin/auth/flows/<id>`.
  - **Codex, browser:** `--browser`. A PKCE flow where the user pastes the redirect URL back.
  - **Claude:** a PKCE flow with Anthropic's manual redirect. The user pastes back `CODE#STATE`.
  - **Grok:** `xolotl auth login grok`. An RFC 8628 device-code flow against the endpoints from xAI's OIDC discovery (`auth.x.ai/.well-known/openid-configuration`); the server polls in the background like Codex. Grok logins can't be imported.
  - **Import:** from `~/.codex/auth.json` or `~/.claude/.credentials.json`.
  - **OpenCode Go:** `xolotl accounts add-key`.

## Token refresh

`Subscriptions::credential` returns a usable credential, refreshing it first when needed.

- **Before expiry:** when the token expires within `refresh_margin_secs` (default 300). Every use goes through this check: requests, usage polls, model discovery and T3Code `api-call`. The usage poll (every 300 s) therefore keeps idle accounts fresh.
- **After a 401:** one forced refresh, then the request is retried on the same account. The refresh is skipped if the token has already changed since it was rejected, so a burst of 401s causes one refresh.
- **Serialized per account:** refresh tokens are single-use, so each account's credential sits behind its own async mutex. Two concurrent requests can't spend the same refresh token. This only holds within one process ([#6](https://github.com/wyrd-company/xolotl/issues/6)).
- **Failures:**
  - A dead grant (`invalid_grant`, `refresh_token_reused`, …) marks the account "re-login needed" and takes it out of rotation.
  - Connection or request-construction failures mean the token request was not sent.
  - Other transport failures, lost response bodies and unusable successful responses have an **unknown outcome**: the provider may have spent the single-use refresh token. These produce an error-level log, `xolotl.oauth.refreshes` with `result=uncertain`, and an account error. A later dead-grant rejection still requires a new login; xolotl cannot recover a token it never received.
  - Non-terminal failures back off per account: 5, 10, 20, 40, 80, 160, then at most 300 seconds between attempts. Requests, polls and forced refreshes share this delay. The next use after the delay retries; no task sleeps or sends a background retry. A successful refresh or new login clears the delay. Retry state lives in memory.
  - A non-terminal refresh failure keeps the current access token available, including when its expiry is unknown. A forced refresh after a 401 never falls back to that rejected token. Pending refresh diagnostics survive successful proxy requests and upstream errors; a successful refresh or new login clears them.
  - A `refresh_token_reused` rejection suggests checking for a login shared with a local CLI or another instance. It does not prove which client spent the token.
- **Claude imports:** a credential with a refresh token but no `expiresAt` refreshes on first use. An import time cannot establish the age of an existing access token. An explicit expiry is preserved; an access-token-only import still waits for a 401.
- **Codex refresh responses** without email, plan or account id keep the previous values, so a paid account isn't reset to "free".

### When the vault write fails

A refreshed credential is written back to OpenBao immediately. If that write fails, the old refresh token in OpenBao has already been spent, so the in-memory copy is the only valid one. Xolotl:

- keeps serving from memory;
- marks the account unsaved: `UNSAVED` in `xolotl accounts list`, `unsaved: true` in the admin API, the account's last error, and the `xolotl.vault.unsaved_credentials` gauge;
- retries the write every 15 s, and once more on graceful shutdown (logging an error if any remain);
- never lets the periodic account sync replace an in-memory credential with the vault copy.

`/readyz` doesn't fail on unsaved credentials: an orchestrator restart is exactly what would lose them. A crash during an OpenBao outage still loses the token. OpenBao remains the only persistent secret store; xolotl does not write a recovery copy to SQLite, disk or environment variables. An encrypted local copy would still introduce another persistent secret store and key-management requirements. Monitor unsaved credentials, restore OpenBao and allow the writes to finish before restarting xolotl. After a crash that loses an unsaved token, log in again.

A SQLite index failure cannot prevent a rotated credential from being saved to OpenBao or marked unsaved in memory.

## Selecting an account

`Subscriptions::select` builds the candidates from enabled accounts that are loaded, not marked "re-login needed", not cooling down, and not already tried for this request. Then:

1. **Session affinity:** if the request carries a session id (Codex `session_id`, Claude Code session id, Grok `x-grok-session-id` then `x-grok-conv-id`, OpenCode session header) and that session used an account in the last `session_affinity_secs` (3600), that account is reused. This keeps prompt caches warm and avoids replaying encrypted reasoning to another account. The exception is an account above the soft limit.
2. **Tier:** accounts below `soft_limit_percent` (95%) of every usage window first, then by highest `priority`.
3. **Strategy** within the best tier: `round-robin` (default), `fill-first` or `least-used`.

A session's [context lock](sessions.md#context-lock) comes before all three, including the soft limit.

## Failover

`Subscriptions::execute` tries up to `max_attempts` (3) accounts. A session's [context lock](sessions.md#context-lock) narrows this: a request on its locked account fails over only when the lock breaks. Each provider classifies an upstream failure as one of four kinds:

| Class | Examples | Effect |
|---|---|---|
| Exhausted | Codex `usage_limit_reached`; Claude 429 with a rejected 5h/7d unified limit; Grok 429 `free-usage-exhausted` (24 h); OpenCode Go and Grok 429 with `Retry-After` over 5 min | Cooldown until the reset time (or `default_cooldown_secs`); next account |
| Auth | 401, revoked OAuth, Grok 403 `bad-credentials` | One forced refresh; then "re-login needed" and next account |
| Transient | 5xx, 529, overloaded, short 429 | Short cooldown on 429 with `Retry-After` (max 300 s); next account |
| Fatal | 400, context length exceeded, Claude overage-only limits, Grok 426 (client version too old) | Returned to the client: another account would fail the same way |

Codex can report a quota error as the first events of a `200` SSE stream. Xolotl reads the start of the stream before sending anything to the client, so it can still fail over. When every account is cooling down, the client gets a 429 with `Retry-After` set to the earliest reset.

A usage poll that reads every account-wide window below 100% lifts a quota cooldown, whether a request or an earlier poll set it. This recovers an account whose cooldown was restored from a reading taken before a quota reset took effect. A reading with no windows changes nothing, and a standalone short rate-limit cooldown is left to expire (if a short rate limit overlapped a longer quota cooldown, lifting the quota cooldown clears the row and any remaining upstream rate limit is re-recorded on the next 429).

## Provider specifics

- **Codex:** requests go to the ChatGPT backend (`chatgpt.com/backend-api/codex/responses`) with `chatgpt-account-id`. The backend is stateless and streaming-only, so xolotl:
  - forces `store: false` and `stream: true` (except `/compact`);
  - removes `previous_response_id` and parameters the backend rejects;
  - wraps a plain-string `input` in a message.
- **Claude:** requests go to `api.anthropic.com` with the OAuth bearer token.
  - The OAuth and Claude Code betas are merged into `anthropic-beta`, and a `betas` body field is moved into the header.
  - Requests that don't come from Claude Code get Claude Code's identifying headers.
- **Grok:** requests go to xAI's CLI chat proxy (`cli-chat-proxy.grok.com/v1/responses`), which only serves streaming Responses; `/responses/compact` is not served.
  - Xolotl owns the identity headers (`x-xai-token-auth`, `x-grok-client-identifier`, `x-authenticateresponse`, `x-grok-client-version`, `user-agent`) and drops the client's copies. A Grok CLI client (`grok-shell` user agent) keeps its own version and user agent; anyone else sends `catalog.grok_client_version`. An upstream 426 reaches the client as a 426 naming the version that was sent.
  - Forces `stream: true` and removes `previous_response_id`, `stop` and other parameters the proxy rejects. A Responses client that didn't ask to stream gets the stream collected into one JSON body (the terminal event's `response`, with `output` filled from `output_item.done` events when empty). Without an `x-grok-conv-id` header, `prompt_cache_key` becomes the conversation id.
  - The proxy sends `{"type":"keepalive"}` events. They are rewritten to SSE comments (`: keepalive`) for every client, so no client sees them as events.
  - The model roster comes from the proxy's `/v1/models`; `catalog.static_models.grok` fills in when that fails.
  - Device-code polling never goes faster than the issuer's `interval`, and each `slow_down` adds five seconds (RFC 8628 3.5). No usage endpoint is known, so Grok accounts have no usage windows; only 429 cooldowns apply.
- **OpenCode Go:** the API key is sent as Bearer (plus `x-api-key` on Messages). Any upstream path is accepted, which is what the passthrough under `/opencode-go` relies on.
  - Every proxied request sends `x-opencode-session`: the first nonempty `x-opencode-session`, `x-claude-code-session-id`, or `session_id` header. Without one, xolotl uses a stable SHA-256 of the authenticated client id. Clients that share a key share this fallback; send a session header to distinguish conversations. The same id selects account affinity, including on passthroughs.
  - The upstream user agent is `xolotl/<version> (<client user agent>)`, or `xolotl/<version>` when the client sends none, following the [OpenCode Go client guidance](https://opencode.ai/docs/go/#where-can-i-use-it).
  - Only 401 marks an API-key account as needing credentials. A 403 is returned to the client without failover or cooldown; the account can serve the next request.
  - Upstream failures include a diagnostic reason in logs and the account's last error. JSON diagnostics use only error type, code, name and message; non-JSON responses use their text. Active account credentials are redacted before the detail is limited to 512 characters, and control characters become spaces. A successful request clears the last error.

## Usage

Usage windows (percent used, reset time) come from two sources:
- **Response headers:** Codex `x-codex-*`, Claude `anthropic-ratelimit-unified-*`.
- **Polling** each account every `usage_poll_secs`: Codex `/wham/usage`, Claude `/api/oauth/usage?cedar_ember=1`, OpenCode Go `/v1/usage`.

Claude's model-family weekly limits come from `limits` entries with `kind: "weekly_scoped"`, `scope.model.display_name`, `percent` and `resets_at`. They become named windows such as `7d-fable`; they do not put the whole account on cooldown. Legacy `seven_day_<model>` windows remain supported, with a matching scoped entry taking precedence.

The internal `iguana_necktie` bucket is excluded from parsing, stored-snapshot reads, recording and the web UI. Cached snapshots cannot use it for account selection, CLI output or header merges, even when polling is disabled.

Windows are stored per account in SQLite, shown by `xolotl accounts list` / `usage`, exported as `xolotl.account.usage_percent`, and used by selection (soft limit, least-used).

The [closed usage interval report](sessions.md#closed-usage-intervals) keeps a history of normalized quota readings by account and window. Each reading carries the provider observation time and belongs to the interval in which SQLite records it. The history keeps only the newest observation of each window for each account within an interval. When a poll or response omits a window or fails, the last recorded reading for that window keeps its original observation time. A delayed observation whose provider read predates the latest one leaves that latest reading in place.

An interval includes the accounts present immediately before it ended. `windows: null` means no reading was available for that account at that boundary. Account removal and re-addition begin a new lifetime for the report, keeping already closed intervals stable. History retains the last reading before the request-log cutoff when it can still be carried into a retained interval. Upgrades start with the one stored snapshot per account, dated by that snapshot's original fetch time. Historical provider bodies, reset credits and credentials are excluded from the interval report.

### What a Codex client sees

The Codex CLI reads usage from two places:

- **`x-codex-*` response headers** on `/responses` and on a `429 usage_limit_reached`. Codex turns them into the limits that `/status`, the status line and its usage notices show.
- **`GET {chatgpt_base_url}/wham/usage`**, read at startup, on `/status` and by T3 Code (`account/rateLimits/read`). Codex sends it only with a ChatGPT login and only to `chatgpt_base_url`; with xolotl as a custom provider (`requires_openai_auth = false`) it refuses before sending anything. Xolotl cannot serve this read.

So xolotl reports usage through headers, and a header set describes **one account**: its windows and reset times come from one account, as Codex expects. Which account:

| Response | Usage headers |
|---|---|
| Success | The upstream headers of the account that served the request, unchanged |
| Upstream `429` (every attempt failed) | The upstream headers of the last account tried |
| Quota error at the start of a `200` stream, no other account left | That account's upstream headers. The body becomes `{"error": {...}}` with `type: "usage_limit_reached"`, the shape Codex parses for a `429` |
| Every account cooling down (xolotl's own `429`) | The stored windows of the account that can serve next: its cooldown is over and the caller's policy admits a request on it, the earliest of both. `Retry-After` gives the same time. A window stored without a duration keeps its slot; the others fill `primary` then `secondary`, shortest first |

The pool as a whole is not reported to Codex. A sum or average of percentages across accounts with different plans is not a limit of any account, and Codex attaches reset times and notices to it. Session affinity keeps a conversation's numbers stable. The pool view is in the CLI, the web UI and T3Code hubs.

### Available resets

Each Codex usage poll also reads `/wham/rate-limit-reset-credits` with the account's credentials. The count includes only credits with `status: "available"`, `reset_type: "codex_rate_limits"`, and either no expiry (`expires_at` absent or `null`) or a future `expires_at`. Credits with invalid expiry values are skipped.

Claude's usage response includes an opt-in `cedar_ember` block. Eligible offers count usable, unpaused grants with valid future expiries (or no expiry), provided `next_grant_id` identifies a usable grant. Omitted `grants` is an empty list and produces zero; an absent or ineligible offer and malformed offer data produce unknown.

Each held reset names the windows it refills, in `refills`, and says in `gives_back_weekly` whether it gives back a part of the week:

- **Claude:** each grant's `clears` names the limits: `five_hour` is `5h`, `seven_day` is `7d`, and `seven_day_overage_included` is `7d-fable`. `type` alone misleads, because a Fable reset can have `type: "full"`. A grant without `clears` is a Fable reset if `gives_back_weekly` is true; otherwise its `type` (`session`, `weekly` or `full`) decides.
- **Codex:** a credit names no windows. Its only known `reset_type`, `codex_rate_limits`, stands for the account's limits as a whole, so it refills every window of the same poll. `title` and `description` are display text and are not read.

Both fields are `null`, meaning unknown, for a limit or type that xolotl does not know, for a grant that claims both to clear the week and to give back a part of it, for a Codex credit when the poll has no windows, and in snapshots stored before the fields existed. An unknown kind still counts in `raw.reset_credits`.

Each provider's count is stored as `raw.reset_credits` in the account's usage snapshot, and the same resets by kind and expiry as `raw.held_resets`. Response-header updates preserve both. If the credit lookup fails or has an invalid response, both are `null` (unknown); quota windows still update. The next successful poll replaces it, including with zero.

The overview shows a total for each Claude and Codex pool across all its accounts, including disabled and cooling accounts. When some counts are unknown, it labels the total as partial. The account list and details show per-account counts. These are snapshots from the last poll; credits can expire or be redeemed elsewhere between polls. `GET /admin/usage/accounts` gives a [budget service](holds.md#the-budget-scope) each expiry, without those that have passed since the poll. Xolotl does not redeem credits; Codex redemption is available through T3Code hubs.

## T3Code hubs

`src/server/management.rs` implements CLIProxyAPI's management API for keys with the `management` scope:

- **`GET /v0/management/auth-files`** lists every account in CLIProxyAPI's shape; T3 Code reads only the Codex and Claude ones. `auth_index` is a stable hash of the account id.
- **`POST /v0/management/api-call`** makes a request with the account's token substituted for `$TOKEN$`. It refreshes and retries once on a 401. The URL's scheme, host and port must match the account's own provider endpoint, so a management key can't send tokens elsewhere.
- **`POST /v0/management/reset-quota`** clears the account's cooldown and re-polls its usage.
