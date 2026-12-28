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

```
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
| `apart_from` | Leaves out every model of one maker: the maker of a provider (`claude`) or of a model (`antigravity/gemini-4-neon`) |

```json
{
  "models": [
    {
      "provider": "codex",
      "model": "example-large",
      "effort": "high",
      "maker": "openai",
      "trust": { "execute": "normal", "review": "normal" },
      "note": "Follows instructions closely.",
      "cost_per_task": 0.5,
      "intelligence_index": 60.0,
      "reachable": false,
      "reachable_at": 1798466700
    }
  ],
  "work_types": [{ "id": "execute", "name": "Execute" }, { "id": "review", "name": "Review" }],
  "scores": {
    "source": "Artificial Analysis",
    "url": "https://artificialanalysis.ai",
    "index_version": 5.0,
    "fetched_at": 1798430400
  }
}
```

Without `work`, the answer has every model the key may see, each with all its efforts, also the ones nobody trusts. `scores` is `null` without a copy. The answer is `cache-control: no-store`.

**What a key sees.** Any key with the `proxy` scope sees the models of the providers in the catalog that its policy allows, under the provider's own names, which work next to a policy's renames. A model of a subscription pool needs an account that the policy uses. A model that xolotl does not route is seen by keys with the `egress` scope, because the forward proxy is their only way through xolotl. The admin token and a web UI session see every model.

**Order.** By cost for each task, lowest first. Models without a known cost follow, by the sum of their list prices for input and output, and then the ones without a price. Equal ones are ordered by Intelligence Index, highest first, then by name.

**Reachable.** An answer lists an unreachable model in its place, so that a client can wait for it or take the next.

| Model of | `reachable` |
|---|---|
| A subscription pool | `true` when the catalog lists the model and an account that the policy uses can serve it: enabled, logged in, not cooling down, and with no window for the model's family at 100%. Otherwise `false`, with `reachable_at` when a cooldown or a reset ends it |
| A provider account | `true` when the catalog lists the model and the account is enabled and has a key or needs none |
| No provider of xolotl | `null`: not known |

A policy's rate limits are not part of it, because they pass within a minute or a day and depend on the request.

**Maker.** `apart_from` goes by who made a model and not by who serves it, since one provider can serve several makers' models. The maker comes from the model's name where the name tells it (`claude-`, `gpt-`, `gemini-`, `grok-`), else from Artificial Analysis. `claude`, `codex` and `grok` each stand for their one maker. Any other provider without a model is a 400 that asks for the model. A model whose maker is unknown is never left out.

`models` is a reserved provider name, because the route takes it.

## Trust

The document is one secret in OpenBao, `trust`, beside the policies: an owner's decision that nothing can rebuild. SQLite holds only what can be fetched or measured again.

```json
{
  "work_types": [{ "id": "ui-design", "name": "UI design" }],
  "fetch_for": ["claude", "codex"],
  "models": {
    "codex/example-large": {
      "note": "Follows instructions closely.",
      "match": "3f0c1a52-6b1e-4c1d-9a53-0d6f2b7c8e10",
      "efforts": { "high": { "execute": "normal", "review": "normal" } }
    }
  }
}
```

- **Work types.** `execute` and `review` always exist. An added one gets its ID from its name: lower case, with hyphens. Removing it removes its trust from every model.
- **A model is keyed by provider and name,** as in policies and `catalog.metadata`. The same model at a pay-per-use provider is rated on its own, so trusting it on a subscription never sends an agent to the one that bills.
- **A model that the catalog doesn't list** can have an entry. When its provider is one of xolotl's, it is unreachable until the provider lists it. When it is not, the model is one that xolotl doesn't route.
- **Writes** carry the version that was read, and use check-and-set. When someone else has saved in between, the answer is 409 and nothing is changed. The document is reloaded every 60 seconds with the policies.
- **Configuration.** `[catalog.trust."<provider>/<model>"]` replaces the stored entry of that model whole. `fetch_for` in `[scores]` replaces the stored one. The page shows both as set in the configuration and doesn't edit them. `[catalog.work_types]` adds work types. A configuration that names a work type or a level that doesn't exist is refused at startup.

```toml
[scores]
fetch_days = 7                    # 0 turns the weekly fetch off
fetch_for = ["claude", "codex"]   # replaces the page's choice

[catalog.work_types]
ui-design = "UI design"

[catalog.trust."codex/example-large"]
note = "Follows instructions closely."
match = "example-large"

[catalog.trust."codex/example-large".efforts]
high = { execute = "normal", review = "normal" }
xhigh = { review = "high" }
```

**The efforts of a model** are the ones its provider reports: `capabilities.effort` in Claude's model list, `supported_reasoning_levels` in Codex's, or `reasoning_levels` in `catalog.metadata`. For a provider that reports none, they are the ones its match has scores for. An effort that has trust is always listed. A model without efforts has one row, and `effort` is `null` in the answer.

## Scores

| | Artificial Analysis | OpenRouter |
|---|---|---|
| Endpoint | `GET /api/v2/language/models/free`, 200 entries a page | `GET /api/v1/benchmarks`, one answer |
| One entry is | One effort of a model | One model at its best effort |
| Gives | Intelligence Index and six capability indexes, cost for each task, list prices, tokens a second | Further Artificial Analysis indexes, such as the Coding Agent Index, and Design Arena ratings by category |
| Free limit | 100 requests in 24 hours for an organization | 500 a day |
| Key in OpenBao | `scores/artificial-analysis` | `scores/openrouter` |

The two never fill in for each other: a score at a model's best effort is served and shown as `best_effort`, beside the efforts and not in one of them. `null` means not measured, and stays `null`.

**A copy is replaced whole.** Every page has to arrive, with one index version on all of them, before a transaction replaces the copy in SQLite. When anything fails, the last good copy stays, with the error and the time of the attempt beside it. So scores of two versions are never compared.

**When xolotl fetches.** Each source is due on its own:

| Why | When |
|---|---|
| Its key was saved | At once |
| Someone pressed **Fetch now** | At once |
| The copy is `fetch_days` old (7) | Then. 0 turns this off |
| A provider in `fetch_for` lists a model it never listed before | A day after the last attempt, or at once when that has passed |
| The last attempt failed | A day after it |

- **The attempt is recorded before its first request,** so a process that keeps restarting doesn't keep fetching.
- **After a 429,** nothing is sent before `X-RateLimit-Reset`, also not by **Fetch now**.
- **After a 401 or 403,** nothing is sent until the key is replaced.
- **One fetch of a source runs at a time.**
- **A question never fetches.**

**Models listed before** are kept in SQLite by provider, because the catalog itself is empty after a restart. The first list of a provider only fills the table. A model that disappears and comes back is not new. Only what a provider answers counts, not `static_models`. Accounts of one pool share a list, so an owner chooses a provider and not one of its accounts.

Removing a source's key deletes its copy. The figures are for use within the organization that holds the key: `/models` needs a client key, `/admin` an administrator, and neither the logs nor telemetry carry figures.

**Matching.** Artificial Analysis names an effort in brackets at the end of an entry's name, as in `Example Large (High)`. The entry's slug without that effort is the model's, and the model's highest effort has the plain slug. A catalog name matches the model whose slug it equals, once its last path segment is in lower case, with hyphens for dots and without a date at the end. `Non-reasoning` is the effort `none`, as clients call it. OpenRouter's names are matched in the same way.

A match that an owner chooses is kept as the ID of one entry, and means the model that this entry belongs to, whatever its name and slug become. An owner can also choose that a model has no match. The configuration takes an ID or a slug.

## Administration

| Route | Does |
|---|---|
| `GET /admin/trust` | Everything the page shows: the document and its version, the models with all figures, the sources with their age, limits and errors |
| `PUT /admin/trust` | Saves the document at the version it was read with |
| `PUT` and `DELETE /admin/scores/{source}/key` | Saves a key and fetches, or removes it with its copy. A key is never served |
| `POST /admin/scores/{source}/fetch` | Fetches now |

All need the `admin` scope. The CLI has the same: `xolotl models trust`, `xolotl models work-types`, `xolotl models offered` for a question, and `xolotl scores` with `set-key`, `remove-key`, `fetch` and `fetch-for`.

## The page

**Models** has two tabs: **Trust** and **Catalog**. Trust shows the sources, a bar, and the ratings in one of three layouts:

| Layout | Shows |
|---|---|
| **Table** | A row for each effort, with its index, cost, speed and a control for each work type. An effort is marked Pareto when no cheaper one scores as high. Above it, what a question gets for each work type and level |
| **Chart** | Index against cost for each task, with the efforts of a model joined by a line. The selected model's ratings are beside it, and what a question gets above it |
| **By work** | For each work type, a lane for each level with the models a question gets, in their order. Efforts are added, dragged in and removed |

- **One draft for all three.** Switching the layout keeps it. Nothing is in effect until **Save**, and what a question would get is shown before that, beside what it gets now. The layout is remembered in the browser, as the policy editor's is.
- **The bar is the same in each layout:** the layout, the index to show, a filter, **Model**, **Work type**, **Discard** and **Save**.
- **Models nobody trusts** are listed below the trusted ones, folded, with their notes. A row moves to the other list when it is saved, not while it is edited.
- **Nothing opens a dialog.** Keys, notes, matches, models and work types are entered in place. Removing a key takes two presses, and the second button names what goes with it: the key and its figures. It has no undo, because xolotl never serves a key.

The page has the credit that the sources ask for: each is named with a link where its figures are.
