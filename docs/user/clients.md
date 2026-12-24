---
title: Connect coding clients
order: 6
product: xolotl
---

This guide shows how to point coding tools and hubs at Xolotl using a client key issued under a policy (see [Issue a client key](policies-and-keys.md#issue-a-client-key)). The examples use `http://xolotl:8317` as the Xolotl URL and `XOLOTL_API_KEY` for the client key.

Point each tool at the path of the provider it was built for: `/claude`, `/codex` or `/grok`. On that path the tool sees and reaches only that provider's models. See [One path per provider](routing-and-sessions.md#one-path-per-provider).

The same tools also work with the shared URL, without a provider in it. There the tool is offered every model your policy allows, from every provider, including ones billed to another account. The shared URL is going away in a later release ([#246](https://github.com/wyrd-company/xolotl/issues/246)), so use the provider paths for new setups.

For application SDK integrations, provider paths, and code-mode MCP scripts, see [Integrate SDKs and MCP code mode](integrate-sdks.md). For wire-format translation rules, see [Wire formats, translation, and code mode](wire-formats-and-translation.md). For the full endpoint contract, see the [HTTP API reference](api-reference.md).

## Claude Code

Set `ANTHROPIC_BASE_URL` and `ANTHROPIC_AUTH_TOKEN` (or `ANTHROPIC_API_KEY`):

```sh
export ANTHROPIC_BASE_URL=http://xolotl:8317/claude
export ANTHROPIC_AUTH_TOKEN=$XOLOTL_API_KEY
```

Claude Code reads its model list from `GET /claude/v1/models` in Anthropic's format, including descriptions, context limits, and API-equivalent list prices. Models with a known input limit of at least one million tokens receive a `[1m]` hint; both hinted and canonical names route and account as the same model. Alias hints require every fallback target to meet the limit. Models with 200K–999K context windows stay untagged so Claude Code compacts early, and unknown models receive no hint. Claude Code discovery filters for names containing `claude` or `anthropic`; select other model names with `--model` or `/model <name>`.

For an exact custom-model context window, set `CLAUDE_CODE_MAX_CONTEXT_TOKENS` in the client session. See [Claude Code model configuration](https://code.claude.com/docs/en/model-config#correct-the-window-for-a-gateway-or-custom-model-id). Upstream context-limit errors are normalized to `prompt is too long` so Claude Code can compact and retry.

## Codex CLI

Add a custom provider to `~/.codex/config.toml`:

```toml
model_provider = "xolotl"

[model_providers.xolotl]
name = "xolotl"
base_url = "http://xolotl:8317/codex/v1"
env_key = "XOLOTL_API_KEY"
wire_api = "responses"
model_catalog_url = "http://xolotl:8317/codex/backend-api/codex/models"
```

The Codex-native catalog authenticates with the same client key, filters to the key's policy, and includes aliases as independent entries. Native Codex metadata passes through.

Instead of `env_key`, Codex can fetch the key from a helper command:

```toml
[model_providers.xolotl.auth]
command = "secrets-helper xolotl-key"
```

See the [official Codex configuration reference](https://learn.chatgpt.com/docs/config-file/config-reference).

### Usage limits in Codex

Codex reads usage limits from response headers on each turn. Through Xolotl, `/status` and the status line show the limits of the pool account that served the last turn. Session affinity keeps a conversation on one account, so the numbers change only when Xolotl moves the conversation to another account. When every account is cooling down, Codex displays "You've hit your usage limit" with the limits of the account that resets first.

Before the first turn, `/status` shows "data not available yet" because Codex reads startup account usage only from ChatGPT with a ChatGPT login. For pool-wide visibility before the first turn, configure a [T3 Code hub](#t3-code), check `xolotl accounts list`, or open the web UI.

## Grok CLI

Point `auth_provider_command` at a command that prints the client key, and configure a model using the Responses backend:

```toml
[auth]
auth_provider_command = "secrets-helper xolotl-key"   # prints $XOLOTL_API_KEY

[model."grok-build"]
base_url = "http://xolotl:8317/grok/v1"
model = "grok-build"
api_backend = "responses"
```

## MCP clients

Register Xolotl's Streamable HTTP server at `http://xolotl:8317/mcp` with `Authorization: Bearer $XOLOTL_API_KEY` using a key whose policy grants the `mcp` scope. For Claude Code:

```sh
claude mcp add --transport http xolotl http://xolotl:8317/mcp \
  --header "Authorization: Bearer $XOLOTL_API_KEY"
```

See [MCP gateway](mcp-gateway.md) for upstream server setup and policies.

## T3 Code

Add a CLIProxyAPI usage source in T3 Code using Xolotl's base URL (`http://xolotl:8317`) and a client key whose policy grants the `management` scope (download [hub-policy.toml](examples/hub-policy.toml)). The hub endpoints live under `/v0/management/` on the same listener as everything else; ensure any reverse proxy forwards that path too.

T3 Code displays Codex and Claude account usage and Codex reset credits. When redeeming a Codex reset credit, T3 Code calls `POST /v0/management/api-call` (which injects the account's token and only contacts that account's provider) and then calls `POST /v0/management/reset-quota` to clear Xolotl's cooldown and refresh usage.

## Verify the connection

Run a model check with your client (for example `claude`, `codex`, or `curl -fsS http://xolotl:8317/claude/v1/models -H "Authorization: Bearer $XOLOTL_API_KEY"`) and confirm the models exposed by your policy appear. For error status codes and full endpoint definitions, see the [HTTP API reference](api-reference.md).
