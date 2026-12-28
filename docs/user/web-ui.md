---
title: Web UI
order: 8
product: xolotl
relationships:
  references: accounts
---

`xolotl serve` serves an admin web UI at `/`. Use it to add accounts, write
policies, issue client keys, add MCP servers and watch usage. The task pages
give the web UI steps first and the CLI commands after them. The
[CLI](cli.md) does the same, with the bootstrap admin token.

## Set up sign-in

The web UI signs in with OpenID Connect, for example with Pocket ID. Only
members of one group get in.

1. In your identity provider, add a confidential client with the callback URL
   `https://<xolotl>/admin/session/callback`. Allow the `groups` scope.
2. Make an admin group, for example `xolotl-admins`, and add yourself to it.
3. Store the client secret in OpenBao:

   ```sh
   bao kv put secret/xolotl/oidc client_secret="..."
   ```

4. Add the client to the config file:

   ```toml
   [ui.oidc]
   issuer = "https://id.example.lan"
   client_id = "..."
   redirect_url = "https://xolotl.example.lan/admin/session/callback"
   admin_group = "xolotl-admins"
   ```

5. Restart xolotl and open `https://xolotl.example.lan/`.

Xolotl checks the `groups` claim itself. A user who is not in `admin_group`
can't sign in, even if the identity provider lets them through.

A session lasts 12 hours. Sessions are in memory, so a restart signs everyone
out. Signing out of xolotl does not sign you out of the identity provider.

When the identity provider is down, use the [CLI](cli.md) with the bootstrap
admin token.

If sign-in fails, xolotl returns you to `/?signin=<reason>`: `denied`,
`expired`, `failed`, `forbidden` (not in the admin group) or `unavailable`. The
server log has the details.

## Screens

| Screen | What you can do |
|---|---|
| Overview | Reload from OpenBao with loaded counts and errors, model discovery status, fixable failures with **Replace key** or **Log in again** links, OpenBao and SQLite health, configured account pools with state bars and usage windows, Claude and Codex reset credit totals, traffic and provider split for the last 24 hours, provider accounts, recent failed requests |
| [Accounts](accounts.md) | Pool accounts by provider with their state and cooldown reason: refresh usage, refresh models, enable or disable. Details: set exact signed 64-bit priority with inline validation, **Retry**, log in again (OAuth accounts) or replace the key (API-key accounts), remove, last error, Claude and Codex reset credits. The **Providers** tab shows provider accounts with their kind, key state and base URL. Set or replace a key with immediate save and discovery feedback, or remove a provider added here |
| [Add account](accounts.md#add-an-account) | Every account kind. Subscriptions: Codex device or browser login, Claude login, OpenCode Go key, import of a CLI credential file. Providers: kind, name, base URL, API key or no key, extra headers |
| [Policies](policies-and-keys.md#write-a-policy) | Providers and the accounts of each subscription provider, scopes (with `key_policies` under the `keys` scope), MCP access, rate limits (in total, per provider and per account) with the policy's consumption, and the model list (below). Each section folds away |
| [Client keys](policies-and-keys.md#issue-a-client-key) | Issue with custom expiry, rotate with custom grace, enable or disable, revoke by row or client ID. Creation/rotation timestamps and all current usage counters, with limits where set. Shows the OpenBao path and retrieval instructions when deployment status is available. Never shows the key |
| [MCP servers](mcp-gateway.md#in-the-web-ui) | Upstream servers: add, edit and remove runtime servers, set header secrets, OAuth sign-in, tools, recent tool calls |
| [Models](#models) | **Trust**: what each model is trusted with, what that offers agents, and the sources of scores ([Choose models for agents](choose-models.md)). **Catalog**: the model catalog with each model's endpoints |
| Usage | The request log grouped by client, account, provider or model, sessions, the tools each key called, and a link to `telemetry.dashboard_url` |

Every member of the admin group has full access.

Use **Repository / report issues** in the sidebar to open the
[Xolotl repository](https://github.com/wyrd-company/xolotl) in a new tab.
Select **Issues** there to report a problem. The link is available on every
screen after sign-in and can be reached with Tab and opened with Enter.

### Overview

In **Deployment**, select **Reload from OpenBao** after changing stored policies,
client keys or accounts outside xolotl. The control waits for the server result,
then shows the loaded policy, client key, pool account and provider account counts,
including zero. It reloads stored entries; refreshing the browser only reads the
current runtime state.

A failed reload shows the underlying error. Check the deployment’s OpenBao access
and retry. Some changes may already have loaded before the failure; the page
refreshes its runtime data after either result.

Reload completion starts background discovery; it does not mean discovery has
completed. **Model discovery** shows the latest provider model counts, discovery
errors and refresh times separately. Use **Refresh models** to retry discovery.
Cached or static models remain visible when discovery fails.

![Overview shows a completed reload with the counts OpenBao returned and a separate model discovery panel](assets/deployment-reload.png)

**Needs action** lists enabled accounts whose credentials were refused, stored
policies that did not load, plus OpenBao and SQLite failures. Account actions
open that account's details. See
[Policies that do not load](policies-and-keys.md#policies-that-do-not-load).
Cooling accounts and credentials waiting to save appear under **Health**;
xolotl retries saving refreshed credentials.

Health shows subscription providers with accounts and provider accounts with a
saved key or no authentication requirement. Disabled providers remain visible
with their state. Each account has a state bar that opens its details. Quota
windows come from the least-used available account with reported usage.
Providers without accounts or keys share a compact **Not set up** line.

**Traffic, last 24h** shows requests, the error rate and failed count, input and
output tokens, and requests by provider. **All errors in Usage** opens Usage
with **Errors only** selected. Remove that filter to include successful requests.

#### Restore OpenBao

Check that the configured OpenBao address is reachable, OpenBao is unsealed,
and xolotl's vault credentials can access its configured mount and prefix.
See [Configuration](configuration.md). Refreshed credentials stay in memory while
xolotl retries saving them. Avoid restarting until they are saved.

#### Restore SQLite

Check that the configured database directory exists, its filesystem has free
space, and the xolotl process can read and write it. See
[Configuration](configuration.md) for the database path. The server log contains
the storage error. Restore storage access without deleting the database.

### Account states

| State | Meaning |
|---|---|
| Available | The account can take requests |
| Cooling down | Waiting for a reset time; the reason and the time left show below the state |
| Re-login needed | An OAuth account whose login the provider refused. Log in again from its details |
| Key rejected | An API-key account whose key the provider refused with a 401. Replace the key from its details |
| Refused | An API-key account whose last recorded error is another 4xx |
| Disabled | You disabled it |
| Unavailable | Not available for another reason, for example its credential is not loaded |

**Retry** clears the cooldown and the re-login state. It does not change the
credential or reset the provider's quota. See
[Recover an account](accounts.md#recover-an-account).

### Policy model list

The **Policies** screen shows the models of a policy in two modes.

- **Rules:** the rules in the order they apply. **Allow rule** and **Deny
  rule** add a row at the top; its switch makes it an allow or a deny rule,
  and the arrows move it. The first rule that matches a model decides. Below
  the rules, **Every other model** sets what happens to a model no rule
  matches and no switch sets.
- **Effective models:** every model of the allowed providers as the policy
  decides it. Turn each model on or off, or every shown model at once, and
  rename it inline. A model a rule decides is greyed out, keeps its own
  switch, and names the rule; **Allow anyway** or **Deny anyway** adds an
  override, a rule for that model at the top, with a switch in its own colour.
  The row shows the state of the accounts the policy uses, and which model took
  its name if a rename did. Filter by provider, sort, and
  show or hide denied models.
See [Policies and client keys](policies-and-keys.md).

The **Resolved models** section lists every model name on each provider's path,
the provider's own name, and the endpoints that serve it. Below it, **Subscription accounts** shows
allowed account IDs or an explicit empty pool. Failed account reads have a retry.
Save warnings remain visible above the editor. Stored policies that did not load
can be deleted beside their error after confirmation, once they have no keys.
Status and key-list failures show their cause with **Retry**.

### Usage

![Apply a 36-hour window and client filter, then see validation preserve an invalid duration and the active query](assets/usage-queries.gif)

Use **Look back** to enter a positive whole-number duration, such as `36h`,
`15m`, `2w`, or `90` seconds. The default is 24 hours. Supported units are
`s`, `m`, `h`, `d` and `w`.

Check **Filter by client**, **account**, **provider** or **model** and enter
an exact value, even one that does not appear in the table. An unchecked filter
matches any value. A checked filter with an empty entry matches requests without
that value, such as the admin token's requests without a client key. Select
**Apply filters** to apply the look-back period and filters together. Invalid
durations keep your entries and show how to correct them. Query failures show
the underlying error with **Retry query**.

Select a row to narrow the view to it. The view then groups by the first of
model, account, client and provider that is not shown or narrowed yet. Each
filter shows as a chip; remove a chip to widen the view again. The URL keeps
the filters and period (`/#/usage?group=model&since=129600&client=...`), so you can bookmark a view.

![The Usage screen: requests per client, then sessions with their size, cache hits and lock, then the tools each key called](assets/usage-sessions.png)

**Sessions** lists the 100 most recently used conversations: how full each one
is against its model's context window, its peak, its turns, its share of prompt
tokens read from cache, and its [context lock](accounts.md#context-lock) with any
failures and breaks. **Tools called** lists each tool a key called and how
often, so you can remove unused tools from its policy by hand. Both follow the
client filter. Tool names are as the upstream sent them.

## Models

**Models** opens on **Trust**, which [Choose models for agents](choose-models.md) describes. **Catalog** lists every model with its endpoints and prices.

Every screen that lists models has a **Refresh models** control. It shows how
old the catalog is, and each provider's model count or discovery error.

- The policy model list refreshes its selected providers, or the provider in
  the filter. Account views refresh their provider.
- When discovery fails, the cached and static models stay visible with the
  error. A provider that answers with an empty list shows
  **Provider returned no models**.
- Xolotl also discovers models after account changes, provider key changes and
  **Reload from OpenBao** on Overview (or `xolotl reload`). The UI checks every
  30 seconds and updates its lists when that discovery completes.

Model catalog rows show context, maximum output, input/output and cache prices per million tokens, with the LiteLLM key or override and last successful fetch age. Small rates retain their precision, including cache prices such as $0.005 per million tokens.

![Models lists the catalog with provider discovery, pricing status and model endpoints](assets/models-catalog.png)

On **Catalog**, choose **Refresh models** to refresh provider discovery and registry prices. **Provider discovery** reports each provider's model count and discovery errors. **Pricing** reports its own result: the latest completed attempt, the last good registry fetch and the age of cached prices. A successful discovery does not mean pricing succeeded. While the refresh runs, the button is disabled and the pricing summary says **Refreshing prices…**.

When pricing fails, the summary shows the underlying reason and retains any cached prices. Correct the registry or connection problem, then choose **Refresh models** again. The same summary appears when you return after a scheduled refresh; it also works when the catalog is empty. If prices have never been fetched, the page says no cached registry prices are available. Configuration overrides still apply. The latest attempt and error are kept until the server restarts; the last good registry cache survives restarts.

![Models shows a pricing refresh failure, its underlying registry error and the age of retained cached prices.](assets/models-pricing.png)

![Refresh models shows progress, succeeds, then reports a registry outage while keeping cached prices.](assets/models-pricing.gif)

The recording shows **Refresh models**, its progress state, successful pricing,
and a second refresh failing with cached prices retained.

Usage and Traffic show API-equivalent USD with priced-request coverage; subscription value is not billed spend.

## Theme

The UI has a light and a dark theme. By default it follows the browser's color
scheme. The three buttons above **Sign out** in the sidebar pick the system, light or
dark theme. The browser keeps the choice.
