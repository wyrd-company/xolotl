---
title: Wire formats and code mode
order: 20
product: xolotl
---

This page explains which LLM wire formats each provider serves, and how the code-mode MCP sandbox isolates upstream tool calls.

## Three LLM wire formats

On [each provider's path](routing-and-sessions.md#one-path-per-provider), Xolotl serves three inference formats:

- **Anthropic Messages** (`POST /<provider>/v1/messages`, `POST /<provider>/v1/messages/count_tokens`)
- **OpenAI Responses** (`POST /<provider>/v1/responses`, `POST /<provider>/v1/responses/compact`)
- **OpenAI Chat Completions** (`POST /<provider>/v1/chat/completions`)

Each provider kind speaks one or more of them:

| Provider | Wire formats |
|---|---|
| `claude` (subscription) | Messages only |
| `anthropic` (API account) | Messages |
| `codex`, `grok` | Responses |
| `openai` (API account) | Responses, Chat Completions |
| `opencode-go` | Messages, Responses, or Chat Completions depending on model |
| `vercel` | Messages, Responses, and Chat Completions |
| `mistral`, `openai-compatible` | Chat Completions |

Xolotl does not translate between them. A request goes to the provider in the format the client sent, so use a client that speaks a format of the provider. `GET /<provider>/v1/models` names the endpoints of each model in `endpoints`. Where that list is wrong, for example for a model server that also speaks Messages, correct it with [`[catalog.wires]`](configuration.md#catalog). The list is only information: xolotl sends a request in another format too, and the provider answers for it. The `claude`, `codex` and `grok` subscriptions answer `404` on an endpoint they don't have.

Errors that Xolotl itself returns are in the format of the endpoint (Anthropic error JSON on `/v1/messages`, OpenAI error JSON elsewhere).

## How code-mode MCP isolates execution

Traditional MCP setups inject every upstream tool schema into the LLM's context window on every turn. Xolotl's `/mcp` gateway instead exposes only `search` and `execute`, keeping context small and credentials in OpenBao:

- **Stateless Streamable HTTP:** `/mcp` serves requests without server-side session state, advertises only the `tools` capability, and returns JSON-RPC `-32601` for unsupported probes such as prompts or resources.
- **Per-execution QuickJS sandbox:** Each `execute` call runs in a fresh QuickJS runtime with no filesystem, network, or timer access. The only I/O available to the script is calling upstream tools authorized by the client key's policy (`mcp_servers`, `allow_tools`, `deny_tools`).
- **Bounded resources:** Execution wall clock (`mcp.execute_timeout_secs`), heap (`mcp.memory_limit_mb`), tool call count (`mcp.max_tool_calls`), output size (`mcp.max_output_bytes`), and concurrency (`mcp.max_concurrent_executions`) are enforced per server configuration (see [Configuration reference](configuration.md#mcp)).
- **Origin protection:** Requests carrying a browser `Origin` header are rejected unless listed in `mcp.allowed_origins`.

For usage examples, see [Integrate SDKs and MCP code mode](integrate-sdks.md) and the [HTTP API reference](api-reference.md).
