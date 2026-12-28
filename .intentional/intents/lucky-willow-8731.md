---
xolotl: minor
xolotl-docs: patch
---

Added the `budget` scope for a service that divides subscription usage between conversations. A key with it reads the closed usage intervals and each account's latest windows and held resets with their expiry, asks which client key has a given SHA-256, and puts Claude Code and Codex conversations on hold. A held conversation's next request is refused with the reopening time in the form its client stops on. Turns in progress and subagents go on, and holds end 15 seconds after they were last sent. See [Connect a budget service](https://wyrd.foo/docs/xolotl/budget-service).
