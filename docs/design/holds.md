# Budget holds

A **budget service** divides a subscription's usage between conversations. It measures through xolotl, and it stops a conversation through xolotl too: a **hold** names a client key and a session, and xolotl refuses that conversation's requests until the hold ends. `src/holds.rs` keeps the holds, `route_json` (`src/server/mod.rs`) applies them, and `src/server/budget.rs` serves the endpoints.

```
coding agent ── request ──▶ route_json ── a subagent's, or another client's? ── yes ──▶ goes on
                                │ no
                                ▼
                        conversation on hold? ── yes ──▶ 429 in the client's form, a request-log row with the hold's ID
                                │ no
                                ▼
                        counted as in flight until its answer ends
```

## The budget scope

A key whose policy lists `budget` reaches these routes and no other:

| Route | Gives |
|---|---|
| `GET /admin/usage/intervals` | [Closed usage intervals](sessions.md#closed-usage-intervals) |
| `GET /admin/usage/accounts` | The latest reading of each account's windows, and its [held resets](subscriptions.md#available-resets) by expiry |
| `GET /admin/key-lookup/{sha256}` | Which client key has a SHA-256 |
| `PUT /admin/holds`, `PUT` and `DELETE /admin/holds/{id}` | The holds |

`admin` includes `budget`, and so does a web UI session. A policy with `budget` alone needs no provider. A release that doesn't know the scope can't load a policy that lists it, and refuses its keys ([Policies](client-keys.md#policies)). A `budget` key reads every key's usage and holds their conversations, so it isn't client use: `egress` can't be combined with it, and a `keys` key can't issue it ([Client keys](client-keys.md#keys-that-manage-keys)). A key that lacks the scope gets a 403 that names the key, because the usual cause is another key put in its place.

The account readings carry identifiers and figures. The email address, the label and the provider's own answer stay in `GET /admin/accounts`.

**Key lookup.** A workspace that joins a budget proves which key it has by the key's SHA-256. The answer is `known` with the client ID, or `unknown`: a digest that no key has is a result with status 200, which can't be mistaken for a wrong address. A disabled or expired key is still its client's. The previous key of a rotation is known while its grace period lasts. An unknown digest reloads the keys as an unknown key does, at most every 10 s, so a key that another instance has just issued is found.

## Taking a hold up

A turn makes many requests, and a refusal between two of them loses work. Only xolotl sees every request, so it decides whether a hold falls between two turns. For each conversation it keeps how many of its **own** requests are in flight, when the last one began, and when the last one finished. A subagent's requests are not the conversation's own: Claude Code marks them with `x-claude-code-agent-id`, and Codex with a `thread-id` that differs from the session. Counting tokens is not a turn, and does not count either. Other clients don't tell a subagent's request from their own, so a hold on one of their sessions refuses nothing.

A request is in flight from the check until its answer has ended, or until the client has left (`InFlight`, which `Accounting::finish` ends).

A hold can carry three times, all in Unix milliseconds on xolotl's clock. `quiet_since_ms` is since when the service believes the conversation is quiet. `wait_until_ms` is when the hook that asks for the hold stops waiting, after which the coding agent sends its turn. `asked_at_ms` is when the hook asked, so a turn that began after the hook asked is recognized even when its first request has already ended, while a request that began earlier does not count. A hold needs at least one of them, also to be renewed: without one, it could stop a turn while a tool runs between two of its requests. The first line that applies decides:

| The hold | Status |
|---|---|
| Has none of `quiet_since_ms`, `wait_until_ms`, `asked_at_ms` | Refused as an invalid request |
| Has an ID that holds another conversation, or waits to | Refused as a conflict |
| Has the ID of the hold the conversation is under | `held`: renewed, with the reason and time it has now |
| Comes from a hook that has stopped waiting (`wait_until_ms <= now_ms`) | `late` |
| Has `asked_at_ms`, and a request began after it (in flight or finished) | `busy` |
| Meets a request in flight, and has no `quiet_since_ms` | Waits for the request to end until `wait_until_ms` (or the 15-second lease), and is then decided again |
| Meets a request in flight | `busy` |
| Has `quiet_since_ms`, and a request finished after it | `busy` |
| Anything else | `held` |

- **`busy` and `late` holds are forgotten.** The turn that got there first runs to its end, and the rejected hold can't reach it later.
- **Why a hook's hold waits.** Claude Code drops a request for a suggested next message before it runs its hook. Its connection can close here after the hook's hold has arrived. Because that request began before `asked_at_ms`, it does not make the hold `busy`; if another request begins while the hold waits, the wait wakes at once and answers `busy`.
- **A refused request is no activity.** It starts no turn, so it updates neither the start nor the end time and makes no conversation busy.
- **One hold for each conversation, and one conversation for each ID.** A set with two holds for one conversation, or with one ID twice, is refused whole. So is one with an ID that holds another conversation, or waits to, even when the set would end that hold. A refused set changes nothing.
- **A wait has one end:** when the hook stops waiting, or 15 seconds after the hold was received, whichever comes first. From then on the hold is `late` and takes nothing up, and its ID is free, also when a later request took the same ID up and before the waiting request has noticed.
- **A later change ends an earlier wait.** A hold that still waits is cleared like one that was taken up: by a `DELETE` of its ID, by a set that doesn't list it, and by a later hold for its conversation with another ID. The request that waits is answered `late`. A set that lists the hold leaves it waiting.

`PUT /admin/holds` replaces the whole set in one step, and the holds it no longer lists end. `PUT /admin/holds/{id}` adds or renews one, and `DELETE /admin/holds/{id}` ends one. Each answer comes when all its holds are settled. A set that was put together before another change was answered would undo that change, so a service sends its changes one after the other, or lists a hold that still waits in the set it sends meanwhile.

There is one set of holds, for one budget service.

## Clocks

Every millisecond timestamp in the holds interface — `quiet_since_ms`, `wait_until_ms`, `asked_at_ms`, `refused_at_ms` and `now_ms` — is on xolotl's wall clock, and xolotl never compares another machine's clock with its own. Each answer from `PUT /admin/holds`, `PUT /admin/holds/{id}` and `DELETE /admin/holds/{id}` carries `now_ms`, taken by xolotl after any wait has settled and after refusals are read, when it builds the answer.

A caller translates between its own clock and xolotl's from the newest answer. Taking `offset = now_ms - arrived_at` (where `arrived_at` is the caller's own clock when the answer arrived), `offset` is `true_offset - response_transit`, because the answer cannot arrive before xolotl built it (`response_transit >= 0`). Adding `offset` to a caller-side event time therefore produces a xolotl-clock time that errs to the early side by `response_transit`. Early is the safe side for all three request members:

- **`wait_until_ms`:** an early deadline ends a wait sooner (`late`) and never lets a hold be taken up after the hook has stopped waiting.
- **`quiet_since_ms`:** an early quiet time catches every request that finished after the conversation became quiet (`busy`); at worst a request that finished within `response_transit` before the quiet time also reads as `busy` and lets one turn pass.
- **`asked_at_ms`:** an early hook time catches every request that began after the hook asked (`busy`); at worst a request that began within `response_transit` before the hook ran also reads as `busy` and lets one turn pass.

In the other direction, `now_ms - refused_at_ms` is each refusal's age purely on xolotl's clock. Subtracting that age from `arrived_at` gives a caller-clock time that errs to the late side by `response_transit`, so a refusal never appears to precede the turn that was refused.

- **Clock jumps between answers.** If xolotl's clock steps forward (or the caller's wall clock steps backward), `offset` errs further early (still safe) until the next answer. If xolotl's clock steps backward (or the caller's wall clock steps forward) by more than `response_transit`, sent times err late until the newest answer replaces `offset` (at most one renewal interval). Anchoring the caller's offset to its own monotonic clock eliminates caller-side wall-clock jumps, and taking `offset` from the newest answer rather than a running maximum ensures a backward step on xolotl heals on the next answer. Inside xolotl, hold leases and wait caps run on the monotonic clock, so a wall-clock step never extends the 15-second lease.
- **Before the first answer.** A caller that has received no answer yet does not know `now_ms`. It reads one first — for instance with an empty `PUT /admin/holds` when starting with no holds, or a `DELETE /admin/holds/<unused-id>` which changes nothing — before sending holds whose times depend on xolotl's clock. An older xolotl omits `now_ms` and refuses `asked_at_ms` with status 422.

## A lease

A hold ends 15 seconds after xolotl received it last (`LEASE`). The time it waits for a request in flight is part of them. A service that renews every five seconds can miss two renewals, and when it stops, every conversation goes on 15 seconds later. A hold that has ended is renewed by nothing: sent again, it is decided as a new one.

Holds are in memory, so a restart of xolotl ends them all, and the service's next set brings them back. The start and end of each conversation's last request are read from the request log at startup (`Holds::seed`, from `own_finished_ms` and `own_finished_ms - MAX(latency_ms, 0)`), so a turn in progress across the restart still reads as busy for both `quiet_since_ms` and `asked_at_ms`. They are remembered for a day. A request that a crash cut off is in no log.

Like rate limits, holds belong to one instance.

## The refusal

Coding agents react differently to the same answer. These forms stop each at once with the reopening time, and no request is sent again:

| Client | Refusal |
|---|---|
| Claude Code (`/v1/messages`) | 429 `rate_limit_error` with `retry-after`, and `(reset after 1h 2m 3s)` behind the reason. Without `retry-after` it retries for minutes, and with one of a minute or less it waits and sends the request again. So the header is never below two minutes, and the message has the true time |
| Codex (every other path) | 429 `usage_limit_reached` with `resets_at`, the form of its own usage limit. With `retry-after` it waits without saying so. It shows the time and not the reason |

`reopens_at` is what the person is told, and the hold doesn't end with it. A time that has passed is given as one second from now.

The check comes before the rate limits, the context lock and the export: a refused request counts against no limit, breaks no lock, reaches no account and is not exported.

## Reporting refusals

Each refused request is a row of the request log with status 429 and `hold_id`. Usage reports count it as a request that failed, with no tokens and no price. Every answer to a change of holds lists the refusals logged after the one that `refusals_after` names, oldest first and at most 500. Their IDs grow and are never used twice, so a service that keeps the last one learns of each refusal once, whichever side restarted in between. The row is committed before the answer goes out, so the service finds it as soon as the client can react. When the log doesn't take it within a second (`REFUSAL_SAVED_WITHIN`), the client gets its answer anyway, because a held conversation has to stop, and xolotl logs an error with the hold. A write that is only slow still finishes, and its row is in a later answer.

## Cost

Holds are looked up under one lock, in two short steps for each request of a Claude Code or Codex conversation: once at the check (recording its start time and incrementing the in-flight count) and once when the answer ends (recording its finish time and decrementing the count). Nothing is read from the database, and the request log's insert needs no additional columns beyond `hold_id` and `own_finished_ms`. Only a refused request waits for that insert. Each conversation's entry holds the in-flight count, last start time and last finish time together, and the memory for conversations that were quiet for a day is given back when three quarters of it are free. A subagent's request and one of another client take neither step.
