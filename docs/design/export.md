# Exchange export

Each request that a client key sends to an account, or each model request that the forward proxy captures, becomes a row with metadata, request and response bodies, and the reply assembled into one format. Rows go to one or more destinations. `[export.clickhouse]` inserts them into a ClickHouse table, and `[export.nats]` publishes them to a NATS JetStream stream that ClickHouse loads. `src/export/mod.rs` holds the row, the capture and the destinations' shared loop. `src/export/spool.rs` holds the spool. `src/export/clickhouse.rs` and `src/export/nats.rs` hold the destinations. [ClickHouse export](../user/clickhouse-export.md) · [NATS export](../user/nats-export.md)

## The guarantee

When the export is on, it loses no request or response data: no body is cut, left out or replaced, and no row is dropped. Every byte of a request that xolotl sends upstream, and every byte of a response that xolotl hands to the client, reaches every destination. A row reports a failure in `error`, and never stands in for data it doesn't hold.

The boundary is xolotl's disk. A byte moves on only once it is written to the [spool](#the-spool) and synced: a request body before xolotl sends it upstream, and each response chunk before the client gets it. A file stays in the spool until each destination has acknowledged storing its rows. When the spool can't take an exchange, xolotl refuses the request with a `503` before any of it moves on. When the spool fails partway through a response, the client's stream ends with an error at that point, and the row holds every byte the client got.

What the guarantee depends on:

- **The spool's disk.** `fdatasync` must mean what it says. Point `export.spool_dir` at persistent storage: a container's writable layer is lost with the container.
- **The destination, once it acknowledges.** A ClickHouse insert answers after the data is written to a part. JetStream acknowledges after the stream has stored the message. Their own durability against power loss is theirs to configure ([ClickHouse](../user/clickhouse-export.md#durability), [NATS](../user/nats-export.md#durability)).
- **Retention at the destination.** The stream's `max-age` and `max-bytes`, and a table's TTL, delete rows on purpose.

`bodies = false` is a destination's choice to keep metadata only. It is configured, not silent, and the rest of its row is still kept.

## Capture

The export follows `Accounting`, which every account kind shares: the pool (`Subscriptions::execute`) and the gateway (`Gateway::execute`, `Gateway::passthrough`) each build one for each attempt, and it writes the request log row. So the export covers every request of a client key that reaches an account, of any kind, with or without a session ([Sessions and context](sessions.md)): the wire formats, the other `/v1/...` endpoints such as embeddings and OCR, and everything under a provider path. It leaves out `count_tokens`, which is not an exchange, and the bootstrap admin token, which has no client key. A new kind of account is exported once its requests go through `Accounting` with the capture, with no code of its own in the export.

| Part | Taken by | When |
|---|---|---|
| Request | `Exporter::capture`, from `capture_for` | Once per request, in the handler, before routing, and spooled before it returns. The client's body, before translation and before `prepare` adds instructions or credentials. A passthrough body that is not JSON streams to the upstream through `Capture::tee_request`, which spools each chunk before it moves on. Headers are never taken. |
| Response | `TapStream`, and `relay_buffered` | Each chunk as it passes, spooled before the client gets it. The upstream's body, before translation, whatever its `Content-Type`. |
| Account kind, upstream model | `Accounting::with_target` | When the attempt's `Accounting` is built: the pool's kind, or the gateway provider's kind. A gateway request then takes the kind of the config `Gateway::send` used, which another instance's change can have made newer than the cached one. |
| Everything else | `Accounting::finish` | When the response finishes or the client disconnects |

The handler passes the capture to the pool or the gateway next to the session, and `Accounting::with_capture` holds it and numbers the attempt. Each attempt, such as each target an alias tries, is a row. The first attempt's row has the exchange's `id`; a later attempt's `id` is derived from it. A target that an alias moves on from has its answer read in the background, so its row has the response without delaying the next target. Inside a pool, the accounts tried before the one that answers are not attempts: their answers never reach the client, and the request log does not count them either.

`Accounting::finish` writes the attempt's row, without its bodies, to the spool in its spawned task, with the request log write. When the last attempt is done and the capture is dropped, the file is handed to the destinations. The session gives the row its `session_key` and `session_source` when there is one; otherwise both are empty.

`account_kind` is the `AccountKind` name of the account that served the attempt ([Accounts and account kinds](accounts.md)). A provider account is its own provider, so its row has the account's name in `provider` and an empty `account_id`; `account_kind` tells a provider account from a pool.

The row's `endpoint` and `response` are the upstream's, and `client_endpoint` and `request` the client's. They differ for a translated request. The request is kept as the client sent it because that is the conversation as the client knows it. The response is kept as the upstream sent it because that is what the tap sees, and it holds what translation drops.

A body that is valid UTF-8 is its column as is, and `request_encoding` or `response_encoding` is empty. Any other body, such as audio, an image or a multipart upload with binary parts, is its bytes in base64, with the encoding `base64`. Either way the exact bytes can be recovered: `if(response_encoding = 'base64', base64Decode(response), response)`.

### Forward proxy

`Exporter` also implements `CaptureSink`. Its `hold`, taken when the forward proxy admits a model request, starts the exchange's spool file, or refuses the request with a `503` when the spool is full. Each frame, in either direction, is written to the spool before it moves on, exactly as relayed. The capture task reads only metadata from the frames: the model, the session and the usage. It submits them with the outcome, and the hold writes the row and hands the file on. The row has `account_kind = 'forward-proxy'`, the upstream hostname in `provider`, and a `cloud-code` session digest when the request carries a session. [Forward proxy row format](forward-proxy.md#the-row)

A body with a `Content-Encoding` is decoded when its row is built. A coding xolotl doesn't decode, or a body that doesn't decode to its end, is kept as relayed, and `error` says so unless the upstream reported an error of its own.

## Assembly

`translate::assemble` decodes a whole upstream body, JSON or SSE, with the decoders that translation uses, and returns the format-neutral `ir::Response` with the error the body reports. A stream that ended early keeps the blocks it got, and the row records both the partial output and the error. A user who interrupts a turn still leaves its output in the table. `output` is the blocks as JSON: `text`, `reasoning` (without the opaque signature or encrypted content) and `tool_call`. `output_text` joins the text blocks.

A response that isn't 2xx is not assembled. `error` is `translate::upstream_error` on its body, cut at 4 KiB, since an error body without a message becomes the message; the body itself is whole in `response`. The wire is `Wire::for_path` on the upstream endpoint without its query string, which a passthrough may keep.

Rows are built when a destination reads the file, so assembling a large stream costs the request nothing. `SseParser` reads each byte once, whether the body comes whole or as many small chunks: it keeps only an unfinished line, searches for its end from the new bytes, and removes the lines it found in one step. This parser also serves translated streams. The Messages decoder keeps its live block indices in a set, as the indices come from the upstream.

One gap remains in what is derived, not in what is kept: the Chat decoder emits tool calls only at `finish_reason`, so a stream cut short in a tool call's arguments has no `tool_call` block for it in `output`. The arguments are in `response`.

## The spool

`export.spool_dir`, by default `export-spool` beside the database, holds one file per exchange:

- `active/<id>`: an exchange being written. The file is created by its first write.
- `sink-<name>/<id>`: a finished exchange waiting for destination `<name>`. Each destination gets a hard link to the same file, so the data is stored once and freed when the last destination has it.
- `unreadable/<id>`: a file that can't be read, set aside for an operator. It is kept, logged as an error and counted.

A file is a sequence of records, each a 12-byte header (kind, attempt, length, CRC-32 of the data) and its data: the head (what the exchange is), request bytes, each attempt's response bytes, and each attempt's row without its bodies. Every record is written and synced (`fdatasync`) before the bytes it holds move on. A new file is synced into its directory, and a finished file is linked into each destination's directory and synced there before it leaves `active`.

At startup, each file left in `active` is an exchange a crash or kill interrupted. Recovery cuts off a torn record at its end, marks it interrupted, and hands it on. Its rows keep what was written: an attempt without a row gets one from the head, status 499 and `error` `incomplete: xolotl stopped before the exchange finished`; an exchange stopped before any answer is one such row with the request. A destination directory whose destination is no longer configured is left alone, with a warning: its exchanges wait for it to come back.

`export.spool_mb` bounds the spool. It counts each file once, whatever its links. Once it is full, a new exchange is refused, and the request with it, until the destinations catch up. An exchange already started may pass the bound: refusing it partway would cut a response the client is already getting. A write that fails, for example on a full disk, ends that exchange's stream with an error, and its file is handed on with what was written.

Syncing costs latency on every chunk. A 120-byte `write` and `fdatasync` took 0.57 ms at the median and 0.75 ms at the 99th percentile on ext4 on NVMe, one writer at a time; a disk with a slow sync, or many streams syncing at once, costs more. That was not measured under load.

Options not chosen:

- **Memory queues bounded by bytes**, as before. A queue that fills, an insert that keeps failing, a shutdown or a crash lost rows.
- **Syncing at the end of an exchange.** A crash would lose response bytes the client already had.
- **One append-only log for every exchange.** A destination would need an index to gather an exchange's records from among the others, and a compaction to free space. One file per exchange is freed by deleting it.
- **A durable spool only while a destination is down.** Every exchange would still pass through memory first, and a crash would lose it.

## Destinations

`Exporter` runs one task per `Sink`. A sink is one destination: it reads the exchanges waiting in its spool directory, oldest first (ids are UUIDv7), turns each into its rows, delivers them, and only then deletes its link. Capture, the spool and assembly are shared, so a new destination adds only how it sends a row and how it knows the row is stored. A destination with `bodies = false` builds its rows without the bodies. Each destination counts its outcomes in `xolotl.export.rows` under its own `sink`.

On shutdown, after the server has stopped, `Exporter::shutdown` waits for the exchanges being written, then lets each destination deliver what waits, within one ten-second deadline. What is left stays in the spool and is delivered after the next start.

## Delivery to ClickHouse

The task takes up to `batch_rows` rows or 32 MiB of waiting exchanges, waiting up to `flush_secs` for a batch to fill, and inserts them with `INSERT … FORMAT JSONEachRow` over HTTP. A failed batch is retried, with backoff from 1 s to 30 s, until ClickHouse stores it; it waits in the spool meanwhile, and so do the exchanges behind it.

Each batch carries an `insert_deduplication_token`: the SHA-256 of its exchanges' ids. Before its first try, the worker pins the batch: it writes the batch's file names to `batch-clickhouse` in the spool root, synced, and removes it once the batch's files are released. After a restart, `Queue::next` returns a pinned batch first, as it was, so a crash between an insert and the deletion of its files retries the same exchanges with the same token, instead of a batch with exchanges that arrived since and a token ClickHouse has not seen. The token is made from every name the batch was pinned with, so a crash or a failed release halfway through the deletion retries what is left under the token of the whole batch; the pin is removed only once every file is released. The table must drop a repeated token: the column check also reads the table's `engine_full` from `system.tables`, and holds the rows, with the `ALTER TABLE ... MODIFY SETTING non_replicated_deduplication_window` to run, unless the table is replicated (`Replicated*` or `Shared*`) or has a non-zero window. A row stored twice anyway, outside the window, has the same `id`; the table xolotl creates is a `ReplacingMergeTree` with `id` in its sort key, and `FINAL` counts it once. Inserts ask for `wait_end_of_query`, and the answer is read to the end: without it ClickHouse can send a 200 before the query fails, and the failure only appears in the body.

Before the first insert, the task checks `system.columns`: inserts set `input_format_skip_unknown_fields`, so a table without `request_encoding` or `response_encoding` would store a base64 body without saying it is one, and a table without `request` or `response` would drop the bodies. While a column a destination with bodies needs is missing, nothing is inserted: the rows wait in the spool, and the error log gives the `ALTER TABLE` that adds it.

A batch body is built once, as `Bytes`, and shared by its tries.

Memory was measured with a mock upstream at about 320 requests a second of 100 KB requests. With glibc's default of one malloc arena per thread, RSS grew with every run, from 200 MiB to 290 MiB, because rows are allocated on the request threads and freed on the export task's thread. With `MALLOC_ARENA_MAX=2`, which the container image sets, RSS stayed at 105–130 MiB with no change in latency. That measurement predates the spool.

Options not chosen:

- **Dropping a batch after a few tries.** That lost rows while ClickHouse was down.
- **A ClickHouse client crate.** `reqwest` is already a dependency, and `JSONEachRow` over HTTP needs nothing else.
- **`RowBinary` for exact bytes.** It would carry any bytes without base64, but the table's columns would have to match xolotl's exactly; `JSONEachRow` lets an operator's table leave columns out.
- **Another allocator.** mimalloc held the same memory with the export on and almost doubled it with the export off.

The client follows no redirects, so credentials go only to the configured `url`. An `https` url signed by a private CA takes `ca_cert`, like the OpenBao client.

A statement with no input, such as `CREATE TABLE`, is sent as the POST body, not as the `query` parameter. ClickHouse refuses a POST without a `Content-Length`, and reqwest sends none for an empty body.

## NATS JetStream

ClickHouse's NATS table engine reads the stream through a durable pull consumer and acknowledges a message only after the views it feeds have inserted it. Rows published while ClickHouse is down wait in the stream, and xolotl runs no loader. Other services will publish to NATS the same way, and other readers can consume the stream without touching xolotl.

Each row is one message on `xolotl.exchanges.<client_id>`, serialized as for the direct export (`JSONEachRow`), so the engine parses it with the same column types. A client id is a policy and key name, which hold no character that NATS reserves in a subject; `nats::subject` replaces any as a guard.

A row larger than a message may be is sent as parts. The largest message is the smaller of the server's `max_payload`, read from the server's `INFO` at each publish, and the stream's `max_msg_size`, less room for the headers. Each part is a row with every field, but only a slice of the large strings, `request`, `response`, `output` and `output_text` in that order, each slice cut on a character boundary and measured as escaped JSON; `part` numbers it from 1, and `parts` says how many there are. Joined in part order, the slices are the strings. The number of parts is the fewest the limit allows, and each part takes an even share of the strings, so the slices depend only on the row and `parts`: a retry after the limit changed either splits the row the same way or into a different number of parts, never into different slices under the same message ID. ClickHouse keeps the parts in a table of their own, and a view joins them back ([ClickHouse tables](../user/nats-export.md#clickhouse-tables)). A whole row has no `part` field, so the rows that fit load as before.

Parts and base64 bodies need `export.nats.schema = 2`, set once the tables of this version exist. A queue table made for an earlier version ignores `part`, `parts`, `request_encoding` and `response_encoding`: it would load each part as a whole row, and the `ReplacingMergeTree` would keep one part of the row and lose the rest without a word, and it would store a base64 body with nothing to tell it from text. Until the operator says the tables are ready, a row that needs parts or has a base64 body waits in the spool, and the rows behind it with it, logged as an error that says what to do. The default is the setting that can't lose data. Likewise, a row whose other fields alone are larger than a message waits, logged as an error, until the limits are raised.

The publisher sends one message at a time and waits for its `PubAck`, so a row counts as `published` only once the stream has stored every part. An exchange's file is deleted only once all its rows are published. A message's ID is the row `id`, or `<id>.<parts>.<part>` for a part, and the stream's duplicate window drops a retry of a publish whose ack was lost: the client buffers a publish while it is disconnected, and may deliver it after the publisher has given up waiting and sent it again. After a restart, the parts a row had published before are sent again; outside the duplicate window, the tables' `ReplacingMergeTree` keeps one of each. A row split two ways, because the limit changed between tries, leaves both splits in the part table, and the view joins a split only when all its parts are there, and takes one. The one gap: a whole row stored by one server whose ack was lost, then sent in parts to a server of the same cluster with a smaller `max_payload`, is in `exchanges_all` twice with one `id`. The user docs ask for one `max_payload` across a cluster.

A failed publish is retried without a limit, with a backoff from 0.5 s to 10 s, while the rows behind it wait in the spool. A message refused as too large, because the limits fell since the row was split, splits it again, smaller.

At startup, `nats::start` validates the server URLs, the CA file's presence and the vault credentials' format. These local errors stop startup. The worker connects in the background: failed initial connections log a warning and retry without a limit, with a backoff from 0.5 s to 10 s. The proxy and admin routers serve requests while rows wait in the spool. After connecting, the async-nats client reconnects without a limit.

The worker reads the stream and checks that one of its subjects covers `xolotl.exchanges.>` before taking any rows, even when nothing waits. A missing stream or wrong subjects logs an error and retries with the same backoff, and the rows wait in the spool, because the operator can repair the stream without restarting the gateway. Stream settings, including its message-size limit, are read again on each attempt until validation succeeds. Xolotl creates neither the stream nor the consumer nor the tables: their limits, retention and permissions belong to whoever runs NATS and ClickHouse.

`xolotl.export.connected`, with `sink = nats`, records 0 before connection and on disconnection, and 1 on connection. It describes transport connectivity, independently of stream validation. The direct ClickHouse sink constructs its HTTP client at startup and connects only when inserting a batch; an unreachable ClickHouse already leaves gateway startup unaffected.

Options not chosen:

- **A loader in xolotl that reads the stream and inserts into ClickHouse.** ClickHouse's engine does that with a few lines of DDL, and a loader in xolotl would serve only xolotl.
- **Vector as the loader.** Its NATS source has no end-to-end acknowledgement, so a crash loses messages it acknowledged but had not written.
- **Redpanda Connect as the loader.** Its `nats_jetstream` input acknowledges after the write. It is the fallback if the engine causes trouble.
- **Publishing several rows before waiting for their acks.** One row at a time keeps the order and the retry simple, and a local server acknowledges well within the measured peak request rate.
- **Creating the stream at startup.** The stream's retention, size and replicas are infrastructure decisions, and a stream created with defaults would keep prompts with no age limit.
- **Cutting a row to fit a message**, as before. It lost the rest of the bodies.
- **The JetStream object store for large bodies.** ClickHouse can't read it.

## Table

`create_table` issues `CREATE TABLE IF NOT EXISTS` before the first insert, and again before each later batch until it succeeds. It does not change a table that exists. It is a `ReplacingMergeTree` ordered by `(client_id, session_key, started_at, id)`, so a session's turns are stored together: queries by session read few granules, and the bodies of consecutive turns, which repeat the conversation so far, compress well; `id` last makes a row stored twice merge into one. Bodies use `ZSTD(3)`. Inserts set `input_format_skip_unknown_fields`, so an operator's own table may leave out columns, for example the bodies of a destination with `bodies = false`. A table made by an earlier version has no `request_encoding` or `response_encoding`; the [column check](#delivery-to-clickhouse) holds the rows until the operator adds them with the `ALTER TABLE` in the user documentation. A table made by an earlier version is a `MergeTree` without the window, so the check holds its rows until the operator sets the window; rows it stored twice before stay so, and `uniqExact(id)` counts them once. Its `request_truncated` and `response_truncated` columns, which no row sets any more, stay false for new rows. Xolotl does not alter a table, because the documented grants are `CREATE TABLE`, `INSERT` and reading `system.columns`, and an `ALTER` that failed before every batch would hold up the rows.

## Upgrading

An earlier version cut bodies at `max_body_bytes`, held rows in memory queues bounded by `queue_mb`, and dropped what didn't fit. Both settings are now ignored, with a warning at startup; `export.spool_dir` and `export.spool_mb` replace them. A deployment upgrades by:

1. Giving `export.spool_dir` persistent storage, or the database's, where it is by default.
2. For the direct export, adding `request_encoding` and `response_encoding` to its table and setting `non_replicated_deduplication_window` on it, unless it is replicated. Until then rows wait in the spool, and the error log gives the statements.
3. For the NATS export, adding the columns, the part table and the views ([Changing the table](../user/nats-export.md#changing-the-table)), then setting `export.nats.schema = 2`. Until then a row larger than a message or with a base64 body waits in the spool, with an error. Raising the server's `max_payload` keeps parts rare but doesn't remove the need.

Rows cut or dropped by an earlier version can't be recovered: they have `request_truncated` or `response_truncated` set.

## Privacy

The SQLite database keeps neither prompts nor client-sent identifiers ([Sessions and context](sessions.md#session-identity)). The export does keep prompts, and so it is off by default. With the export on, prompts and answers are also on xolotl's disk, in the spool, until every destination has them; the spool directory needs the same protection as the destinations. `bodies = false` keeps a destination's row to the fields the request log already has, but the spool still holds the bodies when another destination takes them. The session key in the table is the same digest as in SQLite, not the client's identifier.
