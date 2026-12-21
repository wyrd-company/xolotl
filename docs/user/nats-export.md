---
title: NATS export
order: 12
product: xolotl
---

Xolotl can publish each exported exchange to a NATS JetStream stream, and
ClickHouse loads the stream into a table with its NATS table engine. While
ClickHouse is down for maintenance or a restart, rows wait in the stream and
arrive late instead of being lost. Other readers, such as dashboards or evals,
can read the same stream. It is off until you add `[export.nats]`.

The rows are the rows of the [ClickHouse export](clickhouse-export.md): the same
fields, the same capture, and the same privacy warning. The stream keeps prompts
and answers on the NATS server's disk until they expire.

Xolotl only publishes. It does not create the stream, the consumer or the
tables: this page gives the commands, and you run them once.

## How it works

1. Xolotl publishes each row as one JSON message to
   `xolotl.exchanges.<client_id>`, or as several parts when it is larger than
   a message, and waits until the stream has stored each. Until then the row
   waits in xolotl's spool on disk. The message ID (`Nats-Msg-Id`) is the
   row's `id`, so a publish that xolotl retries after a lost acknowledgement
   is dropped by the stream.
2. ClickHouse reads the stream through a durable pull consumer, and
   acknowledges each message after it has inserted it. Delivery is
   at-least-once. The target table is a `ReplacingMergeTree` with `id` in its
   sort key, so a message delivered twice is merged into one row.

Each captured forward-proxy model request publishes one message under the
proxy key's client ID. Its `account_kind` is `forward-proxy`, its `provider`
is the upstream hostname, and `account_id` is empty. The row carries the
model, the Code Assist session digest when present and the observed usage, plus
the decoded bodies and assembled reply when the NATS destination takes bodies.
[Forward-proxy exchange fields](clickhouse-export.md#forward-proxy-exchanges)

Needs:

- NATS 2.10 or later, with JetStream.
- ClickHouse 26.10 or later, or 26.3.33, 26.7.14, 26.8.11 or 26.9.2. Older
  versions can stop consuming without an error after NATS reconnects.

## Set up

### NATS server

Messages carry the request and response bodies, and real rows reach several
megabytes. The server default `max_payload` is 1 MB. Set it to 8 MB, so that
few rows need parts, and sync the stream to disk as it is written:

```text
max_payload: 8MB
jetstream {
  store_dir: /data/jetstream
  sync_interval: always    # see "Durability" below
}
```

### Stream and consumer

```sh
nats stream add XOLOTL --subjects 'xolotl.exchanges.>' --storage file --retention limits \
  --discard old --max-age 7d --max-bytes <sized> --max-msg-size 8MB --dupe-window 2m --replicas 1 --defaults
nats consumer add XOLOTL clickhouse --pull --deliver all --ack explicit --wait 30s --max-deliver=-1 --defaults
```

Set `--max-bytes` from [Sizing](#sizing). `--max-age` is how long the stream
keeps prompts. `--dupe-window` must be longer than one publish retry (a few
seconds); 2 minutes is the NATS default. Use `--replicas 3` on a cluster.
`--defaults` takes the default for every option not given, instead of asking.

### ClickHouse tables

The target table, a table for rows too large for one message, the NATS engine
table that reads the consumer, the views that move rows from one to the others,
and the view `exchanges_all` that holds every row whole. Query `exchanges_all`:

```sql
CREATE TABLE xolotl.exchanges (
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
    model LowCardinality(String),
    upstream_model LowCardinality(String),
    client_endpoint LowCardinality(String),
    endpoint LowCardinality(String),
    status UInt16,
    latency_ms UInt64,
    streamed Bool,
    input_tokens Nullable(Int64),
    output_tokens Nullable(Int64),
    cached_tokens Nullable(Int64),
    cache_write_tokens Nullable(Int64),
    context_tokens Nullable(Int64),
    context_window Nullable(Int64),
    cost Nullable(Float64),
    tool_calls Array(LowCardinality(String)),
    stop_reason LowCardinality(String),
    error String,
    request String CODEC(ZSTD(3)),
    request_encoding LowCardinality(String),
    response String CODEC(ZSTD(3)),
    response_encoding LowCardinality(String),
    output String CODEC(ZSTD(3)),
    output_text String CODEC(ZSTD(3))
)
ENGINE = ReplacingMergeTree
PARTITION BY toYYYYMM(started_at)
ORDER BY (client_id, session_key, started_at, id);

-- A row larger than a message arrives as parts, kept here until a query joins them.
CREATE TABLE xolotl.exchange_parts (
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
    model LowCardinality(String),
    upstream_model LowCardinality(String),
    client_endpoint LowCardinality(String),
    endpoint LowCardinality(String),
    status UInt16,
    latency_ms UInt64,
    streamed Bool,
    input_tokens Nullable(Int64),
    output_tokens Nullable(Int64),
    cached_tokens Nullable(Int64),
    cache_write_tokens Nullable(Int64),
    context_tokens Nullable(Int64),
    context_window Nullable(Int64),
    cost Nullable(Float64),
    tool_calls Array(LowCardinality(String)),
    stop_reason LowCardinality(String),
    error String,
    request String CODEC(ZSTD(3)),
    request_encoding LowCardinality(String),
    response String CODEC(ZSTD(3)),
    response_encoding LowCardinality(String),
    output String CODEC(ZSTD(3)),
    output_text String CODEC(ZSTD(3)),
    part UInt32,
    parts UInt32
)
ENGINE = ReplacingMergeTree
PARTITION BY toYYYYMM(started_at)
ORDER BY (id, parts, part);

CREATE TABLE xolotl.exchanges_queue (
    id UUID,
    started_at DateTime64(3, 'UTC'),
    finished_at DateTime64(3, 'UTC'),
    trace_id String,
    client_id String,
    session_key String,
    session_source String,
    provider String,
    account_id String,
    account_kind String,
    model String,
    upstream_model String,
    client_endpoint String,
    endpoint String,
    status UInt16,
    latency_ms UInt64,
    streamed Bool,
    input_tokens Nullable(Int64),
    output_tokens Nullable(Int64),
    cached_tokens Nullable(Int64),
    cache_write_tokens Nullable(Int64),
    context_tokens Nullable(Int64),
    context_window Nullable(Int64),
    cost Nullable(Float64),
    tool_calls Array(String),
    stop_reason String,
    error String,
    request String,
    request_encoding String,
    response String,
    response_encoding String,
    output String,
    output_text String,
    part UInt32,
    parts UInt32
)
ENGINE = NATS SETTINGS
    nats_url = 'nats:4222',
    nats_subjects = 'xolotl.exchanges.>',
    nats_stream = 'XOLOTL',
    nats_consumer_name = 'clickhouse',
    nats_format = 'JSONEachRow',
    nats_max_block_size = 1000,
    nats_flush_interval_ms = 1000,
    nats_handle_error_mode = 'stream';

CREATE MATERIALIZED VIEW xolotl.exchanges_mv TO xolotl.exchanges AS
SELECT * EXCEPT (part, parts) FROM xolotl.exchanges_queue WHERE _error IS NULL AND parts = 0;

CREATE MATERIALIZED VIEW xolotl.exchange_parts_mv TO xolotl.exchange_parts AS
SELECT * FROM xolotl.exchanges_queue WHERE _error IS NULL AND parts > 0;

-- Every row, whole: the rows that fit a message, and the rows joined from their parts.
CREATE VIEW xolotl.exchanges_all AS
SELECT * FROM xolotl.exchanges FINAL
UNION ALL
SELECT
    id,
    any(started_at) AS started_at,
    any(finished_at) AS finished_at,
    any(trace_id) AS trace_id,
    any(client_id) AS client_id,
    any(session_key) AS session_key,
    any(session_source) AS session_source,
    any(provider) AS provider,
    any(account_id) AS account_id,
    any(account_kind) AS account_kind,
    any(model) AS model,
    any(upstream_model) AS upstream_model,
    any(client_endpoint) AS client_endpoint,
    any(endpoint) AS endpoint,
    any(status) AS status,
    any(latency_ms) AS latency_ms,
    any(streamed) AS streamed,
    any(input_tokens) AS input_tokens,
    any(output_tokens) AS output_tokens,
    any(cached_tokens) AS cached_tokens,
    any(cache_write_tokens) AS cache_write_tokens,
    any(context_tokens) AS context_tokens,
    any(context_window) AS context_window,
    any(cost) AS cost,
    any(tool_calls) AS tool_calls,
    any(stop_reason) AS stop_reason,
    any(error) AS error,
    arrayStringConcat(arraySort((s, p) -> p, groupArray(request), groupArray(part))) AS request,
    any(request_encoding) AS request_encoding,
    arrayStringConcat(arraySort((s, p) -> p, groupArray(response), groupArray(part))) AS response,
    any(response_encoding) AS response_encoding,
    arrayStringConcat(arraySort((s, p) -> p, groupArray(output), groupArray(part))) AS output,
    arrayStringConcat(arraySort((s, p) -> p, groupArray(output_text), groupArray(part))) AS output_text
FROM xolotl.exchange_parts FINAL
GROUP BY id, parts
HAVING count() = parts
LIMIT 1 BY id;

-- Messages that don't parse are acknowledged and kept here, instead of being
-- delivered again forever.
CREATE TABLE xolotl.exchanges_errors (
    at DateTime DEFAULT now(),
    subject String,
    raw String,
    error String
)
ENGINE = MergeTree ORDER BY at TTL at + INTERVAL 30 DAY;

CREATE MATERIALIZED VIEW xolotl.exchanges_errors_mv TO xolotl.exchanges_errors AS
SELECT _subject AS subject, _raw_message AS raw, _error AS error
FROM xolotl.exchanges_queue WHERE _error IS NOT NULL;
```

The view filters must be `_error IS NULL` and `_error IS NOT NULL` exactly.
The NATS engine's `_error` is `Nullable(String)`, unlike the Kafka engine's
`String`. A filter such as `length(_error) = 0` is NULL for every good row, so
the view drops them all, and the engine still acknowledges them.

To add a TTL, add `TTL toDateTime(started_at) + INTERVAL 30 DAY` to the target
table and the part table.

A row larger than the largest message arrives as several messages, each with a
slice of the bodies and its `part` and `parts`. The part table keeps them, and
`exchanges_all` joins them back once they have all arrived. A whole row has no
`part`, so `parts` is 0 for it. When the message limit changed while a row was
being sent, the row can arrive split two ways, with a different `parts`:
`exchanges_all` joins a split only once it is complete, and takes one.

When NATS needs credentials, add `nats_username` and `nats_password`, or
`nats_credential_file`, to the engine settings, and `nats_secure = 1` for TLS.

### Xolotl

Put the credentials in OpenBao, either a user and password, or the contents of
a `.creds` file:

```sh
bao kv put secret/xolotl/nats user=xolotl password="..."
bao kv put secret/xolotl/nats creds=@xolotl.creds
```

Then configure the export:

```toml
[export.nats]
url = "nats://nats:4222"         # tls:// requires TLS for the whole list. Env: XOLOTL_NATS_URL
stream = "XOLOTL"                # must exist, with subjects covering xolotl.exchanges.>
# ca_cert = "/etc/xolotl/nats-ca.pem"  # requires TLS, including with nats://
bodies = true                    # false: no request, response or output
schema = 2                       # the tables above; 1 for tables made by an earlier version

[export]
# spool_dir = "/data/export-spool"   # default: export-spool beside the database
spool_mb = 4096                  # once full, new requests are refused with 503
```

Use `tls://` to require TLS. A single `tls://` entry requires TLS for every server in the list. Setting `ca_cert` also requires TLS, even with a `nats://` URL. For a private CA, keep `ca_cert` and make sure the servers offer TLS before upgrading. For an intentionally plaintext server, use `nats://` without a CA file.

For TLS failover, list every server in `url`, separated by commas. Use the DNS name or IP address listed in each server's certificate. NATS 2.10 and 2.11 can leave Xolotl without a failover address if you configure only one server, because they send the initial peer list before TLS starts. List peers whose certificates identify them only by IP explicitly on newer servers too. On NATS 2.12 and later, a TLS connection can take up to 5 extra seconds while the client waits for the server's peer announcement.

Set `schema = 2` once the tables above exist. The default, 1, is for tables
made by an earlier version: they would load each part of a split row as if it
were a whole row, and keep only one of them, and they drop the
`request_encoding` and `response_encoding` that tell a base64 body from text.
With `schema = 1`, a row that is too large for one message or has a base64
body waits in xolotl's spool, and the rows behind it with it, and xolotl logs
an error saying what to do.
`max_body_bytes` and `queue_mb` are no longer used: xolotl logs a warning and
ignores them.

At startup xolotl validates the server URL, the CA file's presence and the
vault credentials' format. An error in these local inputs stops startup.
If NATS is unreachable, xolotl serves proxy and admin requests, logs a warning,
and retries the connection while rows wait in its spool.

After connecting, xolotl checks that the stream exists and that its subjects
cover `xolotl.exchanges.>`, even when no rows wait. A missing stream or wrong
subjects produces an error log. Rows wait in the spool while xolotl retries the
check; fix the stream to resume publishing without restarting xolotl.

You can keep `[export.clickhouse]` too. Each destination then gets every
exchange, with the bodies its own `bodies` allows, and the spool keeps an
exchange until both have it.

## Delivery

- **ClickHouse down.** Rows wait in the stream, up to its `max-bytes` and
  `max-age`. ClickHouse inserts them when it is back, with no xolotl restart.
- **NATS down.** Rows wait in xolotl's spool on disk, through a xolotl restart
  too, as the [ClickHouse export](clickhouse-export.md#the-spool) describes.
  Xolotl retries the oldest row until NATS takes it, waiting up to 10 seconds
  between tries, and then publishes the rest. When the spool is full, xolotl
  refuses new requests with `503` until NATS is back.
- **A row too large for a message.** The largest message is the server's
  `max_payload`, or the stream's `max-msg-size` when that is smaller. With
  `schema = 2`, xolotl sends the row in parts, and `exchanges_all` joins them
  back. A row whose fields other than the bodies and the assembled output are
  larger than a message waits in the spool, with an error, until you raise the
  limits.
- **Retries.** A message's ID (`Nats-Msg-Id`) is the row's `id`, or
  `<id>.<parts>.<part>` for a part, so the stream drops a publish that xolotl
  retries within its duplicate window. A part's bytes depend only on the row
  and `parts`, so an ID never names two different slices. A row published
  again later, for example after a restart, is merged by the tables'
  `ReplacingMergeTree`. Give every server of a cluster the same `max_payload`:
  a row stored whole by one server, whose acknowledgement was lost, and sent
  again in parts to a server with a smaller limit, appears twice in
  `exchanges_all`, with the same `id`.

`xolotl.export.rows` with `sink = nats` counts rows by `outcome`: `published`,
once the stream has stored the row and every part of it. With `sink = spool`,
`refused` counts requests refused because the spool was full or failed.

`xolotl.export.connected` with `sink = nats` is 0 before a connection and while
disconnected, and 1 while connected to NATS. It reports connectivity; the stream
check can still be failing while it is 1. Check the error logs for stream
configuration problems.

See [Telemetry](telemetry.md).

## Operations

### Sizing

`max-bytes` must hold the rows that arrive during the longest planned
ClickHouse maintenance, with a margin: rows per second × seconds × row size.
Rows measured 50–150 KB with bodies. For example, 50 rows a second for a
2-hour window at 100 KB is about 36 GB; set 50 GB. With `--discard old`, a full
stream deletes its oldest rows to take new ones.

`export.spool_mb` bounds the rows xolotl holds while NATS is down. Size it as
`max-bytes`, for the longest NATS outage you want to ride out without refusing
requests.

### Permissions

Only xolotl publishes to `xolotl.exchanges.>`, and only ClickHouse consumes:

```text
authorization {
  users = [
    { user: xolotl, password: "...", permissions: {
        publish: ["xolotl.exchanges.>", "$JS.API.STREAM.INFO.XOLOTL"]
        subscribe: ["_INBOX.>"] } }
    { user: clickhouse, password: "...", permissions: {
        publish: ["$JS.API.CONSUMER.MSG.NEXT.XOLOTL.clickhouse", "$JS.API.CONSUMER.INFO.XOLOTL.clickhouse",
                  "$JS.API.STREAM.INFO.XOLOTL", "$JS.ACK.XOLOTL.clickhouse.>"]
        subscribe: ["_INBOX.>"] } }
  ]
}
```

### Lag alert

The NATS monitoring endpoint `/jsz?consumers=true` reports `num_pending` (not
yet delivered) and `num_ack_pending` (delivered, not yet acknowledged) for the
`clickhouse` consumer. Alert when the backlog stays above a threshold, or when
it is not zero and the ack floor does not move. A stalled loader otherwise
looks the same as quiet traffic.

### Count check

The lag alert can't see a view that drops rows, because the engine still
acknowledges them. Compare, hour by hour, the rows xolotl published
(`xolotl.export.rows`, `sink = nats`, `outcome = published`) with the rows in
ClickHouse:

```sql
SELECT toStartOfHour(started_at) AS hour, uniqExact(id) AS rows
FROM xolotl.exchanges_all
WHERE started_at > now() - INTERVAL 1 DAY
GROUP BY hour ORDER BY hour;
```

Also check that `xolotl.exchanges_errors` stays empty.

### Duplicates

Delivery is at-least-once, so a row can be inserted twice, for example after
ClickHouse is killed while it inserts. `ReplacingMergeTree` merges them in the
background. `exchanges_all` reads both tables with `FINAL`.

### Changing the table

The durable consumer keeps its place, so the stream holds rows while you work:

1. Drop the views and the queue table.
2. Alter the target table.
3. Create the queue table and the views again, with the new columns.

The queue table ignores fields it has no column for, so rows with a new field
load into the old tables, without it, until you make the change.

Tables made from an earlier version of this page have no `account_kind`. Add
it with the steps above, and in step 2:

```sql
ALTER TABLE xolotl.exchanges ADD COLUMN IF NOT EXISTS account_kind LowCardinality(String) AFTER account_id;
```

In step 3, the queue table has `account_kind String` after `account_id`, as in
[ClickHouse tables](#clickhouse-tables).

Tables made for a version before the lossless export have neither the encoding
columns nor the part table. Keep `schema = 1`, the default, until they do. Then, with the
steps above, in step 2:

```sql
ALTER TABLE xolotl.exchanges ADD COLUMN IF NOT EXISTS request_encoding LowCardinality(String) AFTER request;
ALTER TABLE xolotl.exchanges ADD COLUMN IF NOT EXISTS response_encoding LowCardinality(String) AFTER response;
```

and in step 3 create the queue table, the part table, the views and
`exchanges_all` as in [ClickHouse tables](#clickhouse-tables). The old
`request_truncated` and `response_truncated` columns can stay; they are false
for new rows. Then set `schema = 2` and restart xolotl. A row that waited for
it is published then.

### Replay

To load rows again, for example after a wrong view:

1. Drop the views and the queue table.
2. `nats consumer rm XOLOTL clickhouse`, then add it again with
   `--deliver <first lost stream sequence>` instead of `--deliver all`.
3. Create the queue table and the views again.

`ReplacingMergeTree` merges the rows loaded twice.

### Durability

Xolotl deletes a row from its spool once JetStream has acknowledged it, so its
guarantee ends there. JetStream writes to disk every 2 minutes by default: on a
single server, a power loss or kernel crash (not a process crash) can lose up
to the last 2 minutes of rows it had acknowledged. Replicas on a cluster cover
this. On a single server, set `jetstream { sync_interval: always }`; its
throughput cost has not been measured. ClickHouse's equivalent is
`fsync_after_insert = 1` on the target and part tables.
