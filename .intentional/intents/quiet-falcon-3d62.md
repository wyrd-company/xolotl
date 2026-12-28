---
xolotl: patch
---

Reject gzip bodies with reserved header flags during forward-proxy capture. Export keeps the original bytes and reports a decode error. The proxy still forwards the response as sent.
