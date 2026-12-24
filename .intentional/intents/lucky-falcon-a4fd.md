---
xolotl: minor
---

Every provider now has its own path, such as `/claude`, `/codex` and `/grok`. A client pointed there sees and reaches only that provider's models, so Claude Code is no longer offered Claude models that Vercel resells. The shared URL works as before, and is going away in a later release.

On the paths that already existed, `/opencode-go` and those of provider accounts such as `/vercel`, two things change. `GET /<provider>/v1/models` lists the models your policy allows instead of the provider's whole list. LLM requests there now follow the policy's renames and aliases, and are checked and re-encoded as on the shared URL instead of being forwarded byte for byte.
