---
xolotl: patch
---

Update the bundled SQLite to 3.54.1, which fixes [CVE-2026-119375](https://nvd.nist.gov/vuln/detail/CVE-2026-119375), and update other Rust and web UI dependencies. TLS connections now [prefer the hybrid post-quantum `X25519MLKEM768` key exchange, with P-384 as the first classical choice](https://github.com/rustls/rustls/releases/tag/v%2F0.23.48), and outbound TLS 1.3 connections [offer a P-384 key share alongside the post-quantum one](https://github.com/rustls/rustls/releases/tag/v%2F0.23.49).
