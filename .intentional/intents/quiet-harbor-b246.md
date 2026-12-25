---
xolotl: major
---

An LLM request now always names its provider in the URL. The shared URL is gone: `/v1/...` and `/backend-api/codex/...` answer 404. Change the base URL of every client that uses it. 0.8.4 already serves the new paths, so you can do this before the upgrade; from an older release, upgrade to 0.8.4 first or change the URLs when you upgrade.

- Claude Code: `ANTHROPIC_BASE_URL=<xolotl>/claude`.
- Codex: `base_url = "<xolotl>/codex/v1"` and, if you set it, `model_catalog_url = "<xolotl>/codex/backend-api/codex/models"`.
- A client set up with a ChatGPT base URL that ends in `/backend-api`: `<xolotl>/codex/backend-api`.
- Grok: `base_url = "<xolotl>/grok/v1"`.
- An Anthropic SDK: `<xolotl>/<provider>`, without `/v1`. The provider is `claude` for Claude subscriptions, or the name of a provider account.
- An OpenAI SDK or an embeddings client: `<xolotl>/<provider>/v1`.

`/mcp`, `/v0/management/` and the web UI stay where they are.

xolotl no longer translates between the Anthropic Messages, OpenAI Responses and Chat Completions formats, and a request never moves to another provider. If a client relied on translation, point it at a provider that speaks its format, or change the format it uses.

Policies name models with `renames` alone, and each rename belongs to its provider, so two providers can give a model the same name. `precedence`, `winners` and `aliases` are gone. Stored policies are converted when xolotl reads them, and an alias becomes a rename of its first target on each provider. Check policies that use aliases:

- A model has one name. An alias is dropped, with a warning in the log, if its model already has a rename or another alias. An alias that only repeats its model's own name gives way without a warning, because that name still works.
- A renamed model is listed under its new name only. Its own name still works in requests, unless another model on the same provider has been renamed to it. Then `<provider>/<model>` still reaches it.
- An alias could reach a model that the policy's rules deny. A rename can't. The first rule that matches decides, so change the rule that denies the model, or put an allow rule for `<provider>/<model>` above it.
- An alias could give the name of a model the provider lists to one it serves without listing it. A rename can't: the listed model keeps its name.
- An alias no longer falls back to its other targets.

`xolotl policies put` refuses a file that still has a removed field. `translated_endpoints` is gone from the model lists and the admin API. In a policy's view, each entry of `models` has a `provider`, a `name` and a `model` instead of `targets` and `alias`, `taken_by` is the name of a model, and `shared` is gone.
