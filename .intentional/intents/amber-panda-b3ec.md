---
xolotl: patch
xolotl-docs: patch
---

Exported forward-proxy exchanges now fill `cost` and `context_window` from model metadata, matching the usage log. `cost` stays null when capture is incomplete or the model or a token category has no known rate. The export table already has both columns, and rows exported earlier keep them null.
