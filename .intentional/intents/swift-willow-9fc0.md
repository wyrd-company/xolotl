---
xolotl: patch
---

A Codex, Claude or OpenCode Go account now returns to rotation on its own once a usage poll shows its quota is no longer exhausted. This fixes accounts that stayed blocked until the old reset time after a successful usage reset, unless an operator selected Retry. With usage polling on, this happens within one polling interval of the provider reporting the reset.
