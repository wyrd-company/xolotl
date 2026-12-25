---
xolotl: major
---

A client now always names its provider in the URL. The shared URL is gone: `/v1/...` and `/backend-api/codex/...` answer 404, and xolotl no longer translates between the Anthropic Messages, OpenAI Responses and Chat Completions formats. Before you upgrade, point every client at its provider's path, which 0.8.4 already serves:

- Claude Code: `ANTHROPIC_BASE_URL=<xolotl>/claude`.
- Codex: `base_url = "<xolotl>/codex/v1"` and, if you set it, `model_catalog_url = "<xolotl>/codex/backend-api/codex/models"`.
- Grok: `base_url = "<xolotl>/grok/v1"`.
- An OpenAI SDK or an embeddings client: `<xolotl>/<provider>/v1`.

`/mcp`, `/v0/management/` and the web UI stay where they are. A client reaches a provider only in a format that provider speaks, and a request never moves to another provider.

Policies name models with `renames` alone, and each rename belongs to its provider, so two providers can give a model the same name. `precedence`, `winners` and `aliases` are gone. Stored policies are converted when xolotl reads them, and an alias becomes a rename of its first target on each provider. Check policies that use aliases:

- A model has one name. An alias is dropped, with a warning in the log, if its model already has a rename or another alias.
- A renamed model is listed under its new name only. Its own name still works in requests.
- An alias could reach a model that the policy's rules deny. A rename can't: add an allow rule for the model.
- An alias could give the name of a model the provider lists to one it serves without listing it. A rename can't: the listed model keeps its name.
- An alias no longer falls back to its other targets.

`xolotl policies put` refuses a file that still has a removed field. `translated_endpoints` is gone from the model lists and the admin API. In a policy's view, each entry of `models` has a `provider`, a `name` and a `model` instead of `targets` and `alias`, `taken_by` is the name of a model, and `shared` is gone.
