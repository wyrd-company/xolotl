---
title: Routing, sessions, and failover
order: 13
product: xolotl
---

This page explains how Xolotl turns a client's model name into an upstream request, how it selects and fails over across subscription accounts, and why long conversations stay pinned to one account and model.

## Account selection order

When a request targets a subscription pool (`codex`, `claude`, `grok`, or `opencode-go`), Xolotl considers only accounts that are enabled, allowed by the policy's `accounts` map, not cooling down, and not waiting for re-login. Among eligible accounts, it decides in this order:

1. **Context lock:** If the conversation has reached `sessions.lock_tokens` (default `60000`), the locked account takes precedence over every rule below.
2. **Session affinity:** If the client supplies a session ID (as Claude Code, Codex CLI, Grok CLI, and OpenCode do) and the account it used within `subscription.session_affinity_secs` (default `3600`) is below `subscription.soft_limit_percent` (default `95.0`), Xolotl stays on that account to keep prompt caches warm.
3. **Soft limit:** Accounts below `soft_limit_percent` in every usage window come before accounts at or above the soft limit.
4. **Priority:** Higher signed 64-bit `priority` values come first.
5. **Strategy:** Among equal accounts, `subscription.strategy` chooses `round-robin` (default), `fill-first` (drain the top account until limited), or `least-used` (pick the account whose highest usage percentage across all windows is lowest).

Configure these settings in the [Configuration reference](configuration.md#subscription).

## Failover and error handling

Xolotl tries up to `subscription.max_attempts` (default `3`) accounts per request when the session is not context-locked:

- **Quota exhaustion** (such as Codex `usage_limit_reached` or a Claude 5-hour or 7-day limit): cools the account down until the upstream reset timestamp and fails over to the next eligible account. When every account is cooling down, Xolotl returns HTTP `429` with `Retry-After` set to the earliest reset.
- **HTTP 401 or revoked OAuth token:** refreshes the OAuth token once and retries; if refresh fails, marks the account `re-login` and fails over.
- **HTTP 5xx, overloaded, or transient 429:** fails over to the next account (unless context-locked).
- **HTTP 400 (context length exceeded) or OpenCode Go 403:** returns the error directly to the client because switching accounts does not fix the request.

## Why context locking exists

Prompt caching saves both cost and latency on long coding sessions, and each provider's prompt cache lives on one specific account and model. Failing over mid-session discards the cache and forces the entire conversation history to be re-processed uncached.

Once a session's prompt reaches `sessions.lock_tokens`, Xolotl pins that model name in that session to its account ahead of `soft_limit_percent` and pool strategy. A locked session does not fail over on a single transient `5xx` or transport error; it breaks the lock and fails over only when one of these occurs:

| Break reason | Cause |
|---|---|
| `cooldown` | The locked account entered cooldown |
| `account_lost` | The account was removed, disabled, marked `re-login`, or lost its credential |
| `policy` | The client key's policy no longer allows the account |
| `limit` | The account hit a policy rate limit |
| `upstream_errors` | `subscription.max_attempts` consecutive requests failed on the account |
| `target_unavailable` | The model name means another model now, because a rename changed or the client moved to another provider's path |

Requests in the same session for a different model name (such as a smaller model for background summarization) route normally without disturbing the lock. Set `sessions.lock_tokens = 0` to disable locking and keep immediate failover on every request.

## One path per provider

Each provider has its own path: `/claude`, `/codex`, `/grok`, `/opencode-go`, and `/<name>` for each provider account. The LLM endpoints come after it, such as `/claude/v1/messages` or `/codex/v1/responses`. There is no URL that several providers share.

- **Only that provider serves the request.** Another provider's model is never offered there, and never used, even when both providers speak the same format. A gateway that resells Claude models can't end up serving Claude Code, or billing for it. Nothing fails over to another provider either: xolotl moves a request only between accounts of the same subscription provider.
- **Names belong to that provider.** Two providers can serve a model of the same name, and each path has its own.
- **Nothing is translated.** The provider gets the request in the format the client sent, so call an endpoint the provider speaks.

Another provider's model gets a `404`, and one the policy refuses gets a `403`.

## Model names

For each model of an allowed provider, the first matching entry in `rules` decides whether a key can use it; otherwise `models` decides; otherwise `deny_other_models` decides (allowed by default).

A model goes by the provider's own name, or by the one `renames` gives it. A rename changes the name in the provider's model list, and the model's own name keeps working in requests. See [Model names](policies-and-keys.md#model-names).

## Why excluding a model keeps active sessions running

Excluding a model via `rules`, `models`, or `deny_other_models` is designed for graceful maintenance and deprecation. Xolotl checks policy model allowance when a session first uses a model; once a completed answer succeeds, that session keeps using the model across turns, compactions, and subagents until the session ages past `database.retention_days`. New sessions receive `403`. Removing a provider from `providers`, removing an account from `accounts`, or revoking and reissuing the key applies immediately to every session.

For step-by-step configuration, see [Accounts](accounts.md) and [Policies and client keys](policies-and-keys.md).
