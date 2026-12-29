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

A hold can carry three times, all in Unix milliseconds on xolotl's holds clock. `quiet_since_ms` is since when the service believes the conversation is quiet. `wait_until_ms` is when the hook that asks for the hold stops waiting, after which the coding agent sends its turn. `asked_at_ms` is when the hook asked, so a turn that began at or after that millisecond is recognized even when its first request has already ended, while a request that began strictly earlier does not count. A hold needs at least one of them, also to be renewed: without one, it could stop a turn while a tool runs between two of its requests. The first line that applies decides:

| The hold | Status |
|---|---|
| Has none of `quiet_since_ms`, `wait_until_ms`, `asked_at_ms` | Refused as an invalid request |
| Has an ID that holds another conversation, or waits to | Refused as a conflict |
| Has the ID of the hold the conversation is under | `held`: renewed, with the reason and time it has now |
| Comes from a hook that has stopped waiting (`wait_until_ms <= now_ms`) | `late` |
| Has `asked_at_ms` not after when this `Holds` started (`asked_at_ms <= started_at_ms`), or a request began at or after it (`started_ms >= asked_at_ms`, in flight or finished) | `busy` |
| Meets a request in flight, and has no `quiet_since_ms` | Waits for the request to end until `wait_until_ms` or the 15-second lease (whichever comes first; with only `asked_at_ms`, waits up to the 15-second lease and answers `late` if it runs out), and is then decided again |
| Meets a request in flight | `busy` |
| Has `quiet_since_ms`, and a request finished strictly after it (`finished_ms > quiet_since_ms`) | `busy` |
| Anything else | `held` |

- **`busy` and `late` holds are forgotten.** The turn that got there first runs to its end, and the rejected hold can't reach it later.
- **Same-millisecond rule.** For `asked_at_ms`, a request that began in the same millisecond (`started_ms >= asked_at_ms`) counts as after and makes the hold `busy`. `quiet_since_ms` keeps strict `finished_ms > quiet_since_ms`, preserving the released promise that nothing finished after `finished_ms` itself.
- **Why a hook's hold waits.** Claude Code drops a request for a suggested next message before it runs its hook. Its connection can close here after the hook's hold has arrived. Because that request began strictly before `asked_at_ms`, it does not make the hold `busy`; if another request begins on the same conversation while a hold with `asked_at_ms` waits, `admit` wakes the wait at once and it answers `busy`. Admitting a request on an unrelated conversation, or on a conversation whose waiting hold has no `asked_at_ms`, wakes nothing.
- **A refused request is no activity.** It starts no turn, so it updates neither the start nor the end time and makes no conversation busy.
- **One hold for each conversation, and one conversation for each ID.** A set with two holds for one conversation, or with one ID twice, is refused whole. So is one with an ID that holds another conversation, or waits to, even when the set would end that hold. A refused set changes nothing.
- **A wait has one end:** when the hook stops waiting, or 15 seconds after the hold was received, whichever comes first (15 seconds when `wait_until_ms` is absent). From then on the hold is `late` and takes nothing up, and its ID is free, also when a later request took the same ID up and before the waiting request has noticed.
- **A later change ends an earlier wait.** A hold that still waits is cleared like one that was taken up: by a `DELETE` of its ID, by a set that doesn't list it, and by a later hold for its conversation with another ID. The request that waits is answered `late`. A set that lists the hold leaves it waiting.

`PUT /admin/holds` replaces the whole set in one step, and the holds it no longer lists end (an empty list ends all holds). `PUT /admin/holds/{id}` adds or renews one, and `DELETE /admin/holds/{id}` ends one. Each answer comes when all its holds are settled. A set that was put together before another change was answered would undo that change, so a service sends its changes one after the other, or lists a hold that still waits in the set it sends meanwhile.

There is one set of holds, for one budget service.

## Clocks

`Holds` reads wall time once when it is constructed and adds elapsed monotonic time (`Instant`) thereafter. That single monotonic-anchored clock never steps while a process runs, and supplies `now_ms`, every start and finish kept in memory, every hold comparison, and `own_finished_ms` on both normal own-request rows (from `InFlight::end`) and refusal rows (`refused_at_ms` from `on_hold`). Nothing else in xolotl reads `own_finished_ms`: usage reports, closed intervals, rate limits and UI errors read `ts` and `started_at`.

Every millisecond timestamp in the holds interface — `quiet_since_ms`, `wait_until_ms`, `asked_at_ms`, `refused_at_ms` and `now_ms` — is on that clock, and xolotl never compares another machine's clock with its own. Each answer from `PUT /admin/holds`, `PUT /admin/holds/{id}` and `DELETE /admin/holds/{id}` carries `now_ms`, taken after any wait has settled and after refusals are read, when xolotl builds the answer.

A caller translates its own times onto xolotl's clock from the newest answer:

- **Offset from the caller's monotonic clock.** Take `offset = now_ms - arrival`, where `arrival` is read on the caller's own monotonic clock when the answer arrives. Because the answer cannot arrive before xolotl built it (`response_transit >= 0`), `offset <= true_offset`, so adding `offset` to a caller-side monotonic time produces a xolotl-clock time that errs to the early side by `response_transit`. Early is the safe side for all three request members: an early `wait_until_ms` ends a wait sooner (`late`); an early `quiet_since_ms` catches every request that finished after the conversation became quiet (`busy`); an early `asked_at_ms` catches every request that began at or after the hook asked (`busy`).
- **Translate each time once.** A caller translates a time onto xolotl's clock when the event happens, with the offset it has then, keeps that translated number, and sends the same number each time it sends the hold again, also after a restart of xolotl. It never re-translates an earlier time with a newer offset. That keeps `quiet_since_ms` on the same clock as the request finishes seeded from the request log across a restart, even when the restarted process starts with a wall clock seconds ahead; a caller computes a new `quiet_since_ms` with a post-restart offset only for a quiet point established after the restart.
- **Fresh sample at start and after any failure.** Only a sample from the present connection to a running xolotl counts. Before its first timed hold, and after any failed call, the caller reads `now_ms` with `DELETE /admin/holds/<unused-id>` (which changes nothing; never an empty `PUT /admin/holds`, which ends all holds). An older xolotl omits `now_ms` and refuses `asked_at_ms` with status 422.
- **Hook transit bound.** Because a coding agent's hook runs on another machine, the time the question reached the service already excludes hook-to-service transit. The caller sends `asked_at_ms` as the time the question reached the service less the longest time the caller allows a question to have been on its way, translated with `offset`.
- **Slow round trips.** A service whose round trip to xolotl is not well under the hook's wait gets `late` and the turn passes. That is the right outcome, not a fault.
- **Not covered.** A machine that is suspended (where monotonic clocks pause differently across hosts), and a wall clock set back between two xolotl processes within the few seconds until the next answer.

## A lease

A hold ends 15 seconds after xolotl received it last (`LEASE`). The time it waits for a request in flight is part of them. A service that renews every five seconds can miss two renewals, and when it stops, every conversation goes on 15 seconds later. A hold that has ended is renewed by nothing: sent again, it is decided as a new one.

Holds are in memory, so a restart of xolotl ends them all, and the service's next set brings them back. The end of each conversation's last request is read from the request log at startup (`Holds::seed`, from `own_finished_ms`), so a turn in progress across the restart still reads as busy for `quiet_since_ms`. It is remembered for a day. Xolotl does not reconstruct request start times from the log: any hold whose `asked_at_ms` is not after when this process's `Holds` was made is answered `busy`, covering requests accepted before the restart, cut off by a crash, or cancelled before leaving a log row. A hold sent again after a restart leaves `asked_at_ms` and `wait_until_ms` out and carries the `quiet_since_ms` already translated when the conversation became quiet (never re-translated with a post-restart offset), or a new `quiet_since_ms` established after the restart.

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

Each refused request is a row of the request log with status 429 and `hold_id`. Usage reports count it as a request that failed, with no tokens and no price. Every answer to a change of holds lists the refusals logged after the one that `refusals_after` names, oldest first and at most 500. Their IDs grow and are never used twice, so a service that keeps the last one learns of each refusal once, whichever side restarted in between. `hold_id` names the hold and nothing more: a hold that is renewed can refuse several turns, and each refusal then carries the same `hold_id`. A service can tie a refusal to one turn only when it gives a hold to one turn and ends it with that turn; under a hold that stands longer, the refusals say that the conversation was refused while that hold stood and how often, and which turns they were follows from the service's own record of turns. `refused_at_ms` is on xolotl's holds clock, for display and for ordering refusals among themselves, never for tying a refusal to a turn. The row is committed before the answer goes out, so the service finds it as soon as the client can react. When the log doesn't take it within a second (`REFUSAL_SAVED_WITHIN`), the client gets its answer anyway, because a held conversation has to stop, and xolotl logs an error with the hold. A write that is only slow still finishes, and its row is in a later answer.

## Cost

Holds are looked up under one lock, in two short steps for each request of a Claude Code or Codex conversation: once at the check (recording its start time and incrementing the in-flight count) and once when the answer ends (recording its finish time and decrementing the count). Nothing is read from the database, and the request log's insert needs no additional columns beyond `hold_id` and `own_finished_ms`. Only a refused request waits for that insert. Each conversation's entry holds the in-flight count, last start time and last finish time together, and the memory for conversations that were quiet for a day is given back when three quarters of it are free. A subagent's request and one of another client take neither step.
