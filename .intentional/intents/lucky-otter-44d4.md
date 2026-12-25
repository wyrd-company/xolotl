---
xolotl: patch
xolotl-docs: patch
---

MCP OAuth sign-in now requires an issuer (`iss`) in the callback when the authorization endpoint and the issuer in its metadata use different origins. Configure the authorization server to return the issuer as specified by RFC 9207.
