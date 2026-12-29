---
xolotl: minor
xolotl-docs: patch
---

Added `now_ms` to every holds answer and optional `asked_at_ms` to `Hold` so a budget service can translate hold times onto xolotl's clock and compute refusal ages without comparing clocks across machines, and reject a hold as `busy` when a request began after its hook asked while ignoring earlier-started requests. See [Connect a budget service](https://wyrd.foo/docs/xolotl/budget-service).
