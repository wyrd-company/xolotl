---
xolotl: minor
xolotl-docs: patch
---

Added `now_ms` to every holds answer and optional `asked_at_ms` to `Hold` on a monotonic-anchored holds clock that never steps while xolotl runs, so a budget service can translate hold times onto xolotl's clock without comparing clocks across machines, reject a hold as `busy` when a request began at or after `asked_at_ms` (or when `asked_at_ms` is not after xolotl started) while ignoring strictly earlier requests, and wake only matching waiting holds on admission. See [Connect a budget service](https://wyrd.foo/docs/xolotl/budget-service).
