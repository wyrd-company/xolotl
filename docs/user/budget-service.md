---
title: Connect a budget service
order: 20
product: xolotl
---

A budget service divides a subscription's usage between conversations, and makes one wait when its share is used up. Xolotl gives it the measurements and refuses the conversations it names. This page connects your service to those endpoints. The [HTTP API reference](api-reference.md#admin-api) has every field.

## 1. Give it a key

The `budget` scope allows what this page uses and nothing else: no models, no other keys, no accounts. The policy needs no providers. Download [budget-policy.toml](examples/budget-policy.toml):

```toml
name = "budget"
description = "Reads usage and holds conversations"
scopes = ["budget"]
```

```sh
xolotl policies put budget-policy.toml
xolotl keys issue --policy budget --name service
```

In the web UI, choose **New policy** under **Policies**, enter the name, uncheck **proxy** and check **budget (read usage, hold conversations)**. Then issue the key under **Client keys**.

The service reads its key from OpenBao at `secret/xolotl/keys/budget/service`, field `api_key`, and sends it as `Authorization: Bearer <budget-key>`. A key whose policy lacks the scope gets a `403` that names the key, for example `key devcontainer/laptop lacks the budget scope`.

The scope reads the usage of every client key and can hold any of their conversations. It can't be combined with `egress`, and a key with the `keys` scope can't issue keys under its policy.

## 2. Read usage

| Request | Answer |
|---|---|
| `GET /admin/usage/intervals?since=<time>` | Closed intervals of five minutes: requests, tokens and list price for each client key, session, provider, account and model, and each account's windows at the interval's end. Start at `since=0`, then pass `next_since` |
| `GET /admin/usage/accounts` | Each subscription account's latest windows and held resets |

A window has its `name`, `used_percent`, `resets_at`, its length as `window_secs`, and `fetched_at`, the time the provider was read. `windows` is `null` for an account that has not been read. `window_secs` is `null` when the provider gives no length.

`held_resets` lists the resets an account can still use, by expiry: `[{"expires_at": 1785542400, "count": 1}]`. `expires_at` is `null` for resets that don't expire. `held_resets` is `null` when the provider reports none or the last read failed.

## 3. Find out whose key it is

A client can prove which key it has without sending it. Ask with the key's SHA-256 in hexadecimal:

```sh
printf %s "$CLIENT_KEY" | sha256sum
curl -fsS -H "Authorization: Bearer $BUDGET_KEY" "$XOLOTL_URL/admin/key-lookup/<sha256>"
```

| Answer | Meaning |
|---|---|
| `{"status": "known", "client_id": "devcontainer/laptop"}` | The key of this client, also when it is disabled or expired. After a rotation the old key is known during its grace period |
| `{"status": "unknown", "client_id": null}` | No client key has this SHA-256 |

## 4. Put conversations on hold

A hold names one conversation of Claude Code or Codex under one client key. Sessions of other clients can't be held:

| Field | Meaning |
|---|---|
| `id` | Your ID for the hold. Send it again to renew the hold |
| `client_id` | The client key |
| `session_key` | The session's digest, as the usage intervals give it |
| `reason` | Why it has to wait. Claude Code shows it to the person |
| `reopens_at` | When it may go on, in Unix seconds. The client tells the person. The hold doesn't end by itself then |
| `quiet_since_ms` | Since when you believe the conversation is quiet, in Unix milliseconds. A request that finished later has begun a turn |
| `wait_until_ms` | For a hold that a client's hook asks for. When the hook stops waiting, in Unix milliseconds. The turn goes ahead then |

Every hold needs `quiet_since_ms`, `wait_until_ms` or both, also when you renew it. Without either, it could stop a turn while a tool runs between two of its requests, so xolotl refuses it.

Send the whole set every few seconds:

```sh
curl -fsS -X PUT "$XOLOTL_URL/admin/holds?refusals_after=0" \
  -H "Authorization: Bearer $BUDGET_KEY" \
  -H "Content-Type: application/json" \
  -d '{"holds": [{
    "id": "hold-1",
    "client_id": "devcontainer/laptop",
    "session_key": "9f86d081884c7d659a2feaa0c55ad015",
    "reason": "This project has used its share of the week",
    "reopens_at": 1785542400,
    "quiet_since_ms": 1785500000000
  }]}'
```

```json
{
  "holds": [{"id": "hold-1", "status": "held"}],
  "refusals": []
}
```

| `status` | Meaning |
|---|---|
| `held` | The conversation's requests are refused |
| `busy` | A request is in flight, or one finished after `quiet_since_ms`. The turn goes on, and the hold is forgotten |
| `late` | `wait_until_ms` had passed, or a later change cleared the hold while it waited. The turn goes on, and the hold is forgotten |

A request that is refused changes nothing:

| Answer | Meaning |
|---|---|
| 400 | A hold has no `id`, neither time or a `session_key` that is not a digest, or two holds in the set share an ID or a conversation |
| 409 | The ID holds another conversation. Give each hold an ID of its own, or end that hold first |

- **Change one hold** with `PUT /admin/holds/<id>`, which takes the same fields, and end one with `DELETE /admin/holds/<id>`. The others stay as they are.
- **Renew within 15 seconds.** They count from when xolotl received the hold, the time it waited included. A hold that isn't sent again ends by itself, so nothing stays refused when your service stops. A restart of xolotl ends every hold.
- **Send one change at a time.** A set replaces everything that was there, also a hold that was added while you put the set together. A request that still waits for a hook's hold is answered `late` when a set doesn't list that hold, when you delete it, or when you send another hold for its conversation.
- **Expect an answer to take as long as the hook waits.** With `wait_until_ms` and without `quiet_since_ms`, xolotl waits for a request in flight to end before it answers.
- **Keep the clocks together.** The times in milliseconds are compared with xolotl's clock.

Subagents that an earlier turn left running go on. Counting tokens does too.

### What the client sees

Claude Code and Codex stop at once and tell the person when they can go on. Claude Code gets a `429` `rate_limit_error` with `retry-after`, and shows your reason with the time. The header is at least 120 seconds, because Claude Code retries by itself after a shorter wait. Codex gets the `429` of its own usage limit with `resets_at`: it shows the time in its own words and not your reason, so show the reason elsewhere.

## 5. Learn what was refused

Each answer to a change of holds lists the requests that were refused since the one `refusals_after` names:

```json
{
  "id": 48213,
  "hold_id": "hold-1",
  "client_id": "devcontainer/laptop",
  "session_key": "9f86d081884c7d659a2feaa0c55ad015",
  "provider": "claude",
  "model": "claude-opus-5-6",
  "refused_at_ms": 1785501234567
}
```

Store the last `id` with what you did about it, and send it as `refusals_after` with your next change. You then learn of each refusal once, also after a restart of either side. A refusal is saved before the client gets its answer, so it is normally in the list at once. When xolotl can't save it within a second, the client gets its answer first: a refusal that is only slow to save is in a later list, and one that can't be saved is in none. Xolotl logs an error with the hold for both. An answer has at most 500, oldest first, and the next one continues from there.

A refused request counts against no [rate limit](policies-and-keys.md#rate-limits). In usage reports it is a request without tokens.
