---
title: Choose models for agents
order: 9
product: xolotl
---

An agent that starts work needs a model that is able enough and no dearer than needed. You say what you trust each model with. An agent asks xolotl, and gets the models for its work, cheapest first.

## 1. Add the sources of scores

Scores and costs come from two services. Each needs an API key of yours, and each can be left out.

| Source | Gives | Key |
|---|---|---|
| [Artificial Analysis](https://artificialanalysis.ai) | For each effort of a model: the Intelligence Index and six more indexes, the average cost of a task, tokens a second | [Get a key](https://artificialanalysis.ai/data-api). The free tier is enough |
| [OpenRouter](https://openrouter.ai) | For each model at its best effort: more indexes, such as the Coding Agent Index, and Design Arena ratings | [Get a key](https://openrouter.ai/settings/keys) |

1. Open **Models** in the [web UI](web-ui.md).
2. Enter a key beside its source and select **Save key**. The scores are fetched at once.

```sh
xolotl scores set-key artificial-analysis
xolotl scores set-key openrouter
xolotl scores
```

Without a key, models are ordered by their list prices.

**Xolotl fetches rarely.** The free tier of Artificial Analysis allows 100 requests a day for your whole organization, and a fetch takes one for each 200 entries. Xolotl fetches once a week. Tick an account under **Fetch also when a model is added to**, and it also fetches when that account lists a new model. By itself it never fetches more than once a day, and an agent's question never causes a fetch. **Fetch now** fetches at once.

**The figures stay in your organization.** The free tier is for internal use. Xolotl serves the figures only to clients with a key and to administrators. Removing a source's key deletes its figures.

## 2. Say what you trust each model with

Each effort of a model has a level for each work type, and it is trusted **up to** that level. A model that is trusted with high work also takes normal and low work.

| Level | Execute | Review |
|---|---|---|
| `low` | Mechanical and fully specified | A mistake that slips through is cheap |
| `normal` | The usual | The usual |
| `high` | Needs judgment, or reaches across a system | A mistake that slips through is expensive |

1. On **Models**, find the model and choose a level for an effort. Select the note to change it. Agents get the note with the model.
2. **Offered** shows what each piece of work gets, with your changes and before them.
3. Select **Save**.

![The Trust page: what each work type is offered, above the trusted models with the levels of each effort](assets/model-trust.png)

A model that you trust with nothing is never offered. **Table**, **Chart** and **By work** show the same ratings, and you can change them in each.

With the CLI:

```sh
xolotl models trust codex/gpt-6-codex --effort high execute=normal review=normal
xolotl models trust codex/gpt-6-codex --note "Follows instructions closely."
xolotl models trust codex/gpt-6-codex --effort high review=none
xolotl models trust
```

**Add a work type** with **Work type** on the page, or with `xolotl models work-types add "UI design"`. Its ID is `ui-design`. You rate models for it like for the others.

**A model that xolotl doesn't route,** such as one that agents use through the Antigravity CLI, can be added with **Model** on the page, or with `--outside`. Agents see it with a key that has the `egress` scope. Xolotl can't tell whether it can be reached.

**The same model at two providers** is rated for each. So trusting a model on a subscription doesn't send agents to a provider that bills for it.

**A wrong match.** Xolotl finds a model at a source by its name. The button with the source's name for the model shows what it found. Select it to choose another one, **No match**, or **By name** to go back.

## 3. Let agents ask

```sh
curl -s -H "Authorization: Bearer $XOLOTL_KEY" \
  "http://127.0.0.1:8317/models?work=review&level=normal&apart_from=claude"
```

| Parameter | Meaning |
|---|---|
| `work` | The work type |
| `level` | `low`, `normal` or `high` |
| `apart_from` | Leaves out one maker's models: `claude`, `codex` or `grok` for the maker behind that subscription, `<provider>/<model>` for the maker of a model, or a maker's ID, such as `google` |

Take the first entry of `models` whose `reachable` is not `false`:

- Send `name` as the model on the path of `provider`, and use `effort`. An `effort` of `null` means that the model has none to set.
- `reachable` is `false` while no account can serve the model, for example at a usage limit. `reachable_at` tells when that ends, if it is known. `null` means that xolotl doesn't route the model.
- `note` is what you wrote about the model.

Without `work` and `level`, the answer has every model the key can see. A key sees the models that its [policy](policies-and-keys.md) allows. Show the credit in `sources` where you show the figures. The [HTTP API reference](api-reference.md#model-choice) has every field.

## In the configuration

What the configuration file sets takes the place of what is set on the page, and the page shows it without letting you change it:

```toml
[scores]
fetch_days = 7                    # 0 turns the weekly fetch off
fetch_for = ["claude-1a2b3c4d5e", "vercel"]

[catalog.work_types]
ui-design = "UI design"

[catalog.trust."codex/gpt-6-codex"]
note = "Follows instructions closely."

[catalog.trust."codex/gpt-6-codex".efforts]
high = { execute = "normal", review = "normal" }
```

It can name `execute`, `review` and the work types in the file itself. The keys of the sources are in OpenBao, never in the file. See [Configuration](configuration.md#scores).
