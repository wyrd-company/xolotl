# Xolotl design notes

These pages describe how xolotl is built and why. For installing, configuring and running it, see the [user documentation](../user/overview.md).

| Page | Covers |
|---|---|
| [Architecture](architecture.md) | Components, storage split, background tasks, source layout |
| [Routing and policies](routing.md) | The path each provider has, the model catalog, wire formats, and the models and names a policy allows |
| [Model trust](model-trust.md) | What an owner trusts each model with, benchmark scores and how rarely they are fetched, matching names, the question an agent asks, the page |
| [Accounts and account kinds](accounts.md) | The account-kind registry, pool and provider accounts, how accounts are added, provider accounts in OpenBao, adding a kind |
| [Subscription accounts](subscriptions.md) | Codex, Claude and OpenCode Go accounts: login, token refresh, account selection, failover, usage, T3Code hubs |
| [Sessions and context](sessions.md) | Session identity, context accounting, the context lock, tool counts |
| [MCP gateway](mcp.md) | Upstream MCP servers, code mode (`search` / `execute`), the QuickJS sandbox, OAuth logins, MCP policies, call log |
| [Web UI](web-ui.md) | OpenID Connect sign-in, sessions and CSRF, how the UI is built and served |
| [Client keys](client-keys.md) | Key records in OpenBao, authentication, rotation and revocation |
| [Exchange export](export.md) | Copying requests to accounts and their responses to ClickHouse, directly or through NATS JetStream: the lossless guarantee, capture points, the on-disk spool, assembly, destinations and their retries, upgrading |
| [Forward proxy](forward-proxy.md) | The opt-in HTTPS forward-proxy listener: proxy authentication, tunnels, interception of capture hosts, certificates from the OpenBao PKI, capture of model requests into the exchange export, the OpenBao setup, threats |
| [Budget holds](holds.md) | The `budget` scope: usage and account readings for a budget service, whose key a digest is, and the conversations it puts on hold |
| [Rate limits](limits.md) | Request and token limits on policies: windows, per-key or per-policy counting, 429 responses, consumption |
| [Releases](releases.md) | Intentional, CI, and the release workflow's tag guard |
| [Known limitations](../user/limitations.md) | What isn't done yet, with the issues that track it |
