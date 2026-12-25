---
title: Developer quickstart
order: 17
product: xolotl
---

In this tutorial, we connect an application to a running Xolotl proxy using a client key, check readiness, list policy-exposed models, send a chat completion request, discover and execute an upstream MCP tool through `/mcp`, and verify the contract against Xolotl's generated HTTP API and configuration references.

## Prerequisites

We need a running Xolotl instance and a client key whose policy grants both `proxy` and `mcp` scopes.

If you are using the disposable local demo (`docs/web-ui-demo.sh` from the [Quickstart](quickstart.md)), wait for it to print `Open http://127.0.0.1:<port> ...`, then run the block below in a second terminal (replacing `<port>` with the printed port) to export `XOLOTL_URL` and read the seeded `devcontainer/workstation` key from the disposable OpenBao container:

```sh
export XOLOTL_URL="http://127.0.0.1:<port>"
BAO_CONTAINER=$(docker ps --filter "name=xolotl-demo-" --format "{{.Names}}" | grep -- "-bao$" | head -n1)
BAO_PORT=$(docker inspect -f '{{range .Config.Env}}{{println .}}{{end}}' "$BAO_CONTAINER" | sed -n 's/^BAO_DEV_LISTEN_ADDRESS=127\.0\.0\.1://p')
export XOLOTL_API_KEY=$(docker exec -e "BAO_ADDR=http://127.0.0.1:$BAO_PORT" -e BAO_TOKEN=xolotl-demo-root "$BAO_CONTAINER" bao kv get -field=api_key secret/xolotl/keys/devcontainer/workstation)
```

If you are using your own Xolotl deployment instead, export your server URL and a client key retrieved from your OpenBao server (`secret/xolotl/keys/<policy>/<client>`):

```sh
export XOLOTL_URL="http://127.0.0.1:8317"
export XOLOTL_API_KEY="<your-client-key>"
```

## 1. Check server readiness

Now we call the unauthenticated readiness probe to confirm Xolotl can reach SQLite and OpenBao:

```sh
curl -fsS --noproxy '*' "$XOLOTL_URL/readyz"
```

Expected output:

```text
ready
```

## 2. List the models exposed to our key

Each provider has its own path. Our demo's model server is the provider account `local`, so we call `GET /local/v1/models` with our client key as a bearer token:

```sh
curl -fsS --noproxy '*' "$XOLOTL_URL/local/v1/models" \
  -H "Authorization: Bearer $XOLOTL_API_KEY"
```

Expected output (in the local demo, `devcontainer` exposes `gemma-4-12b` and `qwen3-coder` on `local`):

```json
{
  "object": "list",
  "data": [
    { "id": "gemma-4-12b", "object": "model", "owned_by": "local" },
    { "id": "qwen3-coder", "object": "model", "owned_by": "local" }
  ]
}
```

## 3. Send an OpenAI-compatible chat completion

Now we send a request to `POST /local/v1/chat/completions` using `qwen3-coder`:

```sh
curl -fsS --noproxy '*' "$XOLOTL_URL/local/v1/chat/completions" \
  -H "Authorization: Bearer $XOLOTL_API_KEY" \
  -H "Content-Type: application/json" \
  -d '{
    "model": "qwen3-coder",
    "messages": [{"role": "user", "content": "Summarize the demo."}]
  }'
```

Expected output: an OpenAI Chat Completions JSON response with `choices[0].message.content`. Xolotl checks the model against the policy and sends the request as it came. Each provider speaks its own formats (see [Wire formats and code mode](wire-formats-and-translation.md)).

## 4. Discover upstream MCP tools with `search`

Now we invoke the code-mode MCP endpoint at `POST /mcp` to inspect the TypeScript declarations of upstream tools allowed by the key's policy:

```sh
curl -fsS --noproxy '*' "$XOLOTL_URL/mcp" \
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

Expected output: a JSON-RPC response containing `declare const project_notes: { find_notes(...): Promise<unknown>; };`.

## 5. Call an upstream MCP tool with `execute`

Now we run a short sandboxed JavaScript snippet through the `execute` tool to call `project_notes.find_notes` and return its result:

```sh
curl -fsS --noproxy '*' "$XOLOTL_URL/mcp" \
  -H "Authorization: Bearer $XOLOTL_API_KEY" \
  -H "Content-Type: application/json" \
  -H "Accept: application/json, text/event-stream" \
  -H "MCP-Protocol-Version: 2025-11-25" \
  -d '{
    "jsonrpc": "2.0",
    "id": 2,
    "method": "tools/call",
    "params": {
      "name": "execute",
      "arguments": {
        "code": "return await project_notes.find_notes({title: \"Launch\"});"
      }
    }
  }'
```

Expected output: a JSON-RPC result with `"isError": false` and the matched note returned by the upstream `project-notes` MCP server, with Xolotl injecting the server's OpenBao header secret transparently.

## What we built and where to go next

We verified server readiness, listed policy-filtered models, completed a chat request through `/local/v1/chat/completions`, discovered allowed MCP tools with `search`, and invoked an upstream tool inside the QuickJS sandbox with `execute`.

- Explore SDK snippets, provider paths, and `execute` patterns in [Integrate SDKs and MCP code mode](integrate-sdks.md).
- Automate client key creation and revocation in [Automate client key provisioning](automate-keys.md).
- Look up every endpoint, request/response schema, and error shape in the [HTTP API reference](api-reference.md) or download [http-api.openapi.yml](definitions/http-api.openapi.yml).
- Check server settings, precedence, and defaults in the [Configuration reference](configuration.md) or download [configuration.schema.v1.json](definitions/configuration.schema.v1.json).
