---
xolotl: patch
xolotl-docs: patch
---

MCP OAuth sign-in now defaults to dynamic registration on private HTTPS deployments when the authorization server supports it. To keep using a private Client ID Metadata Document for a server that can reach it, set `oauth.registration = "client-metadata-document"` for that server.
