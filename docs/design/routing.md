# Routing and policies

Every provider has its own path: `/<provider>/...`, for a subscription pool (`claude`, `codex`, `grok`, `opencode-go`) or a provider account by its name. A request reaches that provider and no other, in the format the client sent. The key's policy decides which of the provider's models it may use, and under what names.

There is no path that several providers share, and nothing is translated ([#246](https://github.com/wyrd-company/xolotl/issues/246)). Both were tried. With one set of names for every provider, a client was offered models it wasn't built for: Claude Code listed the Claude models that a pay-per-use gateway resells, and sessions started on them were billed there. A name could also move to another provider when a policy excluded a model. A client pointed at `/claude` can't be offered, or billed for, a model that another provider sells, even when both speak the same format.

## Model catalog

`src/catalog.rs` keeps the list of models each provider serves and the [model metadata](model-metadata) used for client context hints and list-price accounting.

- **Discovery** runs at startup and every `catalog.refresh_secs` (default 600 s), on `POST /admin/catalog/refresh` (`xolotl models --refresh`), after account login/import, reset, enable/disable or removal, after provider key changes, and on admin reload.
  - The refresh endpoint accepts an optional comma-separated `providers` query to refresh selected providers; omit it to refresh the whole catalog. Eligible providers are the subscription pools and enabled provider accounts.
  - Account views refresh the provider pool; discovery is shared across its accounts. Completed device logins in the web UI trigger refresh through this endpoint.
  - Codex, Claude, Grok and OpenCode Go are asked using one of their accounts. For Codex, `catalog.codex_client_version` is sent, because the backend filters models by client version.
  - Provider accounts are asked via `GET /v1/models` (`?limit=1000` for Anthropic API accounts, whose list is paged).
- **Static models** from `[catalog.static_models]` are added on top. Before the first discovery completes, the catalog holds only these, so requests work from the start.
- If discovery fails for a provider, its previous list is kept.

## Wire formats

There are three LLM wire formats: Anthropic Messages (`/v1/messages`), OpenAI Responses (`/v1/responses`) and OpenAI Chat (`/v1/chat/completions`). Each provider speaks some of them:

| Provider | Formats |
|---|---|
| `claude` | Messages |
| `codex` | Responses |
| `grok` | Responses |
| `opencode-go` | per model: a fixed list speaks Messages, another Responses, the rest Chat |
| `anthropic` kind | Messages |
| `openai` kind | Responses, Chat |
| `vercel` kind | all three |
| other provider accounts | Chat |

`[catalog.wires]` overrides this for a provider (`llamacpp = ["chat", "messages"]`) or a single model (`"opencode-go/new-model" = ["messages"]`). Claude subscription accounts can't be overridden: a `claude` or `claude/<model>` key fails config validation.

The formats are information, not a gate: `ModelCatalog::endpoints` turns them into the `endpoints` that the model lists, `xolotl policies view` and the web UI show. Requests don't consult them. A format the provider doesn't speak is the provider's error to give, because a provider account may speak one that the catalog doesn't know about.

`src/decode/` reads whole responses in these formats for the [exchange export](export.md#assembly). It never touches what the client gets.

## Policies

A policy (`src/policy.rs`) is stored in OpenBao at `policies/<name>`, and every client key belongs to one. Fields are described in the user documentation ([Policies and client keys](../user/policies-and-keys.md)); the example is [`examples/policies/devcontainer.toml`](../../examples/policies/devcontainer.toml).

**Models.** The policy must allow the provider. Then the first entry of `rules` whose glob matches `model` or `provider/model` decides, else the model's `models` switch, else `deny_other_models`.

**Names.** `Policy::names` gives the names on one provider's path: each allowed model's rename, else the provider's own name for it. `renames` maps `provider/model` to a name. It is one setting for one job: a shorter or steadier name than the provider's, such as `kimi-k3` for Vercel's `moonshotai/kimi-k3`.

- A rename belongs to its provider. Two providers can each give a model the same name, and one provider's rename says nothing about another's models. Two models of one provider can't be renamed to the same name.
- A rename overrides a model of the same name on that provider, while the provider lists the renamed model. One the provider has retired takes no name from a model it still serves.
- A rename allows nothing: a denied model stays hidden, and takes no name.
- The model's own name keeps working. Only the list changes. That holds for a model the provider serves without listing it, even when another provider lists that name.

**Lookup.** `Policy::lookup` resolves a requested name on a provider's path:

1. A name of `Policy::names` is that model.
2. `<provider>/` in front always means this provider's own model, which settles a name such as Vercel's `mistral/…` before discovery has listed it.
3. A name that belongs elsewhere gets a 404 from xolotl, not from the provider: a model another provider lists, one with another provider's name in front, or a rename of a model that isn't here. A model the policy renames on this provider is here, listed or not.
4. Any other name is taken as the provider's own model name and goes upstream if the policy allows it, because a provider account may serve models it doesn't list.

A model the policy refuses gets a 403. An LLM request in a session is looked up as if the policy still allowed the models the session keeps ([Models a session keeps](sessions.md#models-a-session-keeps)).

**Older policies.** `policy::from_stored` converts what an earlier release stored each time it reads it, and only saving the policy stores the new form. From before each provider had its own names, it drops `precedence` and `winners`, and turns each of `aliases` into a rename of the alias's first target on each provider. A model has one name, so an alias of a model that has a rename already is dropped, and one that is the model's own name gives way to any other. The log says what was converted and dropped, once per policy and start. An alias also reached a model that the rules deny, and could give a listed model's name to one the provider serves without listing it; a rename does neither. The second can't be kept: a stored rename and a stored alias look the same once converted, and a rename left over from a retired model must not take the name of a model the provider still serves.

The names a policy gives can be inspected with `xolotl policies view <name>` (`GET /admin/policies/<name>/view`). Its `catalog` has every model of the allowed providers with the rule that decided, its name, or the model that took its name (`taken_by`). Its `accounts` maps each subscription provider the policy allows to the accounts that exist now and that the policy's `accounts` entry takes. It is `null` when the accounts can't be read, and the rest of the view still answers, because the web UI's save depends on the preview; a policy that allows no subscription provider reads nothing.

`PUT /admin/policies/<name>` adds a `warnings` list to its answer, present only when there is a warning, naming each allowed subscription provider with no `accounts` entry, for a policy with the `proxy` or `admin` scope. The warning reads the policy and not the pool, so an entry that names only removed accounts does not warn; it shows as an empty list in the view. `warnings` is read-only: `PUT` drops it from its input, so that an answer can be sent back, and refuses every other unknown field.

## Provider paths

The provider must be allowed by the policy: 403 otherwise.

| Path under `/<provider>` | Behaviour |
|---|---|
| `POST` on the wire-format endpoints: `/v1/messages`, `/v1/messages/count_tokens`, `/v1/responses`, `/v1/responses/compact`, `/v1/chat/completions` | An [LLM request](#llm-requests). |
| `GET /v1/models` | The model names the policy exposes on this provider, each with its endpoints. In Anthropic's list format when the request carries `anthropic-version` (Claude Code), and in the Grok CLI's for `grok-shell`. |
| `GET /backend-api/codex/models`, on `codex` | The same names in Codex's own catalog format. |
| `/backend-api/codex/responses` and `/backend-api/codex/responses/compact`, on `codex` | Aliases of the `/v1` paths, for clients configured against the ChatGPT backend path. |
| `GET /v1/responses`, on `codex` | 426: Codex tries a WebSocket first, and falls back to HTTP. |
| Anything else, on a provider account | A raw passthrough to its base URL, with any method. The client's credentials are stripped and the provider's key is injected. JSON bodies are buffered so that `model` can be resolved and checked against the policy, and forwarded as they came unless the name changes; other bodies (multipart uploads) are streamed. |
| Anything else, on `opencode-go` | The same passthrough through the account pool, so load balancing, failover and usage tracking still apply. The body is always buffered, because failover may resend it. |
| Anything else, on `claude`, `codex` or `grok` | 404. |

A path that starts with no provider is a 404. For `/v1/...` and `/backend-api/...`, where clients of older releases call, the message says to add a provider to the base URL.

## LLM requests

`route_json` in `src/server/mod.rs`:

1. Authorize with the `proxy` scope; parse the body and read `model`.
2. Look the name up on the provider, with the models the request's session keeps.
3. Break the session's [context lock](sessions.md#context-lock) if the name now means another model, or the policy can use no account of the locked pool.
4. Send it, with `model` rewritten to the provider's name.
   - **Pools:** the request goes to the pool ([Subscription accounts](subscriptions.md)), which refuses a path it has no upstream for with a 404.
   - **Provider accounts:** the provider's key is injected (Bearer, plus `x-api-key` on `/v1/messages`). Anthropic API accounts get the key in `x-api-key` only, or a bearer token from workload identity federation, and their headers are prepared for the API ([Accounts](accounts.md#anthropic-and-openai-api-accounts)). For Mistral, a few OpenAI parameter spellings it rejects are rewritten.

A provider account and OpenCode Go also get the query the client sent; the other pools have fixed URLs.

Errors use the shape of the endpoint that was called: Anthropic-style on `/v1/messages`, OpenAI-style elsewhere.

Upstream redirects are never followed, on any route: a 3xx is relayed to the client as is, so provider credentials and account tokens never reach another origin.
