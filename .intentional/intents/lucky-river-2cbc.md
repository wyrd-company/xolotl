---
xolotl: patch
xolotl-docs: patch
---

NATS export now requires TLS whenever a private CA bundle is configured. For intentionally plaintext servers, remove the CA setting before upgrading. For TLS clusters, list each failover address in the export URL using the name or IP on its certificate.
