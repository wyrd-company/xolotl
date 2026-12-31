---
xolotl: minor
xolotl-docs: patch
---

Each entry of `held_resets` in `GET /admin/usage/accounts` now has `refills`, the windows the reset refills by the names that `windows` uses, and `gives_back_weekly`, whether it gives back a part of the week. Both are `null` for a kind of reset that xolotl doesn't know. The account details in the web UI and `xolotl accounts list` show what each reset refills. See [Connect a budget service](https://wyrd.foo/docs/xolotl/budget-service).
