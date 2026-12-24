---
title: Wire formats, translation, and code mode
order: 20
product: xolotl
---

This page explains how Xolotl bridges the three LLM wire formats so clients can reach any policy-allowed model, what translation preserves or drops, and how the code-mode MCP sandbox isolates upstream tool calls.

## Three LLM wire formats

Xolotl serves three inference formats on its main listener:

- **Anthropic Messages** (`POST /v1/messages`, `POST /v1/messages/count_tokens`)
- **OpenAI Responses** (`POST /v1/responses`, `POST /v1/responses/compact`, and `/backend-api/codex/responses`)
- **OpenAI Chat Completions** (`POST /v1/chat/completions`)

Each provider kind speaks one or more formats natively:

| Provider | Native wire formats |
|---|---|
| `claude` (subscription) | Messages only |
| `anthropic` (API account) | Messages |
| `codex`, `grok` | Responses |
| `openai` (API account) | Responses, Chat Completions |
| `opencode-go` | Messages, Responses, or Chat Completions depending on model |
| `vercel` | Messages, Responses, and Chat Completions |
| `mistral`, `openai-compatible` | Chat Completions |

Override native wire assumptions with [`[catalog.wires]`](configuration.md#catalog) for any provider except `claude` subscription accounts.

## How translation works

Translation happens only on the shared URL. On [a provider's own path](routing-and-sessions.md#one-path-per-provider), such as `/claude`, requests reach that provider as the client sent them. The shared URL and translation are going away in a later release ([#246](https://github.com/wyrd-company/xolotl/issues/246)).

When a client calls an endpoint that the target provider does not speak natively, Xolotl converts the request through an intermediate representation, streams or forwards the upstream call, and converts responses and Server-Sent Events back into the caller's format. Errors are also rendered in the caller's wire format (Anthropic error JSON on `/v1/messages`, OpenAI error JSON on `/v1/responses` and `/v1/chat/completions`).

### Deliberate boundaries

- **Claude subscription accounts are native-only:** They serve only `/v1/messages` so Claude Code traffic and prompt-cache breakpoints pass through unchanged. To reach a Claude model from an OpenAI client, alias it to an `anthropic` API account, `vercel`, or `opencode-go`.
- **Compaction is native-only:** `/v1/responses/compact` is forwarded only to providers that speak Responses natively; other targets return HTTP `400` listing the endpoints the model supports.
- **Translated token counts are approximate:** When `/v1/messages/count_tokens` targets a non-Messages provider, Xolotl computes a local UTF-8 byte estimate covering messages, system prompts, and tool definitions and marks the response with `"estimated": true` and `x-xolotl-token-count`.
- **Unsupported features are dropped rather than faked:** Hosted server tools (such as web search) and non-image attachments (such as PDFs) have no cross-format equivalent and are dropped during translation. Responses `previous_response_id` is rejected on translated targets, and structured outputs are not translated to Messages providers. Tool calls translated from Chat Completions arrive complete rather than argument-by-argument.

## How code-mode MCP isolates execution

Traditional MCP setups inject every upstream tool schema into the LLM's context window on every turn. Xolotl's `/mcp` gateway instead exposes only `search` and `execute`, keeping context small and credentials in OpenBao:

- **Stateless Streamable HTTP:** `/mcp` serves requests without server-side session state, advertises only the `tools` capability, and returns JSON-RPC `-32601` for unsupported probes such as prompts or resources.
- **Per-execution QuickJS sandbox:** Each `execute` call runs in a fresh QuickJS runtime with no filesystem, network, or timer access. The only I/O available to the script is calling upstream tools authorized by the client key's policy (`mcp_servers`, `allow_tools`, `deny_tools`).
- **Bounded resources:** Execution wall clock (`mcp.execute_timeout_secs`), heap (`mcp.memory_limit_mb`), tool call count (`mcp.max_tool_calls`), output size (`mcp.max_output_bytes`), and concurrency (`mcp.max_concurrent_executions`) are enforced per server configuration (see [Configuration reference](configuration.md#mcp)).
- **Origin protection:** Requests carrying a browser `Origin` header are rejected unless listed in `mcp.allowed_origins`.

For usage examples, see [Integrate SDKs and MCP code mode](integrate-sdks.md) and the [HTTP API reference](api-reference.md).
