---
title: ClickHouse export
order: 11
product: xolotl
---

Xolotl can copy each request to an account, and its response, to a ClickHouse
table, so you can query what your agents asked and what the models answered. It is
off until you add `[export.clickhouse]`.

The rows hold prompts and answers as the clients and upstreams sent them, whole.
Anyone who can read the table can read your conversations. Set `bodies = false`
to keep only the request log fields.

Nothing is cut, left out or dropped. Xolotl writes each exchange to its
[spool](#the-spool) on disk before any of it moves on, and keeps it there until
ClickHouse has stored it. When it can't keep an exchange, it refuses the request
instead.

## What is exported

One row for each request with a client key that xolotl sends to an account, of
any kind: subscription pools, provider accounts and API key accounts alike. That
is every request on a provider's path: the LLM endpoints, and others such as
embeddings and OCR. Two
kinds of request are not exported: `count_tokens`, which is not an exchange, and
requests with the bootstrap admin token, which have no client key.

Each row has:

- the request log fields: client, provider, account, model, endpoint, status,
  latency, tokens, cost, context size and trace id;
- `account_kind`: the kind of the account that served the request, as on the
  **Accounts** screen, such as `claude`, `opencode-go` or `mistral`. For a
  provider account, `provider` is the account's name and `account_id` is empty;
- the session's `session_key`, the same digest as in the request log and at
  `GET /admin/sessions`, and `session_source`, what it was read from. Both are
  empty for a request without a session: one on an endpoint that is not an
  LLM conversation, such as embeddings;
- `request`: the body the client sent, whole, before
  xolotl adds anything for the upstream. The export excludes HTTP headers;
- `response`: the body the upstream sent, whole: JSON, the SSE stream, or any
  other bytes, such as audio;
- `request_encoding` and `response_encoding`: empty when the body is UTF-8 text,
  as almost every body is; `base64` when it is not, such as audio, an image or a
  multipart upload, and the column holds its bytes in base64. The exact bytes
  are `if(response_encoding = 'base64', base64Decode(response), response)`;
- `output`, `output_text`, `stop_reason` and `tool_calls`: the response
  assembled from the stream, in one format whatever the provider. `output` is a
  JSON array of `text`, `reasoning` and `tool_call` blocks. A stream that was cut
  short keeps what arrived;
- `error`: the failure the response reported, as `type: message`, cut at 4 KiB.
  The response itself is whole in `response`.

`client_endpoint` and `endpoint` are the endpoint without the provider in front,
such as `/v1/messages`. They are the same, except in rows from releases up to
0.8.4, which could translate a request to another endpoint of the upstream.

### Forward-proxy exchanges

Each captured [forward-proxy](forward-proxy.md) model request adds one row with
`account_kind = 'forward-proxy'`. Filter on that value to find these exchanges.
`provider` is the upstream hostname, and `account_id` is empty. The proxy key
supplies `client_id`. Both model fields hold the model from the request, and
both endpoint fields hold the path without the query string.

`session_key` holds the digest of the Code Assist session ID when present,
with `session_source = 'cloud-code'`. The row includes observed input, output
and cached tokens when capture is complete. `cost` is the API price of those
tokens and `context_window` is the model's context window, both from
[model metadata](configuration.md#catalog) as in xolotl's usage log. `cost` is
null when capture is incomplete or the model or a token category has no known
rate, and `context_window` is null when the window is unknown.
`context_tokens` is null.
With `bodies = true`, the row carries the request and response bodies, decoded
from their `Content-Encoding`, and the reply assembled from the response. A body
in a coding xolotl can't decode is kept as it was sent, in base64, and `error`
says so.
`bodies = false` retains the metadata, including whether the reply streamed.
Export covers the model calls only. HTTP headers and OAuth traffic stay out.

### Interrupted exchanges

- A response the client or the upstream cut short keeps every byte that passed,
  and `error` says why.
- An exchange that xolotl was serving when it crashed or was killed is
  exported after it starts again, with what it had passed on, status 499 and
  `error` `incomplete: xolotl stopped before the exchange finished`.
- A Chat Completions stream cut short while a tool call's arguments arrive has
  no block for that call in `output`. The arguments are in `response`.

## Set up

Create the database. Xolotl creates the table in it before its first insert,
unless `create_table = false`:

```sql
CREATE DATABASE xolotl;
CREATE USER xolotl IDENTIFIED BY '...';
GRANT CREATE TABLE, INSERT ON xolotl.* TO xolotl;
```

Before its first insert, xolotl reads the table's columns and engine from `system.columns` and `system.tables`,
which these grants allow.

For an `https` url signed by a private CA, point `ca_cert` at the CA's PEM
bundle.

Put the password in OpenBao. A `user` there wins over the config file. The
`url` can't hold credentials:

```sh
bao kv put secret/xolotl/clickhouse user=xolotl password="..."
```

Then configure the export:

```toml
[export.clickhouse]
url = "http://clickhouse:8123"   # the HTTP interface. Env: XOLOTL_CLICKHOUSE_URL
database = "xolotl"
table = "llm_exchanges"
# user = "xolotl"                # unless the OpenBao secret has one
# ca_cert = "/etc/xolotl/clickhouse-ca.pem"  # PEM CA bundle for an https url with a private CA
create_table = true              # CREATE TABLE IF NOT EXISTS before the first insert
ttl_days = 0                     # rows expire after this many days; 0 keeps them
bodies = true                    # false: no request, response or output
batch_rows = 100                 # rows per insert
flush_secs = 5                   # longest a row waits for its insert

[export]
# spool_dir = "/data/export-spool"   # default: export-spool beside the database
spool_mb = 4096                  # once full, new requests are refused with 503
```

`ttl_days` applies only to a table xolotl creates. `max_body_bytes` and
`queue_mb` are no longer used: xolotl logs a warning and ignores them.

## The spool

Xolotl writes each exchange to a file in `export.spool_dir`, and syncs it,
before any of it moves on: the request before it goes upstream, and each piece
of the response before the client gets it. The file stays until every
destination has stored its rows. That is what makes the export lossless, and
it has three consequences:

- **Keep the spool on persistent storage.** By default it is `export-spool`
  beside the database, which the container image keeps on its data volume.
  What waits there survives a restart and is delivered after it.
- **A full spool refuses requests.** When `spool_mb` of exchanges wait,
  because ClickHouse has been down long enough, xolotl answers new requests with
  `503` and logs an error, until ClickHouse catches up. Size `spool_mb` for the
  longest outage you want to ride out: requests a second × seconds × request
  size. Rows measured 50–150 KB with bodies.
- **Prompts are on xolotl's disk** until ClickHouse has them. Protect the spool
  directory as you protect the table.

When the spool's disk fails during a response, the client's stream ends with an
error at that point, and the row keeps everything the client got.

## Delivery

Xolotl inserts waiting rows in batches of `batch_rows`, or every `flush_secs`.
When ClickHouse is down or refuses a batch, xolotl logs a warning and tries the
batch again, waiting up to 30 seconds between tries, until ClickHouse stores it.
Rows wait in the spool meanwhile, and after a restart too. On shutdown xolotl
inserts what waits for up to ten seconds, and leaves the rest for the next start.

Every try of a batch carries the same `insert_deduplication_token`, so a batch
that ClickHouse stored but did not acknowledge is not stored twice. Xolotl
records which exchanges a batch holds in the spool before it first tries it,
and after a restart tries that batch first, as it was, even if xolotl was
killed between the insert and removing its files. The token needs a table that
drops a repeated insert: a replicated table, or one with
`non_replicated_deduplication_window`, which the table xolotl creates has.
Xolotl checks this before its first insert, and while the table lacks it, rows
wait in the spool and the error log gives the `ALTER TABLE` that sets it. The
table xolotl creates is also a `ReplacingMergeTree` with `id` in its sort key,
so a copy that got past the token anyway, for example from an insert more than
1000 inserts old, is merged: for exact counts, use `FINAL`.

Before its first insert, xolotl checks that the table has the `request`,
`response`, `request_encoding` and `response_encoding` columns, unless
`bodies = false`. Without them, ClickHouse would drop what they hold. While one
is missing, xolotl inserts nothing: rows wait in the spool, and the error log
gives the `ALTER TABLE` that adds it.

The container image sets `MALLOC_ARENA_MAX=2`. Set it too when you run the
binary yourself: without it, glibc keeps freed bodies in per-thread arenas and
memory grows under load.

`xolotl.export.rows` counts rows by `outcome`: `inserted`, or `retried` for the
rows of a batch that failed and will be tried again. With `sink = spool`,
`refused` counts requests refused because the spool was full or failed, and
`unreadable` counts spool files set aside because they could not be read. See
[Telemetry](telemetry.md).

### Durability

Xolotl's guarantee ends when ClickHouse acknowledges an insert. ClickHouse
answers once the data is written, but by default it does not sync it to disk,
so a power loss or kernel crash of the ClickHouse host (not a process crash)
can lose the last inserts. Set `fsync_after_insert = 1` on the table, or use
replicas, if that matters.

## The table

```sql
CREATE TABLE xolotl.llm_exchanges (
    id UUID,
    started_at DateTime64(3, 'UTC'),
    finished_at DateTime64(3, 'UTC'),
    trace_id String,
    client_id LowCardinality(String),
    session_key String,
    session_source LowCardinality(String),
    provider LowCardinality(String),
    account_id LowCardinality(String),
    account_kind LowCardinality(String),
    model LowCardinality(String),           -- the name the client asked for
    upstream_model LowCardinality(String),
    client_endpoint LowCardinality(String),
    endpoint LowCardinality(String),
    status UInt16,
    latency_ms UInt64,
    streamed Bool,
    input_tokens Nullable(Int64),           -- cached and uncached
    output_tokens Nullable(Int64),
    cached_tokens Nullable(Int64),
    cache_write_tokens Nullable(Int64),
    context_tokens Nullable(Int64),
    context_window Nullable(Int64),
    cost Nullable(Float64),                 -- the API price of the tokens
    tool_calls Array(LowCardinality(String)),
    stop_reason LowCardinality(String),
    error String,
    request String CODEC(ZSTD(3)),
    request_encoding LowCardinality(String),  -- '' or 'base64'
    response String CODEC(ZSTD(3)),
    response_encoding LowCardinality(String),
    output String CODEC(ZSTD(3)),
    output_text String CODEC(ZSTD(3))
)
ENGINE = ReplacingMergeTree
PARTITION BY toYYYYMM(started_at)
ORDER BY (client_id, session_key, started_at, id)
SETTINGS non_replicated_deduplication_window = 1000
```

To make the table yourself, set `create_table = false`. Xolotl inserts with
`input_format_skip_unknown_fields`, so a table may leave out columns, except
the body columns above when `bodies = true`.

### Upgrade a table

Xolotl creates a table only when it is missing, so a table made by an earlier
version lacks the newer columns and the deduplication window. Until it has
`request_encoding`, `response_encoding` and the window, xolotl holds the rows in
the spool and logs the statements to run:

```sql
ALTER TABLE xolotl.llm_exchanges ADD COLUMN IF NOT EXISTS account_kind LowCardinality(String) AFTER account_id;
ALTER TABLE xolotl.llm_exchanges ADD COLUMN IF NOT EXISTS request_encoding LowCardinality(String) AFTER request;
ALTER TABLE xolotl.llm_exchanges ADD COLUMN IF NOT EXISTS response_encoding LowCardinality(String) AFTER response;
ALTER TABLE xolotl.llm_exchanges MODIFY SETTING non_replicated_deduplication_window = 1000;
```

A replicated table needs only the columns.

Within a minute of the change, xolotl inserts what waited. Rows inserted before
the change have empty new columns. Their `request_truncated` and
`response_truncated` columns, which an earlier version set when it cut a body,
stay false for new rows; a row an earlier version cut or dropped can't be
recovered.

A table made by an earlier version is a `MergeTree`, which doesn't merge a
row stored twice. The window keeps a retried batch from being stored twice;
rows an earlier version stored twice stay so. Count them by distinct `id`, or
move the data to a table made as above.

## Example queries

The turns of one session, in order:

```sql
SELECT started_at, model, input_tokens, output_tokens, stop_reason, left(output_text, 200)
FROM xolotl.llm_exchanges
WHERE session_key = '…'
ORDER BY started_at;
```

Sessions by size and cache hit ratio:

```sql
SELECT client_id, session_key, count() AS turns, max(context_tokens) AS peak,
       sum(cached_tokens) / sum(input_tokens) AS cache_hit
FROM xolotl.llm_exchanges
WHERE status = 200 AND started_at > now() - INTERVAL 7 DAY
GROUP BY client_id, session_key
ORDER BY peak DESC
LIMIT 20;
```

The tools each model calls:

```sql
SELECT upstream_model, tool, count() AS calls
FROM xolotl.llm_exchanges ARRAY JOIN tool_calls AS tool
GROUP BY upstream_model, tool
ORDER BY calls DESC;
```

Requests and tokens by account kind:

```sql
SELECT account_kind, provider, count() AS requests, sum(input_tokens) AS input, sum(output_tokens) AS output
FROM xolotl.llm_exchanges
WHERE started_at > now() - INTERVAL 7 DAY
GROUP BY account_kind, provider
ORDER BY requests DESC;
```

The system prompt of a Messages request:

```sql
SELECT JSONExtractRaw(request, 'system') FROM xolotl.llm_exchanges
WHERE client_endpoint = '/v1/messages' LIMIT 1;
```
