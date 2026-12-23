---
xolotl: patch
---

Update the `url` dependency to 2.5.9 (with `form_urlencoded` 1.2.3), fixing [RUSTSEC-2026-0592](https://rustsec.org/advisories/RUSTSEC-2026-0592.html) ([GHSA-hrj5-67jp-wqp9](https://github.com/advisories/GHSA-hrj5-67jp-wqp9)), a stack overflow in `Url::origin()` on nested `blob:` URLs.
