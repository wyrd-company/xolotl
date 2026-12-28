---
xolotl: minor
xolotl-docs: patch
---

Added `GET /models`, which answers which models can do a piece of work, cheapest first. An owner says how far they trust each effort of a model with each work type, on the new **Trust** page under **Models**, with `xolotl models trust` or in `[catalog.trust]`, and can add work types. Scores and the cost of a task come from Artificial Analysis and OpenRouter with keys of your own, set on that page or with `xolotl scores set-key`. They are fetched once a week, and when an account you choose lists a new model. Without a key, models are ordered by list price. The model catalog has moved to **Models → Catalog**. `models` is now a reserved provider name: rename a provider account of that name before you upgrade, because xolotl skips it when it is in OpenBao and doesn't start when it is in the configuration file. See [Choose models for agents](https://wyrd.foo/docs/xolotl/choose-models).
