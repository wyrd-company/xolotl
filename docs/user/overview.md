---
title: Overview
order: 12
product: xolotl
---

Xolotl is a self-hosted proxy for LLM subscriptions, AI gateway providers, and MCP servers. Your coding agents get one URL and one client key while every real credential stays in OpenBao, never inside agent containers.

The recording shows an operator signing in to the Xolotl web UI, inspecting the configured subscription and provider accounts, creating a new policy, issuing a client key into OpenBao (showing only its Vault path and retrieval command), and reviewing recorded traffic on the Usage screen.

![Web UI walkthrough showing sign-in, accounts, creating a policy, issuing a client key into OpenBao, and viewing usage](assets/demo.gif)

## What it does

- **Subscription proxy.** Log in Codex (ChatGPT), Claude, and Grok Build subscription accounts, and add OpenCode Go API keys. Xolotl keeps OAuth tokens fresh, spreads requests across accounts, and fails over when an account reaches its quota.
- **AI gateway.** Send requests to the Anthropic and OpenAI APIs, Vercel AI Gateway, Mistral, and OpenAI-compatible servers such as llama.cpp with keys stored in OpenBao or workload identity federation.
- **One path per provider.** Point each client at its provider's path, such as `/claude` or `/codex`, and it sees only the models of that provider its policy allows (see [One path per provider](routing-and-sessions.md#one-path-per-provider)). On the shared URL, a policy decides which provider serves a model name, and Xolotl translates between Anthropic Messages, OpenAI Responses, and Chat Completions so clients can reach models across providers (see [Wire formats, translation, and code mode](wire-formats-and-translation.md)).
- **MCP gateway.** One MCP server at `/mcp` gives agents code-mode access (`search` and `execute`) to the upstream MCP servers their policy allows while keeping upstream credentials and OAuth logins in OpenBao.
- **Client keys and policies.** Each client gets its own key whose policy sets allowed providers, models, aliases, MCP tools, and request/token rate limits. Keys are issued into OpenBao and never printed.
- **Usage and telemetry.** A SQLite request log, per-account usage windows, lossless exchange exports to ClickHouse or NATS JetStream, and OpenTelemetry traces, logs, and metrics.
- **Web UI and CLI.** Administer every setting from a browser (OpenID Connect sign-in) or from the `xolotl` CLI.

## How it fits together

```text
Claude Code, Codex CLI, Grok CLI, SDKs, MCP clients, T3 Code
        │  client key
        ▼
     xolotl ── policy ──┬── subscription accounts: codex, claude, grok, opencode-go
        │               ├── provider accounts: anthropic, openai, vercel, mistral, openai-compatible
        │               └── /mcp ── upstream MCP servers
        ├── OpenBao: every secret
        ├── SQLite: runtime state, no secrets
        └── OpenTelemetry: traces, logs, metrics
```

## Where to start

- **New operators:** Follow the [Quickstart](quickstart.md) tutorial to run Xolotl locally and walk through the web UI, then deploy for real with [Installation](install.md) and the [Configuration reference](configuration.md).
- **Developers integrating applications or scripts:** Follow the [Developer quickstart](developer-quickstart.md), then see [Integrate SDKs and MCP code mode](integrate-sdks.md) and the [HTTP API reference](api-reference.md).
- **Architecture and trade-offs:** Read [Routing, sessions, and failover](routing-and-sessions.md) and [Known limitations](limitations.md) before depending on Xolotl in production.
