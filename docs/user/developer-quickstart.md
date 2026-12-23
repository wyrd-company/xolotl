---
title: Developer quickstart
order: 17
product: xolotl
---

In this tutorial, we connect an application to a running Xolotl proxy using a client key, list the policy's models, send a chat completion request, run a code-mode MCP script at `/mcp`, and verify the contract against Xolotl's generated API and configuration references.

## Prerequisites

We need a running Xolotl instance and a client key whose policy grants the `proxy` and `mcp` scopes. If you do not have one yet, start the local demo from the [Quickstart](quickstart.md) (`docs/web-ui-demo.sh`) in another terminal, or use your own deployment URL and key:

```sh
export XOLOTL_URL="http://127.0.0.1:8317"
export XOLOTL_API_KEY="<your-client-key>"
```

Replace `<your-client-key>` with the `api_key` stored in OpenBao at `secret/xolotl/keys/<policy>/<client>`.

## 1. Check server readiness

Now we call the unauthenticated readiness probe to confirm Xolotl can reach SQLite and OpenBao:

```sh
curl -fsS "$XOLOTL_URL/readyz"
```

Expected output:

```text
ready
```

## 2. List the models exposed to our key

Next, we call `GET /v1/models` with our client key as a bearer token:

```sh
curl -fsS "$XOLOTL_URL/v1/models" \
  -H "Authorization: Bearer $XOLOTL_API_KEY"
```

Expected output (model IDs depend on your policy and configured providers):

```json
{
  "object": "list",
  "data": [
    {
      "id": "qwen3-coder",
      "object": "model",
      "owned_by": "local"
    }
  ]
}
```

## 3. Send an OpenAI-compatible chat completion

Now we send a request to `POST /v1/chat/completions` using one of the model IDs returned in step 2 (here `qwen3-coder`):

```sh
curl -fsS "$XOLOTL_URL/v1/chat/completions" \
  -H "Authorization: Bearer $XOLOTL_API_KEY" \
  -H "Content-Type: application/json" \
  -d '{
    "model": "qwen3-coder",
    "messages": [{"role": "user", "content": "Reply with the single word ok."}]
  }'
```

Expected output: an OpenAI Chat Completions JSON response with `choices[0].message.content`. Xolotl routes the model through the policy and translates wire formats automatically if the upstream provider speaks Messages or Responses instead of Chat Completions (see [Wire formats, translation, and code mode](wire-formats-and-translation.md)).

## 4. Call an upstream tool through `/mcp`

Now we invoke the code-mode MCP endpoint at `POST /mcp` to search for available tools exposed by the key's policy:

```sh
curl -fsS "$XOLOTL_URL/mcp" \
  -H "Authorization: Bearer $XOLOTL_API_KEY" \
  -H "Content-Type: application/json" \
  -H "Accept: application/json, text/event-stream" \
  -H "MCP-Protocol-Version: 2025-11-25" \
  -d '{
    "jsonrpc": "2.0",
    "id": 1,
    "method": "tools/call",
    "params": {
      "name": "search",
      "arguments": {"query": ""}
    }
  }'
```

Expected output: a JSON-RPC result containing TypeScript declarations for up to 20 tools allowed by the policy, which we can then invoke in a single sandboxed script using the `execute` tool.

## What we built and where to go next

We verified server readiness, discovered policy-filtered models, completed an LLM request through `/v1/chat/completions`, and queried the code-mode MCP gateway at `/mcp`.

- Explore SDK snippets, passthroughs, and `execute` scripts in [Integrate SDKs and MCP code mode](integrate-sdks.md).
- Automate client key creation and revocation in [Automate client key provisioning](automate-keys.md).
- Look up every endpoint and status code in the [HTTP API reference](api-reference.md) or download [http-api.openapi.yml](definitions/http-api.openapi.yml).
- Check server settings and defaults in the [Configuration reference](configuration.md) or download [configuration.schema.v1.json](definitions/configuration.schema.v1.json).
