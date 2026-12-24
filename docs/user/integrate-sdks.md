---
title: Integrate SDKs and MCP code mode
order: 18
product: xolotl
---

This guide shows how to call Xolotl's LLM endpoints, provider paths, code-mode MCP server, and T3 Code management hub endpoints from application code. All examples use `XOLOTL_URL` (for example `http://xolotl:8317`) and `XOLOTL_API_KEY` (a client key issued under a policy with the required scope).

Xolotl accepts client keys in `Authorization: Bearer <key>`, bare `Authorization`, `x-api-key`, or `x-management-key`.

## Call OpenAI-compatible SDKs

Point any OpenAI SDK at `<XOLOTL_URL>/v1` with `XOLOTL_API_KEY` as the API key and any model name or alias exposed by the key's policy:

```js
const response = await fetch(`${process.env.XOLOTL_URL}/v1/chat/completions`, {
  method: "POST",
  headers: {
    Authorization: `Bearer ${process.env.XOLOTL_API_KEY}`,
    "Content-Type": "application/json",
  },
  body: JSON.stringify({
    model: "fast",
    messages: [{ role: "user", content: "Summarize the release notes." }],
  }),
});
const data = await response.json();
console.log(data.choices[0].message.content);
```

For OpenAI Responses workloads, send `POST /v1/responses` (or `/backend-api/codex/responses` for ChatGPT-backend-compatible clients). Verify that `GET /v1/models` returns the expected model names and aliases for the key.

## Call Anthropic Messages SDKs

Set `ANTHROPIC_BASE_URL` to `<XOLOTL_URL>` (without `/v1`) and pass `XOLOTL_API_KEY` in `x-api-key` or `Authorization: Bearer`:

```sh
curl -fsS "$XOLOTL_URL/v1/messages" \
  -H "x-api-key: $XOLOTL_API_KEY" \
  -H "anthropic-version: 2023-06-01" \
  -H "Content-Type: application/json" \
  -d '{
    "model": "claude-haiku-5-5",
    "max_tokens": 128,
    "messages": [{"role": "user", "content": "Hello"}]
  }'
```

To estimate prompt size before inference, call `POST /v1/messages/count_tokens`. Native Messages providers answer directly; translated targets return a local UTF-8 byte estimate with `"estimated": true` and an `x-xolotl-token-count` header.

## Call one provider on its own path

Put a provider's name in front of the path to reach that provider and no other: `/claude`, `/codex`, `/grok`, `/opencode-go`, or the name of a provider account such as `/vercel`. An SDK works there with only its base URL changed:

- OpenAI SDKs: `<XOLOTL_URL>/<provider>/v1`
- Anthropic SDKs: `<XOLOTL_URL>/<provider>`

`GET /<provider>/v1/models` lists the models your key can use there. Requests are not translated, so call an endpoint the provider speaks. See [One path per provider](routing-and-sessions.md#one-path-per-provider).

On a provider account and `/opencode-go`, every other path and method is passed through too, such as OCR, embeddings, or account billing queries. Xolotl strips the client key and injects the provider credential from OpenBao:

```sh
curl -fsS "$XOLOTL_URL/mistral/v1/ocr" \
  -H "Authorization: Bearer $XOLOTL_API_KEY" \
  -H "Content-Type: application/json" \
  -d '{"model": "mistral-ocr-latest", "document": {"type": "document_url", "document_url": "https://example.com/doc.pdf"}}'
```

The key's policy must allow the provider, and when the request body is JSON with a `model` field, the policy must also allow that model.

## Run MCP code-mode `search` and `execute`

Connect any Streamable HTTP MCP client to `<XOLOTL_URL>/mcp` using a key whose policy grants the `mcp` scope. Instead of exposing every upstream tool individually, `/mcp` exposes two tools:

1. **`search` (`{ query }`)**: returns TypeScript declarations for up to 20 allowed tools whose server name, tool name, or description contains every word in `query` (an empty string lists all allowed tools):

```ts
/** github-work: GitHub, work account */
declare const github_work: {
  /** Create an issue */
  create_issue(args: {
    owner: string;
    repo: string;
    title: string;
    body?: string;
  }): Promise<unknown>;
};
```

2. **`execute` (`{ code }`)**: runs the body of an async JavaScript function inside a QuickJS sandbox and returns `{ result, logs, calls }` or `{ error, logs, calls }`:

```js
const issues = await github_work.list_issues({
  owner: "acme",
  repo: "api",
  state: "open",
});
return JSON.parse(issues)
  .filter((i) => i.labels.some((l) => l.name === "bug"))
  .map((i) => i.number);
```

- Always `await` every tool call you depend on. When `code` returns, Xolotl stops waiting for unawaited calls, which may never start or may be logged as `cancelled`.
- Use `codemode.call(server, tool, args)` to invoke a tool dynamically by name.
- Browser callers must send an `Origin` listed in `mcp.allowed_origins`; non-browser MCP clients omit `Origin`.

## Integrate T3 Code management hubs

To read pool usage and redeem Codex reset credits from a hub client, issue a key under a `management`-only policy (download [hub-policy.toml](examples/hub-policy.toml)) and call the `/v0/management/*` endpoints documented in the [HTTP API reference](api-reference.md#management-hubs):

1. `GET /v0/management/auth-files` lists enabled Codex and Claude accounts with cooldown timestamps.
2. `POST /v0/management/api-call` proxies provider usage checks and Codex reset-credit redemption using the account's stored credential.
3. `POST /v0/management/reset-quota` clears Xolotl's cooldown and last error after a credit redemption and schedules a usage poll.

## Verify the integration

Confirm that `GET /v1/models` returns HTTP `200`, your inference or `/mcp` call succeeds, and any error responses match the status codes in the [HTTP API reference](api-reference.md) ([download http-api.openapi.yml](definitions/http-api.openapi.yml)). For translation rules and sandbox boundaries, see [Wire formats, translation, and code mode](wire-formats-and-translation.md).
