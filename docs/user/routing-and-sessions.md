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

Once a session's prompt reaches `sessions.lock_tokens`, Xolotl pins that model name in that session to its account and model ahead of alias order, `soft_limit_percent`, and pool strategy. A locked session does not fail over on a single transient `5xx` or transport error; it breaks the lock and fails over only when one of these occurs:

| Break reason | Cause |
|---|---|
| `cooldown` | The locked account entered cooldown |
| `account_lost` | The account was removed, disabled, marked `re-login`, or lost its credential |
| `policy` | The client key's policy no longer allows the account |
| `limit` | The account or provider hit a policy rate limit |
| `upstream_errors` | `subscription.max_attempts` consecutive requests failed on the account |
| `target_unavailable` | The model name no longer resolves to the locked target |

Requests in the same session for a different model name (such as a smaller model for background summarization) route normally without disturbing the lock. Set `sessions.lock_tokens = 0` to disable locking and keep immediate failover on every request.

## Model name resolution

A policy maps every catalog model to the names a client sees in four stages:

1. **Allow or deny:** For each model of an allowed provider, the first matching entry in `rules` decides; otherwise `models` decides; otherwise `deny_other_models` decides (allowed by default).
2. **Shared plain names:** When multiple providers serve the same model name, one provider wins the plain name via `winners`, then `precedence`, then the default order (`claude`, `codex`, `grok`, `opencode-go`, then gateway providers alphabetically). Losing providers remain addressable as `<provider>/<model>`.
3. **Renames:** Entries in `renames` expose a model under a new name and remove it from plain-name contention.
4. **Aliases:** Entries in `aliases` add custom names pointing to one target or an ordered fallback chain tried on `429` or `5xx`.

## One path per provider

Each provider has its own path: `/claude`, `/codex`, `/grok`, `/opencode-go`, and `/<name>` for each provider account. The endpoints are the same as on the shared URL, such as `/claude/v1/messages` or `/codex/v1/responses`, with three differences:

- **Only that provider serves the request.** Another provider's model is never offered there, and never used, even when both providers speak the same format. A gateway that resells Claude models can't end up serving Claude Code.
- **Names belong to that provider.** Stage 2 above doesn't apply, because nothing else competes for a name. An alias works if it has a target on this provider, and uses only those targets. An alias or rename for another provider's model alone doesn't take a name away from a model this provider lists.
- **Nothing is translated.** The provider gets the request in the format the client sent.

Policies, rate limits, sessions, context locks and failover between a provider's accounts work the same as on the shared URL. Another provider's model gets a `404`, and one the policy refuses gets a `403`.

## Why excluding a model keeps active sessions running

Excluding a model via `rules`, `models`, or `deny_other_models` is designed for graceful maintenance and deprecation. Xolotl checks policy model allowance when a session first uses a model; once a completed answer succeeds, that session keeps using the model across turns, compactions, and subagents until the session ages past `database.retention_days`. New sessions receive `404` (or `403` on a provider's own path). Removing a provider from `providers`, removing an account from `accounts`, or revoking and reissuing the key applies immediately to every session.

For step-by-step configuration, see [Accounts](accounts.md) and [Policies and client keys](policies-and-keys.md).
