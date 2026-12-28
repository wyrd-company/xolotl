---
relationships:
  extends: model-metadata
---

# Model trust

An owner says how far they trust each model with each kind of work. An agent asks which models can do a piece of work, and gets the trusted ones, cheapest first. The order comes from published benchmark costs, which xolotl fetches rarely and keeps.

| Word | Means |
|---|---|
| **Work type** | A kind of work, such as `execute` or `review`. An owner adds others |
| **Level** | How demanding a piece of work is: `low`, `normal` or `high` |
| **Trust** | For one effort of a model and one work type, the highest level it may do. It includes the levels below |
| **Source** | A service that publishes scores: Artificial Analysis or OpenRouter |
| **Copy** | Everything xolotl keeps of one source's last good answer |
| **Match** | Which of a source's models a model of the catalog is |

Trust is advice. A model that a key's policy allows works for that key whether or not anyone trusts it, and trust allows nothing that a policy denies.

```text
Artificial Analysis ─┐                        ┌─ policy of the key: may it see the model?
OpenRouter ──────────┴▶ scores (SQLite) ──┐   │
                                          ├──▶│─▶ GET /models ──▶ agent
owner ──▶ trust (OpenBao, configuration) ─┘   │
                     catalog, account states ─┘
```

| Module | Owns |
|---|---|
| `src/trust.rs` | Work types, levels, notes and matches: the stored document, the configuration over it, and the answer to a question |
| `src/scores/mod.rs` | The copies, when to fetch, and the lookup of a model's figures. `artificial_analysis.rs` and `openrouter.rs` each turn one source's answer into the types of this module, and nothing outside them knows a source's fields |
| `src/server/trust.rs` | The endpoints |

## The question

```http
GET /models?work=review&level=normal&apart_from=claude
Authorization: Bearer <client key>
```

| Parameter | Meaning |
|---|---|
| `work` | A work type. An unknown one is a 400 that lists the known ones |
| `level` | `low`, `normal` or `high`. Goes with `work` |
| `apart_from` | Leaves out every model of one [maker](#makers) |

```json
{
  "models": [
    {
      "provider": "codex",
      "model": "example-large",
      "name": "example-large",
      "effort": "high",
      "maker": "openai",
      "trust": { "execute": "normal", "review": "normal" },
      "note": "Follows instructions closely.",
      "input_cost_per_token": 0.000002,
      "output_cost_per_token": 0.000008,
      "cost_per_task": 0.5,
      "scores": { "intelligence_index": 60.0, "engineering_index": null },
      "tokens_per_second": 80.0,
      "best_effort": { "coding_agent_index": 55.0, "design_arena": { "website": 1200.0 } },
      "reachable": false,
      "reachable_at": 1798466700
    }
  ],
  "work_types": [{ "id": "execute", "name": "Execute" }, { "id": "review", "name": "Review" }],
  "sources": {
    "artificial_analysis": {
      "name": "Artificial Analysis",
      "url": "https://artificialanalysis.ai",
      "index_version": 5.0,
      "fetched_at": 1798430400
    },
    "openrouter": {
      "name": "OpenRouter",
      "url": "https://openrouter.ai",
      "index_version": null,
      "fetched_at": 1798430460
    }
  }
}
```

An entry is one effort of one model. Without `work`, the answer has every model the key may see, each with all its efforts, also the ones nobody trusts. The answer is `cache-control: no-store`.

| Field | Comes from |
|---|---|
| `provider`, `model` | The catalog. They identify the model in the owner's document |
| `name` | What a client sends as the model on the provider's path. See below |
| `input_cost_per_token`, `output_cost_per_token` | The catalog's list prices, in US dollars |
| `cost_per_task`, `scores`, `tokens_per_second` | Artificial Analysis, for this effort |
| `best_effort` | OpenRouter, for the model at its best effort, whatever the entry's effort is. The same in each entry of a model |
| `sources` | Who published the figures, with a link and their age. `null` for a source without a copy, and then its fields in the entries are `null` too |

**The name to send.** A policy can give a model another name, and that name can be another model's own. `name` is the one that reaches this model under the key's policy: its rename, or its own name, or `<provider>/<model>` when a rename has taken its own name.

**What a key sees.** The route takes client keys and the admin token, not a web UI session: the page reads `/admin/trust`.

- **Models that xolotl routes** need the `proxy` scope and a policy that allows the provider and the model. A model of a subscription pool also needs an account that the policy uses.
- **Models that xolotl doesn't route** need the `egress` scope, since the forward proxy is their only way through xolotl. The policy's rules, model switches and `deny_other_models` decide about `<provider>/<model>` as they do for any other model. Its `providers` list doesn't, because it names providers of xolotl.
- **The admin token** sees every model.

**Order.** By cost for each task, lowest first. Models without a known cost follow, by the sum of their list prices for input and output, and then the ones without a price. Equal ones are ordered by Intelligence Index, highest first, then by name.

### Reachable

An answer lists an unreachable model in its place, so that a client can wait for it or take the next.

| Model of | `reachable` |
|---|---|
| A subscription pool | `true` when the catalog lists the model and an account that the policy uses can serve it |
| A provider account | `true` when the catalog lists the model and the account is enabled and has a key, workload identity or `no_auth` |
| No provider of xolotl | `null`: not known |

An account of a pool can serve a model when it is enabled and logged in, and nothing blocks it. Two things block it, each until its own time: a cooldown, and a window for the model's family that is at 100% and has not reset. A window for a family is named after it, such as `7d-fable`, and applies to the models with that word between the hyphens of their name. An account is free when its last blocker ends. `reachable_at` is when the first account that the policy uses is free, and is `null` when no time is known, or when only a person can change it.

A policy's rate limits are not part of it, because they depend on the request.

### Makers

`apart_from` goes by who made a model and not by who serves it, since one provider can serve several makers' models. The first line that gives a maker decides:

| The model's name | Maker |
|---|---|
| Has a namespace, as in `anthropic/claude-example` | The namespace |
| Begins with a family in a table in `src/trust.rs`, such as `claude-`, `gpt-`, `gemini-`, `grok-`, `kimi-`, `qwen` | The family's maker |
| Has a match on Artificial Analysis | The creator given there |

Makers have IDs in lower case. The table also brings a namespace and a creator that write the same maker in different ways to one ID.

`apart_from` takes a model as `<provider>/<model>`, one of `claude`, `codex` and `grok` for the maker behind that subscription, or a maker's ID as the answer gives it. Anything else is a 400 that lists the makers known. A model whose maker is unknown is left out when `apart_from` is given, because nothing shows that it is another maker's.

`models` is a reserved provider name, because the route takes it.

## Trust

The document is one secret in OpenBao, `trust`, beside the policies: an owner's decision that nothing can rebuild. SQLite holds only what can be fetched or measured again.

```json
{
  "work_types": [{ "id": "ui-design", "name": "UI design" }],
  "fetch_for": ["claude-1a2b3c4d5e", "vercel"],
  "models": {
    "codex/example-large": {
      "note": "Follows instructions closely.",
      "match": { "artificial_analysis": "3f0c1a52-6b1e-4c1d-9a53-0d6f2b7c8e10", "openrouter": false },
      "efforts": { "high": { "execute": "normal", "review": "normal" } }
    },
    "antigravity/example-pro": {
      "outside": true,
      "efforts": { "default": { "execute": "low" } }
    }
  }
}
```

- **Work types.** `execute` and `review` always exist. An added one gets its ID from its name: lower case, with hyphens. Removing it removes its trust from every model.
- **A model is keyed by provider and name,** as in policies and `catalog.metadata`. The same model at a pay-per-use provider is rated on its own, so trusting it on a subscription never sends an agent to the one that bills.
- **`outside` marks a model that xolotl doesn't route.** The owner adds it by name. Once xolotl has a provider of that name, the entry is that provider's and the mark means nothing. Any other entry belongs to a provider of xolotl, also when that provider or its model is gone: it is unreachable, and seen only by keys whose policy allows it.
- **Writes** carry the version that was read, and use check-and-set. The document is reloaded every 60 seconds with the policies. A reload and a save exclude each other, so a reload never puts back what a save has replaced.

**Configuration.** What is set there replaces what is stored, and the page shows it as set in the configuration and doesn't edit it.

```toml
[scores]
fetch_days = 7                                # 0 turns the weekly fetch off
fetch_for = ["claude-1a2b3c4d5e", "vercel"]

[catalog.work_types]
ui-design = "UI design"

[catalog.trust."codex/example-large"]
note = "Follows instructions closely."
match = { artificial_analysis = "example-large", openrouter = false }

[catalog.trust."codex/example-large".efforts]
high = { execute = "normal", review = "normal" }
xhigh = { review = "high" }
```

- **A model** in `[catalog.trust]` replaces that model's stored entry whole.
- **A work type** in `[catalog.work_types]` takes the place of a stored one with its ID, and can't be removed on the page.
- **Trust in the configuration** can name `execute`, `review` and the work types of `[catalog.work_types]`, not stored ones. So nothing an owner removes on the page can keep xolotl from starting. A work type or level that doesn't exist is refused at startup.

**The efforts of a model** come from the first of these that has any:

1. `reasoning_levels` in `catalog.metadata`.
2. What its provider reports: `capabilities.effort` in Claude's model list, `supported_reasoning_levels` in Codex's.
3. The ones its match on Artificial Analysis has scores for.

An effort that has trust is listed as well. Efforts are in lower case, and the source's `Non-reasoning` is `none`, as clients call it. A model that has no efforts by any of these has the one row `default`: that is its key in the document, `effort` is `null` in the answer, and the client sends no effort. Scores of an entry without an effort in its name belong to this row.

## Scores

| | Artificial Analysis | OpenRouter |
|---|---|---|
| Endpoint | `GET /api/v2/language/models/free`, 200 entries a page | `GET /api/v1/benchmarks`, one answer |
| One entry is | One effort of a model | One model at its best effort |
| Gives | Intelligence Index and six capability indexes, cost for each task, list prices, tokens a second | Further Artificial Analysis indexes, such as the Coding Agent Index, and Design Arena ratings by category |
| Free limit | 100 requests in 24 hours for an organization | 500 a day |
| Key in OpenBao | `scores/artificial-analysis` | `scores/openrouter` |

The two never fill in for each other: a score at a model's best effort is served and shown as `best_effort`, beside the efforts and not in one of them. `null` means not measured, and stays `null`.

**A copy is replaced whole.** Every page has to arrive, with one index version on all of them, before a transaction replaces the copy in SQLite. When anything fails, the last good copy stays, with the error and the time of the attempt beside it.

**The scores of an answer are of one moment.** The answer first finds out which models can be reached, which can mean waiting for SQLite and OpenBao. After that, it reads the copies, the matches and the state of both sources once, and waits for nothing more. So a fetch that ends meanwhile changes every figure of the answer or none, and a key that is removed meanwhile takes all its figures out of it. With whole copies, this is why scores of two versions are never compared.

**When xolotl fetches.** Saving a key and pressing **Fetch now** fetch at once. By itself, xolotl fetches from a source when its key has not been tried since it was saved, which is so when no requests were left at the time. It also fetches when a day has passed since the last attempt, and one of these holds:

- The copy is `fetch_days` old.
- A chosen account has listed a model since the last attempt that it never listed before.
- The last attempt failed.

Whoever asks for a fetch, these hold:

- **An attempt is recorded before its first request,** so a process that keeps restarting doesn't keep fetching.
- **The limit is kept,** as the last response gave it: how many requests are left, and when they come back. With none left, no request is sent before that time, whoever asks and whichever page is next. A 429 counts as none left. The limit belongs to an organization and not to a key, so it stays when a key is removed or replaced. A key of another organization then waits as well, for a day at most.
- **After a 401 or 403,** nothing is sent until the key is replaced.
- **One fetch of a source runs at a time.**
- **A question never fetches.**

**Accounts to fetch for.** An owner chooses accounts by ID: a subscription account, or a provider account by its name. At each catalog refresh, xolotl asks every chosen account for its own model list, beside the list that the catalog takes from the pool. SQLite keeps the models that each has listed, because the catalog is empty after a restart. The first list of an account only fills the table. A model that disappears and comes back is not new. A list that can't be read, and `static_models`, change nothing.

**Removing a key** removes its figures. The key goes first, then the copy, the state of its last fetch and the matches. The limit stays. Figures are served only while their source has a key, so what a crash between the two leaves behind isn't served, and it is deleted at the next reload. A fetch that is running when its key is removed or replaced stores nothing. Each time a key is saved or removed counts as a new installation, also when the same key is entered again. A fetch belongs to the installation it started with, and stores its copy only while that is the current one. Changing a key and storing a copy exclude each other.

The figures are for use within the organization that holds the key. `/models` needs a client key and `/admin` an administrator, and neither the logs nor telemetry carry figures.

**Matching.** Each source has its own identity for a model:

| | Artificial Analysis | OpenRouter |
|---|---|---|
| Identity | The `id` of an entry. It stands for the model that the entry belongs to | `model_permaslug` |
| Name to compare | The slug without the effort | The last segment of the slug |

Artificial Analysis names an effort in brackets at the end of an entry's name, as in `Example Large (High)`. The entry's slug without that effort is the model's, and the model's highest effort has the plain slug. Names are compared in lower case, with hyphens for dots and without a date at the end, by the last segment of the catalog's name.

A model that has no match is compared by name after each fetch. What it finds is kept in SQLite by the source's identity, and holds for as long as the source lists that identity, whatever its name becomes. An owner's choice in the document wins over it. `false` says that the model has no match there. The configuration also takes a slug of Artificial Analysis.

## Administration

All of these need the `admin` scope.

| Route | Does |
|---|---|
| `GET /admin/trust` | Everything the page shows |
| `PUT /admin/trust` | Saves the document |
| `POST /admin/trust/preview` | What a document that is not saved would offer |
| `PUT` and `DELETE /admin/scores/{source}/key` | Saves or removes a key. A key is never served |
| `POST /admin/scores/{source}/fetch` | Fetches now |

`{source}` is `artificial-analysis` or `openrouter`.

- **Reading.** The answer has `version`, `document` as it is stored, `configured` with what the configuration sets, `work_types` and `fetch_for` as they take effect, `models` with every model and effort in the form of `/models`, `matches` with what each model is at each source and whether an owner chose it, `choices` with the models of each source, `accounts` that can be chosen, and `sources`. A source has `key` (whether one is set), `fetched_at`, `index_version`, `requests_left`, `resets_at`, `attempted_at`, `error`, `fetching`, and `reason`: the model that caused the last fetch, if one did.
- **Saving.** The body is `{"version": 3, "document": {...}}`. `version` is the one that was read, and 0 when nothing is stored. The answer is what `GET` gives. When someone else has saved in between, it is a 409 with nothing changed. A document with an unknown work type or level is a 400, and so is a new entry for a provider that xolotl doesn't have, unless it is `outside`. Entries that are stored already may stay.
- **Preview.** The body is `{"document": {...}, "apart_from": "claude"}`. The answer has the models offered for each work type and level, for the draft and for what is saved, from the function that answers `/models`. It also has the draft's `models` and `matches`, so a new match shows its figures before it is saved. The page sends it as the person edits, as the policy editor does.
- **Keys.** The body of `PUT` is `{"api_key": "..."}`, as for a provider's key. It answers as soon as the key is stored, with the source as in `GET`, and a fetch begins. `fetching` is `true` then. With no requests left, the key is stored and nothing is sent: `fetching` is `false`, `requests_left` is 0 and `resets_at` says when. The key has not been tried then, so xolotl fetches by itself once that has passed, whatever `fetch_days` is. `DELETE` answers with the source as in `GET`, without a key.
- **Fetching.** **Fetch now** answers when the fetch has ended, with the source as in `GET`: a fetch that failed has its `error`, and the copy it kept. It is a 409 while another one runs, and a 429 with `retry-after` while no requests are left.

| Command | Does |
|---|---|
| `xolotl models`, with `--refresh` and `--metadata` | Lists the catalog |
| `xolotl models trust` | Lists every model with its trust |
| `xolotl models trust codex/example-large --effort high execute=normal review=none --note "..."` | Changes one model. `none` takes trust away. `--match-artificial-analysis` and `--match-openrouter` take an identity, `none` or `auto`. `--outside` adds a model that xolotl doesn't route |
| `xolotl models work-types`, with `add <name>` and `remove <id>` | The work types |
| `xolotl models offered execute normal --apart-from claude` | Asks `/models` |
| `xolotl scores` | The sources, with their age, requests left and errors |
| `xolotl scores set-key <source>`, `remove-key`, `fetch` | The keys. `set-key` reads the key as `xolotl providers set-key` does |
| `xolotl scores fetch-for <account>...` | Chooses the accounts |

A command that changes the document reads it, changes it and saves it, and does so again after a 409.

## The page

**Models** has two tabs: **Trust** and **Catalog**. Trust shows the sources, a bar, and the ratings in one of three layouts:

| Layout | Shows |
|---|---|
| **Table** | A row for each effort, with its index, cost, speed and a control for each work type. An effort is marked Pareto when no cheaper one scores as high. Above it, what a question gets for each work type and level |
| **Chart** | Index against cost for each task, with the efforts of a model joined by a line. The filter leaves the scale and the Pareto line as they are for all models. The selected model's ratings are beside it, and what a question gets above it |
| **By work** | For each work type, a lane for each level with the models a question gets, in their order. Efforts are added, dragged in and removed |

- **One draft for all three.** Switching the layout keeps it. Nothing is in effect until **Save**, and what a question would get is shown before that, from the preview, beside what it gets now. The layout is remembered in the browser, as the policy editor's is.
- **The bar is the same in each layout:** the layout, the index to show, a filter, **Model**, **Work type**, **Discard** and **Save**. The filter stays when the layout changes, and finds the same models. When a draft can't be saved, the reason is in the bar, and what the last draft without a fault gets stays shown until the scores change.
- **What a question gets has one head in each layout,** with the choice of a maker to leave out. Where the draft changes what comes first, it says what comes first now.
- **Models nobody trusts** are listed below the trusted ones, folded, with their notes. A row moves to the other list when it is saved, not while it is edited.
- **Accounts to fetch for** are ticked by account, below the sources, under the name that **Accounts** shows.
- **Each source's match is chosen beside its figures.**
- **Nothing opens a dialog.** Keys, notes, matches, models and work types are entered in place. Removing a key takes two presses, and the second button names what goes with it: the key and its figures. It has no undo, because xolotl never serves a key.

The page has the credit that the sources ask for: each is named with a link where its figures are.
