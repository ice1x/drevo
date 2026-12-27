# Admin Guide

Running drevo in production: deployment, configuration, observability, backups, authentication,
and the replication / streaming substrate. For calling the database see the
[SDK Reference](sdk-reference.md).

---

## 1. Binaries

drevo builds one binary (`Cargo.toml` `[[bin]]`):

| Binary | Source | Features | Role |
|--------|--------|----------|------|
| `drevo-server` | [`src/bin/server.rs`](https://github.com/ice1x/drevo/tree/main/src/bin/server.rs) | `http`, `redb-backend` | HTTP API + Web UI + Bolt listener. |

```bash
cargo build --release --bin drevo-server --features http,redb-backend
```

`drevo-server` reads its config from the environment, serves on `${DREVO_HOST}:${DREVO_PORT}`,
and shuts down gracefully on `SIGTERM` / `Ctrl-C` - flipping `/health` and `/ready` to `503`
and draining in-flight requests before exiting.

The HTTP port is bound before the store is opened. While the server starts, `GET /health`
answers `200` and every other request, `GET /ready` included, answers `503` with
`Retry-After: 1` and the step it is on; once the store and the other databases are open and
Bolt accepts connections, `/ready` answers `200` and the API is served:

```text
$ curl -s http://localhost:8080/ready
{"ready":false,"phase":"opening store"}
```

The steps are `opening store`, `configuring`, `opening databases`, `pruning context traces`
and `starting listeners`; each is logged as `startup phase=...`, and each database as it
opens (`opening database` / `database open ... ms=...`). The image's `HEALTHCHECK` probes
`/ready`, so `depends_on: {drevo: {condition: service_healthy}}` in Compose waits until drevo
can serve.

The MCP server for AI agents is a separate process maintained in its own
repository - [github.com/ice1x/drevo-mcp](https://github.com/ice1x/drevo-mcp) -
which connects to a running `drevo-server` over HTTP / Bolt (it never opens the
redb file, so it never contends for redb's single-process lock).

---

## 2. Configuration

`drevo-server` is configured entirely through environment variables:

| Variable | Default | Meaning |
|----------|---------|---------|
| `DREVO_HOST` | `0.0.0.0` | Bind address. Must be non-empty. |
| `DREVO_PORT` | `8080` | TCP port (1-65535; `0` is rejected). |
| `DREVO_DATA_DIR` | `/data` | Directory holding the single `drevo.redb` file. |
| `RUST_LOG` | `info` | `tracing` env-filter (e.g. `drevo=debug,info`). |
| `DREVO_SLOW_QUERY_MS` | `0` (off) | Log every statement that runs longer than this many milliseconds, in auto-commit mode or in an explicit transaction, at WARN. See [Slow-statement log](#slow-statement-log); it can also be changed at runtime. |
| `DREVO_QUERY_TIMEOUT_MS` | `0` (off) | Per-statement wall-clock limit in milliseconds, for HTTP `/cypher` and Bolt, applied to every database. A statement over it fails with `statement exceeded the N ms statement timeout` (Bolt: `Neo.ClientError.Transaction.TransactionTimedOut`) and releases its locks. A statement is all or nothing: an auto-commit statement that times out leaves none of its writes, and an explicit transaction is rolled back as usual. Non-integer values are rejected. |
| `DREVO_PREPARED_TX_WARN_SECS` | `60` | Log an ERROR (and so raise a Web UI notification) for each two-phase-commit transaction that has stayed prepared longer than this many seconds. While one is prepared, transactions that write the records it wrote are refused, as is every REST or bulk write. `0` turns the alert off. |
| `DREVO_PREPARED_TX_TIMEOUT_SECS` | unset (never) | Opt-in **heuristic rollback** of a two-phase-commit transaction that has stayed prepared this long. This unblocks writes but overrides the coordinator: its late commit is refused with a heuristic-rollback error, and an ERROR is logged. Leave it off unless writes being blocked is worse than cross-store inconsistency. |
| `DREVO_HTTP_FORMATS` | `json` | Body formats the HTTP API offers next to JSON: a comma list of `json`, `cbor`, `msgpack`. See [Binary HTTP bodies](#binary-http-bodies-cbor-messagepack-opt-in). A format the binary was built without is rejected at startup. |
| `DREVO_WAL_FORMAT` | `json` | Encoding of the write-ahead log: `json`, `cbor`, `msgpack`, `cbor-compact` (CBOR with the built-in field names as small integers), `cbor-zstd` or `cbor-compact-zstd` (the same, each record compressed with zstd). See [Write-ahead-log format](#write-ahead-log-format-opt-in). |
| `DREVO_STORAGE` | `memory` | Where databases keep the values of their records (properties, titles, bodies): `memory`, or `disk` to keep them in the write-ahead log and read them back through a cache. See [Record values on disk](#record-values-on-disk-opt-in). |
| `DREVO_VALUE_CACHE_MB` | sized to the data | The size in megabytes of the one cache every database on disk reads its values through: all of them with `DREVO_STORAGE=disk`, and those created with `OPTIONS {storage: 'disk'}`. Unset, the cache holds a quarter of the values of the databases open on disk, and never less than 64 MB. |
| `DREVO_RELATIONSHIPS` | `disk` | Where databases on disk keep their relationships: `disk`, in store files next to the log, or `memory`. Counts only for a database with its values on disk. See [Relationships on disk](#relationships-on-disk). |
| `DREVO_READ_ONLY` | `false` | Serve every database read-only. See [Read-only databases](#read-only-databases). |
| `DREVO_AUDIT_LOG` | `off` | Security audit log: `off`, `stdout`, or a file path. See [Audit log](#audit-log). Needs the `auth` feature. |
| `DREVO_AUDIT_QUERY_TEXT` | `false` | Add a refused statement's text to its audit event. |
| `DREVO_OIDC_ISSUER` | unset (off) | Accept bearer tokens from this OpenID Connect provider: its exact `iss`. See [Identity provider (OIDC)](#identity-provider-oidc). Needs the `oidc` feature. |
| `DREVO_OIDC_AUDIENCE` | required with an issuer | A value the token's `aud` must hold, usually the client id. |
| `DREVO_OIDC_USERNAME_CLAIM` | `sub` | The claim naming the user, such as `preferred_username` or `email`. |
| `DREVO_OIDC_ROLES_CLAIM` | `groups` | The claim listing the user's groups. |
| `DREVO_OIDC_ROLE_MAP` | unset | Groups to roles: `admins=admin,devs=editor`. A group not listed gives no role. |
| `DREVO_RERANK_MODEL_DIR` | unset (off) | A cross-encoder that reranks hybrid-search candidates when a search asks for `rerank: true`: a directory holding its `config.json`, `tokenizer.json` and `model.safetensors` (an XLM-RoBERTa sequence classifier, such as `cross-encoder/mmarco-mMiniLMv2-L12-H384-v1`). Loaded once at startup, on CPU; a directory that does not load stops the server. The server never downloads a model: put the files there, for a container on a mounted volume. Needs the `rerank-local` feature (in the published image). See [Rerank](cypher-reference.md#rerank-900). |
| `DREVO_EMBEDDINGS_LOCAL_DIR` | unset (off) | A sentence-embedding model run on CPU inside the server, in place of an embeddings upstream: a directory holding its `config.json`, `tokenizer.json`, `model.safetensors` and, when it has one, `1_Pooling/config.json` (a BERT model such as `intfloat/multilingual-e5-small` or `cointegrated/rubert-tiny2`). Loaded once at startup; a directory that does not load stops the server. The server never downloads a model: put the files there, for a container on a mounted volume. Needs the `embeddings-local` feature (in the published image). See [Local embedder](cypher-reference.md#local-embedder-901). |
| `DREVO_EMBEDDINGS_LOCAL_PREFIX` | unset | Text put before every input of the local model, kept as given: `query: ` (with the space) for e5 models. |
| `DREVO_NER_MODEL_DIR` | unset (off) | A GLiNER span model that finds entity mentions for `engine: 'local'` of `drevo.extract.*`, on CPU, with no chat endpoint: a directory holding `gliner_config.json`, `model.safetensors`, `tokenizer.json` and `encoder_config.json` (see [Local entity model](#local-entity-model-ner-local-opt-in)). Loaded once at startup; a directory that does not load stops the server. The server never downloads a model: put the files there, for a container on a mounted volume. Needs the `ner-local` feature (in the published image). |
| `DREVO_EMBEDDINGS_BACKEND` | unset | `upstream` or `local`: which embedder serves when both an upstream and `DREVO_EMBEDDINGS_LOCAL_DIR` are configured. With both and no choice the server does not start. |
| `DREVO_BOLT_PORT` | unset (off) | Serve Bolt on this port, same host as HTTP (Neo4j drivers, `cypher-shell`). |
| `DREVO_TX_ISOLATION` | `snapshot` | When an explicit transaction may commit after others committed since it began. `snapshot`: unless one of those wrote a node or relationship it also wrote, or deleted an endpoint of a relationship it wrote. `serializable`: only if nothing at all was committed. A transaction can ask for its own with `drevo.isolation` in its metadata. See [Concurrency](cypher-reference.md#concurrency). |
| `DREVO_MAX_TX_WRITES` | `1000000` | How many writes (node or relationship creates, updates and deletes) one explicit transaction may buffer before it commits. A transaction keeps them all in memory, so this bounds what one runaway `BEGIN` can hold. The statement that goes over fails with `Neo.ClientError.General.TransactionOutOfMemoryError` (HTTP 507), which drivers do not retry, and the transaction is rolled back. `SHOW TRANSACTIONS` shows each open transaction's `bufferedWrites`. Auto-commit statements are not limited. `0` means no limit. |
| `DREVO_EXPAND_MAX_HOPS` | `6` | The most `hops` one `drevo.graph.expand` call may ask for. A call asking for more fails with an error naming this limit. At least `1`. |
| `DREVO_EXPAND_MAX_NODES` | `5000` | The largest `maxNodes` one `drevo.graph.expand` call may ask for, which bounds the rows and the memory one call can use. A call asking for more fails with an error naming this limit; when it is below `200`, calls that name no `maxNodes` get it instead. At least `1`. |
| `DREVO_INGEST_WORKERS` | `2` | [Ingest-job](#ingest-jobs) items extracted at once, across every database. A job's `concurrency` is capped by it. At least `1`. |
| `DREVO_INGEST_MAX_ATTEMPTS` | `5` | Attempts an ingest item gets when its job names no `maxAttempts`; after the last failed one the item is `dead`. 1-100. |
| `DREVO_COMMUNITY_MAX_LLM_SYNC` | `20` | The most communities one synchronous `drevo.community.summarize` with `mode: 'llm'` may ask the chat model to summarise (one call each, made during the call but before its write, so it never holds the writers' turn). A synchronous `auto` or `llm` call on a server with a chat upstream configured therefore makes up to this many model calls before it returns. A call over it fails with an error pointing at `async: true`, which runs it as an [ingest job](#ingest-jobs) with no limit; `mode: 'auto'` writes extractive summaries instead. At least `1`. |
| `DREVO_INGEST_RETRY_BASE_MS` | `2000` | A failed ingest item waits `base × 2^attempts` milliseconds (at most 5 minutes, less a random part of up to half) before it is tried again. At least `1`. |
| `DREVO_RAG_TRACE_RETENTION_DAYS` | `0` (keep forever) | Delete [context traces](cypher-reference.md#context-traces) (`:ContextTrace`, recorded by `drevo.rag.context` with a `session`) older than this many days, in every database, at startup and every 24 hours after - the same as an administrator running `drevo.rag.pruneTraces`. A whole number; `0` keeps them. |
| `DREVO_TX_CONFLICT_HISTORY` | `10000` | The most commits a database remembers to decide whether an explicit transaction overlapped with them. It remembers only the commits made since the oldest open transaction began, and none when no transaction is open. A transaction that saw more than this many commits since it began gets the retryable conflict (counted as `history`). Raise it if `drevo_tx_conflicts_total{reason="history"}` grows; each remembered commit costs about 8 bytes per record it wrote. |
| `DREVO_MAX_CONNECTIONS` | `512` | Bolt connections served at once. One more is refused when the driver says `HELLO`, with `Neo.TransientError.Request.NoThreadsAvailable`, which drivers retry. `0` means no limit. See [Connection limits](#connection-limits). |
| `DREVO_HTTP_MAX_IN_FLIGHT` | `256` | HTTP requests served at once. One more gets `503` with `Retry-After: 1`; `/health`, `/ready` and `/metrics` are always served. `0` means no limit. |
| `DREVO_IDLE_SESSION_TIMEOUT_MS` | `0` (off) | Close a Bolt connection that holds an open transaction and sends nothing for this many milliseconds, and roll the transaction back. Connections without a transaction may stay idle. See [Client timeouts](#client-timeouts). |
| `DREVO_TLS_CERT` | unset (off) | PEM certificate chain, leaf first. Together with `DREVO_TLS_KEY` it turns on TLS: HTTP is served as HTTPS and Bolt as `bolt+s://`. See [TLS](#tls). Setting only one of the pair, or a build without the `bolt-tls` feature, is rejected at startup. |
| `DREVO_TLS_KEY` | unset (off) | PEM private key for `DREVO_TLS_CERT` (PKCS#8, PKCS#1 RSA or SEC1 EC). |
| `DREVO_GRPC_PORT` | unset (off) | Serve the gRPC API on this port, same host as HTTP. See [gRPC API](#grpc-api-opt-in). Rejected at startup by a build without the `grpc` feature. |
| `DREVO_FLIGHT_PORT` | unset (off) | Serve the Arrow Flight endpoint on this port, same host as HTTP. See [Arrow Flight](#arrow-flight-opt-in). Rejected at startup by a build without the `arrow-flight` feature. |
| `DREVO_AUTO_COMPACT` | `off` | Opt-in auto-compaction on open (`1`/`true`/`yes`/`on`). See §6. |
| `DREVO_AUTO_COMPACT_RATIO` | `2.0` | Minimum bloat ratio to trigger auto-compaction. |
| `DREVO_AUTO_COMPACT_MIN_BYTES` | `10485760` | Minimum file size (10 MiB) before auto-compaction is considered. |

Invalid configuration exits with code `2`; a runtime failure exits with `1`.

### Connection limits

A server serves at most `DREVO_MAX_CONNECTIONS` Bolt connections (default 512) and
`DREVO_HTTP_MAX_IN_FLIGHT` HTTP requests (default 256) at once, so a connection leak, an
oversized pool or a retry storm cannot exhaust its memory or file descriptors.

- **Bolt:** a connection over the limit completes the handshake, gets
  `Neo.TransientError.Request.NoThreadsAvailable` in reply to `HELLO`, and is closed. The message
  names the limit. Drivers treat the code as transient: a managed transaction (`execute_read`,
  `execute_write`) retries until a connection frees up, and a plain `session.run` raises a
  `TransientError` the application can retry.
- **HTTP:** a request over the limit gets `503 Service Unavailable` with `Retry-After: 1`.
  `/health`, `/ready` and `/metrics` are never refused, so monitoring keeps working.
- When Bolt is full, the operator can still look at it over HTTP:

  ```sh
  curl -s localhost:8080/cypher -H 'Content-Type: application/json' \
    -d '{"query": "SHOW CONNECTIONS YIELD connectionId, userAgent, connectTime"}'
  ```

Each driver keeps a pool of connections per process (100 by default for the Neo4j drivers), so
size the limit as the sum of the pools that connect, plus room for tools. A refusal is logged at
WARN once a minute at most; `drevo_connections_rejected_total{protocol}` counts every one and
`drevo_connections_active{protocol}` shows what is open.

### Client timeouts

How overlapping transactions behave - snapshots, the retryable conflict error, why there are
no deadlocks - is in the Cypher reference under [Concurrency](cypher-reference.md#concurrency).

A client can give its own statement or transaction a time limit, in milliseconds:

- **Bolt:** the `tx_timeout` that Neo4j drivers send on `BEGIN` and on an auto-commit `RUN`.
  In Python that is `session.run(Query(q, timeout=1))` or `@unit_of_work(timeout=1)`. For an
  explicit transaction the limit covers the whole transaction from `BEGIN`.
- **HTTP:** `timeout_ms` in the `POST /cypher` body:

  ```sh
  curl -s localhost:8080/cypher -H 'Content-Type: application/json' \
    -d '{"query": "MATCH (t:Ticket) RETURN count(t)", "timeout_ms": 2000}'
  ```

Past the limit the statement stops and an explicit transaction is rolled back. Over Bolt the error is
`Neo.ClientError.Transaction.TransactionTimedOutClientConfiguration`, which drivers do not retry.
A transaction that runs past its limit while the client sends nothing is rolled back at once. The
connection stays open, and the next `RUN` or `COMMIT` reports the timeout. `0` means no limit.

`DREVO_QUERY_TIMEOUT_MS` caps a client's limit: a client cannot ask for more time than the server
gives a statement. When the server's limit is the shorter one, the error is the server's
`Neo.ClientError.Transaction.TransactionTimedOut`.

`DREVO_IDLE_SESSION_TIMEOUT_MS` deals with clients that open a transaction and go silent, such as a
crashed script or a paused debugger. Their connection is closed and the transaction rolled back,
so it stops holding its snapshot of the graph and any locks. The driver sees a closed connection and
opens a new one. The silence is counted from the server's last reply, so a statement that runs
longer than the limit is not idle time.

### Binary HTTP bodies (CBOR, MessagePack, opt-in)

JSON is the HTTP API's format and is always available. Two binary formats can
be offered next to it:

| Format | Media type | Cargo feature |
|--------|------------|---------------|
| CBOR | `application/cbor` | `format-cbor` |
| MessagePack | `application/msgpack` (also `application/x-msgpack`, `application/vnd.msgpack`) | `format-msgpack` |

Both are compiled into the Docker image. They are served only once listed in
`DREVO_HTTP_FORMATS`, e.g. `DREVO_HTTP_FORMATS=json,cbor,msgpack`.

A client then chooses per request:

- **Request body:** send `Content-Type: application/cbor` (or msgpack). A
  format that is not enabled is answered `415`, a malformed body `400`.
- **Response body:** send `Accept: application/cbor` (or msgpack); `q`
  weights are honoured. Without `Accept`, or with `*/*`, the answer is JSON. An
  `Accept` that names only formats the server does not offer is answered `406`.

Every JSON endpoint takes part, error bodies included. The Web UI, GraphML and
other non-JSON responses are never transcoded. Bolt is a separate, already
binary protocol and is not affected.

The gain is largest on embeddings. A float that fits in 32 bits, which is what
an embedding model returns, takes 5 bytes in CBOR against about 20 characters
in JSON, so a `/cypher` answer carrying vectors shrinks roughly fourfold.
MessagePack writes every float in 9 bytes.

```bash
curl -s localhost:8080/cypher -H 'Accept: application/cbor' \
  -H 'Content-Type: application/json' -d '{"query":"MATCH (n) RETURN n LIMIT 10"}' \
  -o result.cbor
```

### Write-ahead-log format (opt-in)

The write-ahead log (`native.wal`) is JSON Lines by default. With
`DREVO_WAL_FORMAT=cbor` or `msgpack` it is written as framed binary records
instead. `cbor-compact` is CBOR in which the built-in field names of a
record (`UpsertNode`, `id`, `kind`, `created_at`, …) are small integers
while property names stay text; `cbor-zstd` and `cbor-compact-zstd` also
compress each record with zstd (level 3). All of them are compiled into the
Docker image (Cargo features `format-cbor` / `format-msgpack` / `wal-zstd`).

- **Switching:** set the variable and restart. A log in another format than
  the configured one is compacted at start, and compaction rewrites it in
  the configured format, so the switch happens at that restart. It works in both directions, and a log in any
  compiled-in format opens whatever the setting is.
- **Size:** which format is smallest depends on what the records hold. A
  float that fits in 32 bits takes 5 bytes in CBOR against about 20
  characters in JSON, so a log dominated by vectors shrinks several-fold
  (MessagePack writes every float in 9 bytes), and zstd takes a further third
  off such records. A log of small records is mostly field names, which
  `cbor-compact` removes, while a record that small does not compress and
  still pays the zstd frame header. Two real logs, compacted (reopen is the
  best of three on the same machine):

  | Format | Knowledge graph: 4,185 nodes, 2,152 with a 1,536-float embedding | Road network: 240,451 junctions and 278,377 roads, 518,828 records |
  |---|---:|---:|
  | `json` | 73.8 MB, 199 ms | 127.3 MB, 1.25 s |
  | `cbor` | 19.5 MB, 208 ms | 91.7 MB, 1.33 s |
  | `msgpack` | 39.2 MB, 185 ms | 93.7 MB, 1.10 s |
  | `cbor-zstd` | 12.8 MB, 217 ms | 93.4 MB, 1.56 s |
  | `cbor-compact` | 18.6 MB, 281 ms | **59.2 MB**, 2.35 s |
  | `cbor-compact-zstd` | **12.1 MB**, 289 ms | 63.9 MB, 2.40 s |

  So: `cbor-zstd` for logs of large records such as embeddings and long
  texts; `cbor-compact` where disk matters more than restart time on a log
  of many small records (it reads through an extra tree, so it reopens
  slower than `cbor`); plain `cbor` otherwise, and when a log must stay
  readable by a build without the `wal-zstd` feature. Compressing costs
  about 10 µs a record. A compressed JSON record would still be larger than
  plain CBOR, which is why compression comes with CBOR only.
- **Durability:** unchanged. A binary log starts with an 8-byte header, and
  each record carries its length and a CRC-32. A torn last record (a crash
  mid-write) is dropped on open; a damaged record with valid records after it
  refuses to open, exactly as with JSON Lines.
- **Readability:** a binary or compressed log can no longer be inspected
  with `tail` or `jq`. To look inside, set `DREVO_WAL_FORMAT=json` and restart, or use
  `GET /export/json`.

### gRPC API (opt-in)

Next to HTTP and Bolt, drevo can serve Cypher over gRPC (HTTP/2 +
protobuf). It is compiled into the Docker image (Cargo feature `grpc`) and
served only when `DREVO_GRPC_PORT` is set, e.g. `DREVO_GRPC_PORT=50051`.

The schema is [`proto/drevo.proto`](https://github.com/ice1x/drevo/blob/main/proto/drevo.proto)
(package `drevo.v1`); generate a client for any language from it.

- **`Execute(ExecuteRequest)`** runs one statement (`query`, `params`, and
  optionally `database`) and streams back a `Header` with the column names,
  the rows in batches of 256, and a `Summary` with the write counters.
- **Values** keep their Cypher type, including nodes, relationships and
  paths. A list of floats (an embedding) is sent as a packed `FloatList`.
- **Errors** end the call with a status: `INVALID_ARGUMENT` for a query that
  does not parse or fails, `NOT_FOUND` for an unknown database, `UNAVAILABLE`
  while writes are paused by a prepared two-phase commit, `UNIMPLEMENTED` for
  database administration (use HTTP or Bolt).
- **`Health`** returns `ok` and the server version.

When the server requires a login (see [Logging in](#logging-in)), `Execute`
needs an `authorization` metadata entry written as the HTTP header:
`Basic <base64 of user:password>` or `Bearer <session token>` (from
`POST /auth/login`). Without a valid one the call ends with
`UNAUTHENTICATED`; too many failed logins in a row with
`RESOURCE_EXHAUSTED`; a user who must change the password first with
`PERMISSION_DENIED` (change it over HTTP or Bolt). `Health` needs no login.

With [TLS](#tls) configured, use `-cacert cert.pem` instead of `-plaintext`.

```bash
grpcurl -plaintext -import-path proto -proto drevo.proto \
  -H "authorization: Basic $(printf 'ann:ann-password' | base64)" \
  -d '{"query":"MATCH (n) RETURN n.title LIMIT 3"}' \
  localhost:50051 drevo.v1.Drevo/Execute
```

### Arrow Flight (opt-in)

For analytics, drevo can return Cypher results as Arrow record batches over
Arrow Flight, straight into pandas, polars, DuckDB or anything else that speaks
Flight. It is compiled into the Docker image (Cargo feature `arrow-flight`)
and served only when `DREVO_FLIGHT_PORT` is set, e.g.
`DREVO_FLIGHT_PORT=8815`.

Call `DoGet` with the statement as the ticket: either the Cypher text, or a
JSON object `{"query": …, "params": {…}, "database": …}`. The result comes
back in record batches of up to 8192 rows. Column types follow the values:

| Values in the column | Arrow type |
|---|---|
| integers | `Int64` |
| floats, or integers and floats | `Float64` |
| booleans | `Boolean` |
| strings | `Utf8` |
| lists of numbers (embeddings) | `List<Float64>` |
| nodes, relationships, maps, mixed types | `Utf8` holding JSON |

Only `DoGet` and `Handshake` are served; other Flight calls answer
`UNIMPLEMENTED`.

When the server requires a login, `DoGet` takes the same `authorization`
header as the gRPC API. `Handshake` with a `Basic` header answers with a
session token, as the payload and as an `authorization: Bearer <token>`
header, so a client logs in once with the password and then sends only the
token:

With [TLS](#tls) configured, connect to `grpc+tls://` and pass `tls_root_certs`.

```python
import pyarrow.flight as flight
client = flight.connect("grpc://localhost:8815")
token = client.authenticate_basic_token("ann", "ann-password")
options = flight.FlightCallOptions(headers=[token])
table = client.do_get(
    flight.Ticket(b"MATCH (t:Task) RETURN t.title, t.estimate"), options
).read_all()
df = table.to_pandas()
```

### Embeddings proxy (`/v1/embeddings`, opt-in)

drevo can host an **OpenAI-compatible** `POST /v1/embeddings` endpoint so one
instance serves graph, vector search, **and** embedding generation. It is
off by default: the endpoint is always present but answers `503`
(`embeddings backend not configured`) until a backend is compiled **and**
configured. The proxy backend forwards each request to a configured upstream
(OpenAI / Ollama / vLLM / any OpenAI-compatible server).

1. **Build** with the feature (pulls a `reqwest` HTTP client on the pure-Rust
   `rustls`+`ring` stack - no OpenSSL, no C toolchain):

   ```
   cargo build --release --features embeddings-proxy
   ```

2. **Configure** the upstream. These are read only under `embeddings-proxy`:

   | Variable | Default | Meaning |
   |----------|---------|---------|
   | `DREVO_EMBEDDINGS_UPSTREAM` | (unset) | Full upstream URL, e.g. `https://api.openai.com/v1/embeddings` or `http://localhost:11434/v1/embeddings`. Unset ⇒ endpoint stays `503`. Must be `http`/`https`. |
   | `DREVO_EMBEDDINGS_API_KEY` | (unset) | Bearer token forwarded as `Authorization: Bearer …`. |
   | `DREVO_EMBEDDINGS_MODEL` | (unset) | Default model when a request omits `model`. |

   A set-but-invalid `DREVO_EMBEDDINGS_UPSTREAM` (empty or non-http scheme)
   fails startup fast rather than degrading silently.

   **Runtime configuration (env *or* Web UI).** The same three settings can be
   set at runtime - no restart, no env edit - through the Web UI **Settings**
   panel (the ⚙ button) or the `/config/embeddings` endpoint:

   ```
   GET  /config/embeddings   -> { "configured": true, "upstream": "…",
                                  "model": "…", "api_key_set": true }
   POST /config/embeddings   { "upstream": "https://…/v1/embeddings",
                               "api_key": "sk-…", "model": "…" }
   ```

   The `GET` status is **secret-free** - it reports only whether a key is set,
   never the key. On `POST`, a **blank/omitted `api_key` keeps** the stored
   secret (so the model can change without re-entering the token); a bad
   `upstream` is a `400`. The value is persisted to
   `<DREVO_DATA_DIR>/embeddings_config.json` (mode `0600`) and **wins over the
   env vars** on the next boot, so a UI-set key survives restarts. A change
   applies live to both `/v1/embeddings` and the semantic-query embedder.

> **Security (OWASP A10 / SSRF).** The upstream is taken **only** from these
> variables - **never** from the request body. The request type carries no URL
> field, so a caller cannot redirect drevo's outbound call at an internal
> address (e.g. a cloud metadata endpoint). A host allowlist and a request
> timeout knob are tracked as Phase 20 / follow-up hardening.

Request / response shape:

```
POST /v1/embeddings
{ "model": "text-embedding-3-small", "input": ["text a", "text b"] }
-> { "object": "list",
     "data": [ { "object": "embedding", "index": 0, "embedding": [ … ] }, … ],
     "model": "text-embedding-3-small", "usage": { … } }
```

`input` accepts a single string or an array; an empty `input` is a `400`; an
upstream failure surfaces as `502`.

The proxy is a **transparent passthrough**: `model` + `input` are validated,
but any other request field (OpenAI `dimensions` / `encoding_format` / `user`,
Voyage / Anthropic-recommended `input_type` / `output_dimension`, …) is
forwarded verbatim, and the upstream response - including base64 embeddings
(`encoding_format: "base64"`) - is returned unchanged. So any OpenAI-compatible
provider works without drevo needing to know its parameter set. (The outbound
destination is still config-only - a forwarded field never changes it.)

### Local embedder (`embeddings-local`, opt-in)

Instead of an upstream, the server can embed text itself with a small model
on CPU: no network, no API key. Put a model directory on a volume and point
`DREVO_EMBEDDINGS_LOCAL_DIR` at it; for an e5 model also set
`DREVO_EMBEDDINGS_LOCAL_PREFIX='query: '`.

```
docker run -v /srv/models/multilingual-e5-small:/models/e5:ro \
  -e DREVO_EMBEDDINGS_LOCAL_DIR=/models/e5 \
  -e DREVO_EMBEDDINGS_LOCAL_PREFIX='query: ' \
  ice1x/drevo
```

The startup log names the model, its dimension and the load time;
`CALL drevo.semantic.info()` then reports `backend = 'local'`, and
`POST /v1/embeddings` answers from the model. Vectors made by another model
(another dimension) are not replaced: register the target on a new embedding
property and run `drevo.semantic.reindex`. With an upstream configured as well
(env or Web UI), set `DREVO_EMBEDDINGS_BACKEND` to `upstream` or `local`.

### Text-to-Cypher (`drevo.cypher.fromText`, opt-in)

`CALL drevo.cypher.fromText($question) YIELD cypher` turns a plain-language
question into a Cypher query with an LLM. drevo sends the question and the
graph's schema (labels, relationship types, property keys) to an
OpenAI-compatible `chat/completions` endpoint and returns the generated query
**without running it**. The Web UI's **Ask** button uses it. It needs the
`embeddings-proxy` build feature, which the Docker image includes.

| Variable | Default | Meaning |
|----------|---------|---------|
| `DREVO_TEXT2CYPHER_UPSTREAM` | (unset) | Full `chat/completions` URL. Unset ⇒ the procedure reports "not configured". Must be `http`/`https`. |
| `DREVO_TEXT2CYPHER_MODEL` | `gpt-4o-mini` | Chat model to request. |
| `DREVO_TEXT2CYPHER_API_KEY` | (unset) | Bearer token, if the upstream needs one. |

A local Ollama needs no key. From the drevo container it is reached through the
Docker host:

```
DREVO_TEXT2CYPHER_UPSTREAM=http://host.docker.internal:11434/v1/chat/completions
DREVO_TEXT2CYPHER_MODEL=qwen2.5-coder:14b
```

**Runtime configuration (Web UI or endpoint).** The same three settings can be
changed while the server runs, from the Web UI **Settings** panel (the ⚙
button, section *Text-to-Cypher (Ask)*) or the `/config/text2cypher`
endpoint, exactly like the embeddings provider:

```
GET  /config/text2cypher  -> { "configured": true, "upstream": "…",
                               "model": "…", "api_key_set": false }
POST /config/text2cypher  { "upstream": "http://host.docker.internal:11434/v1/chat/completions",
                            "model": "qwen2.5:14b-instruct" }
```

A blank or omitted `api_key` keeps the stored one; a blank `model` takes the
default; a bad `upstream` is a `400`. The value is kept in
`<DREVO_DATA_DIR>/text2cypher_config.json` (owner-only, sealed when the store
is encrypted, part of a server backup) and wins over the `DREVO_TEXT2CYPHER_*`
variables at the next start. `drevo.cypher.fromText` uses the new provider from
the next call; the status never contains the key.

`GET /` reports `"text2cypher": {"model": "…"}` once an upstream is configured
(`null` otherwise); the upstream URL is not exposed. `scripts/drevo-restart.sh`
forwards the three variables from `~/.drevo.env` into the container. The prompt carries the
whole schema, so on a large graph a model running on CPU can take minutes;
on Apple Silicon run the native arm64 Ollama so the model uses the GPU.

### Extraction (`drevo.extract.*`, opt-in)

`drevo.extract.entities`, `drevo.extract.facts` and `drevo.extract.ingest` read
entities and facts out of a text with an LLM (see the
[Cypher Reference](cypher-reference.md#extraction)). They call an
OpenAI-compatible `chat/completions` endpoint - by default the one
text-to-Cypher uses, so a single local Ollama serves both. Like
text-to-Cypher they need the `embeddings-proxy` build feature, which the
Docker image includes; without an endpoint they fail with an error naming
`drevo.extract.status()`.

| Variable | Default | Meaning |
|----------|---------|---------|
| `DREVO_EXTRACT_UPSTREAM` | `DREVO_TEXT2CYPHER_UPSTREAM` | Full `chat/completions` URL (`http`/`https`). Neither set ⇒ extraction is not configured. |
| `DREVO_EXTRACT_MODEL` | `DREVO_TEXT2CYPHER_MODEL`, else `gpt-4o-mini` | Chat model to request; a call's `model` key overrides it. |
| `DREVO_EXTRACT_API_KEY` | `DREVO_TEXT2CYPHER_API_KEY` while the upstream is the text-to-Cypher one | Bearer token. The text-to-Cypher key is never sent to a different upstream. |
| `DREVO_EXTRACT_TIMEOUT_MS` | `60000` | How long one model call (one passage) may take. The statement timeout still applies to the whole statement. |

```
DREVO_EXTRACT_UPSTREAM=http://host.docker.internal:11434/v1/chat/completions
DREVO_EXTRACT_MODEL=qwen2.5:14b-instruct
```

`scripts/drevo-restart.sh` forwards the four `DREVO_EXTRACT_*` variables, the
`DREVO_INGEST_*` variables and `DREVO_COMMUNITY_MAX_LLM_SYNC` from
`~/.drevo.env` into the container, so they survive a restart and a recreate
by the watchdog.

**Runtime configuration.** `GET`/`POST /config/extract` work like
`/config/text2cypher` (admin only):

```
GET  /config/extract  -> { "configured": true, "upstream": "…", "model": "…",
                           "api_key_set": false, "timeout_ms": 60000 }
POST /config/extract  { "upstream": "http://host.docker.internal:11434/v1/chat/completions",
                        "model": "qwen2.5:14b-instruct", "timeout_ms": 120000 }
```

A blank or omitted `api_key` keeps the stored one, a blank `model` takes the
default, an omitted `timeout_ms` takes 60000, and a bad `upstream` or a
`timeout_ms` of 0 is a `400`. The value is kept in
`<DREVO_DATA_DIR>/extract_config.json` (owner-only, sealed when the store is
encrypted, part of a server backup) and wins over the `DREVO_EXTRACT_*`
variables at the next start; the procedures use it from the next call.
`CALL drevo.extract.status()` shows the endpoint in use, the last call's
error and how many items it dropped.

**Extracting documents as they are written.** An `afterAsync` trigger runs
`drevo.extract.ingest` on every new `:Document` after its commit, so the
write does not wait for the model:

```text
CALL apoc.trigger.install('drevo', 'extract_documents',
  'UNWIND $createdNodes AS d WITH d WHERE d:Document
   CALL drevo.extract.ingest(d.body, {source: {id: d.id, title: d.title, kind: "document"}}) YIELD facts
   RETURN count(*)',
  {phase: 'afterAsync'})
```

The first argument is the database the trigger belongs to - `drevo`, the
default one, here.

`CREATE (:Document {id: 'doc-1', title: 'Chapter One', body: $text})` then
returns at once; a little later the document's `:Source`, its `:Chunk`s, the
entities and the cited facts are in the graph. A failed extraction is logged
as a trigger failure and shows in `drevo.extract.status()`; the document stays.
The trigger runs on one worker thread, one document at a time, so it suits
short texts.

### Local entity model (`ner-local`, opt-in)

`engine: 'local'` of `drevo.extract.entities` and `drevo.extract.ingest`
finds entity mentions with a GLiNER model on the server's CPU instead of the
chat model (see the
[Cypher Reference](cypher-reference.md#local-entity-model-engine-local)):
no endpoint, no network, exact character spans. Facts still need the chat
endpoint. The model is GLiNER multi v2.1 (Apache-2.0, multilingual, an
mDeBERTa-v3 encoder). Its directory holds four files, from three Hugging
Face repositories:

| File | Taken from |
|------|------------|
| `gliner_config.json` | `urchade/gliner_multi-v2.1`, as is |
| `model.safetensors` | `urchade/gliner_multi-v2.1`, as is (1.16 GB) |
| `tokenizer.json` | `onnx-community/gliner_multi-v2.1` (the mDeBERTa tokenizer with GLiNER's `<<ENT>>` and `<<SEP>>` tokens) |
| `encoder_config.json` | `config.json` of `microsoft/mdeberta-v3-base`, renamed |

```
docker run -v /srv/models/gliner_multi-v2.1:/models/gliner:ro \
  -e DREVO_NER_MODEL_DIR=/models/gliner \
  ice1x/drevo
```

The weights are read into memory at startup (about their file size). The
startup log names the model and the load time; `CALL drevo.extract.status()`
then lists `'local'` in `engines` and the directory's name in `nerModel`. A
passage is read by one call at a time; ingest jobs with `engine: 'local'`
wait for the model like other jobs wait for an endpoint, and start when it is
installed. `scripts/drevo-restart.sh` does not forward `DREVO_NER_MODEL_DIR`:
it names a path inside the container, so it needs a mount as well.

### Ingest jobs

For a long text - a book is hundreds of passages and a model call each - use
an ingest job (`drevo.ingest.submit`, see the
[Cypher Reference](cypher-reference.md#ingest-jobs)) instead of one
`drevo.extract.ingest` call. The job is stored in the graph as an
`:IngestJob` with one `:IngestItem` per passage, so it survives a restart and
can be read with Cypher; each database runs its jobs on a scheduler thread of
its own, one transaction per passage.

Community summaries run as jobs too: `drevo.community.summarize({async:
true, …})` stores a job with `pipeline: 'community'` and one item, which the
scheduler runs as the whole summarize call, with the retries, `status`,
`errors`, `cancel` and `retryFailed` below. As for a synchronous call, the
graph is planned read-only, the model is asked with no transaction, lock,
scheduler gate or statement timeout held - each request is bounded only by
`DREVO_EXTRACT_TIMEOUT_MS`, the model phase as a whole is not - and then one
transaction writes the communities and marks the item done. Stopping a
database does not wait for a model call in flight; its answer is dropped and
the item runs again after the next start.

| Variable | Default | Meaning |
|----------|---------|---------|
| `DREVO_INGEST_WORKERS` | `2` | Items with the model at once, across every database. A job's `concurrency` is capped by it when the job runs (a larger `concurrency` is accepted at submit and counts as this). Raise it as far as the model's rate limit allows. |
| `DREVO_INGEST_MAX_ATTEMPTS` | `5` | Attempts per item when the job names no `maxAttempts` (1-100). |
| `DREVO_INGEST_RETRY_BASE_MS` | `2000` | The wait before attempt `n + 1` is `base × 2^n`, at most 5 minutes, less a random part of up to half, so items that failed together do not retry together. |

**What `dead` means.** An item is `dead` when it will not be tried again: it
used `maxAttempts` on failures that may pass (a rate limit `429`, a timeout,
a `5xx`, a lost connection), or it failed in a way another attempt cannot fix
(another `4xx` - a wrong model name or key -, an answer that is not the
extraction JSON even when asked twice, or `drevo.extract.ingest` refusing the
passage, e.g. an unknown source id). A job whose remaining items are all dead
is `failed`, and an ERROR (target `drevo::ingest`, with the job id, the number
of dead items and the last error) goes to the log and the Web UI's problem
feed.

**Runbook.**

1. Find failed jobs and why:

   ```cypher
   CALL drevo.ingest.list('failed', 20) YIELD job
   RETURN job.id, job.failed, job.total, job.updated_at
   ```

   ```text
   CALL drevo.ingest.errors($jobId, 10) YIELD seq, attempts, last_error
   ```

2. Fix the cause - the endpoint (`POST /config/extract`), the model, the key,
   or the rate limit (`DREVO_INGEST_WORKERS`, a job's `concurrency`).
3. Run the dead items again with fresh attempts:

   ```text
   CALL drevo.ingest.retryFailed($jobId) YIELD requeued
   ```

4. When a job is done (or given up with `drevo.ingest.cancel`), drop its
   stored passages - the item nodes hold the text, so a 1 MB book keeps 1 MB
   in the graph until then; the job node and its counters stay:

   ```text
   CALL drevo.ingest.purge($jobId) YIELD deleted
   ```

`drevo.ingest.pause` / `resume` hold a job back without losing its place;
an item already with the model finishes either way. When the server stops,
the items with the model are lost and run again after the next start; a
running job carries on, a paused one stays paused. When a database is
dropped or closed while items are with the model, those calls keep their
`DREVO_INGEST_WORKERS` slots until the model answers or
`DREVO_EXTRACT_TIMEOUT_MS` passes (60 s by default); the answers are thrown
away and the items run again when the store is next opened.

**Jobs wait for an extraction endpoint.** Without one, submitted jobs stay
`queued` and the scheduler sleeps - it does not poll. Configuring the
endpoint (`POST /config/extract`, or `DREVO_EXTRACT_*` at start) wakes every
database's scheduler and the waiting jobs start at once.

**Items deleted mid-flight.** An `:IngestItem` deleted by hand while the model
answers it is gone: nothing is written for it, its worker slot is given back,
and its job finishes once nothing else is left to run - `cancelled` when it
lost items and none is dead, with `done` / `failed` counted from the items
that remain. Deleting the `:IngestJob` with its items mid-flight ends the same
way, with nothing left behind. An item whose `:Chunk` is not found after its
extraction was written - the job's `source_id` was changed and no longer
matches its config's `source` - is `dead` at once with `last_error` naming
both ids (see `drevo.ingest.errors`); fix the job or submit it again.

`drevo_ingest_items_total{state}` and
`drevo_ingest_jobs_active` (see [Prometheus metrics](#prometheus-metrics))
and the `ingest` events on [`GET /events`](#change-events-get-events) show
progress. The Web UI does not show ingest jobs yet; follow
`/events?names=ingest` or poll `drevo.ingest.status`.

---

## 3. Docker

The [`Dockerfile`](https://github.com/ice1x/drevo/tree/main/Dockerfile) is a multi-stage build (Rust builder → `debian:bookworm-slim`
runtime) that compiles `--features http,redb-backend`, runs as a non-root `drevo` user (UID/GID
`999`), exposes port `8080`, and persists to the `/data` volume.

```bash
docker build -t drevo .
docker run -d -p 8080:8080 -v drevo-data:/data drevo
```

[`docker-compose.yml`](https://github.com/ice1x/drevo/tree/main/docker-compose.yml) wires the same up with a healthcheck on `/health`:

```bash
docker compose up -d        # build + start
docker compose logs -f      # follow logs
docker compose down         # stop (data volume kept)
docker compose down -v      # stop and wipe data
```

### Keeping the container alive

Two layers cover two different failures (see [`scripts/README.md`](https://github.com/ice1x/drevo/tree/main/scripts/README.md)):

- **Docker restart policy** - the compose service sets `restart: unless-stopped`
  (and [`scripts/drevo-restart.sh`](https://github.com/ice1x/drevo/tree/main/scripts/drevo-restart.sh), the bare-`docker
  run` path, passes `--restart unless-stopped`). This relaunches the container
  after a crash, an OOM-kill, or a Docker/host reboot. It does **not** act on an
  intentional stop, and it **cannot** resurrect a *removed* container - a stray
  `docker rm -f drevo` (e.g. another project reusing the name) deletes the
  container object, leaving the restart policy nothing to act on.
- **Watchdog** - [`scripts/drevo-watchdog.sh`](https://github.com/ice1x/drevo/tree/main/scripts/drevo-watchdog.sh),
  scheduled every 30s via the launchd/systemd templates in
  [`scripts/watchdog/`](https://github.com/ice1x/drevo/tree/main/scripts/watchdog), recreates the container whenever it
  is missing or not running. This is the layer that survives an accidental
  `docker rm -f`. Pause it without a fight by `touch ~/.drevo-watchdog.disabled`.

`scripts/drevo-restart.sh` starts the container with the server settings found
in the shell or in `~/.drevo.env`: every setting of [Configuration](#2-configuration)
that needs nothing but its value, so `DREVO_READ_ONLY=1` or
`DREVO_TX_ISOLATION=serializable` in that file takes effect at the next restart
and after a recreate by the watchdog. Settings that name a path inside the
container (`DREVO_ENCRYPTION_KEY_FILE`, `DREVO_TLS_CERT`, `DREVO_TLS_KEY`,
`DREVO_BACKUP_DIR`) or open another port (`DREVO_GRPC_PORT`,
`DREVO_FLIGHT_PORT`) also need a mount or a published port, which the script
does not add: use `docker-compose.yml` or your own `docker run` for those.

A variable exported in the shell wins over the same variable in
`~/.drevo.env`, so one restart can differ from the file without editing it:

```bash
DREVO_IMAGE=ice1x/drevo:0.0.88 scripts/drevo-restart.sh
```

Exported empty (`DREVO_AUTH= scripts/drevo-restart.sh`), a variable leaves
that setting out for the one restart.

The script returns once `GET /ready` answers `200`, that is once the store and
every database are open, and prints the step the server is on while it waits
(`starting: opening databases`). It fails at once when the container stops
running (for example a server that exits on a bad setting and is restarted by
the policy), and after `DREVO_READY_TIMEOUT_SECS` seconds (default 600) when
the server is still not ready; both errors point at `docker logs`.

### Memory after large deletes

The image sets `MALLOC_ARENA_MAX=2`. glibc's allocator otherwise keeps one
memory arena per busy thread, and what a delete and rewrite of a large graph
frees in them stays resident. On a 112,000-node, 210,000-relationship road
graph, a delete and rewrite took the process from 265 MB to 398 MB without
the setting (198 MB after a restart), and to 219 MB with it.

Running `drevo-server` on Linux outside the image, set the same variable:

```bash
MALLOC_ARENA_MAX=2 drevo-server
```

### Memory footprint

What a graph costs in memory, measured on a road network of 242,947
junctions (`{osm_id, lat, lon}`) and 281,421 roads (`{car_s, walk_s}`),
524,368 entities, in a process that reopened the store from its log:

| | heap | per entity |
|---|---:|---:|
| the graph: records, adjacency, ids, labels, stamps | 256 MB | 512 B |
| + property-value index | 68 MB | 130 B |
| + value cache | 190 MB | 379 B |
| + full-text index over node strings | 37 MB | 74 B |
| + full-text index over relationship strings | 37 MB | 74 B |
| **everything** | **588 MB** | **1,170 B** |

The property-value index keeps each value once in its posting and once in
its node's entry. The row above is scaled from the same index built over
242,947 synthetic junctions of the same shape, which take 62 MB with the
current layout and took 206 MB with the earlier one (225 MB on the road
network).

The graph itself is made of a `Node` record (160 bytes: id, uuid, kind,
title, body, body_html, two timestamps and the property list, plus a
16-byte `Arc` header and the heap behind each non-empty string), an `Edge`
record (104 bytes plus the same), one 48-byte entry per property (a shared
name and a 32-byte value), two 20-byte adjacency entries per relationship,
and a 16-byte change stamp per entity. A junction with three numeric
properties comes to about 340 bytes, a road with two to about 230; the rest
of the 512 is the tables that hold them. The 48 bytes of uuid, `Arc` header
and stamp are the floor every entity has before any content.

Where to start when a graph has to fit a small box:

- **Turn the secondary indexes off** for a graph that is only traversed or
  routed over: `CALL drevo.indexes.setSecondary(false)` (see the Cypher
  reference, *Secondary indexes*) drops the three index families above,
  56% of the memory here. Lookups by property then scan the label; ids,
  adjacency, labels, declared indexes and `drevo.path.weighted` are
  unaffected.
- **Keep strings off entities that do not need them.** Every string
  property and title is trigram-indexed while the full-text indexes are on;
  a street name on each of 280,000 roads cost more than the roads.
- **Expect a peak above the resting size while queries run.** A statement
  holds its rows until it answers: a `MATCH … ORDER BY … LIMIT k` keeps `k`
  rows, but a `MATCH … RETURN` over a label holds them all, and a route
  search holds its frontier (about 19 MB for a cross-city A* route on this
  graph). The allocator keeps part of such a peak as resident memory
  afterwards; see *Memory after large deletes* for the setting that bounds
  it on Linux.

The log on disk is a separate matter: the same graph is 127 MB as JSON and
59 MB as `cbor-compact` (see *Write-ahead-log format*), and the format has
no effect on the memory above.

### Record values on disk (opt-in)

With `DREVO_STORAGE=disk`, a database keeps in memory only what traversal
needs - ids, kinds, links, the indexes - and leaves the values of its
records (properties, titles, bodies) in its write-ahead log. A statement that
reads a value reads it back through one cache, shared by every database of
the server:

```bash
DREVO_STORAGE=disk drevo-server
```

What stays in memory for a relationship is its change stamp (16 bytes):
the rest is in store files next to the log (see [Relationships on
disk](#relationships-on-disk)). With `DREVO_RELATIONSHIPS=memory` it is about
100 bytes: where its values are in the log and the node it starts from (40),
its entry in the neighbour list of each end (20 each), and the stamp. A graph
of 450,000 relationships then keeps about 45 MB of them, whatever they carry.

The cache is sized to the data. As each database opens, it counts how much
its values take when read back, and the cache holds a quarter of that total
over every database open on disk, never less than 64 MB. A database that
closes takes its share out again. The log line `record values; the value
cache is sized to the data` says the server runs this way.

A quarter is a trade, not an oversight. Disk storage is there to keep memory
down; a cache that held every value would take what memory storage takes.
Reads of the values the cache does not hold go to the log, so a workload
that reads most of its values over and over is slower on disk than in
memory. To give it a fixed budget instead, set `DREVO_VALUE_CACHE_MB`:

```bash
DREVO_STORAGE=disk DREVO_VALUE_CACHE_MB=256 drevo-server
```

On a transit timetable of 16,000 stops and 99,000 hops carrying 990,000
departure times in list properties (17 MB of numbers), the heap of the
server:

| | `memory` | `disk`, 64 MB cache |
|---|---:|---:|
| after writing the timetable | 256 MB | 75 MB |
| after deleting and writing it again, three times | 258 MB | 86 MB |
| after a restart, the cache full | 261 MB | 147 MB |

A quarter of its values is less than 64 MB, so a cache sized to the data
stays at its floor of 64 MB. With 30 journey searches from four sessions at
once on the Docker image, each pass took:

| | `memory` | `disk`, 64 MB cache | `disk`, 256 MB cache |
|---|---:|---:|---:|
| time of a pass | 3.8-4.2 s | 9.6-10.2 s | 4.5-5.7 s |
| resident memory after loading | 216 MB | 95 MB | 100 MB |

What stays in memory with `disk`:

- the records' ids, kinds and links, and the indexes other than full-text
  (the property-value index takes most of it; *Memory footprint* above shows
  how to turn the secondary indexes off);
- the values written since the last compaction of the log, which runs every
  4,096 writes and when a database opens;
- the cache, up to its size;
- for each full-text index, the list of its trigrams and the changes not yet
  merged into its file: up to 1 MB, or a sixteenth of the file once the file
  is larger than 16 MB, so that each merge, which rewrites the file, comes
  after changes in proportion to it.

The full-text indexes over nodes and relationships keep their postings in
files next to the log (`native.wal.index-fts-*`). The files are rebuilt
when the database opens and removed when it closes. A backup does not need
them: a database opened from a copy that has them removes them and builds
its own. An encrypted database keeps its full-text indexes in memory, since
their files would hold its text in the clear.

On a knowledge graph of 4,696 notes and 10,943 links with long texts, the
heap after opening goes from 258 MB to 92 MB with the full-text indexes on
disk, 64 MB of which is the cache.

Opening a database on disk builds its indexes one record at a time, so it
does not read every value into memory at once: on the timetable above the
process peaks at 84 MB while opening (354 MB with `memory`). A statement
that scans every record of a label, such as `MATCH (n) WHERE n.title
CONTAINS 'x' RETURN n`, reads them one at a time and holds only the rows
its `WHERE` keeps. An aggregate right after the `MATCH`, such as
`RETURN n.kind, count(n)` or `RETURN count(n) + 1`, folds each row into its
group as it comes and holds none of them. A `RETURN` that does not
aggregate, such as `RETURN n.title ORDER BY n.created`, holds what it
returns and its sort keys, not the records: sorting the titles of every
record holds the titles, not the bodies. An index (full-text, text
or property) answers the same question without reading every record.

Queries answer the same in both modes. A value not in the cache costs one
read of its record from the log, so a query that reads values of many
records that are not cached is slower than in memory; traversal that only
follows links is not. A value in the cache costs a lookup: on a grid of
40,000 junctions and 160,000 roads, 30 weighted routes that read the cost of
every road they pass take 0.30 s in memory and 0.49 s on disk once the
cache holds the roads (1.6 s with a cache of 64 MB, which holds about two
thirds of them). Give the cache room for the values the busiest queries
read. When it is full, a record no query read since the cache last went
past it makes room first. An encrypted database keeps its values encrypted on
disk. The setting applies to every database the server opens, and can be
changed between restarts: the log is the same in both modes.

One database can keep its values otherwise than the rest. `CREATE DATABASE`
takes the storage in its options: a database of street routes whose
procedures read every road can stay in memory on a server with
`DREVO_STORAGE=disk`, and a large archive can go to disk on a server in
memory:

```text
CREATE DATABASE roads OPTIONS {storage: 'memory'}
CREATE DATABASE archive OPTIONS {storage: 'disk'}
```

The choice is kept next to the database's log, in `storage.json`, and holds
after every restart whatever `DREVO_STORAGE` says then. A database created
without it follows `DREVO_STORAGE`, as before. Every database on disk reads
through the same cache (sized to the data, or of `DREVO_VALUE_CACHE_MB`
megabytes), on a server in memory too; a database in memory never reads
through it.

### Relationships on disk

A database on disk keeps its relationships in two store files next to its log, which every
compaction of the log writes anew: `<log>.rels`, one record of 40 bytes per relationship (its
two ends, its kind, its weight and where its values are in the log), and `<log>.adj`, the
neighbour lists of every node, outgoing and incoming, sorted by kind. Both are read in 8 KB
pages through the value cache, so they share its budget. What changed since the last compaction
stays in memory on top of them until the next one, so a relationship keeps only its change stamp
(16 bytes) in memory.

On a graph of 452,000 relationships with a cache of 128 MB, the heap of the open database:

| | `DREVO_RELATIONSHIPS=memory` | `disk` |
|---|---:|---:|
| heap of the open database | 60.2 MB | 20.5 MB |
| opening it | 0.55 s | 0.52 s |
| the neighbours of every node, one after another | 0.03 s | 0.10-0.12 s |
| two hops from a quarter of the nodes | 0.07 s | 0.08 s |
| a compaction, the first and every one after it | 2.8-3.0 s | 3.1-3.5 s |
| store files | - | 37 MB |

A walk that reads the neighbours of many nodes is slower: each list is read from a page of the
cache instead of from memory. Keep relationships in memory for a database whose queries walk
most of the graph over and over:

```bash
DREVO_STORAGE=disk DREVO_RELATIONSHIPS=memory drevo-server
```

The setting is `disk` unless set, and applies to every database on disk, those created before
it included. Nothing is converted: the log stays the only record of the data, and the next compaction
writes the store files (one runs every 4,096 writes, at a start 4,096 operations or more past
the checkpoint, and on **Shrink** in the Storage panel of the Web UI, `POST /storage/shrink`, for the database
selected there). A database whose files are missing, damaged or of another log reads its relationships from the
checkpoint and the log as before. Setting `memory` goes back the same way; the next compaction
removes the files. An earlier version opens the database as it is. A backup does not carry the
files, and a restore removes those left in the target directory. An encrypted database keeps
its relationships in memory, since the files would hold its links in the clear, and so does a
database in memory or one opened read-only.

One database on disk can keep its relationships otherwise than the rest; `relationships` comes
with `storage: 'disk'`:

```text
CREATE DATABASE routes OPTIONS {storage: 'disk', relationships: 'memory'}
```

The choice is kept in `storage.json` with the storage and holds after every restart, whatever
`DREVO_RELATIONSHIPS` says then. `POST /databases` takes the same choice
(`{"name": "routes", "storage": "disk", "relationships": "memory"}`), and so does the New
database dialog of the Web UI. `GET /databases` reports where each database keeps its values
and relationships in its `layout` map (`{"routes": {"storage": "disk", "relationships":
"memory"}}`), and the Storage panel of the Web UI shows it for the active database.

### Upgrading a server

A new image opens the data directory of an earlier one as it is: the write-ahead log keeps
its format, and there is no migration step. The image requires a
login, so a data directory with no `<DREVO_DATA_DIR>/security.json` gets its first user
when the new image first starts (see [Users](#users)). Choose that user before the first
start. Otherwise the server creates `neo4j` with a generated password, and clients that
connect without credentials are refused.

1. Copy the data while the old container is stopped, so you can go back:

   ```bash
   docker stop drevo
   cp -a ~/drevo_data ~/drevo_data.bak-before-upgrade
   ```

2. Set `DREVO_AUTH` in the container's environment: `none` to keep connections without a
   login, or `user/password` for the first user, whose credentials the clients then pass.
   A wrapper script that runs `docker run` must forward the variable;
   [`scripts/drevo-restart.sh`](https://github.com/ice1x/drevo/tree/main/scripts/drevo-restart.sh)
   forwards `DREVO_AUTH` from `~/.drevo.env`.

   ```bash
   docker run -d --name drevo -p 8080:8080 -p 7687:7687 \
     -e DREVO_AUTH=none -v ~/drevo_data:/data ice1x/drevo:latest
   ```

3. Check the first start's log. It names what was done with `DREVO_AUTH`:
   `DREVO_AUTH=none: no first user created`, `created the first user from DREVO_AUTH`, or a
   `WARN` line with the generated `neo4j` password.

   ```bash
   docker logs drevo 2>&1 | grep DREVO_AUTH
   ```

4. Compare the node count with the one before the upgrade:

   ```bash
   curl -s -X POST localhost:8080/cypher -H 'Content-Type: application/json' \
     -d '{"query": "MATCH (n) RETURN count(n) AS nodes"}'
   ```

A data directory that already has `security.json` keeps its users, whatever `DREVO_AUTH`
says.

---

## 4. Kubernetes

Manifests live under [`k8s/`](https://github.com/ice1x/drevo/tree/main/k8s) as a Kustomize base plus `dev` / `prod` overlays.

```bash
kubectl apply -k k8s/base/            # base
kubectl apply -k k8s/overlays/prod/   # prod overlay (own namespace, larger PVC)
kubectl rollout status deployment/drevo
kubectl port-forward svc/drevo 8080:8080
```

Key constraints - **drevo is single-writer** (redb holds an exclusive file lock):

- `replicas: 1`, `strategy.type: Recreate` (a RollingUpdate would deadlock on the RWO PVC).
- The PersistentVolumeClaim is `ReadWriteOnce`; size it for the graph **plus** FTS indices
  (which can be several times the raw graph size).
- Liveness probe → `GET /health` (cheap, DB-independent, `200` from the moment the port is
  bound, so a large store opening is not mistaken for a hung process); readiness →
  `GET /ready` (`503` with the startup step until the store is open and Bolt is up, and
  during a SIGTERM drain).
- `terminationGracePeriodSeconds: 30` matches the server's drain window.
- Pod runs non-root (`runAsUser: 999`, `fsGroup: 999`).

The Service is `ClusterIP` by design - front it with your own Ingress / Gateway for TLS and
external exposure.

---

## 5. Observability

### Prometheus metrics

`GET /metrics` on `drevo-server` returns the Prometheus text exposition format. The standard
bundle (dependency-free, always compiled - see [`src/observability/`](https://github.com/ice1x/drevo/tree/main/src/observability)):

| Metric | Type | Labels |
|--------|------|--------|
| `drevo_http_requests_total` | counter | `status` (`2xx`…`5xx`) |
| `drevo_http_request_duration_seconds` | histogram | - |
| `drevo_http_requests_in_flight` | gauge | - |
| `drevo_queries_total` | counter | `status` (`ok`/`error`) |
| `drevo_query_duration_seconds` | histogram | - |
| `drevo_process_uptime_seconds` | gauge | - |
| `drevo_storage_file_bytes` | gauge | - |
| `drevo_statement_timeouts_total` | counter | - |
| `drevo_tx_conflicts_total` | counter | `reason` |
| `drevo_tx_merged_commits_total` | counter | - |
| `drevo_connections_rejected_total` | counter | `protocol` |
| `drevo_connections_active` | gauge | `protocol` |
| `drevo_prepared_transactions` | gauge | - |
| `drevo_prepared_transaction_oldest_age_seconds` | gauge | - |
| `drevo_ingest_items_total` | counter | `state` (`done`/`failed`/`dead`) |
| `drevo_ingest_jobs_active` | gauge | - |
| `drevo_build_info` | gauge | `version` |

`drevo_storage_file_bytes` (#253 slice 1) is the physical on-disk size of the backend file,
refreshed on every scrape from an O(1) file stat (`0` for the ephemeral in-memory backend).
Pair it with the **logical** size from `GET /storage/bloat` (below) to alert on reclaimable
copy-on-write bloat.

`drevo_tx_conflicts_total{reason}` counts explicit-transaction commits that failed with
`Neo.TransientError.Transaction.Outdated` because another transaction committed first (see
[Concurrency](cypher-reference.md#concurrency)): `overlap` - a commit the transaction did not see
touched the same nodes or relationships, or the combined result broke a constraint; `would_pass` -
none did, and the transaction was rejected only because it ran `serializable`; `history` - the
transaction began before the oldest of the `DREVO_TX_CONFLICT_HISTORY` remembered commits.
`drevo_tx_merged_commits_total` counts the commits that went through although others committed
since they began. A growing `history` means the history is too short for the transactions'
lifetimes; a high `would_pass` share under `serializable` is what snapshot isolation would save.

`drevo_ingest_items_total{state}` counts [ingest-job](#ingest-jobs) item attempts by how they
ended: `done` (written), `failed` (to be tried again) and `dead` (given up); a rising `failed`
rate usually means the model's rate limit, a rising `dead` count a job that needs attention.
`drevo_ingest_jobs_active` is the number of jobs queued or running in every database.

`drevo_statement_timeouts_total` (#552) counts statements stopped by `DREVO_QUERY_TIMEOUT_MS`,
over HTTP and Bolt. Each one is also logged at **ERROR** (target `drevo::query`) with the
protocol, database, limit and query text (truncated to 2 000 characters). A timeout almost
always means a slow path in drevo worth fixing, so alert on any increase.

**Two-phase commit (#556).** A transaction prepared by a distributed-transaction coordinator (see
the [RFC](rfc-two-phase-commit.md) and the `drevo.tx.*` procedures in the Cypher reference)
holds back every write that could make its resolution fail, until it is resolved:

- a Cypher statement or explicit transaction that writes a node or relationship the prepared one
  wrote, links to a node it deleted, deletes a node its relationships need, or would break a
  declared constraint once it commits (a second node with a UNIQUE value it claimed);
- every direct REST write (`POST /nodes`, `/import/json`, …) and embedded `GraphEngine` write,
  whatever it touches.

Those fail fast and are retryable: HTTP 503, Bolt
`Neo.TransientError.Transaction.LockAcquisitionTimeout`. Every other statement and transaction
commits as usual, and reads keep working. Prepared transactions survive restarts
and compaction, and are never resolved automatically. Operators can:

- watch `drevo_prepared_transactions` and `drevo_prepared_transaction_oldest_age_seconds`, and
  alert when the latter grows;
- rely on the ERROR the server logs once a transaction has been prepared longer than
  `DREVO_PREPARED_TX_WARN_SECS`;
- list and resolve transactions over HTTP on the default database:
  - `GET /transactions/prepared` → `{"prepared": [{gid, prepared_at, op_count}]}`;
  - `POST /transactions/prepared/{gid}/commit` and `POST /transactions/prepared/{gid}/rollback`.
    An unknown gid returns 404.
  - `POST /transactions/prepared/{gid}/heuristic-rollback`.

Resolve with the coordinator's decision. If the coordinator is gone and writes must resume, use the
**heuristic rollback**: HTTP above, `CALL drevo.tx.heuristicRollback($gid)`, or
`Drevo.heuristic_rollback_prepared` in Python. Unlike a plain rollback, the outcome is remembered,
so the coordinator's late commit fails loudly (HTTP 409) instead of silently finding nothing.
`DREVO_PREPARED_TX_TIMEOUT_SECS` does the same automatically. Any heuristic outcome means atomicity
across stores may be broken and must be reconciled.

A WAL that contains 2PC records cannot be read by a drevo release older than this one. An older
binary may even drop a trailing prepare silently. Before downgrading, resolve every prepared
transaction and compact the WAL.

**Problem feed.** `GET /problems?since=<seq>` returns the server's recent WARN/ERROR log events
(at most 200 kept in memory, oldest dropped first) as
`{"problems": [{seq, at, level, target, message, fields}], "next": <seq>}`; pass `next` back
as `since` to fetch only newer ones. Credential-looking fields (`*key*`, `*token*`,
`*secret*`, `*password*`, `authorization`) and `sk-…` API keys are redacted before they are
stored. A Bolt client dropping its connection is logged at debug, not as a problem.

Scrape config:

```yaml
scrape_configs:
  - job_name: drevo
    metrics_path: /metrics
    static_configs:
      - targets: ['drevo:8080']
```

### Slow-statement log

With `DREVO_SLOW_QUERY_MS=500`, every statement that runs 500 ms or longer is logged once at
**WARN**, target `drevo::slow_query`, whether it ran in auto-commit mode or inside an explicit
transaction, over any protocol. The event carries:

- `duration_ms` and `threshold_ms`;
- `query`, the statement text cut to 2 000 characters;
- `params`, the parameter **names** only, never their values, which can hold secrets;
- `protocol` (`bolt`, `http`, `grpc` or `flight`), `user` and `client` when known, `database`
  and `explicit`.

Being WARN, it shows in the problem feed (`GET /problems`) and the Web UI's notifications, so
the query that made the server slow can be found after the fact. `drevo_slow_statements_total`
counts them.

The threshold can be changed while the server runs, for example during an incident, from the
⚙ Settings panel or over HTTP (admin only when logins are on). The change lasts until the
server restarts; `DREVO_SLOW_QUERY_MS` sets it at start.

```bash
curl -s -X POST localhost:8080/config/slow-query \
  -H 'Content-Type: application/json' -d '{"threshold_ms": 500}'
# {"threshold_ms":500,"slow_statements":0}
curl -s -X POST localhost:8080/config/slow-query \
  -H 'Content-Type: application/json' -d '{"threshold_ms": null}'   # off
```

### Structured query log

Every query emits a `tracing` event tagged with OpenTelemetry database semantic-convention
fields (`db.system="drevo"`, `db.operation`, `db.statement`, `otel.status_code`,
`duration_seconds`) - `info` on success, `warn` on failure. OTLP **wire** export is
deliberately out of scope (it would drag gRPC/protobuf into the default dependency graph); add
an opt-in `tracing-opentelemetry` layer if you want spans exported.

---

## 6. Storage, backup, and recovery

Each database is a write-ahead log plus a few sidecars. The default database lives in
`${DREVO_DATA_DIR}/native.wal`, and every other one in `${DREVO_DATA_DIR}/databases/<name>/`.
Next to each log sit its sidecars, named after the log file (`native.wal.origin.json`):

- `<log>.origin.json`, `<log>.tombstones.json` and `<log>.stamps.jsonl`: replica identity and
  causal stamps. The server leaves no tombstones of deleted records: they are for merging with
  peers, which the server does not do (its replicas ship the log), so `tombstones.json` stays
  empty however much is deleted and written again;
- `<log>.sequences.json`: the sequences;
- `<log>.semantic.json`: index registrations and constraints;
- `<log>.checkpoint`: what the log held when it was last compacted, without the values (see
  [Start from a checkpoint](#start-from-a-checkpoint)). It can be deleted at any time: the
  database then reads its whole log at the next start. A backup does not carry it, and a restore
  removes one left in the target directory;
- `<log>.rels` and `<log>.adj`: the relationships and neighbour lists of a database on disk as
  of the last compaction (see [Relationships on disk](#relationships-on-disk)). Like the
  checkpoint, they can be deleted at any time, a backup does not carry them, and a restore
  removes them;
- `<log>.ids`: the ids a vacuum freed and nobody took yet, and the id epoch (see
  [Reusing the ids of deleted records](#reusing-the-ids-of-deleted-records)). It exists only
  once a vacuum ran. A backup carries it. Do not delete it: the database would start at epoch 0
  again. A damaged one stops the database from opening.

Two stores whose logs share a directory therefore keep their own sidecars. A store written by an
earlier version has them under fixed names (`origin.json`, …): it takes them over the first time
it opens, when no other store's log (with its `<file>.lock`) is in the directory. When there is
one, those files may be the other store's, so the store starts with a fresh replica identity and
the lowest stamps, and copies the tombstones, sequences and registrations; the old files stay for
the other store.

The users (`security.json`), the embeddings settings (`embeddings_config.json`) and the text-to-Cypher settings (`text2cypher_config.json`) are kept in
the data directory itself. Every acknowledged write is fsynced to the log before it returns; the
log is compacted in place as it grows.

### Start from a checkpoint

Every compaction leaves a checkpoint next to the log: the length of the compacted log and a
fingerprint of its bytes, the id counters, and every record's place in the graph without its
values (a node: where it is in the log, its kind and its title; a relationship: where it is, its
two ends and its kind). A database on disk (`DREVO_STORAGE=disk` or `OPTIONS {storage: 'disk'}`)
loads the checkpoint at start and reads only the log written after it. A database in memory
reads its whole log, since it keeps every value anyway.

At start, the server compacts a log only when that pays:

- it has no checkpoint (never compacted by this version, or the checkpoint was deleted or does
  not match the log),
- it is in another format than `DREVO_WAL_FORMAT`, or
- 4096 operations or more were written after the checkpoint.

A server restarted many times a day no longer rewrites its logs at every start. On a graph of
64,000 nodes and 452,000 relationships with a 210 MB log, a database on disk opens in
0.55 s from its checkpoint (10 MB) against 2.3 s reading its whole log, and the server opens it
in about 1 s against 5 s, of which 2.7 s were the compaction.

### Reusing the ids of deleted records

A database hands out each node id and relationship id once: a deleted record leaves a gap, and the
ids only grow. To reuse the ids of deleted records, an administrator runs a vacuum:

```cypher
CALL drevo.storage.vacuum() YIELD nodeIds, relationshipIds, epoch
```

Every id below the last one handed out that names no record becomes free. New nodes and
relationships take free ids, lowest first, before any new id. A live record keeps its id. The
procedure returns how many node and relationship ids became free and the database's new
**id epoch**. It also logs a warning: an id kept outside the database since an earlier epoch may
name another record now. An application that stores ids keeps the epoch next to them, or stores
`uuid` instead. To read the epoch and how many freed ids are left:

```cypher
CALL drevo.storage.ids() YIELD epoch, nodeIds, relationshipIds
```

A database that never ran a vacuum is at epoch 0 and reuses nothing.

The vacuum:

- needs `EXECUTE ADMIN PROCEDURES` (the `admin` role), runs in auto-commit mode only, and is
  refused on a read-only database;
- runs only while no other transaction is open and none is prepared. Otherwise it fails and
  changes nothing; run it again when they end;
- compacts the log first, then writes the free ids to `<log>.ids`. On a graph of 64,000 nodes
  and 452,000 relationships with 6,400 nodes deleted, finding the free ids takes 0.07 s; the
  rest is the compaction;
- frees no id whose tombstone is still kept for merging with peers (the server leaves none).

An id taken after a vacuum and freed again waits for the next vacuum, also across a restart or a
crash: at start, every id the log mentions is taken from the free ids. Replicas apply the log in
order, so they apply a delete before a record that reuses its id.


### Physical backups

A physical backup copies every database's log and sidecars, plus the server's files, while the
server keeps serving. Writers pause only for the moment it takes to note where each log ends.
Each file is recorded with its SHA-256 in a manifest.

```bash
curl -X POST http://localhost:8080/admin/backup -H 'content-type: application/json' \
     -d '{"name": "monday"}'
curl -X POST http://localhost:8080/admin/backup -H 'content-type: application/json' \
     -d '{"name": "tuesday", "since": "monday"}'
curl http://localhost:8080/admin/backups
```

- **Where.** Backups go to `DREVO_BACKUP_DIR`, `<data_dir>/backups` by default; copy them off
  the machine as usual. Without a `name`, one is made from the time (`backup-20261017-153012`).
- **Incremental.** With `since`, each database that continues that backup gets only the log
  written since. A database created since, or whose log was compacted since, is backed up in
  full, and the answer says why (`full_because`).
- **Logins.** With logins required, both routes need `ALL DBMS PRIVILEGES`.
- **Web UI.** The Storage panel (⛁) lists the newest backups and has **Full backup** and
  **Incremental** buttons; Incremental continues the newest backup in the list.

A stopped server is backed up from the command line, with the same environment:

```bash
DREVO_DATA_DIR=/data drevo-server backup --to /backups/monday
DREVO_DATA_DIR=/data drevo-server backup --to /backups/tuesday --since /backups/monday
```

**Restore** into a new, empty data directory, giving the full backup and then each incremental in
the order they were taken. Every checksum and the chain are checked first; a damaged file or a
gap stops the restore and leaves nothing behind. Then point the server at the restored directory.

```bash
drevo-server restore --from /backups/monday --from /backups/tuesday --to /data-restored
DREVO_DATA_DIR=/data-restored drevo-server
```

With Docker, the image's entry point is `drevo-server`, so the command follows the image name
in a container that mounts the volumes (with the server's container stopped, for `backup`):

```bash
docker run --rm -v drevo_data:/data -v drevo_backups:/backups ice1x/drevo backup --to /backups/monday
```

A GraphML or JSON export (`GET /export/graphml`, `GET /export/json`) remains the portable,
logical copy of one database's graph.

### Databases: listing, creating and choosing one

One server holds the default database (`drevo`) and any number of named ones. Four commands work
on them, over HTTP (`POST /cypher`) and over Bolt alike:

| Command | What it does |
|---|---|
| `SHOW DATABASES` | Lists the databases with their access (`read-write` or `read-only`). |
| `CREATE DATABASE <name> [IF NOT EXISTS] [OPTIONS {storage: 'memory' \| 'disk', relationships: 'memory' \| 'disk'}]` | Creates a database; `storage` keeps its record values in memory or on disk whatever `DREVO_STORAGE` says (see [Record values on disk](#record-values-on-disk-opt-in)), and `relationships`, given with `storage: 'disk'`, its relationships whatever `DREVO_RELATIONSHIPS` says (see [Relationships on disk](#relationships-on-disk)). |
| `ALTER DATABASE <name> SET ACCESS READ ONLY \| READ WRITE` | Switches its access (see [Read-only databases](#read-only-databases)). |
| `USE <name> <statement>` | Runs the statement on that database. |

`CREATE DATABASE` and `ALTER DATABASE` take effect at once: they run in auto-commit mode, not
inside an explicit transaction, and not in a read session.

**Over Bolt** a driver names the database of a session (`driver.session(database="languages")`),
and every statement of the session runs there. `USE <name>` in a statement has to name the same
database as the session or the open transaction; another one is refused with
`Neo.ClientError.Statement.ArgumentError`. A database that does not exist is
`Neo.ClientError.Database.DatabaseNotFound`, a name already taken
`Neo.ClientError.Database.ExistingDatabaseFound`.

**Over HTTP** `POST /cypher` runs a statement on the default database unless the request says
otherwise, in one of three ways:

- `database` in the body (`db` for short):

  ```sh
  curl -s localhost:8080/cypher -H 'Content-Type: application/json' \
    -d '{"database": "languages", "query": "MATCH (l:Language) RETURN count(l)"}'
  ```

- the header `X-Drevo-Database`, which the Web UI sends for the database its picker has selected:

  ```sh
  curl -s localhost:8080/cypher -H 'Content-Type: application/json' \
    -H 'X-Drevo-Database: languages' -d '{"query": "MATCH (l:Language) RETURN count(l)"}'
  ```

- a leading `USE <name>` in the statement: `{"query": "USE languages MATCH (l:Language) RETURN count(l)"}`.

A database that does not exist is a `404`. When a request names its database in more than one of
these ways they have to agree: a header naming one database and a body or a `USE` naming another
is a `400`. The body takes `query`, `database` (`db`), `params`, `timeout_ms` and `access`; any
other field is a `400` that names it, so a misspelt field never sends a statement to the wrong
database.

The other routes that work on one database's graph follow the header as well: the exports
(`GET /export/json`, `/export/overview`, `/export/graphml`), the imports (`POST /import/json`,
`/import/graphml`), full-text search (`POST /search/fts`), `/facets`, `/paths/shortest`, the
REST graph routes (`/nodes`, `/edges` and the routes under them) and the storage routes of the
Web UI's Storage panel (`GET /storage/bloat`, `POST /storage/shrink`, `GET /storage/keyspaces`).
Where a header cannot be set, as
in a download link, `?db=<name>` says the same; a header and a `?db=` naming different databases
are a `400`. No header and no `?db=` means the default database. A user's privileges for these
routes are checked on the database the request selects, so a user without access to a database
gets a `403` for it.

```sh
curl -s -o languages.graphml 'localhost:8080/export/graphml?db=languages'
```

The server's own routes (`/status`, `/databases`, `/config/*`, `/storage/*`, `/admin/*`,
`/metrics`) ignore the header, so a picker still naming a database that was dropped does not lock
the Web UI out of them. `GET /events` and `GET /report` take `?db=`, and `POST /rag/context` takes
`db` in its body.

### Read-only databases

A read-only database answers queries, search and exports, and refuses every write and schema
change with Neo4j's `Neo.ClientError.General.ForbiddenOnReadOnlyDatabase` (HTTP 403). Drivers do
not retry it.

Make one database read-only, and back:

```bash
curl -X POST http://localhost:8080/cypher -H 'content-type: application/json' \
     -d '{"query": "ALTER DATABASE erp SET ACCESS READ ONLY"}'
curl -X POST http://localhost:8080/cypher -H 'content-type: application/json' \
     -d '{"query": "ALTER DATABASE erp SET ACCESS READ WRITE"}'
```

The setting is kept in `<data_dir>/database_access.json`, so it survives a restart.
`SHOW DATABASES` has an `access` column (`read-only` or `read-write`), and `GET /databases` an
`access` map, a `layout` map (see [Relationships on disk](#relationships-on-disk)) and
`read_only_server`. The Web UI marks a read-only database in its picker. With
logins required, `ALTER DATABASE` needs `DATABASE MANAGEMENT`.

`DREVO_READ_ONLY=true` makes the whole server read-only:

- every database is opened read-only;
- no database can be created, dropped or switched;
- nothing in the data directory is written, so it can be mounted read-only. This suits a
  reporting replica, a published snapshot or a demo copy.

The server still writes its users and settings files when they change. Create the users
beforehand, or set `DREVO_AUTH=none`.

```bash
docker run -d -p 8080:8080 -e DREVO_READ_ONLY=true -v drevo_data:/data:ro ice1x/drevo
```

### Read-only sessions

A client can ask for READ access for one session, transaction or statement, whatever the
database allows. A READ statement may read, search and call the procedures that only read. It
may not:

- write (`CREATE`, `MERGE`, `SET`, `REMOVE`, `DELETE`, `FOREACH`) or change the schema
  (indexes, constraints);
- call a procedure that writes or acts outside the transaction: the chat-model procedures
  (`drevo.extract.*`, `drevo.cypher.fromText`, LLM community summaries), `drevo.semantic.embed`,
  `drevo.rag.context` (it records a trace), the `drevo.memory.*` writers, `drevo.events.post`,
  triggers, sequences, prepared transactions, `dbms.killConnections`,
  `dbms.terminateTransactions`;
- send text to the embedding service: a search that would embed its query text, such as
  `drevo.semantic.query`, is refused; a vector search with a given vector, a full-text search
  and a hybrid search without an embedder run;
- change users, roles, privileges or databases (`SHOW …` runs).

Refusals use Neo4j's `Neo.ClientError.Statement.AccessMode` (HTTP 403), before anything runs, so
no model or service is called. The procedures a READ session may call are listed in
`drevo::cypher::executor::READ_PROCEDURES`; a procedure added later is refused until it is listed.
A statement that passes runs in a transaction that is then rolled back, so nothing it does
reaches the graph.

- **Bolt:** the `mode` the drivers send on `BEGIN` and `RUN`. With the Neo4j Python driver:

  ```python
  with driver.session(default_access_mode=neo4j.READ_ACCESS) as session:
      session.run("MATCH (n) RETURN count(n)").single()  # runs
      session.run("CREATE (:X)")  # Neo.ClientError.Statement.AccessMode
  ```

- **HTTP:** `"access": "read"` in the `POST /cypher` body (`"write"` or absent: as before):

  ```bash
  curl -X POST http://localhost:8080/cypher -H 'content-type: application/json' \
       -d '{"query": "MATCH (t:Ticket) RETURN count(t)", "access": "read"}'
  ```

READ access is a guard the client asks for, for example to let an agent run its own statements;
it is not a privilege. To keep a user from writing, grant them no write privileges
([Roles and privileges](#roles-and-privileges)).

### Encryption at rest

A server built with the `encryption` feature (the Docker image has it) encrypts every database
with a 256-bit key when one is given. Each log record and each sidecar is sealed with
XChaCha20-Poly1305: the data on disk reads as random bytes, and a changed byte is detected and
refused. Encrypted:

- every database's log and its sidecars (`.origin.json`, `.tombstones.json`, `.stamps.jsonl`,
  `.semantic.json`, `.sequences.json`, `.ids`);
- the server's `database_access.json`, `security.json` (users, password hashes, roles and
  privileges) and `embeddings_config.json` (the embeddings provider and its API key);
- physical backups, which copy the encrypted files as they are.

Nothing in the data directory is left in the clear.

Make a key and keep it outside the data directory; without it the data cannot be read:

```bash
openssl rand -hex 32 > /etc/drevo/drevo.key
chmod 600 /etc/drevo/drevo.key
DREVO_ENCRYPTION_KEY_FILE=/etc/drevo/drevo.key drevo-server
```

`DREVO_ENCRYPTION_KEY` takes the 64 hex digits directly instead (set one of the two). A server
started without the key, or with another one, refuses to open an encrypted database, and a
server with a key refuses a database in the clear.

Encrypt existing data, change the key, or go back to the clear, with the server stopped:

```bash
# Encrypt a data directory in the clear with the key
DREVO_DATA_DIR=/data DREVO_ENCRYPTION_KEY_FILE=/etc/drevo/drevo.key drevo-server encrypt
# Re-encrypt with a new key; afterwards start the server with the new key
DREVO_DATA_DIR=/data DREVO_ENCRYPTION_KEY_FILE=/etc/drevo/drevo.key \
    drevo-server rotate-key --new-key-file /etc/drevo/new.key
# Decrypt
DREVO_DATA_DIR=/data DREVO_ENCRYPTION_KEY_FILE=/etc/drevo/new.key drevo-server decrypt
```

Each command rewrites every database and swaps each file in atomically. A backup or restore of an
encrypted server needs the same key in its environment.

What it costs (`cargo bench --features encryption --bench encryption_bench`, Apple M-series):

| Operation | Compared with the clear |
|---|---|
| One durable write | about the same (the fsync dominates) |
| A batch of 1,000 nodes | +10% |
| Reopening a store (replaying its log) | +107% |

### Storage bloat (#253 slice 1)

redb is copy-on-write: freed pages go to an internal freelist and the file **keeps its
high-water mark** - it never returns space to the OS on its own. Under heavy churn (constant
create/update/delete, FTS re-index, body rewrites - the agent-memory / KG workload) the file can
outgrow its live data, and only `compact()` (or a dump→fresh-import `shrink`) reclaims the slack.
**But a large file is not automatically bloat:** for text-heavy graphs the FTS trigram index is
legitimately several times the record data, so measure `bloat_ratio` (file ÷ *stored*, below)
before reaching for `compact`/`shrink` - a ratio near 1 means the file is already minimal and a
rebuild will only produce a same-size (or larger) file.

Observe the ratio and act on it:

```bash
# Physical size, continuously, via Prometheus:
curl -s http://localhost:8080/metrics | grep '^drevo_storage_file_bytes'

# On-demand storage report + bloat ratio (HTTP or CLI):
curl -s http://localhost:8080/storage/bloat        # {"file_bytes":…, "stored_bytes":…, "logical_bytes":…, "index_bytes":…, "bloat_ratio":…}
python -m drevo bloat /data/drevo.redb             # prints file / stored (records + index) + ratio, hints at ≥2×

# Reclaim when the ratio is high:
python -m drevo compact /data/drevo.redb           # in place (needs exclusive access)
python -m drevo shrink  /data/drevo.redb small.redb  # dump → fresh import (robust, writes a new file)
```

`bloat_ratio = file_bytes / stored_bytes`, where `stored_bytes` is **all** stored rows - the
`node` + `edge` records (`logical_bytes`) *plus* every secondary index (`index_bytes`: adjacency,
uuid/title/kind keys, property index, FTS trigrams, vectors). The index footprint is a legitimate
cost, not bloat - for text-heavy graphs the FTS trigram index alone can exceed the records several
times over, so dividing by `stored_bytes` (not `logical_bytes`) is what keeps an index-rich file
from reading as bloated. A ratio near 1 means the file is already minimal (compaction/rebuild
cannot shrink it); a ratio well above 1 is reclaimable copy-on-write high-water-mark slack. The
`/storage/bloat` scan streams the whole keyspace - a maintenance call, not per-request.

**Automatic compaction (opt-in, #253 slice 2).** Set `DREVO_AUTO_COMPACT=1` and drevo reclaims
bloat **on open**: the moment a database handle is built it is the sole owner of the file, which
is the one point that satisfies `compact()`'s exclusive-access requirement - so a churny,
long-lived store stays bounded across restarts instead of climbing forever. It fires only when
the file is at least `DREVO_AUTO_COMPACT_MIN_BYTES` (default 10 MiB) **and** the bloat ratio is at
least `DREVO_AUTO_COMPACT_RATIO` (default 2.0). It is **off by default**, and best-effort: a
compaction failure is logged and ignored so it never denies access to intact data. The reclaim
runs a `/storage/bloat`-style scan on open, so keep the ratio threshold meaningful rather than
near 1. For a long-running server that rarely restarts, also schedule the manual `compact` /
`shrink` above as a maintenance job.

Monitor disk growth against node/edge count and FTS index size; pre-size the PVC accordingly.

---

## 7. Authentication

Users, passwords, session tokens and roles come from the
[`drevo-auth`](https://github.com/ice1x/drevo/tree/main/drevo-auth) crate, which drevo
re-exports. Bolt authentication is built in two layers:

- A dependency-free `Authenticator` trait (always compiled). A session with no authenticator
  accepts any connection; with one, it authenticates the Bolt `HELLO` before going ready.
- An Argon2id-backed `UserStore` behind the **`auth`** feature (`bolt-auth` is the same
  feature under its earlier name). Passwords are stored as salted Argon2id PHC strings, and
  a successful login can issue a session token: 32 random bytes from the operating system,
  kept in memory.

```rust
use drevo::bolt::auth::UserStore;

let mut store = UserStore::new();
store.add_user("neo4j", "secret")?;           // hashes with Argon2id
assert!(store.verify_basic("neo4j", "secret"));
let token = store.issue_token("neo4j");       // Some(64 hex characters)
```

Roles and privileges live in the user catalog (the crate's `privileges` and `users` modules,
below).

### Users

A server built with the `auth` feature (the Docker image is) keeps its users in
`<DREVO_DATA_DIR>/security.json`. The file holds Argon2id hashes, never passwords, and is
readable by its owner only. A damaged file stops the server rather than starting it with no
users.

The first user is created from `DREVO_AUTH` when there are none, as with Neo4j's
`NEO4J_AUTH`:

| `DREVO_AUTH` | First start |
|---|---|
| `admin/long-password` | creates `admin` with that password (at least 8 characters) |
| `none` | creates nobody |
| unset | creates `neo4j` with a generated password, logged once at `WARN`; it must be changed at the first login |

Later starts leave existing users alone, whatever `DREVO_AUTH` says.

Manage users with Cypher over HTTP (`POST /cypher`) or Bolt, in auto-commit mode; inside an
explicit transaction these commands fail with
`Neo.ClientError.Transaction.ForbiddenDueToTransactionType`:

```
CREATE USER ann SET PASSWORD 'first-password'
CREATE USER bob IF NOT EXISTS SET PASSWORD $pw CHANGE NOT REQUIRED SET STATUS SUSPENDED
ALTER USER ann SET PASSWORD 'second-password' CHANGE REQUIRED
ALTER USER bob SET STATUS ACTIVE
DROP USER bob IF EXISTS
SHOW USERS
SHOW CURRENT USER
ALTER CURRENT USER SET PASSWORD FROM 'old-password' TO 'new-password'
```

`SHOW USERS` returns `user`, `roles`, `passwordChangeRequired`, `suspended` and `home`.
`roles` lists `PUBLIC`, which every user has, then the roles given to the user. The first user
(from `DREVO_AUTH`) has `admin`. The catalog also holds Neo4j's built-in roles (`PUBLIC`,
`reader`, `editor`, `publisher`, `architect`, `admin`) with their default privileges. A catalog
written before roles existed is upgraded on the first start: its users get `admin`, so they keep
the access they had. An upgraded `security.json` cannot be read by older drevo versions.
Passwords are string literals or `$parameters`; neither a password nor its hash ever appears in
a result, an error or a log line. Errors use Neo4j codes: a bad name or password, an existing or
unknown user is `Neo.ClientError.General.InvalidArguments` (HTTP 400, 409 or 404).

### Roles and privileges

Roles hold privileges in Neo4j's model, and users get roles. Manage them with Cypher, in
auto-commit mode like the user commands:

```
CREATE ROLE triage IF NOT EXISTS AS COPY OF reader
RENAME ROLE triage TO bug_triage
DROP ROLE bug_triage IF EXISTS
GRANT ROLES reader, triage TO ann, bob
REVOKE ROLE triage FROM bob
SHOW POPULATED ROLES WITH USERS

GRANT MATCH {*} ON GRAPH bugs NODES Bug, Feature TO triage
DENY READ {reporter} ON GRAPH bugs NODES Bug TO triage
GRANT SET PROPERTY {status} ON GRAPH bugs NODES Bug TO triage
GRANT ACCESS ON DATABASE bugs TO triage
GRANT EXECUTE PROCEDURE apoc.text.* ON DBMS TO triage
REVOKE DENY READ {reporter} ON GRAPH bugs NODES Bug FROM triage

SHOW ROLE triage PRIVILEGES
SHOW USER ann PRIVILEGES
SHOW PRIVILEGES AS COMMANDS
SHOW SUPPORTED PRIVILEGES
```

- **Graph privileges**: `TRAVERSE`, `READ {props}`, `MATCH {props}`, `CREATE`, `DELETE`,
  `SET LABEL labels`, `REMOVE LABEL labels`, `SET PROPERTY {props}`, `MERGE {props}`, `WRITE`
  and `ALL GRAPH PRIVILEGES`, `ON GRAPH * | name, … | HOME GRAPH`, for `NODES labels`,
  `RELATIONSHIPS types` or `ELEMENTS …` (every node and relationship when omitted).
- **Database privileges**: `ACCESS`, `START`, `STOP`, `INDEX`, `CONSTRAINT`, `NAME` and
  `TRANSACTION [MANAGEMENT] [(users)]`, `ALL DATABASE PRIVILEGES`,
  `ON DATABASE * | name, … | HOME DATABASE`.
- **DBMS privileges**: `USER`, `ROLE`, `PRIVILEGE` and `DATABASE MANAGEMENT`,
  `EXECUTE PROCEDURE globs`, `EXECUTE FUNCTION globs` (user-defined functions with a
  namespace, such as `apoc.text.*`; as in Neo4j, built-in functions like `toUpper` are always
  allowed), `EXECUTE ADMIN PROCEDURES`,
  `ALL DBMS PRIVILEGES`, `ON DBMS`.

A deny always wins over a grant. `REVOKE GRANT …` or `REVOKE DENY …` takes back one kind;
`REVOKE …` alone takes back both. `SHOW … PRIVILEGES` returns Neo4j's columns `access`,
`action`, `resource`, `graph`, `segment`, `role` and `immutable` (plus `user` for user
privileges). `AS COMMANDS` returns the `GRANT` / `DENY` commands that recreate them, and
`AS REVOKE COMMANDS` returns the commands that remove them. Run on a server with the same
roles and no privileges, the `AS COMMANDS` output recreates the same privileges.

Every user has `PUBLIC`, which cannot be dropped, renamed, granted or revoked. The built-in
roles start with Neo4j's default privileges:

| Role | Privileges |
|---|---|
| `PUBLIC` | `ACCESS ON HOME DATABASE`, `EXECUTE PROCEDURE *`, `EXECUTE FUNCTION *` |
| `reader` | `ACCESS ON DATABASE *`, `MATCH {*}` on every node and relationship |
| `editor` | `reader`'s, and `WRITE ON GRAPH *` |
| `publisher` | `editor`'s, and `NAME MANAGEMENT ON DATABASE *` |
| `architect` | `publisher`'s, and `INDEX` and `CONSTRAINT MANAGEMENT ON DATABASE *` |
| `admin` | `architect`'s, and `START`, `STOP`, `TRANSACTION MANAGEMENT ON DATABASE *` and `ALL DBMS PRIVILEGES` |

Not supported: `IMMUTABLE` privileges, property-based segments (`WHERE` / `FOR`) and
`DEFAULT GRAPH`.

#### What is checked

When the server requires a login, every statement on Bolt, HTTP, gRPC and Arrow Flight runs
with the signed-in user's privileges. A statement that needs a privilege the user lacks fails
with `Neo.ClientError.Security.Forbidden` (HTTP 403, gRPC `PERMISSION_DENIED`), and nothing of
it is written:

- **Database**: using a database needs `ACCESS` on it (`PUBLIC` has its home database, the
  default one); `CREATE DATABASE` needs `DATABASE MANAGEMENT`.
- **Writes**: `CREATE` needs `CREATE` on the node's labels or the relationship's type, plus
  `SET PROPERTY` for each property it sets; `DELETE` needs `DELETE`; `SET` / `REMOVE` of a
  property need `SET PROPERTY` for it; `SET` / `REMOVE` of a label need `SET LABEL` /
  `REMOVE LABEL`. `MERGE`, `FOREACH` and the `drevo.memory.*` procedures write through the
  same checks.
- **New names**: a write that brings in a label, relationship type or property key the
  database does not know yet needs `NAME MANAGEMENT` (`publisher` and up), as in Neo4j; with
  `WRITE` alone (`editor`) only the names already in use may be written. A name is known once
  a node or relationship has carried it since the database was opened. Labels and keys that a
  built-in procedure writes for itself (`ContextTrace`, `Source`, `IngestJob`, ...) need no
  `NAME MANAGEMENT`.

  ```text
  -- ed is an editor; the graph has :Bug nodes with a title.
  CREATE (:Bug {title: 'typo'})        -- allowed
  CREATE (:Feature {title: 'dark'})    -- Forbidden: the new label Feature
  MATCH (b:Bug) SET b.severity = 2     -- Forbidden: the new property key severity
  ```
- **Functions**: a user-defined function such as `apoc.text.levenshteinDistance` needs
  `EXECUTE FUNCTION` (which `PUBLIC` has for every function); built-in functions such as
  `toUpper` are always allowed. Function names match case-insensitively.
- **Schema**: `CREATE` / `DROP INDEX` need `INDEX MANAGEMENT`, constraints `CONSTRAINT
  MANAGEMENT`. `SHOW INDEXES` / `SHOW CONSTRAINTS` need only access.
- **Users, roles and privileges**: `CREATE` / `ALTER` / `DROP USER` and `SHOW USERS` need
  `USER MANAGEMENT`; the role commands and `SHOW ROLES` need `ROLE MANAGEMENT`; `GRANT` /
  `DENY` / `REVOKE` and `SHOW PRIVILEGES` need `PRIVILEGE MANAGEMENT`. Every user may run
  `SHOW CURRENT USER`, `ALTER CURRENT USER SET PASSWORD`, `SHOW USER PRIVILEGES` (their own)
  and `SHOW SUPPORTED PRIVILEGES`.
- **Procedures**: every `CALL` needs `EXECUTE PROCEDURE` (which `PUBLIC` has for every
  procedure). The two-phase-commit procedures (`drevo.tx.prepare`, which pauses every write
  until resolved, and `commitPrepared`, `rollbackPrepared`, `heuristicRollback`,
  `listPrepared`) also need `EXECUTE ADMIN PROCEDURES`, and
  `drevo.semantic.register` / `reindex` need `INDEX MANAGEMENT`.

Reads filter instead of failing, as in Neo4j:

- A node the user may not `TRAVERSE` is not matched, expanded, counted (`count(*)` included),
  returned or found by `fts.search` and the other search, vector and memory procedures. A
  relationship is hidden when its type may not be traversed or either of its nodes is hidden,
  so variable-length and shortest paths route around hidden nodes.
- A property without `READ` reads as `null`: `n.salary`, `keys(n)`, `properties(n)` and a
  returned `n` leave it out, and `WHERE n.salary > 0` or `{salary: …}` in a pattern does not
  match on it.
- `SHOW DATABASES` lists only the databases the user may access.

Roles with graph-wide grants and no graph denies (`reader`, `editor`, `admin`) skip filtering
altogether, at no measurable cost. A role with denies costs about 1.6× on a filtered scan of
20 000 nodes that hides a property on every node (`cargo bench --features auth --bench
privilege_bench`).

Still not filtered: graph algorithms (`drevo.pagerank`, …) compute over the whole graph, and
only their results are filtered; `db.labels()` / `db.propertyKeys()` list every name. `MERGE`
does not match a node the user cannot see, and so may create a second one; constraint checks
still see all data.

The REST routes outside `/cypher` serve the graph as stored, so they need privileges under
which filtering would change nothing (otherwise `403`, `Neo.ClientError.Security.Forbidden`):

| Routes | Need |
|---|---|
| `GET /export/…`, `/nodes…`, `/edges`, `/facets`, `/paths/shortest`, `POST /search/fts` | read the whole graph (no graph denies, e.g. `reader`) |
| `POST /nodes`, `/edges`, `/import/json`, `/import/graphml` | read and write the whole graph (e.g. `editor`) |
| `POST /databases`, `DELETE /databases/{name}` | `DATABASE MANAGEMENT` |
| `/storage/…`, `/config/…`, `/transactions/prepared…`, `/problems`, `/report` | `ALL DBMS PRIVILEGES` (`admin`) |

`/status`, `/auth/…`, `GET /databases`, `/metrics`, `/v1/embeddings` and the Web UI need only a
login.

A role change applies from the next statement. A server started with `DREVO_AUTH=none` checks
nothing.

### Logging in

Bolt, HTTP, gRPC and Arrow Flight clients must log in as one of these users, unless the server
runs with `DREVO_AUTH=none`:

- **Bolt**: the `HELLO` credentials, a password (`basic`) or a session token (`bearer`).
- **HTTP**: `Authorization: Basic …` or `Bearer <session token>`, or the `drevo_session` cookie
  that `POST /auth/login` sets for the Web UI, which then shows a sign-in screen. `/`, `/health`,
  `/ready`, `/status` and the Web UI's own files stay open, so health checks keep working.
  Refused requests get `401` (`429` while locked, `403` until a required password change).
- **gRPC and Arrow Flight**: an `authorization` metadata entry, `Basic …` or `Bearer <session
  token>`, on every call (see [gRPC API](#grpc-api-opt-in) and [Arrow Flight](#arrow-flight-opt-in)).
- Session tokens expire after 30 minutes unused or 12 hours in all.

Either way:

- A wrong password, an unknown user or a suspended user gets
  `Neo.ClientError.Security.Unauthorized` with the same message, and the connection closes.
- Three failed logins in a row lock the user for five seconds
  (`Neo.ClientError.Security.AuthenticationRateLimit`), even with the right password. A wrong
  current password in `ALTER CURRENT USER SET PASSWORD FROM … TO …` counts toward the same
  lock, and a locked user cannot change their password until it ends.
- A user whose password must be changed can log in but can only run
  `ALTER CURRENT USER SET PASSWORD FROM … TO …`; anything else gets
  `Neo.ClientError.Security.CredentialsExpired`.
- `SHOW CURRENT USER` and `ALTER CURRENT USER` act on the logged-in user.
- Changing a user's password, suspending or dropping the user ends their session tokens.

Without TLS, passwords and session tokens travel in clear text: turn TLS on (below) or keep
the server on a trusted network.

### Identity provider (OIDC)

drevo accepts access tokens from an OpenID Connect provider, such as Keycloak, Kanidm,
Auth0, Entra ID or Dex. A client sends the token where it would send a password:

- HTTP: `Authorization: Bearer <token>` on any request.
- Bolt: the `bearer` scheme, e.g. `neo4j.bearer_auth(token)` in the Python driver.
- gRPC and Arrow Flight: `authorization: Bearer <token>` metadata.

```bash
docker run -d --name drevo -p 8080:8080 -p 7687:7687 -v drevo_data:/data \
  -e DREVO_BOLT_PORT=7687 \
  -e DREVO_OIDC_ISSUER=https://login.example.com/realms/drevo \
  -e DREVO_OIDC_AUDIENCE=drevo \
  -e DREVO_OIDC_USERNAME_CLAIM=preferred_username \
  -e DREVO_OIDC_ROLE_MAP='drevo-admins=admin,drevo-devs=editor,staff=reader' \
  ice1x/drevo:latest
```

```python
from neo4j import GraphDatabase, bearer_auth

driver = GraphDatabase.driver("bolt://localhost:7687", auth=bearer_auth(access_token))
driver.execute_query("MATCH (t:Task) RETURN t.title")
```

drevo checks each token as follows:

1. The server fetches the provider's keys from `<issuer>/.well-known/openid-configuration`
   and caches them. A token signed with an unknown key fetches them again, at most once a
   minute, so key rotation needs no restart.
2. The signature must be RS256 or ES256 and verify against those keys. `none`, HMAC and
   other algorithms are refused.
3. `iss` must equal `DREVO_OIDC_ISSUER`, and `aud` must hold `DREVO_OIDC_AUDIENCE`.
4. `exp` must be in the future and `nbf`, if present, in the past, with 60 seconds of clock
   skew allowed.

A refused token gets the same `Neo.ClientError.Security.Unauthorized` answer as a wrong
password. The audit log records why it was refused (`login_failed`).

The provider and its key set must be served over HTTPS, except from the same machine
(`localhost`, `127.0.0.1`, `::1`).

The user is the value of `DREVO_OIDC_USERNAME_CLAIM`, and their roles come from the groups in
`DREVO_OIDC_ROLES_CLAIM` through `DREVO_OIDC_ROLE_MAP`. Everyone also has `PUBLIC`. The
roles and their privileges are the server's own: create and grant them as for local users,
and a change applies to the next statement.

Such a user has no record in `security.json`, even when a local user has the same name. Their
token never gives them that local user's roles or password. For them:

- `SHOW CURRENT USER` shows the token's name and roles.
- `SHOW USER PRIVILEGES` shows the privileges of those roles.
- `ALTER CURRENT USER SET PASSWORD` is refused: the password lives with the provider.

Local users keep working next to the provider: passwords, session tokens and the Web UI's
sign-in. A provider also makes logins required when the server was started with
`DREVO_AUTH=none`. In that case no first local user is created, and the users come from the
provider.

Typical settings:

| Provider | `DREVO_OIDC_ISSUER` | Username claim | Groups claim |
|---|---|---|---|
| Keycloak | `https://<host>/realms/<realm>` | `preferred_username` | `groups` (add the *Group Membership* mapper to the client) |
| Kanidm | `https://<host>/oauth2/openid/<client>` | `preferred_username` | `groups` |
| Auth0 | `https://<tenant>.auth0.com/` (with the trailing slash) | `sub` or `email` | a namespaced claim added by an Action, e.g. `https://drevo/groups` |

The token must be an access token whose `aud` names drevo. With Keycloak, add an
*Audience* mapper; with Auth0, request it for an API whose identifier is
`DREVO_OIDC_AUDIENCE`.

### Audit log

`DREVO_AUDIT_LOG` records security events: `off` (the default), `stdout`, or a file path. A
file gets one JSON object per line, readable by its owner only. It rotates at 10 MiB, and
five old files are kept (`audit.log.1` … `audit.log.5`).

```json
{"time":"2026-10-17T09:12:44.031Z","event":"login_failed","outcome":"failure","user":"ann","client":"10.0.0.7:51234","surface":"bolt","reason":"invalid principal or credentials"}
```

| `event` | When |
|---|---|
| `login_succeeded` | a password login (a reused session token is not logged again) |
| `login_failed`, `login_locked` | a refused login; a user locked after failed logins |
| `logout` | `POST /auth/logout` |
| `password_changed` | `ALTER USER … SET PASSWORD`, `ALTER CURRENT USER SET PASSWORD` |
| `user_changed`, `role_changed`, `privilege_changed` | the other user, role and privilege commands; `target` names what changed |
| `forbidden` | a statement, command or route refused for a missing privilege |

`surface` is `bolt`, `http`, `grpc` or `flight`, and `user` is who acted. An event never
carries a password or token. Set `DREVO_AUDIT_QUERY_TEXT=true` to add the text of a refused
statement as `query`; the text of user and role commands is never recorded. Failed logins,
lockouts and refusals are also logged at WARN, so they show in the Web UI's problem feed
(for admins) even without an audit log.

### TLS

With `DREVO_TLS_CERT` and `DREVO_TLS_KEY` set, the HTTP port serves **HTTPS**, the Bolt
port serves **`bolt+s://`**, and the gRPC and Arrow Flight ports serve gRPC over TLS (ALPN
`h2`), all with the same certificate. Plain-text clients on those ports get no answer. The Web UI's
session cookie is then marked `Secure`. The Docker image is built with TLS (Cargo feature
`bolt-tls`, pure-Rust rustls); a certificate the server cannot read stops it at startup.

```bash
docker run -d --name drevo -p 8443:8080 -p 7687:7687 \
  -v drevo_data:/data -v /etc/drevo/tls:/tls:ro \
  -e DREVO_AUTH=admin/change-me-now -e DREVO_BOLT_PORT=7687 \
  -e DREVO_TLS_CERT=/tls/cert.pem -e DREVO_TLS_KEY=/tls/key.pem \
  ice1x/drevo:latest

curl --cacert /etc/drevo/tls/cert.pem -u admin:change-me-now https://localhost:8443/auth/me
```

Drivers connect with `bolt+s://host:7687`, or `bolt+ssc://` for a self-signed certificate.
For a test certificate:

```bash
openssl req -x509 -newkey rsa:2048 -nodes -days 365 -subj /CN=localhost \
  -addext subjectAltName=DNS:localhost -keyout key.pem -out cert.pem
```

gRPC and Flight clients trust the same certificate:

```bash
grpcurl -cacert /etc/drevo/tls/cert.pem -import-path proto -proto drevo.proto \
  -H "authorization: Basic $(printf 'admin:change-me-now' | base64)" \
  -d '{"query":"MATCH (n) RETURN n.title LIMIT 3"}' \
  localhost:50051 drevo.v1.Drevo/Execute
```

```python
import pyarrow.flight as flight
cert = open("/etc/drevo/tls/cert.pem", "rb").read()
client = flight.connect("grpc+tls://localhost:8815", tls_root_certs=cert)
token = client.authenticate_basic_token("admin", "change-me-now")
table = client.do_get(
    flight.Ticket(b"MATCH (t:Task) RETURN t.title"), flight.FlightCallOptions(headers=[token])
).read_all()
```

---

### Change events (`GET /events`)

`GET /events` streams committed changes as [Server-Sent
Events](https://html.spec.whatwg.org/multipage/server-sent-events.html), so an app refreshes when
the graph changes instead of polling. Each node or relationship that a committed write creates,
changes or deletes is one event, in commit order. Work that was rolled back never appears.

```bash
curl -N 'http://localhost:8080/events?labels=Task,DEPENDS_ON'
```

```text
id: 42
event: node
data: {"op":"upsert","id":7,"uuid":"0192…","labels":["Task"],"cursor":42}

id: 43
event: relationship
data: {"op":"upsert","id":3,"uuid":"0192…","type":"DEPENDS_ON","from":7,"to":8,"cursor":43}

id: 44
event: node
data: {"op":"delete","id":8,"cursor":44}
```

An event names what changed, not its values: read them with a query. In a browser:

```js
const events = new EventSource("/events?labels=Task");
events.addEventListener("node", (e) => refresh(JSON.parse(e.data)));
events.addEventListener("lagged", () => reloadEverything());
```

The Web UI follows this stream when **Live** is ticked in its Graph panel: the overview reloads
shortly after the graph changes, once for a burst of changes. While a query or search result is
on screen it stays put and the **Refresh** button is highlighted instead. The browser remembers the
setting.

#### Named events (`drevo.events.post`)

A write can also say what happened, so clients need not work it out from the changed nodes.
`CALL drevo.events.post(name, payload)` posts a named event, once per row; the payload is any
value but a node, relationship or path. The event waits for the statement, or its explicit
transaction, to commit, then arrives as a `posted` event after the changes it committed. A failed
statement or a rolled-back transaction posts nothing.

```cypher
CREATE (i:Invoice {no: 'INV-7', status: 'approved'})
WITH i
CALL drevo.events.post('invoice_approved', {invoice: i.no}) YIELD name
RETURN i.no, name
```

```text
id: 45:1
event: posted
data: {"name":"invoice_approved","payload":{"invoice":"INV-7"},"cursor":45}
```

```js
const events = new EventSource("/events?names=invoice_approved");
events.addEventListener("posted", (e) => notify(JSON.parse(e.data).payload));
```

#### Ingest progress

Each [ingest job](#ingest-jobs) sends an `ingest` event when its state or counts change, at most
once a second per job (the latest state wins); `done` never goes down. Follow them alone with
`?names=ingest`:

```text
id: 52:3
event: ingest
data: {"jobId":"0193…","state":"running","done":12,"failed":0,"total":40,"cursor":52}
```

#### Stream options

- **Resuming.** The SSE `id` is the stream position: the change cursor, followed by `:<n>` once
  named events have been posted, where `n` counts them. After a reconnect, a client resumes from
  `?since=<id>` or from the `Last-Event-ID` header, which `EventSource` sends by itself, and misses
  nothing. `since` also takes a bare cursor from an event's data. Without either, the stream starts
  at the latest change.
- **`lagged`.** The server keeps the latest 10 000 changes and 10 000 named events for resuming;
  named events are kept in memory only. An older position, or one from before a restart, gets a
  `lagged` event carrying the current cursor: reload, then follow from there.
- **`labels`** keeps nodes with any of the listed labels and relationships of any of the listed
  types. A deletion carries only the id, because what was deleted is gone, so it passes `labels`.
  Deleting a node removes its relationships with it, without an event for each of them.
- **`names`** keeps the named events with any of the listed names. Naming one kind (`labels` or
  `names`) leaves the other out unless it is named too: `?names=invoice_approved` carries only
  those events, `?labels=Invoice&names=invoice_approved` both.
- **`db`** follows another database than the default: `?db=erp`.
- **Logins.** With logins required, the stream needs a login like any other route. It also leaves
  out the nodes and relationships the user may not traverse.

### Graph-RAG context (`POST /rag/context`)

`POST /rag/context` answers "what does the graph know about this question?" with text ready for an
LLM prompt, within a token budget. It runs [`drevo.rag.context`](cypher-reference.md#graph-rag-retrieval)
and returns its row as one JSON object, for clients that do not speak Cypher.

```bash
curl -s http://localhost:8080/rag/context \
  -H 'content-type: application/json' \
  -d '{"query": "panic before the team meeting", "config": {"label": "Entry", "format": "triples", "tokenBudget": 800}}'
```

```json
{
  "text": "Monday shift | Entry | Panic before the team meeting, heart racing.\nMila | Person | Keeps a mood journal\nMila | WROTE | Monday shift\n",
  "tokens": 34,
  "format": "triples",
  "nodeIds": [2, 1],
  "relIds": [1],
  "truncated": false,
  "mode": "hybrid",
  "traceId": null
}
```

With `"session"` (or `"trace": true`) in `config`, the call records a
[context trace](cypher-reference.md#context-traces) and `traceId` is its id; that is a write, so
the user then also needs the `CREATE` privilege.

- **Body.** `query` (required) is the question; `config` is the `drevo.rag.context` config map
  (every key optional); `db` names another database than the default; `timeoutMs` stops the call
  after that many milliseconds, like `timeout_ms` on `POST /cypher` (`0` or absent: no limit of
  its own; the server's `DREVO_QUERY_TIMEOUT_MS` still caps it).
- **Errors.** A missing `query`, a `timeoutMs` that is not a whole number ≥ 0, a config that is not
  a map, an unknown config key or a bad value is a `400` whose `error` names the key. An unknown
  `db` is a `404`.
- **Logins and privileges.** The route runs as the signed-in user, exactly like `POST /cypher`: it
  needs `EXECUTE PROCEDURE` on `drevo.rag.context` and access to the database (a `403` with
  `Neo.ClientError.Security.Forbidden` otherwise), and it leaves out the nodes and relationships
  the user may not read.
- **Time limit.** `DREVO_QUERY_TIMEOUT_MS` applies as to any statement, and `timeoutMs` can only
  shorten it; a context that takes longer is a `400` saying which limit it exceeded.
- **Embeddings.** With an embeddings upstream configured and a `label` given, seeds come from BM25
  and embedding similarity together (`mode: "hybrid"`); without one, from BM25 alone
  (`mode: "fts"`).

## 8. Replication & streaming (substrate)

These Phase 15 subsystems are **always-compiled library substrate** - the event/log/role model
and the seams to plug in transports - but are **not yet wired into the running server CLI**.
A deployment integrates them programmatically. The guide is honest about that so you don't go
looking for a config flag that isn't there.

### Replication ([`src/replication/`](https://github.com/ice1x/drevo/tree/main/src/replication))

A Write-Ahead-Log-based MAIN/REPLICA model. A `Primary<B>` wraps a `StorageBackend`, tees every
write into a `WriteAheadLog` stamped with a monotonic `Lsn`, and returns the assigned LSN. A
read-only `Replica<B>` replays the log in LSN order, enforcing strict ordering and gap
detection. It ships no network transport - you stream the log delta over Bolt, HTTP long-poll,
or an in-process channel.

### Streaming ingestion ([`src/streaming/`](https://github.com/ice1x/drevo/tree/main/src/streaming))

A transport-agnostic, broker-grade ingestion engine. An `IngestConsumer` drives a `StreamSource`
(Kafka / NATS / HTTP long-poll / CDC, behind a trait) into an `IngestSink` (a live `Drevo`
handle, behind a trait), polling batches, decoding `IngestEvent`s addressed by producer-owned
keys, applying them idempotently (last-writer-wins), committing offsets, and dead-lettering
un-ingestable messages. Re-delivery after a crash converges on the identical graph.

### CDC from PostgreSQL ([`src/streaming/cdc.rs`](https://github.com/ice1x/drevo/tree/main/src/streaming/cdc.rs))

Decodes a Postgres logical-replication feed in the **wal2json** format and maps row changes into
streaming `IngestEvent`s via a declarative `SchemaMap`: a row's primary key becomes a namespaced
node key, columns map to `title` / `body` / `properties`, and declared foreign keys become
edges. drevo bundles **no** Postgres driver - supply the replication-slot connection and feed
the bytes in.

---

## 9. Operational quick reference

```bash
# Health
curl -sf http://localhost:8080/health      # liveness
curl -sf http://localhost:8080/ready       # readiness
curl    http://localhost:8080/status | jq  # version + uptime

# Metrics
curl -s http://localhost:8080/metrics | grep '^drevo_'

# Storage bloat (physical vs. logical, #253 slice 1)
curl -s http://localhost:8080/storage/bloat | jq
python -m drevo bloat /data/drevo.redb

# Backup (physical, online) and restore
curl -X POST http://localhost:8080/admin/backup -H 'content-type: application/json' -d '{}'
drevo-server restore --from /data/backups/<name> --to /data-restored

# Read-only: one database, or the whole server
curl -X POST http://localhost:8080/cypher -H 'content-type: application/json' \
     -d '{"query": "ALTER DATABASE erp SET ACCESS READ ONLY"}'
DREVO_READ_ONLY=true drevo-server

# Full-graph export / import (JSON)
curl -s http://localhost:8080/export/json > graph.json
curl -X POST http://localhost:8080/import/json -H 'content-type: application/json' \
     -d "{\"dump\": $(cat graph.json)}"
```
