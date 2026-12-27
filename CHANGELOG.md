# Changelog

All notable changes to drevo are recorded here. This complements the git
history and the in-repo issue tracker; format loosely follows
[Keep a Changelog](https://keepachangelog.com/).

## [Unreleased]

### Added

- **A benchmark on the Pokec social network** (issue #994).
  `benches/pokec_bench.rs` loads SNAP's Pokec network (1.6M users, 30.6M
  friendships) at chosen sizes and prints the memory and build time of the
  property index that serves range queries, the time to load and to open the
  store in memory and on disk, the heap of the open server, and p50 / p95 /
  p99 of a fixed read mix. `docs/benchmarks.md` has the recipe and a
  reference run on 100,000 and 1,000,000 users.

- **Reusing the ids of deleted records on request: `CALL
  drevo.storage.vacuum()`** (issue #975, phase 5 of
  `docs/rfc-page-store.md`). A database still hands out each id once; an
  administrator's vacuum makes every id below the last one that names no
  record reusable, lowest first, and raises the database's id epoch, which
  it returns with the counts of node and relationship ids freed, and logs a
  warning. Live records keep their ids. It runs only while no other
  transaction is open or prepared, compacts the log first and keeps the
  free ids in `<log>.ids` (sealed on an encrypted store, carried by
  backups); an id taken and freed again waits for the next vacuum, across a
  crash too. `CALL drevo.storage.ids()` reads the epoch and the ids left.
  In drevo-core: `NativeGraph::vacuum_ids`, `reusable_ids` and `id_epoch`.
- **Relationships on disk for the server: `DREVO_RELATIONSHIPS`,
  `CREATE DATABASE ... OPTIONS {relationships: ...}` and the Web UI**
  (issue #973, phase 4 of `docs/rfc-page-store.md`). A database with its
  values on disk (`DREVO_STORAGE=disk` or `OPTIONS {storage: 'disk'}`) now
  keeps its relationships and neighbour lists in `<log>.rels` and
  `<log>.adj` by default: on a graph of 452,000 relationships the heap of
  the open database is 20.5 MB instead of 60.2 MB, and a walk over the
  neighbours of every node takes 0.10 to 0.12 s instead of 0.03 s.
  `DREVO_RELATIONSHIPS=memory` keeps them in memory, as before; the setting
  applies to databases created before it too, since nothing is converted
  (the next compaction writes the files, and removes them under `memory`),
  and an earlier version opens the database as it is.
  `CREATE DATABASE <name> OPTIONS {storage: 'disk', relationships: 'memory'
  | 'disk'}` keeps one database's choice in its `storage.json` whatever
  `DREVO_RELATIONSHIPS` says later; `relationships` comes with
  `storage: 'disk'`, so `storage.json` always names the storage and an
  earlier server still reads it. `POST /databases` takes `storage` and
  `relationships`, and `GET /databases` reports each database's `layout`
  (`{"storage": "disk", "relationships": "disk"}`). The Web UI's New
  database button opens a dialog with the name, the storage and the
  relationships instead of a name prompt, the picker shows the new
  database once created, and the Storage panel shows the active database's
  layout. Library: `NativeService::set_default_relationships`,
  `default_relationships` (on disk unless changed) and `open_with_layout`;
  `DatabaseLayout`, `DatabaseRelationships` and
  `DatabaseRegistry::create_with_layout`. `scripts/drevo-restart.sh`
  forwards `DREVO_RELATIONSHIPS`.

- **Neighbour lists on disk in a store file** (issue #971, phase 3 of
  `docs/rfc-page-store.md`). With `Relationships::Disk`, every compaction
  also writes `<log>.adj`: each node's outgoing and incoming lists, in the
  order the graph keeps them (kind, then neighbour), 20-byte entries in
  8 KB pages behind an index of 16-byte records by node id, every page with
  a SHA-256. The graph reads a node's lists through the value cache, usually
  from one page; a list changed after the compaction is copied into memory
  and changed there until the next one. The lists are written before the
  new log replaces the old one, so a page that cannot be read fails the
  compaction with the old log in place. A relationship then keeps 17 bytes
  in memory (its version stamp) instead of 59. On the #927 graph at scale 4
  (452,000 relationships, cache 128 MB) the heap of an open database is
  20.5 MB instead of 60.2 MB with relationships in memory; it opens in
  0.52 s; a fan-out from every node takes 0.10 to 0.12 s instead of 0.03 s,
  a two-hop walk from a quarter of the nodes 0.08 s instead of 0.07 s, and
  a compaction about the same 3.1 s; the file takes 19 MB. A restore
  removes a neighbour store left in the target directory. No new API: the
  same option as phase 2, still library only.

- **Relationships on disk in a store file** (issue #969, phase 2 of
  `docs/rfc-page-store.md`). A graph opened on disk with
  `Relationships::Disk` keeps, after a compaction, every relationship in
  `<log>.rels`: one 40-byte record per relationship id (its two ends, its
  kind, its weight and where its values are in the log), in 8 KB pages with
  a SHA-256 each, read through the value cache, the same budget as the
  values. What is written after the compaction stays in memory on top of
  the file until the next one; a snapshot keeps reading the file it was
  taken from. A relationship then keeps 59 bytes in memory instead of 100
  (its entries in the neighbour lists of both ends and its version stamp).
  On the #927 graph at scale 4 (452,000 relationships) the heap of an open
  database is 41.8 MB instead of 60.2 MB; it opens in the same 0.6 s,
  neighbour fan-out takes the same time, reading relationships with their
  values from cold pages about 40% longer, and a compaction 0.4 s longer
  (3.2 s). The file is rebuilt by every compaction from the log, which
  stays the source of truth: a file that does not match the log or does
  not check is not used, and an older version opens the database as
  before. An encrypted database keeps its relationships in memory, as it
  keeps its indexes. A restore removes a store left in the target
  directory. The server does not use it yet: its options come in phase 4.
  - drevo-core: `Relationships`, `NativeGraph::open_durable_with_layout`
    and `NativeGraph::relationships` are new.

- **The value cache of databases on disk is sized to the data** (issue
  #942). Without `DREVO_VALUE_CACHE_MB`, each database that opens on disk
  counts how much its values take when read back, and the one cache holds
  a quarter of that total over every database open on disk, never less
  than 64 MB; a database that closes takes its share out again. Before,
  the cache was 64 MB whatever the size of the data. A quarter keeps disk
  storage what it is for, less memory: a cache that held every value would
  take what memory storage takes, so a workload that reads most of its
  values over and over is still slower on disk than in memory. With
  `DREVO_VALUE_CACHE_MB` set, the budget is that size, as before.
  - drevo: `Config::value_cache_mb` and `StorageConfig::Disk::cache_mb`
    are `Option<u64>` (`None` = sized to the data);
    `StorageConfig::DEFAULT_CACHE_MB` is replaced by `CACHE_FLOOR_MB` (64)
    and `CACHE_DATA_PERCENT` (25); `StorageConfig::value_cache`,
    `native_service::value_cache_sized_to_data` and
    `NativeService::set_disk_cache` are new;
    `NativeService::set_disk_cache_bytes` is removed.
  - drevo-core 0.3.1: `ValueCache::sized_to_data(floor_bytes, percent)`
    and `NativeGraph::disk_value_bytes` are new; `ValueCacheStats::capacity`
    is the budget at the moment of the call.

- **A database keeps its record values where it was created to** (issue
  #927). `CREATE DATABASE roads OPTIONS {storage: 'memory'}` keeps a
  database whole in memory on a server with `DREVO_STORAGE=disk`, and
  `OPTIONS {storage: 'disk'}` puts one on disk on a server in memory. The
  choice is kept in `storage.json` next to the database's log and holds
  after a restart, whatever `DREVO_STORAGE` says then; a database created
  without it follows `DREVO_STORAGE`. Every database on disk shares one
  cache of `DREVO_VALUE_CACHE_MB` megabytes, now read on a server in memory
  too; reads of a database in memory never go through it. An unknown option
  or storage is refused (HTTP 400, Bolt `ArgumentError`) and creates
  nothing. `NativeService::open_with_storage`,
  `NativeService::disk_storage`, `DatabaseRegistry::create_with_storage` and
  `DatabaseStorage` are new.

- **Opening a database on disk reads one record at a time** (issue #927).
  Every index built on open (labels, properties, full-text, text, path and
  point indexes) now visits the records one at a time instead of taking
  them all at once, so a database on disk no longer holds every value in
  memory while it opens: on the timetable of #927 the process peaks at
  84 MB while opening, against 354 MB in memory. In drevo-core:
  `NativeGraph::for_each_node` and `NativeGraph::for_each_edge`.

- **Full-text indexes on disk with `DREVO_STORAGE=disk`** (issue #927).
  The node and relationship full-text indexes of a database on disk keep
  their postings in a file next to the log, rebuilt on open and removed on
  close, and hold only up to 1 MB of unmerged changes in memory. Searches
  answer as before. On a knowledge graph of 4,696 notes with long texts the
  heap after opening goes from 258 MB to 92 MB (64 MB of it the value
  cache). In drevo-core: `NativeFtsIndex::on_disk`,
  `NativeFtsRelIndex::on_disk` and `NativeGraph::disk_index_path`.

- **Record values on disk: `DREVO_STORAGE=disk`** (issue #927). A
  database keeps its ids, kinds, links and indexes in memory and leaves the
  values of its records (properties, titles, bodies) in its write-ahead log,
  read back through one cache shared by every database
  (`DREVO_VALUE_CACHE_MB`, 64 by default). On a 99,000-hop timetable the
  heap after writing goes from 256 MB to 75 MB, and after a restart from
  261 MB to 147 MB with the cache full. In drevo-core:
  `NativeGraph::open_durable_with_storage` and `Storage::Disk(ValueCache)`.
  A transaction no longer fails with a conflict when the only change since
  it began was a compaction of the log.

- **Entity extraction without a chat model: `engine: 'local'`** (issue
  #902). `drevo.extract.entities`, `drevo.extract.ingest` and ingest jobs
  take `engine: 'local'`: the entity mentions are found by a GLiNER span
  model (multi v2.1, multilingual) on the server's CPU, with any list of
  `types`, as exact character spans; overlapping spans keep the higher
  score. `ingest` with the local engine writes mentions only unless
  `facts: true`, which asks the chat model for the facts of each passage and
  tells it the entities already found. Without a model the call fails
  naming `DREVO_NER_MODEL_DIR`; `drevo.extract.status()` adds `engines` and
  `nerModel`. The model is read from `DREVO_NER_MODEL_DIR` at startup and
  never downloaded; the `ner-local` feature needs Rust 1.94 and is in the
  published image, without a model. `engine: 'llm'` stays the default.

- **Node similarity and link prediction** (issue #906).
  `CALL drevo.similarity.neighbours([config]) YIELD node1, node2,
  similarity` gives, for each node, the nodes most alike it by their
  neighbours (`jaccard`, `overlap` or `cosine`, weighted by a relationship
  property when one is named), with `topK`, `similarityCutoff`, `labels`,
  `relationshipTypes` and `direction`. `CALL drevo.linkprediction.score(a,
  b[, config]) YIELD score` scores how likely a relationship between two
  nodes is (`commonNeighbours`, `adamicAdar`, `resourceAllocation`,
  `preferentialAttachment`, `totalNeighbours`), and
  `drevo.linkprediction.top` returns the best pairs not yet linked, leaving
  out pairs joined by an `exclude` type such as a reviewer's `NOT_LINKED`.
  The scores follow Neo4j GDS; all three only read and see the graph as
  the signed-in user may.

- **Structural node embeddings: FastRP** (issue #907).
  `CALL drevo.embed.fastrp([config]) YIELD node, embedding` gives every node
  a vector from the structure of the graph, with no language model: nodes
  whose neighbourhoods overlap two or three hops out get vectors that point
  the same way. `CALL drevo.embed.fastrp.write(config) YIELD nodesWritten,
  dimension, writeProperty` writes them to a node property that
  `drevo.vector.query` and `CREATE VECTOR INDEX` search like any embedding.
  The config takes `dimension` (128), `iterationWeights`,
  `normalizationStrength`, `nodeSelfInfluence`, `randomSeed`, `labels`,
  `relationshipTypes`, `direction`, `weightProperty` and numeric
  `featureProperties`; the same seed gives the same vectors. It runs on one
  CPU core in time linear in the relationships.

- **A text embedder inside the server** (issue #901). A server built with
  the new `embeddings-local` feature (the published image has it) loads a
  sentence-embedding model from `DREVO_EMBEDDINGS_LOCAL_DIR` at startup and
  runs it on CPU, so semantic search, auto-embed, reindex, the vector leg
  of hybrid search, graph RAG and `POST /v1/embeddings` work with no
  upstream and no API key. BERT models with CLS or mean pooling fit, such
  as `intfloat/multilingual-e5-small` (384 dimensions; set
  `DREVO_EMBEDDINGS_LOCAL_PREFIX='query: '`) or `cointegrated/rubert-tiny2`
  (312). Nothing is downloaded. With both an upstream and a local model
  configured, `DREVO_EMBEDDINGS_BACKEND` (`upstream` or `local`) must say
  which serves, else the server does not start. `drevo.semantic.info`
  gains a `backend` column, and `drevo.semantic.reindex` now hands the
  embedder up to 32 texts per call. On an Apple M1 Max under load,
  e5-small answered a query in 62 ms and embedded 43 passages a second;
  rubert-tiny2 took 3.4 ms and 255 passages a second.

- **Rerank of hybrid search by a cross-encoder** (issue #900).
  `drevo.search.hybrid`, `drevo.search.hybridRelationships` and the
  graph-RAG procedures take `rerank: true` (or `{top, property}`): the
  question and the text of the top fused candidates go to a cross-encoder
  that reads them together, and the candidates are reordered by its scores,
  reported in a new `rerankScore` column. The text is the one the semantic
  target embeds, a named property, or a node's title and body.
  `drevo.rag.evaluate` gains the strategy `'hybrid+rerank'` to measure the
  effect on a gold set. The model runs on CPU inside the server: a build
  with the new `rerank-local` feature (the published image has it; the
  feature needs Rust 1.94) loads an XLM-RoBERTa cross-encoder such as
  `cross-encoder/mmarco-mMiniLMv2-L12-H384-v1` from
  `DREVO_RERANK_MODEL_DIR` at startup and never downloads one. With nothing
  configured, searches are unchanged and `rerank: true` says what to set.
  On an Apple M1 Max, 20 passages took 0.6 s and 50 took 1.6 s.

- **Entity resolution: a rejected pair is not offered again** (issue #899).
  `CALL drevo.entity.reject(a, b) YIELD a, b, created` records that two
  nodes are not the same thing, as one `NOT_SAME_AS` relationship between
  them. `drevo.entity.candidates` leaves such a pair out, whichever way the
  relationship points, and `drevo.entity.merge` refuses to fold the two
  together unless the config says `force: true`. When one of the two is
  merged into a third node the rejection moves to that node, one per pair.
  Deleting the relationship brings the pair back.

- **Entity resolution: a pair score learned from the graph's own review**
  (issue #899). `CALL drevo.entity.fit(label[, config]) YIELD positives,
  negatives, accuracy, features, coefficients, intercept` fits a logistic
  regression to the pairs reviewers merged (`:Alias` nodes) and rejected
  (`NOT_SAME_AS`), over five features of two names (the name score,
  Jaro-Winkler, shared words in any order, the length ratio and differing
  initials), and stores it on one `:EntityModel` node per label.
  `drevo.entity.candidates` with `scorer: 'learned'` scores pairs with it,
  with a default threshold of 0.5 and reasons naming what each feature
  added. The fit is deterministic and needs `minExamples` (5) pairs of each
  kind. The default scorer is unchanged.

- **Graph-RAG: a learned scope decider for `scope: 'auto'`** (issue #903).
  `CALL drevo.rag.fitScope(examples[, config]) YIELD local, global,
  dimension, embedder, accuracy` fits a logistic regression over the
  embeddings of questions labelled local or global, given as `{query,
  scope}` maps or read from the context traces a reviewer marked with
  `wrongScope`, and stores it on one `:ScopeModel` node per embedding model
  and dimension. `drevo.rag.context` and `drevo.rag.retrieve` with
  `scopeDecider: 'learned'` let it pick the scope from what the question
  means, where the rules look at its first words and its best match; with
  no model for the server's embedder, or no embedder, the rules decide. Both
  procedures, and a context trace, report the new `decider` column
  (`'rules'`, `'learned'`, or `null` for a named scope), and
  `drevo.rag.evaluate` gains the strategies `'rag-auto'` and
  `'rag-auto-learned'` to compare the two on a gold set. The default is
  unchanged. The logistic regression is now shared with
  `drevo.entity.fit`, whose results stay the same.

- **Cypher: small pieces of Neo4j 5** (issue #870). Functions `nullIf(a, b)`,
  `valueType(x)`, `char_length(s)` / `character_length(s)`,
  `btrim(s[, chars])` and `normalize(s[, form])`; the `||` operator, which
  joins two strings or two lists; `exists(pattern)`, the function form of a
  pattern predicate (`exists(n.prop)` is refused with what to write
  instead); and `COLLECT { MATCH ... RETURN expr }`, the list of `expr` over
  the matches for each row. `normalize` adds the `unicode-normalization`
  crate.

- **drevo-py: read-only statements and time limits** (issue #853).
  `Drevo.execute(..., access="read", timeout_ms=...)` and
  `Drevo.begin(access="read", timeout_ms=...)` give embedded drevo the rules
  a server gives Bolt's `mode: "r"` and `tx_timeout`: a write, a schema change
  or a procedure with outside effects raises `drevo.AccessModeError` before
  it runs, and a statement or transaction past its limit stops with
  `QueryTimeoutError` and is rolled back. In Rust,
  `NativeService::client_deadline(limit)` returns a `ClientDeadline` whose
  `run` bounds every statement run inside it.

- **Cypher: `CALL { ... }` subqueries** (issue #865). A subquery runs once
  for each incoming row: `CALL (p) { MATCH (p)-[:WROTE]->(post) RETURN
  post.title AS latest ORDER BY post.created_at DESC LIMIT 1 }` gives the
  latest post of each person. The body imports outer variables through the
  list after `CALL` (`(*)` for all) or a leading `WITH`, may be a `UNION`,
  and may write (`CALL { WITH t SET t.reviewed = true }`). A row the body
  returns nothing for is dropped; a body without `RETURN` passes the rows
  through. A write inside a subquery is refused in a READ session before
  anything runs. `IN TRANSACTIONS` parses and is refused by name.

- **Cypher: `WHERE` inside a node or relationship pattern** (issue #867).
  `MATCH (p:Person WHERE p.age > 28)` and
  `MATCH (a)-[r:KNOWS WHERE r.since > 2020]->(b WHERE b.age > a.age)` filter
  while the pattern is matched; the predicate may use its own variable and
  the variables bound before it. It works in `OPTIONAL MATCH`, pattern
  comprehensions, `EXISTS { }` and `COUNT { }`, and is refused by name in
  `CREATE`, `MERGE` and on a variable-length relationship.
- **Cypher: `EXPLAIN` and `PROFILE`** (issue #868). `EXPLAIN <statement>`
  checks the statement and returns how it would run as a table of steps
  (`step`, `operator`, `details`) without running it: whether a pattern
  starts from the property index (`NodeIndexSeek ... by name`), a label
  scan or every node, then each expand, filter, aggregation, sort and
  write. It reads, writes and calls nothing, so it is allowed in a READ
  session and safe for a statement that would call a model. `PROFILE
  <statement>` runs the statement and returns the same steps with the rows
  each clause left and the time it took (`rows`, `ms`), in place of the
  statement's own rows. A variable no clause has bound is reported by
  `EXPLAIN` without a run (`drevo::cypher::scope::unbound_variable`).

- **Web UI: show or hide relationships by type** (issue #858). Under the
  label chips, a "Relationships" row has one chip per relationship type on
  the canvas, with its count, most common first. A click hides the edges of
  that type; a second click shows them again. The nodes stay where they are.
  The hidden types are kept when the canvas is redrawn and cleared when
  another database is picked.
- **Cypher: dates, datetimes and durations** (issue #866).
  `date('2026-11-27')`, `datetime('2026-11-27T10:00:00+02:00')` and
  `duration('P1DT2H')` are values of their own kind, built from a text or a
  map (`date({year, month, day})`, `datetime({epochMillis})`,
  `duration({days, hours})`). They have components (`.year`, `.dayOfWeek`,
  `.epochMillis`, `.months`), compare and sort as moments in time, and a
  duration shifts a date or a datetime (`date() - duration('P7D')`).
  `duration.between(a, b)`, `duration.inMonths`, `duration.inDays` and
  `duration.inSeconds` give the time between two of them. A property stores
  a temporal value as its ISO 8601 text and a client receives that text, as
  before for `datetime()`; a comparison with a stored text reads it as a
  value, so `WHERE e.created_at >= datetime() - duration('P7D')` works on
  existing data. `datetime()` is now a datetime, not a text: `datetime().year`
  is the year (it was `null`) and `datetime() + 1` is an error (it was the
  text with `1` added); text functions still take it as its text. Named time
  zones, `time`, the `local` types and `truncate` are not supported.

- **Cypher: schema procedures, `SHOW PROCEDURES` and `SHOW FUNCTIONS`**
  (issue #869). `db.schema.nodeTypeProperties()` and
  `db.schema.relTypeProperties()` return each property of every label set
  and relationship type with its value types and whether every element has
  it; `db.schema.visualization()` returns the labels and which relationship
  types join them; `dbms.components()` returns the server's name, version
  and edition. `SHOW PROCEDURES` lists every procedure of the build with
  its mode (`READ` / `WRITE`) and output columns, `SHOW FUNCTIONS` every
  built-in function with its category. All of them are reads. The schema
  procedures read every node and relationship once per call.

- **`drevo.path.timetable`: `arriveBy` - be there by a time, leave as late
  as possible** (issue #776). `arriveBy` (seconds after midnight of the query
  date) replaces `departAt`; giving both, or neither, is refused. Each row is
  a journey that leaves later than every journey with fewer transfers, the
  latest first; `arriveAt` is the real arrival, `maxDuration` bounds
  `arriveBy − departAt`, and transfer time, footpaths, `maxWalk` and `days`
  mean the same as with `departAt`. The search is the forward one run on the
  timetable seen in a mirror of time (every hop from its end stop to its
  start stop, times negated), so both directions share one implementation;
  on random networks it agrees with a brute-force search for every number of
  transfers. Rust API: `drevo::timetable::latest_departures`,
  `NativeService::timetable_arrive_by`.
- **`drevo.rag.evaluate` / `drevo.rag.evaluateSummary`: does the graph help
  on this corpus?** (issue #790). Given questions and the nodes their context
  should hold (`{query, expected: [id | {name, label}]}`, a name matching a
  node's `name` or `title` exactly, or `{query, traceId}` to compare against
  what a context trace included), each strategy -
  `'vector'` (embedding top-k, the baseline), `'fts'`, `'hybrid'`,
  `'hybrid+expand'` (nearest first) and `'rag'` (the full pipeline with
  Personalized PageRank) - writes its context within one shared
  `tokenBudget` and is scored on what fits: `hit`, `recall`, `precision`,
  `mrr`, `tokens`, `durationMs`, `nodeIds`, plus `recallRetrieved` before the
  budget cut. The summary averages per strategy with `p50Ms`/`p95Ms`. Read
  only (no trace is recorded); unresolved expectations, an unknown or
  unavailable strategy (`'rag-global'` without community summaries,
  `'vector'` without an embedder or a `label`) fail with an error naming them. `examples/rag_eval.rs` prints the
  summary for a store and a JSONL gold set as a markdown table, and
  `benches/rag_retrieve_bench.rs` times each pipeline stage on a GraphML copy
  of real data - numbers in `docs/benchmarks.md` ("Graph-RAG pipeline").
- **Community summaries: `drevo.community.summarize([config]) YIELD
  community, size, summary, keywords, mode`, `drevo.community.query(query,
  k[, config])`, `drevo.community.of(node)`, `drevo.community.stale()`, and
  `scope: 'local' | 'global' | 'auto'` in `drevo.rag.context` /
  `drevo.rag.retrieve`** (issue #789). `summarize` partitions the graph
  (Louvain with `resolution`, or `'wcc'`; bookkeeping labels left out unless
  `labels` says otherwise; `relTypes`) and writes `(:Community {id, layer,
  size, modularity, summary, keywords, mode, computed_at, member_ids_hash})`,
  `MEMBER_OF {layer, rank}` from each member (rank = PageRank inside the
  community) and `RELATED_COMMUNITY {weight}` between linked communities;
  `replace` recomputes a `layer`, layers coexist. Summaries are extractive -
  the best-ranked members by label (`maxMembers`), ten keywords and the three
  most frequent relationship types, deterministic, within `tokenBudget` -
  for communities of at least `minSize`; `mode: 'llm'` reports that no chat
  model is configured and `'auto'` writes extractive summaries;
  `async: true` is refused. `query` ranks a layer's communities by BM25 over
  their summaries fused with the vector leg when they are embedded
  (`drevo.semantic.register('Community', 'summary', 'embedding', 'auto')`).
  `stale` reports communities whose member set changed. In
  `drevo.rag.context` / `drevo.rag.retrieve`, `scope: 'global'` builds the
  context from the best-matching communities' summaries and then their
  members of the `communityLayer` (default `'default'`); `'auto'` picks
  global when the search finds no seed, for an overview question
  (`globalHint`), or - when both search legs ran - for a weak best seed
  (`globalThreshold`, 0.02). Both procedures, `POST /rag/context` and
  context traces gain a trailing `scope`. Each community stores the
  `labels`/`relTypes` it was computed with (`config`), which `stale` reuses;
  `summarize` always runs as one transaction. `Community` is
  now one of the default `excludeLabels` of the local scope.

- **Durable ingest jobs: `drevo.ingest.submit(items, config)` loads a whole
  book in the background** (issue #788). The job is stored in the graph -
  `(:IngestJob {id, state, total, done, failed, priority, config, …})
  -[:HAS_ITEM]->(:IngestItem {seq, state, attempts, next_attempt_at,
  last_error, text, offset, length})`, and `(:IngestItem)-[:PRODUCED]->(:Chunk)`
  once written - so it survives a restart: items left `running` are queued
  again when the database opens. A scheduler per database runs each item as
  a `drevo.extract.ingest` of its passage in one transaction, at most
  `DREVO_INGEST_WORKERS` (2) items at once server-wide and a job's
  `concurrency`, highest `priority` first. A rate limit, timeout, `5xx` or
  lost connection is retried after `DREVO_INGEST_RETRY_BASE_MS × 2^attempts`
  (2 s base, 5 min cap, jitter) up to `maxAttempts`
  (`DREVO_INGEST_MAX_ATTEMPTS`, 5); another `4xx`, a malformed answer after
  the built-in retry or a refused call makes the item `dead` at once. A job
  ends `done`, `failed` (only dead items left; an ERROR in the problem feed)
  or `cancelled`. `drevo.ingest.status`, `list` and `errors` read jobs;
  `pause`, `resume`, `cancel`, `retryFailed` (dead → queued, fresh attempts)
  and `purge` (drop a finished job's items) need write privileges. Progress
  arrives as `ingest` events on `GET /events` (at most one a second per job)
  and in `drevo_ingest_items_total{state}` / `drevo_ingest_jobs_active`. The
  chat client now sends concurrent calls concurrently, and an upstream
  `4xx` other than 408/429 is no longer treated as transient
  (`LlmError::Status`, `ExtractError::Refused`, `is_retryable()`). A Web UI
  view of the jobs is not part of this change.

- **Context traces: `drevo.rag.context` with a `session` (or `trace: true`)
  records what went into the context** (issue #784). A `:ContextTrace` node
  holds the question, the returned text, its tokens and budget, the search
  mode, seed/node/relationship counts, `durationMs` and the effective config
  as JSON; `INCLUDED {rank, distance, seedScore, pprScore, tokens}` links the
  nodes written (their tokens sum to the trace's), `SKIPPED {rank, reason:
  'budget' | 'maxNodes'}` the nodes retrieved but left out, and
  `INITIATED_BY` the session's newest message. `traceId` (also in
  `POST /rag/context`) is its id. `drevo.rag.traces(session, limit)` lists
  them newest first, `drevo.rag.explain(traceId)` returns the nodes by rank
  with their status, `drevo.rag.replay(traceId)` re-runs the stored config on
  today's graph and reports whether the text `changed` (recording nothing),
  and `drevo.rag.pruneTraces(olderThan)` (`EXECUTE ADMIN PROCEDURES`) deletes
  older traces; `DREVO_RAG_TRACE_RETENTION_DAYS` runs it at startup and every
  24 hours. Recording is a write and needs `CREATE`; without `session` or
  `trace` the call stays read-only. Search hits that are hidden from the
  user or carry an excluded label (messages, traces of the same question)
  no longer take the places of the `k` seeds of `drevo.rag.*`.

- **LLM extraction inside the database: `drevo.extract.entities(text[,
  config])`, `drevo.extract.facts(text[, config])`, `drevo.extract.ingest(text,
  config)`, `drevo.extract.chunks(text[, config])` and
  `drevo.extract.status()`** (issue #786). A text is cut into passages
  (`chunkChars`, 1500, at paragraph / sentence / word boundaries, 10 %
  overlap, character offsets) and each is sent to an OpenAI-compatible chat
  endpoint asking for one JSON object of entities and facts, each quoting the
  passage verbatim with its character offset. Every quote is located in the
  passage before it is used - moved to its nearest place when the offset is
  wrong, whitespace differences repaired, dropped and counted in `skipped`
  when the passage does not contain it - so invented quotes never reach the
  results or the graph. A non-JSON answer is asked for once more, then the
  call fails. Config: `types` (POLE+O by default, extra types allowed),
  `relations` (allow-list, upper-snake-cased), `schemaHint`, `language`,
  `model`, `minConfidence` (0.5), and for `ingest` `source` (required),
  `session`, `resolve` (`'exact'` or `'fuzzy'`, as `rememberEntity` resolves)
  and `dryRun`. `ingest` writes in one transaction,
  through the long-term memory procedures: the `:Source`, its `:Chunk`s
  (`<sourceId>#<order>`, `FROM` + `NEXT`), each entity with
  `MENTIONED_IN {offset, length, surface}`, and each fact (non-exclusive)
  with `source_id, chunk_id, quote, offset, length`; re-ingesting changes
  nothing. Called from an `afterAsync` `apoc.trigger`, it extracts every new
  document after its commit. The endpoint is `DREVO_EXTRACT_UPSTREAM /
  _MODEL / _API_KEY` (each defaulting to its `DREVO_TEXT2CYPHER_*` twin; the
  text-to-Cypher key is only reused for the same upstream) with
  `DREVO_EXTRACT_TIMEOUT_MS` (60000), settable at runtime through `GET`/`POST
  /config/extract` and kept in `extract_config.json` (sealed when encrypted,
  part of a server backup). Needs the `embeddings-proxy` build feature; without
  an endpoint the procedures report a capability error naming
  `drevo.extract.status()`. The chat client of `drevo.cypher.fromText` is now
  shared as `drevo::llm` (`ChatCompleter`); text-to-Cypher behaves as before.

- **Graph-RAG in one call: `drevo.rag.context(query[, config]) YIELD text,
  tokens, format, nodeIds, relIds, truncated, mode, traceId`,
  `drevo.rag.retrieve(query[, config]) YIELD node, seedScore, distance,
  pprScore, rank, via, truncated` and `POST /rag/context`** (issue #783). A
  question becomes LLM-ready context inside the database: seeds from
  `drevo.search.hybrid`, the walk of `drevo.graph.expand` (2 hops by default,
  conversation and bookkeeping labels left out), the relationships between
  the nodes found, a ranking (`rank: 'ppr'` - Personalized PageRank over just
  those nodes, teleporting to the seeds by search score - `'distance'` or
  `'none'`, seeds always first), and a greedy writer that fills `tokenBudget`
  (2000, at least 50) best-ranked first, skipping a node that does not fit
  whole. Formats `markdown` (`## Entities` / `## Relations`), `triples`
  (`A | REL | B`, the cheapest) and `json` (sorted keys); tokens estimated as
  ⌈chars / 4⌉ (`'approx'`) or ⌈words × 1.3⌉ (`'words'`); `textProperties`,
  `maxBodyChars` (cuts `body`, `text`, `description` and `quote` at a character
  boundary; names and titles stay whole), `includeProvenance` (writes
  `valid_from→valid_until`, `«quote»`, `(source_id)` when present) and
  `source` (keeps elements of the listed `source_id`s, and those without
  one). Output is byte-identical for the same graph and config; `mode`
  reports the search mode that ran; no match gives an empty context, not an
  error. The statement timeout is checked between stages. `session` is
  accepted; `traceId` is `null` until context traces land. `POST
  /rag/context {query, db?, config?, timeoutMs?}` returns the row as JSON
  with the privileges and time limits of `POST /cypher` (400 naming a bad key, 403
  without the privilege). In Rust: the `drevo::rag` module (`RagConfig`,
  `Subgraph`, `serialize::render`, `tokens`).

- **Entity resolution** (issue #787): `drevo.entity.candidates(label[,
  config]) YIELD a, b, nameScore, vectorScore, score, reasons` lists the
  pairs of nodes that probably name the same thing - Jaro-Winkler on
  normalised names (case, accents and punctuation folded, initials allowed
  for: «Пушкин» and «А. С. Пушкин» score 1.0), optionally cosine on an
  embedding property, a weighted score with a threshold, blocking
  (`'prefix3'`, `'token'`, `'none'`) capped by `maxPairs`, and readable
  reasons (`['name:1.00', 'shared_token:пушкин']`); nodes of different types
  never pair. `drevo.entity.merge(keepId, dropIds[, config]) YIELD kept,
  merged, relationshipsMoved, propertiesMerged` folds nodes into one in a
  single transaction: relationships re-created on the kept node without
  duplicates, properties combined by `strategy` (`'keepFirst'`, `'newest'`,
  `'collect'`), dropped names kept in `aliases` and as `(:Alias {name,
  normalised})-[:ALIAS_OF]->` nodes, dropped ids in `merged_ids`; different
  types are refused unless `force: true`. `drevo.entity.aliases(name) YIELD
  entity, aliases` finds a node by any of its names, and
  `drevo.entity.normalise(name)` returns the compared form.
  `drevo.memory.rememberEntity`'s fifth argument also takes `resolve`
  (`'exact'` - the default -, `'alias'`, `'fuzzy'`) and `threshold`: a fuzzy
  mention reuses the one entity of its type above the threshold and
  otherwise records `POSSIBLY_SAME {score}` near-misses.
- **Provenance for long-term memory** (issue #785): memory can record where
  it read something. `drevo.memory.addSource(id, uri, title, kind) YIELD node`
  upserts a `:Source`; `drevo.memory.addChunks(sourceId, chunks) YIELD node`
  upserts its `:Chunk {id, source_id, order, offset, length, text, body}`
  passages, linked `FROM` the source and chained `NEXT` in `order`
  (idempotent on `id`, gaps allowed). `drevo.memory.rememberEntity` and
  `drevo.memory.assertFact` take an optional fifth `provenance` map
  `{source, chunk, quote, offset, length, surface}` (a source / chunk given
  as a map is upserted, given as an id it must exist; a quote must occur in
  the chunk's text, and stand exactly at an `offset` when one is given): a fact carries `source_id, chunk_id, quote, offset,
  length`, an entity gets `MENTIONED_IN {offset, length, surface}` the chunk.
  `drevo.memory.evidence(name, k) YIELD chunk, quote, offset, source, fact`
  lists the passages behind an entity, newest first, and
  `drevo.memory.factsAt` yields two more columns at the end, `source` and
  `quote`. The four-argument forms behave as before.
- **Personalized PageRank: `drevo.pagerank.personalized(sourceNodes[,
  config]) YIELD node, score`** (issue #781). The random walk jumps back to
  the seed nodes (a node, a node id, or a list mixing both) instead of to a
  random node, so the scores say which nodes matter for those seeds: dangling
  mass returns to the seeds too, nodes they cannot reach are not returned,
  and the scores sum to 1. The config map takes `damping` (0.85), `maxIterations`
  (20), `tolerance` (1e-6), `direction` (`'outgoing'`, `'incoming'`,
  `'both'`), `relTypes`, `sourceWeights`, `limit` and `minScore`; rows come
  best first, ties by node id. `drevo.pagerank` now takes the same optional
  map (without `sourceWeights`); `drevo.pagerank()` returns exactly what it
  did. In Rust, `PageRankConfig` gains `personalization:
  Option<Personalization>` (so it is no longer `Copy`), honoured by
  `pagerank` and `pagerank_parallel`, and `algorithms::oriented_edges`
  reverses or doubles edges for a direction.

- **Seed → k-hop expansion in one call: `drevo.graph.expand(seeds[, config])
  YIELD node, distance, via, truncated`** (issue #782). A breadth-first walk
  inside the database from a node, a node id or a list of both, returning
  each node reached once at its shortest distance with the relationship that
  first reached it (`via: {fromId, relId, relType, direction}`), in a fixed
  order (seeds, then distance and node id). Config: `hops` (1), `direction`,
  `relTypes`, `labels`, `excludeLabels`, `perNodeLimit` (25, lowest
  relationship ids first), `maxNodes` (200; `truncated` is then `true` on
  every row), `asOf` (walks `valid_from` / `valid_until` facts valid at that
  time) and `includeSeeds`. Nodes and relationships the user may not
  traverse are neither returned nor walked through. The server caps a call
  with `DREVO_EXPAND_MAX_HOPS` (default 6) and `DREVO_EXPAND_MAX_NODES`
  (default 5000). Replaces the client-side walk that took one `neighbors`
  round-trip per node.
- **Hybrid search in one call: `drevo.search.hybrid(query, label,
  embeddingProperty, k[, config]) YIELD node, score, ftsRank, vectorRank,
  mode`** (issue #780), and `drevo.search.hybridRelationships` for
  relationships. The server runs the BM25 ranking of `fts.search` and the
  cosine ranking of `drevo.semantic.query`, `candidates` deep (default
  `max(k, 20)`), and fuses them with Reciprocal Rank Fusion
  (`score = Σ weight / (rrfK + rank)`, `rrfK` 60), so a client no longer pulls
  two lists over Bolt and fuses them itself. `ftsRank` / `vectorRank` are each
  node's rank in the two lists (`null` when absent); `mode: 'auto'` ranks by
  BM25 alone when no embedder is installed, or when the installed one fails
  on the query (logged as a warning), and says `'fts'` on every row; an
  explicit `'hybrid'` fails instead, with the `semantic embedding` capability
  error or the embedder's error. The config map (`candidates`, `rrfK`,
  `mode`, `ftsFilter`, `weights`) rejects unknown keys by name.
- **`maxWalk` on `drevo.path.timetable`** (issue #774): the most seconds of
  footpaths in a row, between two rides or after the start cost. Without it
  the search followed footpaths as far as they went - on Sofia's graph, where
  every footpath is at most 5 minutes, a chain of 11 of them made a 46-minute
  "walk to the first stop", and 1.7 km "transfers". With a bound, a way to a
  stop that arrives later but has walked less is kept alongside the earliest,
  so the bound never hides a stop the earliest way cannot walk on from; the
  default (no bound) searches exactly as before. On a copy of that graph
  (3,262 stops, 10,390 hops, 20,220 footpaths; 40 random pairs, every
  service running) `maxWalk: 300` cut the longest chain from 7,869 s to
  300 s at p50 147 ms against 124 ms unbounded.

- **drevo-core: `VersionVector::covers` and `VersionVector::iter`** (issue
  #799). A sync host can now tell whether its vector has observed everything
  another one has - `mine.covers(&base)` is true when, for every origin in
  `base`, `mine` has an equal or later clock - and list a vector's entries as
  `(OriginId, Hlc)` pairs. A host that merges a delta only when its vector
  covers the delta's base no longer loses the writes of a push it missed;
  before, the only way to compare two vectors was to decode their private
  layout.
- **READ access per session, transaction or statement** (issue #825). The Bolt
  `mode: "r"` the drivers send (`session(default_access_mode=READ)`) and
  `"access": "read"` on `POST /cypher` now restrict the statement to
  reading: a write, a schema change, user / role / database administration,
  a procedure outside `READ_PROCEDURES` (the chat-model, embedding, event,
  trigger, sequence, prepared-transaction and memory-writing procedures,
  `drevo.rag.context`, `dbms.killConnections`, …) and embedding query text
  are refused with `Neo.ClientError.Statement.AccessMode` (HTTP 403) before
  they run, so no model is called. A statement that passes runs in a
  transaction that is rolled back. Before, drevo ignored the mode: a client
  that rolled back an agent's "read" still let it call a chat model, which
  costs money and sends data out. Rust API: `Access`,
  `NativeService::execute_with_access`, `execute_in_tx_with_access`.

### Changed

- **A database on disk opens from a checkpoint, and a restart no longer
  rewrites every log** (issue #967). Every compaction leaves
  `<log>.checkpoint` next to the log: its length and a fingerprint, the id
  counters, and every record's place in the graph without its values. A
  database on disk loads it and reads only the log written after it; one
  in memory still reads its whole log. The server compacts a log at start
  only when it has no checkpoint, is in another format than
  `DREVO_WAL_FORMAT`, or grew by 4096 operations since; before, it
  compacted every log at every start. A log of commits that each hold
  many records is compacted at open on disk only once they hold 4096
  records or more after the checkpoint. On the #927 graph at scale 4 (210
  MB log, 452,000 relationships) a database on disk opens in 0.55 s
  instead of 2.3 s, and the server opens it in about 1 s instead of 5 s.
  A restore removes a checkpoint left in the target directory.
  - drevo-core: `NativeGraph::open_report` and `OpenReport` are new.

- **A relationship keeps 100 bytes in memory instead of 161** (issue #962).
  In disk storage, measured after reopening a store of 40,000
  relationships. The neighbour lists are trimmed to their length once a
  store is open (replay left up to half of them unused), a neighbour entry
  takes 20 bytes instead of 24, a relationship's slot keeps the node it
  starts from and finds where it ends in that node's neighbour list, and a
  change stamp takes 16 bytes instead of 32. Memory storage saves the same.
  Nothing changes on disk or in the API.

- **A list of numbers in a property takes 4 or 8 bytes a number, not 32**
  (issues #927, #942; decision D1 of RFC #938). A property map keeps a
  list whose elements are all whole numbers, or all numbers written as
  floating point, packed: 4 bytes a number when every one fits 32 bits,
  else 8, instead of a JSON value each. Every other value is kept as
  before, and every value reads back exactly as written. On the timetable
  of #927 the drevo-core graph in memory takes 86.5 MB instead of 192.1 MB
  (346 MB instead of 769 MB at four times the size). On disk the cache
  holds the same records in 62 MB instead of 178 MB, so ten timetable
  searches with the default 64 MB cache take 2.5-3.0 s instead of
  6.2-7.2 s, as fast as in memory.

  **Breaking, drevo-core 0.3.0:** `Properties::get` returns
  `Option<Cow<'_, Value>>` (borrowed, or built from the packed numbers),
  `Properties::iter` and `values` yield `Cow<'_, Value>`, and borrowing
  `&Properties` yields `(&str, Cow<'_, Value>)`. New:
  `Properties::get_ref` and `iter_ref` lend a `ValueRef` (`Json(&Value)`
  or `Numbers`), `Properties::numbers` lends the packed numbers
  (`Numbers::I32`, `I64` or `F64`) without a copy, `Properties::get_str`
  lends a string, and `Properties::heap_bytes` estimates the heap a map
  holds. Gone: `get_mut`, `iter_mut`, `values_mut` and indexing with
  `properties["key"]`; `retain` takes the name only. The log, snapshots and
  dumps are written byte for byte as before.

- **The license is Apache-2.0, stated the same way everywhere.** The README
  had an Apache-2.0 badge on top and "MIT" at the bottom, the architecture
  doc said MIT, and the Cargo and Python manifests said "MIT OR Apache-2.0".
  The manifests of `drevo`, `drevo-core`, `drevo-auth`, `drevo-py` and
  `neo4j-to-drevo` now declare `Apache-2.0`, every package ships the
  Apache-2.0 text as `LICENSE`, the `LICENSE-MIT` files and the MIT PyPI
  classifier are gone, and the READMEs and docs name Apache-2.0. Versions
  already published keep the license they were published with.

- **The hyphen `-` in place of the long dash everywhere** (issue #880). The
  long dash (U+2014) and the en dash (U+2013) are gone from every tracked
  file: README, docs, comments, workflows, the Web UI and messages. What a
  client can see: error and log messages that had a long dash now have ` - `
  (for example `invalid edge weight: NaN - weight must be a finite f32`), the
  graph-RAG text context joins a node's extra fields with ` - `, and the Web
  UI shows `-` for an empty value. `tests/no_long_dash_tests.rs` fails if
  either character comes back.

- **Cypher: a column without `AS` is named by its expression, not `expr`**
  (issue #864). `RETURN count(*), max(p.age)` returned two columns both
  named `expr`, so a client that reads a row by column name (a drevo-py row
  is a `dict`, a Neo4j driver has `record["..."]`) kept one value and lost
  the other. A column is now named by its text as written in the query, as
  Neo4j does: `count(*)`, `max(p.age)`, `toUpper(p.name)`, `1 + 1`. A
  variable, a property and a parameter keep their names (`p`, `p.name`,
  `$limit`). A string literal is named as written (`'a'`, not `"a"`) and
  `null` as written. **If you read the `expr` column, use the new name or
  give the item an alias.** `UNION` arms written differently
  (`RETURN 1 + 1 UNION RETURN 2 + 2`) no longer share the name `expr` and
  need an alias, as in Neo4j.

- **The Web UI's Storage panel follows the graph** (issue #777). While the
  panel is open, its file size, bloat share and keyspace counts reload after
  a change on `GET /events`, once per burst of changes, like the live
  overview. The **Refresh** button is gone: the panel shows what the server
  knows without being asked. Transactions keep their poll, backups reload
  after a backup, Shrink reloads the stats as before.

- **A change of vehicles over footpaths takes `minTransfer` too** (issue
  #774). Only a change at one stop added it; a walk between rides counted its
  seconds alone, so a 0 s footpath (GTFS `transfers.txt` joining the two
  poles of one stop) let a journey leave one bus and board the next in the
  same second. Boarding after a walk is now ready at the later of the arrival
  and the transfer time after the ride, i.e. the transfer takes
  `max(walk, minTransfer)`; a walk longer than `minTransfer` needs no extra
  time, as before.

### Fixed

- **Writes made directly on the engine from several threads keep their
  order** (issue #1). `NativeGraph::update_node` and the other direct writes,
  which `NativeService`, the Python, C and WebAssembly APIs use too, changed
  the graph under its lock and took their place in the log after releasing
  it, so two threads could swap there: the store reopened later had the older
  value. The change feed, the sync stamps and the tombstone file had the same
  gap; a delete racing with an update could be forgotten and never reach the
  peers. All of them now follow the order in the graph, and concurrent writes
  still share one fsync. Merging a peer's changes with `apply_delta` compares
  stamps under the lock too, so an older change no longer replaces a local
  write made meanwhile, a relationship is not attached to a node deleted
  meanwhile, and one change merged by two threads makes one record. A backup
  waits for the writes already queued. Writes made in Cypher were not
  affected.

- **What is written in Cypher reaches sync peers** (issue #1025).
  `delta_since` sends the writes that carry a causal stamp, and a commit of
  a transaction gave none, so nothing created, changed or deleted by a
  Cypher statement was ever sent. Now a commit stamps what it wrote and
  leaves tombstones for what it deleted, also for a transaction prepared and
  committed in two phases, and an imported JSON dump is stamped too. A write
  made in Cypher by an earlier version still has no stamp of its own: a peer
  that has synced since gets that record when it is next changed. A server
  merges with no peers and keeps neither stamps nor tombstones of its
  transactions (`DatabaseRegistry::set_tombstone_retention`), so its
  databases do not grow by them. In a store that does merge,
  `drevo.storage.vacuum` leaves the ids of deleted records taken while their
  tombstones are kept. In drevo-core:
  `NativeGraph::tombstone_retention`.

- **Deletes reach sync peers again** (issue #1024). Since v0.0.102
  `NativeService::open` and `NativeService::in_memory` kept no tombstones,
  so a program that merges its stores with `delta_since` / `apply_delta`
  sent none of its `delete_node` / `delete_edge` calls, and the peer sent
  the deleted record back. Opening a store also erased the tombstones saved
  in earlier sessions. They are kept now, as `NativeGraph` keeps them,
  however the store is opened. Tombstones
  already erased by v0.0.102 to v0.0.115 cannot be recovered. The Python, C
  and WebAssembly APIs cannot merge stores and still keep none; a Rust
  program that merges with nobody can do the same with
  `service.graph().set_tombstone_retention(Some(Duration::ZERO))`.

- **Resolving a prepared transaction in Cypher no longer hangs the
  database** (issue #1026). `CALL drevo.tx.commitPrepared` compacted the log,
  when it was due, and ran the `after` triggers while its own statement still
  held the indexes. Both need the indexes too: with another client writing or
  reading at that moment, or with an `after` trigger alone, the statement
  waited for itself and every later one waited for it, while `/ready` stayed
  green. Now both wait for the end of the statement.

- **CI checks out the repository again.** Its git history uses SHA-256
  object ids now, which `actions/checkout@v4` cannot fetch: every job ended
  at its first step. All workflows use `actions/checkout@v7`.

- **The Python sdist builds again** (issue #1022). maturin 1.17 writes the
  archive to a temporary file inside its output directory and packs every
  file of the root crate that git does not ignore. With the output in
  `wheelhouse/` it packed its own temporary file until the CI runner's disk
  was full. The `Build sdist` job of `python-wheels.yml` now writes to
  `target/sdist`, which git ignores.

- **Bolt replies no longer wait 40 ms on Linux** (issue #1028). The server
  sent every reply as three small writes, and the kernel held back all but
  the first until the client acknowledged it, which a Linux client delays by
  40 ms. Now the replies to one message go out together, a large result in
  pieces of about 64 KB, and accepted Bolt sockets, plain and TLS, send
  without delay (`TCP_NODELAY`).

- **No input takes the server down** (issues #1011-#1016, #1019, #1020; found in
  an audit for the defects AI-written code tends to leave). Each of these used to
  abort the process or panic; now each returns a result or an error:
  - A Bolt message nested tens of thousands of levels deep, sent before login,
    overflowed the stack. Values may nest 100 levels, and a length prefix
    cannot reserve more memory than the message holds.
  - `=~` over a long string, or a pattern with very deeply nested groups,
    overflowed the stack. Matching now takes one pass without backtracking or
    recursion per character, and groups nest up to 200 deep.
  - `reduce(acc = [], ... | [acc])` built a list a hundred thousand levels
    deep. Lists and maps nest at most 100 levels.
  - `round(x, precision)` with a huge negative precision asked for 2^63
    bytes. `range()` with bounds near the integer limits overflowed its count
    and now fails with the element-limit error.
  - A GraphML import nested a million elements deep overflowed the stack.
    Elements nest at most 64 deep.
  - `vector_search` with a huge `k` reserved memory for `k` candidates up
    front.
  - `duration()` of `i64::MIN`, a GraphML id past `u64::MAX` and Bolt
    temporal parameters near the integer limits overflowed. Each is now
    refused as out of range.

  Tests: `tests/crash_inputs_tests.rs`, `tests/cypher_extreme_arguments_tests.rs`.
- **A schema change that cannot be saved fails instead of being lost at
  restart** (issue #1006). This covers constraints, indexes, semantic labels and
  triggers. Before, a failed write of `semantic.json` was ignored, so the
  statement reported success and the change was gone after a restart. Now the
  statement fails with a storage error, and two schema changes at once no
  longer race on the file. Test: `tests/schema_sidecar_write_errors_tests.rs`.
- **A storage failure in `/cypher` is a server error** (issue #1017). It now
  gets the status the REST routes give it (500, 503, ...) instead of 400. The
  gRPC API and Arrow Flight answer `INTERNAL` or `UNAVAILABLE` instead of
  `INVALID_ARGUMENT`, through one shared mapping. Test:
  `tests/cypher_storage_error_status_tests.rs`.
- **`ALTER CURRENT USER SET PASSWORD` honours the login lockout** (issue
  #1008). A wrong current password counts as a failed login, so a session
  token cannot be used to guess the password without limit. Passwords are
  hashed outside the user-catalog lock. Test:
  `drevo-auth/tests/change_password_lockout.rs`.
- **`DENY EXECUTE FUNCTION` is enforced** (issue #1009). It covers
  user-defined, namespaced functions such as `apoc.text.*`, matched
  case-insensitively; built-in functions are always allowed, as in Neo4j.
  Test: `tests/function_and_name_privilege_tests.rs`.
- **`NAME MANAGEMENT` is enforced** (issue #1010). As in Neo4j, a write that
  brings in a label, relationship type or property key the database does not
  know yet needs it. An `editor` (`WRITE` only) may write only the names
  already in use; `publisher` and up hold it. Names that built-in procedures
  write for themselves are exempt. Test:
  `tests/function_and_name_privilege_tests.rs`.
- **Heavy HTTP routes no longer block the server's workers** (issue #1018).
  These are export and import, traversals, facets, shrink, the storage
  benchmark, prepared-transaction rollbacks, dropping a database, and the
  login check of every authenticated request. Each now runs off the async
  workers, so `/health` answers while they run. Test:
  `tests/http_liveness_heavy_routes_tests.rs`.
- **A replica never resyncs from part of the source** (issue #1007). A record
  that cannot be read back made `dump_wal` return a prefix of the graph, and a
  lagging `NativeReplica` rebuilt itself from it while reporting itself in
  sync. drevo-core 0.3.5 adds `NativeGraph::try_dump_wal`, which returns the
  error, and the replica uses it. Test:
  `drevo-core/tests/dump_unreadable_records.rs`.
- **A `SET` that gives a property the value it already has writes nothing**
  (issue #1002, found while probing #983). Every `SET` / `REMOVE` item wrote a
  new version of its node or relationship even when no value changed: a log
  record, an index update, a change-feed op and a copy held by the
  transaction. Now a write whose result equals the stored record is skipped:
  the record keeps its `updated_at`, no trigger fires, and `properties_set`
  still counts the item. A value of another type (`540` and `540.0`) is a
  change and is written. On the #983 workload (re-syncing 4,400 + 1,400
  unchanged nodes with 34 properties each over Bolt), a native server
  finishes a sync in 22 s instead of 45 s and settles at 223 MB RSS instead
  of 274 MB. Test: `tests/set_unchanged_value_tests.rs`.
- **A statement that sets many properties of each node holds one copy of
  the node per row** (issue #1000, found while probing #983). A transaction
  kept the whole node for every write to it, and `SET n.a = .., n.b = ..`
  writes once per item, so `UNWIND $rows .. SET` of K properties held rows x
  K copies of every node until it committed: 128 MB for 40 properties of 500
  nodes, against 10 MB for one. Writes of one node or relationship in a row
  now keep its latest version only; every write still counts towards the
  transaction's write limit. A re-sync of 4,400 nodes that adds properties
  each time peaks at about half the memory and runs about four times faster.

- **The benchmark guide and the nightly benchmark workflow describe what
  exists** (issue #993). `docs/benchmarks.md` no longer links the removed
  `comparison_bench` harness and `benchmarks.yml`, nor quotes numbers measured
  on the removed key-value engine; it says how to run the benches and the
  cross-engine workload on a drevo server. The header of `bench.yml` names the
  benches and the GitHub-hosted runner it has. `tests/bench_docs_tests.rs`
  checks that both name only files and benches that exist.

- **`scripts/drevo-restart.sh` returns once the server is ready** (issue
  #990). The script waited for `/health`, which now answers as soon as the
  HTTP port is bound, so it printed `drevo up` while the store and the
  databases were still being opened; on older servers a store that took more
  than 30 s to open failed the restart although the server was fine. It now
  waits for `GET /ready` (present on every version), prints the startup step
  while it waits, stops at once when the container is no longer running, and
  gives up after `DREVO_READY_TIMEOUT_SECS` (default 600, the start period of
  the image's `HEALTHCHECK`).

- **The Storage panel's routes work on the database the request selects**
  (issue #992). `GET /storage/bloat`, `POST /storage/shrink` and
  `GET /storage/keyspaces` always acted on the default database: **Shrink**
  with another database selected in the Web UI compacted the default one and
  answered with its report. They now follow `X-Drevo-Database` / `?db=` like
  the other per-database routes, a name that is no database is a `404`, and a
  user's privileges are checked on the selected database.

- **The HTTP port answers while the server starts, and `/ready` is a real
  readiness signal** (issue #988). The port is now bound before the store
  is opened: `/health` answers `200` at once, and `/ready`, like every other
  request, answers `503` with `Retry-After: 1` and the step the server is on,
  e.g. `{"ready":false,"phase":"opening databases"}`, until the store and
  the other databases are open and Bolt accepts connections; then `200`.
  Before, nothing listened for the whole startup (37 s for 400,000 nodes),
  so a client could not tell a starting server from a dead one. Each step
  and each database opened is logged. The image has a `HEALTHCHECK` on
  `/ready` (start period 10 minutes), so `depends_on: condition:
  service_healthy` works without copying one; `docker-compose.yml` probes
  `/ready` too. `drevo::server::run_with_startup` and `drevo::startup`
  report the startup to an embedding program.

- **A range with both bounds on one property is one index scan** (issue
  #997). `WHERE n.age >= $lo AND n.age < $hi` took every node above the
  lower bound and every node below the upper bound from the property index
  and intersected them, so its cost followed half the label rather than the
  rows in the range (11 ms for ~600 of 100,000 Pokec users, against 20 us
  for an equality lookup). The two bounds, in either order and on either
  side of the operator, are now read from the index as one bounded range
  (`NativePropertyIndex::range_ids_between`).

- **A Cypher statement keeps using the indexes after its first write**
  (issue #986). Once a statement had written, every later node lookup in it
  walked the whole graph, because the label and property indexes do not yet
  show the statement's own writes: a batched `UNWIND $rows AS r MERGE (n:L
  {key: r.key}) SET ...` that creates nodes, or a `MATCH` after a `CREATE`,
  cost one walk of the graph per row. The lookup now reads the indexes and
  adds the nodes the transaction has written so far, this statement
  included, reading only the writes since the previous lookup. drevo-core
  0.3.2: `NativeGraph::tx_index_overlay_since`.

- **Writing to a database on disk no longer slows down as its full-text
  index grows** (issue #984). A full-text index on disk kept up to 1 MB of
  changes in memory and then rewrote its whole file to merge them, so the
  bytes written grew with the square of the index: loading 100,000 nodes
  with ten text properties each had not finished after an hour. The changes
  may now take a sixteenth of the file once it is larger than 16 MB, and the
  same load takes 31 s. Memory for an index's changes is still bounded:
  6 MB for a 94 MB index file.

- **Every compaction of a database with its relationships on disk takes
  about 3 s again, not only the first** (issue #977). A compaction after the
  first reads the neighbour lists back from `<log>.adj` in node order, with
  a memory of the last page read; it went back and forth between a page of
  the index and a page of lists, so it read two pages per node and way. It
  keeps the last page of each now. On a graph of 64,000 nodes and 452,000
  relationships a compaction after the first took 10.2 s and takes 3.2 to
  3.5 s, as the first does; the server holds writes while it compacts,
  every 4,096 writes.

- **A deleted id is no longer handed out again after a restart** (issue
  #965). The id counters were rebuilt on open from the records in the log,
  and a compacted log holds only live records; the server compacts on
  every open, so after deleting the newest node or relationship and
  restarting, the next create took its id. A compaction now ends with a
  record of the last ids handed out (a record with that id created and
  deleted again, so any reader of the log, including a backup, a replica
  or an older version, counts past it).

- **After a restart, a transaction no longer takes the ids a prepared
  transaction holds** (issue #976). Replaying a prepared transaction kept
  its records for its resolution but did not count their ids, so after a
  restart (before any compaction) the next transaction to create a node or
  relationship got one of them, and its commit failed with
  `PreparedPending` (Bolt `Neo.TransientError.Transaction.LockAcquisitionTimeout`)
  though it touched nothing the prepared one wrote. The ids are counted
  when the prepared transaction is replayed.

- **A database on disk whose log rewrites records of a large commit opens
  in seconds** (issue #960). Replaying a rewrite or a delete of a node reads
  the record it replaces. On disk, that record was read through the value
  cache, and each miss decoded the whole log record holding it. A log record
  larger than the cache was therefore decoded again for every rewrite. Opening
  2,000 tasks created in one import and retitled four times took 428 s with a
  1 MB cache; it now takes 2 s. The replaced record is now read with a memo
  of the last decoded log record, as a compaction reads, not through the
  cache.

- **A `drevo.path.timetable` search holds about a third of the memory it
  did** (issue #942). A search keeps what it reads of each stop it reaches.
  Per stop it kept a map from every trip id to a list of its own, a set of
  every ridden trip entry keyed by 32 bytes, and a list of hops per boarded
  trip. A stop now keeps one list of its departures ordered by trip, and a
  round keeps its ridden entries in 16 bytes and its hops in one list. On a
  network of 3,000 stops and 180,000 departures, one search peaks at 14 MB
  instead of 38 MB: 77 bytes per departure instead of 212. The journeys are
  the same.

- **The property-value index takes 115 bytes per value instead of 301**
  (issue #953). It kept each value several times: as a posting, again in
  the forward index under a copy of its key, again for range scans and
  once more for the keys that block them. Now each value is kept once in
  its posting and once in its node's entry under a numbered key, a string
  is shared between the two, and an integer is looked up in the ordered map
  that serves its ranges. On the #927 timetable at scale 4 (64,000 stops)
  the index goes from 95 MB to about 36 MB. Lookups and range scans answer
  the same.

- **`drevo.spatial.nearest` without a point index reads only its label,
  one node at a time** (issue #942). It took a copy of every node in the
  database, of any label, and sorted every match before keeping `k`. With
  `DREVO_STORAGE=disk` that read back every value of the database on each
  call. It now visits the nodes of the label as they come and keeps the
  nearest `k`; with values on disk a call over 2,000 stops next to 1,500
  long journal entries holds 0.02 MB instead of 2.6 MB. The answers are the
  same. `GraphSnapshot` gains `for_each_node` and `node_ids_by_kind`.

- **A `RETURN` after a `MATCH` holds what it returns, not the rows**
  (issue #944). `MATCH (e:Entry) RETURN e.title ORDER BY e.title` kept
  every matched row, each with the whole record, until it sorted them; now
  each row is projected, with its sort key, as the `MATCH` makes it. With
  `DREVO_STORAGE=disk` the records stay in the cache's budget: the query
  holds the titles. The answers are the same, ties included.

- **An aggregate inside an expression folds rows as they come** (issue
  #944). `RETURN count(n) + 1`, `CASE WHEN max(x) > 0 ...`,
  `size(collect(x))` and the like right after a `MATCH` held every row
  until the statement answered, like a `WITH` that keeps them; now each
  aggregate in them folds rows one at a time, as a bare `count(n)` did.
  With `DREVO_STORAGE=disk`, such a query over 3,000 timetable hops holds
  0.7 MB instead of 12 MB. The answers are the same.

- **A value read from the disk cache no longer costs a reshuffle** (issue
  #942, part 1). With `DREVO_STORAGE=disk`, every read of a cached record
  moved it to the front of a sorted recency list, which allocated and took
  half the time of a weighted route. The cache now marks the record as used
  and evicts by going round its records (CLOCK), so a read allocates
  nothing. 30 routes on a 40,000-junction grid with the roads cached:
  0.77 s before, 0.49 s now, 0.30 s in memory.

- **Deleted records no longer leave tombstones behind for ever** (issue
  #941). Each node or relationship deleted through the REST API left a
  tombstone in memory and in `tombstones.json`, rewritten in full on every
  delete: a store that deleted and wrote the same 1,000 stops each day grew
  by 167 KB a day and slowed down quadratically. The server merges with no
  peers, so it now keeps none (the sidecar stays at 2 bytes). In
  drevo-core: `NativeGraph::set_tombstone_retention` (`None`, the default,
  keeps tombstones for ever for peer merges with `delta_since` /
  `apply_delta`; `Some(d)` forgets those older than `d`).

- **An aggregate folds the rows a `MATCH` makes as they come** (issue
  #944). When the clause after a `MATCH` is a `RETURN` or `WITH` whose
  aggregates are plain `count`, `sum`, `avg`, `min`, `max`, `collect` or
  `stdev` / `stdevp` calls, each row goes into its group as soon as it is
  made, keeping a count or the argument's values instead of the row. On
  the timetable of #927 (5,000 relationships with departure lists, on
  disk) `MATCH ()-[h:HOP]->() WHERE size(h.dep) = 12 RETURN count(h)` held
  11.92 MB while it ran and now 0.03 MB; on the full #927 graph the same
  count of 99,000 relationships took the server from 71 MB to 444 MB RSS.

- **A scan holds only the rows it keeps** (issue #944). `MATCH` reads its
  candidates one at a time (a full scan and a label scan no longer take
  every node first) and applies `WHERE` to each row as soon as it is made,
  so the rows `WHERE` drops are never held together. On a journal of 1,500
  long entries kept on disk, `MATCH (e:Entry) WHERE size(e.body) < 0
  RETURN count(e)` peaked at 3.96 MB above the open database and now at
  0.03 MB. In drevo-core: `GraphEngine::scan_nodes` and
  `GraphEngine::node_ids_by_kind`.

- **Deleting data gives its memory back** (issue #928). A deleted node kept
  its own adjacency lists (empty, at their old capacity), and the engine kept
  a slot for every id ever handed out in its node, relationship, adjacency
  and stamp tables, so a store whose data is deleted and written again grew
  with every round. Now a deleted node's lists go with it, and a run of 64 ids
  that are all deleted releases its slots. On the timetable graph of #927
  (129,000 records deleted and written again three times) the heap left after
  the deletes drops from 62 MB to 48 MB; the rest is the conflict history and
  the tombstones.

- **HTTP: the database the Web UI selects is the one a call runs on** (issue
  #905). The Web UI sends the database of its picker in the header
  `X-Drevo-Database`, and no route read it: a statement typed in the Cypher
  console, the graph on the canvas and a GraphML backup all used the default
  database, a write included. `POST /cypher`, the exports and imports,
  `/search/fts`, `/facets`, `/paths/shortest` and the REST graph routes now
  run on the database the header names, or `?db=<name>` where a header cannot
  be set (the GraphML download). A name that is no database is a 404; a header
  that disagrees with the body's `database`, a `USE` or `?db=` is a 400. The
  route privileges are checked on the selected database. Routes of the server
  itself ignore the header.

- **The conflict history keeps only what an open transaction can ask
  about** (issue #930). Each database kept the write sets of its last 10,000
  commits whatever their size, with or without an open transaction; an
  import that deletes and writes a large graph left tens of megabytes behind
  (about 9 MB per round of the #927 timetable import, growing for 19
  rounds). Now it keeps the commits made since the oldest open transaction
  began, and none when no transaction is open; `DREVO_TX_CONFLICT_HISTORY`
  is the most it keeps.

- **Indexes give their room back when records are deleted** (issue #932).
  The full-text indexes on nodes and relationships, the property, label and
  path indexes and the executor's value cache kept the room of the most
  records they ever held: a map keeps its capacity when entries are removed,
  and an index rebuilt after a large batch was cleared rather than replaced.
  Deleting the #927 timetable graph left about 6 MB of empty index room
  behind. A map now shrinks once fewer than a quarter of its room is used,
  and a rebuild starts from fresh maps.

- **Reopening a store takes no more memory than writing it** (issue #936).
  Property values read back from the log were decoded into lists that kept
  the room the decoder grew while reading (a list of 9 numbers kept room
  for 16, at 32 bytes each), and the property map kept unused entries the
  same way. The #927 timetable graph took 299 MB reopened against 256 MB
  written; it now takes 261 MB. Lists read back, nested ones included, and
  the property map are fitted to what they hold.

- **Deleting a node drops its relationships from the full-text index on
  relationships** (issue #934). A node delete removed the node's
  relationships, but the change feed only said that the node was gone, so
  the index kept the relationships until it happened to rebuild: they
  counted in `len()` and in the BM25 statistics, and their memory grew with
  every delete-and-write round. A node delete now logs a `DeleteEdge` for
  each of its relationships before the `DeleteNode`, on every path
  (`delete_node`, `delete_nodes`, a registered or embedded transaction, a
  merged peer delete), so every reader of the change feed sees them go.

- **HTTP: `POST /cypher` runs on the database its body names** (issue #896).
  A body such as `{"database": "languages", "query": "CREATE ..."}` was
  accepted and the statement ran on the default database: the field was
  not known and unknown fields were dropped without a word. `database`
  (`db` for short) now chooses the database, as a leading `USE <name>`
  does; a database that does not exist is a `404`, and a body that names
  one database while its statement says `USE` for another is a `400`.
  **Behaviour change:** a body field the endpoint does not know (anything
  but `query`, `database`, `db`, `params`, `timeout_ms`, `access`) is now a
  `400` that names it, where it used to be ignored.
- **Security: `POST /import/graphml` needs to write the whole graph**
  (issue #912). With logins required, the GraphML restore needed only a
  login, so a reader or a user with `PUBLIC` alone could add nodes and
  relationships to the graph. It now needs what `POST /import/json` needs:
  read and write access to the whole graph (e.g. `editor`); anyone else
  gets a `403` and the graph stays as it was.
- **Bolt: `SHOW DATABASES`, `CREATE DATABASE`, `ALTER DATABASE` and `USE`
  work** (issue #897). The four database commands were known only to
  `POST /cypher`; over Bolt `SHOW DATABASES` failed with `expected INDEXES
  or CONSTRAINTS after SHOW`, so a Neo4j driver or the MCP server could
  not list databases, create one or send a statement with `USE`. Both
  protocols now take them to the same code. Over Bolt `CREATE DATABASE`
  and `ALTER DATABASE` run in auto-commit mode only, and `USE <name>` has
  to agree with the database of the session or the open transaction.
- **Cypher: one `MATCH` no longer binds the same relationship twice**
  (issue #886). A pattern with two or more relationships could bind one
  relationship to two of its places, so
  `MATCH (a)-[:WROTE]->(p)<-[:WROTE]-(b)` paired every author with
  themselves and `MATCH (a)-[:KNOWS]-(b)-[:KNOWS]-(c)` returned `a` as its
  own friend of a friend. As in Neo4j, a relationship is now bound at most
  once in the result of one `MATCH`, whatever the direction: across fixed
  hops, variable-length hops and all the comma-separated patterns of the
  clause. Nodes may still repeat, and a second `MATCH`, `EXISTS { }`,
  `COUNT { }`, a pattern predicate and a pattern comprehension are each a
  match of their own. **Statements with two or more relationships in one
  `MATCH` may return fewer rows than before**: the rows that are gone used
  one relationship twice. `MERGE` is unchanged.
- **Cypher: `DISTINCT` and grouping no longer slow down with the square of
  the distinct keys** (issue #879). `RETURN DISTINCT`, `WITH DISTINCT`,
  `UNION`, `count(DISTINCT x)`, `collect(DISTINCT x)` and grouping
  (`RETURN x, count(*)`) compared every new key with every key seen before,
  so 40 000 distinct values took 1.9 s and 400 000 about three minutes. A key
  is now found through a hash table: 40 000 distinct values take 14 ms and
  400 000 take 0.2 s (release build). The result is the same, rows and
  groups still come out in the order of first appearance. The hash follows
  the equality of values: `1` and `1.0` are one key, a node is a key by its
  id, and a date equals the ISO text it is stored as.

- **Cypher: an aggregate in `WHERE`, `SET` or `UNWIND` says where
  aggregates may stand** (issue #898). `MATCH (l:Language) WHERE count(l) >
  0 RETURN l` failed with ``function call `count` is not supported``,
  which reads as if `count` did not exist. The error now names the rule
  and the way out: an aggregate function may stand only in `RETURN`, in
  `WITH` and in the `ORDER BY` after them; aggregate in `WITH` first, then
  filter. Counting per group after an `OPTIONAL MATCH` (`RETURN l.name,
  count(w)`), sorted by the count or by the group, is now pinned by
  tests, through `POST /cypher` with `USE` too; sorting by the count is
  what failed with this message before 0.0.93 (#863).
- **Cypher: integer arithmetic is exact over the whole 64-bit range**
  (issue #887). `+`, `-`, `*`, `/`, `%` on two integers and `sum()` over
  integers were computed in a 64-bit float, so above 2^53 the low digits
  were wrong (`1764364800000000001 + 1` gave `1764364800000000000`, and
  `% 1000` of it gave `0`): nanosecond timestamps and 64-bit identifiers
  were affected. They are computed in integers now. **A result that does
  not fit 64 bits is an error** (`integer overflow`) where it used to be
  silently clamped to the largest integer, and `5 % 0` is an error like
  `5 / 0` where it used to be `0`. The smallest integer can be written,
  `-9223372036854775808`, and dividing it by `-1` is an error instead of a
  panic. Floats and small integers behave as before.
- **Cypher: `ORDER BY` after an aggregation sorts by the grouping expression
  and by the aggregate** (issue #863). `RETURN p.name, count(*) ORDER BY
  p.name` failed with `unbound variable p`, and `ORDER BY count(*)` with
  `function call count is not supported`; only an alias could be sorted by.
  Now `ORDER BY` after an aggregating `RETURN` / `WITH` may repeat any
  expression of the projection, or build on one (`ORDER BY
  toLower(p.name)`, `ORDER BY size(collect(x))`). A variable the grouping
  folded away is refused with a message that says so, and an aggregate that
  is not an item of the projection is refused by name.

- **Cypher: `null IN [1, 2]` is `null`, not `false`** (issue #888). A
  `null` on the left of `IN` was compared with every item and found in
  none, so the answer was `false` and its negation `true`. As in Neo4j it
  is `null` now, unless the list is empty (`null IN []` stays `false`).
  **`WHERE NOT n.p IN [...]` no longer returns the nodes whose `n.p` is
  missing**; write `OR n.p IS NULL` to keep them. `WHERE n.p IN [...]`
  returns what it did.
- **Web UI: a hub stands at the centre of its neighbours instead of pulling
  them into one knot** (issue #856). A hub is a node with at least 20
  relationships and at least √(number of nodes) of them, such as a project's
  `types.py` or its layer. It is now left out of the islands. Its
  relationships count as a single one when the groups are found, and once
  the islands are packed it is placed at the centre of the nodes it links to.
  Inside a large island, the smaller groups found among its nodes are pulled
  together as patches. On the live graph (4596 nodes, 10898 relationships)
  the median relationship between two ordinary nodes of the `providers`
  island went from 8.8 to 6.1 node widths, and from 3.7 to 3.2 over the
  whole graph. A hub's own relationships now fan out from the middle of its
  neighbours, so they are longer than before.
- **Cypher: `<`, `<=`, `>`, `>=` work on two lists and on NaN** (issue
  #890). Both raised `type mismatch: expected comparable types`, though
  `ORDER BY` sorts lists and NaN: a filter such as `WHERE x > 2` failed for
  the whole statement when one `x` was NaN. As in Neo4j, two lists now
  compare item by item (`[1, 2] < [1, 3]`, `[1] < [1, 2]`), and every
  ordering test with NaN is `false`. An ordering test between two
  different kinds of value (`1 < 'a'`) is an error as before.
- **Web UI: a large graph is laid out as islands of related nodes** (issue
  #854). The overview of thousands of nodes came out as one even disc, its
  relationships running across it in every direction. A fresh layout now
  finds the groups of the graph - nodes related more among themselves than
  to the rest (Louvain) - lays each group out on its own and packs the
  groups with room between them, groups that share relationships side by
  side; nodes with no relationship are kept together in one more. On a
  4596-node, 10898-relationship graph the median relationship spans 2.5
  node spacings instead of 5.4 and one in ten is longer than ten instead of
  one in four; the layout takes 2.7 s instead of 4.1 s. The picture takes
  about twice the area, the room between the groups.

- **Cypher: `+` joins a string with a number or a boolean, and adds an
  element to either end of a list** (issue #859). `'f' + 1`, `1 + '2'` and
  `'x' + true` were type errors; they now give `"f1"`, `"12"` and `"xtrue"`,
  the other side written as `toString()` writes it. So
  `UNWIND range(1, 30) AS i CREATE (:File {name: 'f' + i})` works.
  `[1, 2] + 3` gives `[1, 2, 3]`, `0 + [1, 2]` gives `[0, 1, 2]`, and a
  string next to a list is one more element. Null still gives null; `-`,
  `*` and the other operators still refuse a string.

- **Two stores whose logs share a directory keep their own identity and
  stamps** (issue #826). A durable store's sidecars were named after the
  directory (`origin.json`, `stamps.jsonl`, `tombstones.json`,
  `sequences.json`, `semantic.json`), so two stores side by side (`a.gbk`,
  `b.gbk`) shared one replica origin, and node 1 of one store took the later
  stamp of node 1 of the other on open - which decides Last-Writer-Wins in
  delta sync. The sidecars are now named after the log file
  (`a.gbk.origin.json`, …), as the lock already was. A store written before
  takes over its fixed-name files when it is alone in its directory; next to
  another store's log it starts with a fresh origin and the lowest stamps and
  copies the tombstones, sequences and registrations. A restore writes the
  engine's sidecars under the restored log's name. drevo-core: `native::sidecar_path`,
  `native::adopt_legacy_sidecar`.
- **Procedure arguments read the row** (issue #818). `UNWIND $questions AS q
  CALL drevo.rag.context(q) YIELD text RETURN q, text`, `MATCH (m:Message)
  WITH m.text AS q CALL drevo.rag.retrieve(q) …`, `fts.search(q, k)`,
  `drevo.search.hybrid`, `drevo.memory.recall` and every other procedure that
  evaluated its arguments with no row failed with `UnboundVariable` (the
  variable was "not defined") and worked with literals and parameters only.
  A `CALL` now runs once per input row with its arguments evaluated against
  that row, and each row is joined with its own results, in row order.
  **Behaviour change:** a graph-writing procedure (`drevo.memory.addMessage`,
  `recordReasoning`, `rememberEntity`, `assertFact`, `retractFact`,
  `addSource`, `addChunks`, `drevo.rag.context`, `drevo.rag.pruneTraces`)
  after a clause that produces several rows now runs once per row, and not
  at all when there are no rows; it used to run exactly once either way. A
  standalone `CALL` is unchanged, and any other call whose arguments read
  nothing from the row is still evaluated once.
- **Two-phase commit no longer conflicts at graph level** (issue #828).
  `drevo.tx.prepare` failed with `Neo.TransientError.Transaction.Outdated`
  after any commit made since `BEGIN`, even to unrelated nodes, and with
  `Neo.TransientError.Transaction.LockAcquisitionTimeout` while any other
  transaction was prepared - so every two-phase-commit participant on a
  server was serialized. A prepare now follows the rule of `COMMIT`: it
  conflicts only with a commit that wrote what it wrote, and waits only for a
  prepared transaction it overlaps (the same node or relationship, a
  relationship to a deleted node, or a `UNIQUE` value both claim). Several
  transactions can be prepared at once and resolved in any order, also after
  a restart. In `drevo-core`, `NativeGraph::tx_prepare` returns
  `PrepareError::Conflict` / `PreparedPending` under these rules.
- **Full-text search leaves the server's bookkeeping out** (issue #819).
  `fts.search`, `db.index.fulltext.queryNodes`, `drevo.search.hybrid`, the
  REST `/search/fts` and the Web UI search returned `:ContextTrace` nodes
  (every traced question was a hit for the same question asked again) and
  `:IngestItem` nodes (a submitted text was found as its queue rows), and
  their text shifted the BM25 scores of everything else. `:ContextTrace`,
  `:IngestJob` and `:IngestItem` are no longer full-text indexed; `:Message`
  and `:ReasoningTrace` stay searchable, and traces and jobs are read by id
  as before. An existing store needs nothing: the index is rebuilt when the
  server starts. In `drevo-core`, `NativeFtsIndex::without_labels(labels)`
  makes an index that leaves out nodes carrying one of the labels.
- **Full-text search reads the transaction's own writes** (issue #817).
  `fts.search`, `fts.searchRelationships`, `db.index.fulltext.queryNodes`,
  `drevo.search.hybrid`, `drevo.memory.recall` and the `drevo.rag.*`
  procedures used to fail with "searches the full-text index, which covers
  committed data only" (`Neo.ClientError.Transaction.ForbiddenDueToTransactionType`
  over Bolt) once their statement or explicit transaction had written - so
  `addMessage` followed by `drevo.rag.context` in one `execute_write`, or two
  traced `drevo.rag.context` calls in one statement, could not run. They now
  find what the transaction created or changed, leave out what it deleted,
  and rank with the scores the same search gives after `COMMIT`; a search
  in a transaction that has not written answers as before. In `drevo-core`,
  `NativeFtsIndex::search_with_changes` and
  `NativeFtsRelIndex::search_with_changes` take the transaction's
  `tx_changes`. `NativeQueryContext::tx_has_written` is replaced by
  `NativeQueryContext::tx` (the statement's transaction and its graph).
- **`scripts/drevo-restart.sh` forwards the extraction, ingest and community
  settings** (issue #821). A container restarted by the script, or recreated
  by the watchdog, came up without `DREVO_EXTRACT_UPSTREAM`,
  `DREVO_EXTRACT_API_KEY`, `DREVO_EXTRACT_MODEL`, `DREVO_EXTRACT_TIMEOUT_MS`,
  `DREVO_INGEST_WORKERS`, `DREVO_INGEST_MAX_ATTEMPTS`,
  `DREVO_INGEST_RETRY_BASE_MS` and `DREVO_COMMUNITY_MAX_LLM_SYNC` even when
  the environment file set them: a separate extraction endpoint or model,
  the ingest worker count and the LLM summary cap silently fell back to
  their defaults.
- **An ingest item deleted while the model answered it no longer leaves its
  job `running` forever, and a chunk-id mismatch fails the item with the
  reason** (issue #806). The scheduler matches the item before writing its
  extraction, so nothing is written for an item that is gone; its slot is
  given back and the job finishes once nothing else is left - `cancelled`
  when it lost items, its counters taken from the items that remain. An item
  whose chunk is not found after the write (the job's `source_id` differs
  from its config's `source`) is `dead` with `last_error` "chunk `<id>` not
  found after ingest: the job's source_id … differs from config.source …"
  instead of staying `running` with no error. While no extraction endpoint is
  installed the scheduler sleeps instead of reading the jobs every second;
  installing one (`POST /config/extract`, `drevo::extract::install`) wakes
  every database's scheduler and the queued jobs start.
- **The vendored Web UI libraries ship with their licence notices** (issue
  #827). drevo redistributes cytoscape, layout-base, cose-base,
  cytoscape-fcose, webcola and cytoscape-cola (all MIT) inside
  `drevo-server`; five of the six files carried no copyright or permission
  notice, and nothing else in the repository, the crate or the Docker image
  did. `static/web/vendor/LICENSES.txt` lists every vendored file with its
  package, version, licence and copyright line, followed by the licence
  text; it is embedded in the binary and served at
  `GET /ui/vendor/LICENSES.txt`.
- **Web UI: the overview no longer downloads the whole graph dump** (issue
  #846). On every page load and every Refresh the browser fetched
  `GET /export/json` - 115 MB for a store of 4582 nodes, 67 MB of it
  embeddings - to draw a sample of 50 nodes. It now fetches the new
  `GET /export/overview`: every node and relationship with its kind, title
  and the property values of up to 256 bytes of JSON, the keys of larger
  values listed under `omitted`. On the same store that is 3.3 MB. A node's
  full properties are fetched (`GET /nodes/{id}`) when it is opened in the
  inspector; a relationship's inspector names the values it does not show.
  `/export/overview` needs the same privilege as `/export/json`.
- **Web UI: the node limit reaches 5000 and the field shows the value in
  use** (issue #822). **Show … nodes** accepted any number, drew at most
  2000 and kept showing what was typed. The limit is now 5000, and a value
  above it, below 1 or not a number is replaced in the field by the one
  used.
- **Web UI: a large overview no longer freezes the tab** (issue #823). From
  250 nodes on the graph was laid out by fcose in one call: 2.1 s for 500
  nodes and 13.9 s for 2000, with no repaint and no clicks, and again on
  every double-click expand. Such a graph is now arranged by d3-force in
  short steps between which the tab paints and answers, with a progress bar
  on the canvas. On a copy of a real store: 500 nodes in 0.7 s, 2000 nodes
  (8224 relationships) in 3-5 s, 4582 nodes (10 894 relationships) in
  7-9 s, with no pause longer than about a second. Expanding a node of a
  large graph fits the new nodes in and leaves the others where they are.
  Graphs under 250 nodes keep the fcose layout. d3-force 3.0.0 and its
  three modules (d3-dispatch, d3-quadtree, d3-timer 3.0.1; ISC) are
  vendored under `static/web/vendor/` and listed in `LICENSES.txt`.
- **Web UI: nodes and titles of a large overview no longer overlap** (issue
  #824). About half of the circles of a 2000-node overview lay on another
  one, and the titles covered both. The layout now places each node as the
  box of its circle and its title, at the size it is drawn with, and
  finishes with WebCola's overlap removal: on the same copy no two boxes
  overlap at 500, 2000 and 4582 nodes. The labels of the eight most
  connected nodes still grow when zoomed out, as before.
- **`scripts/drevo-restart.sh` forwards every server setting that needs
  only its value** (issue #840). The script passed on a hand-kept list, and
  22 settings the server reads were not on it: `DREVO_READ_ONLY`,
  `DREVO_WAL_FORMAT`, `DREVO_ENCRYPTION_KEY`, `DREVO_TX_ISOLATION`,
  `DREVO_TX_CONFLICT_HISTORY`, `DREVO_MAX_TX_WRITES`,
  `DREVO_PREPARED_TX_TIMEOUT_SECS`, `DREVO_PREPARED_TX_WARN_SECS`,
  `DREVO_MAX_CONNECTIONS`, `DREVO_HTTP_MAX_IN_FLIGHT`, `DREVO_HTTP_FORMATS`,
  `DREVO_SLOW_QUERY_MS`, `DREVO_AUDIT_LOG`, `DREVO_AUDIT_QUERY_TEXT`,
  `DREVO_EXPAND_MAX_HOPS`, `DREVO_EXPAND_MAX_NODES`,
  `DREVO_RAG_TRACE_RETENTION_DAYS` and the five `DREVO_OIDC_*`. Set in the
  environment file, they looked applied and were not. They are forwarded
  now, so **a setting already present in that file takes effect at the next
  restart**. Settings that also need a mount or a published port are named
  in the script header. A test fails when the server gains a setting the
  script neither forwards nor excepts with a reason.
- **`scripts/drevo-restart.sh`: a variable exported in the shell wins over
  the environment file** (issue #844). The script said so and did the
  opposite: it read `~/.drevo.env` after the shell's environment, so
  `DREVO_IMAGE=ice1x/drevo:X scripts/drevo-restart.sh` restarted on the image
  named in the file and reported success; the same held for the ports, the
  container name and every forwarded setting. The shell's `DREVO_*` values
  are now put back after the file is read. A variable exported empty leaves
  that setting out for the one restart; a variable set only in the file is
  used as before.
- **A failing statement that calls a writing procedure leaves nothing
  behind** (issue #796). In plain auto-commit (no triggers, no
  authentication) the `drevo.memory.*` writers (`addMessage`,
  `recordReasoning`, `rememberEntity`, `assertFact`, `retractFact`,
  `addSource`, `addChunks`), a `drevo.rag.context` that records a trace,
  and `drevo.rag.pruneTraces` wrote straight to the graph, so a constraint violation or a later failing `CALL` in the
  same statement left part of their writes. Every statement that calls a
  writing procedure now runs as one transaction, as plain `CREATE`/`MERGE`
  statements already did: one WAL record and fsync per statement, nothing
  kept on failure. A `drevo.rag.context` without `session` or `trace` stays a
  read.

- **A question in plain language finds its seeds** (issue #820). The
  full-text leg required every word of the query, so `drevo.rag.retrieve` /
  `drevo.rag.context` returned nothing for "who watched the storm from the
  lighthouse" without an embedder, and with one the seeds came from the
  vector leg alone. Full text gains an any-word mode - a node matches when it
  holds any word of the query and ranks by the BM25 weight of the words it
  holds - as `ftsMode: 'all' | 'any'` in the config of `drevo.rag.*` and
  `drevo.search.hybrid`, and as an optional third argument of `fts.search` /
  `fts.searchRelationships` (`{ftsMode: 'any'}`). **Behaviour change:** the
  graph-RAG procedures default to `'any'`; pass `ftsMode: 'all'` for the old
  seeds. `fts.search`, `drevo.search.hybrid`, `drevo.community.query`,
  `drevo.memory.recall` and `db.index.fulltext.queryNodes` keep `'all'`. A
  context trace records the mode, and a trace recorded before replays as
  `'all'`. In `drevo-core`: `FtsMatch` and
  `NativeFtsIndex::search_matching` / `search_matching_with_changes` (and
  the same on `NativeFtsRelIndex`).
- **`drevo.community.summarize` writes LLM summaries and runs as a job**
  (issue #804). `mode: 'llm'` was a stub that always failed, and `'auto'`
  always wrote extractive summaries: both now ask the chat model of
  `drevo.extract.*` (`DREVO_EXTRACT_UPSTREAM`, `model` overriding its own)
  with the community's extractive view, keeping the extractive keywords.
  `async: true` was refused; it now stores an ingest job with `pipeline:
  'community'` and yields its `jobId` (a new trailing column, `null` on
  synchronous rows); the scheduler runs the call with the ingest retries and
  backoff. The model is never asked during a write: the call plans
  read-only, asks the model outside any transaction, lock, scheduler gate
  or statement timeout (each request bounded by `DREVO_EXTRACT_TIMEOUT_MS`),
  then writes with the answers, so a retried commit does not ask again. A
  synchronous `mode: 'llm'` over more than `DREVO_COMMUNITY_MAX_LLM_SYNC`
  (default 20) communities is refused with a pointer to `async: true`, and
  `'auto'` falls back to extractive there; `'llm'` needs the statement to
  open with the call. The error without a chat model now says which
  variable configures one.

- **`drevo.rag.evaluate` runs the `'rag-global'` strategy** (issue #807). It
  refused it as if community summaries did not exist; it now runs
  `drevo.rag.context` with `scope: 'global'` and the config's
  `communityLayer`, scored like the other strategies, so one gold set compares
  local (`'rag'`) against global retrieval. It joins the default strategies
  when that layer holds a `:Community`; naming it when the layer has none
  fails with "run `drevo.community.summarize` first".
- **A direct `drevo.extract.ingest` call no longer runs the model while
  holding up other writers, nor asks it again on a retry** (issue #805). A
  statement opening with the call ran its model calls inside its write, so
  every other writing statement on the database waited for the whole
  extraction, and a commit conflict re-ran every model call (up to 8 times).
  The statement now reads the call's arguments and asks the model first,
  outside the writers' turn and the statement timeout (the model is bounded
  by `DREVO_EXTRACT_TIMEOUT_MS`, the write by `DREVO_QUERY_TIMEOUT_MS`), then
  writes what it found the way an ingest job does. A call that only runs per
  row (`UNWIND … CALL drevo.extract.ingest(…)`, as in a trigger) still asks
  during the write, but a retried write reuses the answers.
- **`drevo.search.hybrid` refuses `weights` that are all zero** (issue #808).
  `{fts: 0, vector: 0}` scored every node 0 and silently returned no rows; it
  is now an error, "weights must not all be zero", as for
  `drevo.pagerank.personalized`. One zero leg is still allowed.

- **`asOf` is parsed as a timestamp** (issue #808). `drevo.graph.expand`,
  `drevo.memory.factsAt` and `drevo.rag.retrieve` / `drevo.rag.context`
  compared `asOf` with `valid_from` / `valid_until` as strings, so
  `'yesterday'` was accepted and `'2024-03-01T02:00:00+02:00'` (00:00 UTC)
  counted as later than `'2024-03-01T00:30:00Z'`. `asOf` must now be an
  RFC 3339 timestamp (any offset, fractional seconds) or a date
  (`'2024-03-01'`, midnight UTC); it is normalised to UTC as `datetime()`
  writes it, compared as an instant against bounds that parse, and anything
  else is an error naming `asOf` with an example.

- **A second citation of a cited fact is kept** (issue #808).
  `drevo.memory.assertFact` with a provenance map on a fact that already
  cited a passage wrote the new `:Source` / `:Chunk` but dropped the
  citation, leaving them unreferenced and missing from
  `drevo.memory.evidence`. The fact keeps its first citation in its own
  properties; each further one is now
  `(:Chunk)-[:EVIDENCES {fact_id, quote, offset, length, created_at}]->(subject)`,
  and `evidence` lists every citing chunk, newest first, once each.

- **`drevo.rag.context` markdown has the layout of drevo-py's
  `Context.to_text('markdown')`** (issue #808), as #783 promised: `## Seeds`
  / `## Neighbours` with `- name (kind=Label, id=7)` lines sorted by kind,
  name and id, and `## Edges` with `- 3 -[REL]-> 4 (id=12, weight=1.0)` lines
  sorted by ends and id, `- (none)` for an empty section; a node's other text
  values and provenance follow its line. It was `## Entities` /
  `## Relations` in rank order. The budget still takes nodes best-ranked
  first; `triples` and `json` are unchanged. `Subgraph` gains `rel_weights`.

- **An index rebuilt from a snapshot could skip a commit made during the
  rebuild** (issue #770). The label, property, path, text, point and
  full-text indexes and the value cache rebuild when the change feed was
  trimmed past their cursor, and the path, text and point indexes when their
  definitions change. They took the cursor from the feed head read after the
  rebuild, so a commit landing in between was never indexed until the node
  changed again. They now resume from the head read before the snapshot.

- **Soft keywords can name variables** (issue #765). `RETURN 1 AS starts`,
  `WITH … AS ends`, `MATCH (contains:Stop)`, `UNWIND list AS in` and the
  like were parse errors ("expected identifier"); Neo4j accepts them. The
  keywords that only ever stand between operands or inside a clause -
  `starts`, `ends`, `contains`, `in`, `is`, `on`, `by`, `asc`, `desc`,
  `and`, `or`, `xor` - now name variables, aliases, pattern and path
  variables, `UNWIND`/`FOREACH`/`reduce`/list-predicate variables and
  `YIELD` aliases, keeping their written casing. Each still works as a
  keyword in its own position; clause keywords and expression openers
  (`CASE`, `EXISTS`, `NOT`, `ALL`, `TRUE`, `FALSE`, `NULL`, …) stay
  reserved.

- **A lookup by property value could miss a node committed while the indexes
  caught up** (issue #768). The service recorded the change-feed head after
  syncing its indexes, so a commit landing in between counted as indexed
  although the property index had not read it; `MATCH (n:Note {title: …})`
  then missed that node until the next write, while a label scan found it.
  The head is now read before the indexes sync.

- **`scripts/drevo-restart.sh` did not forward `DREVO_TEXT2CYPHER_*`**, so a
  text-to-Cypher upstream set in `~/.drevo.env` never reached the container
  and the Web UI's **Ask** reported "not configured". The three variables
  are forwarded like the embeddings ones.

- **`MATCH … ORDER BY … LIMIT k` held every matched row until the sort**
  (issue #743). Two such scans over 240,451 road junctions, each returning
  six rows, took up to 183 MB of transient heap that the allocator then kept
  as RSS. The MATCH now holds only the `SKIP + LIMIT` rows that sort first
  (ties in scan order, as before) and the clause after it sorts those. The
  rows are the same; on 50,000 nodes the peak for `… ORDER BY n.i DESC
  LIMIT 6` is a few MB instead of about 40.

- **A binary log reopened about twice as slowly as the same log as JSON**
  (issue #740). `cbor`, `msgpack` and `cbor-zstd` records were read into a
  `serde_json::Value` tree and converted from there; they are now read and
  written straight from the ops. A road network's log of 518,828 records
  reopens in 1.33 s as `cbor` (was 2.35 s; 1.25 s as `json`) and 1.10 s as
  `msgpack`; a knowledge graph's `cbor` log in 208 ms (was 291 ms). Logs
  written before and after read each other. `cbor-compact` keeps the tree
  its key transform works on and is unchanged.

- **Reading a `cbor-zstd` log of small records took twice as long as
  `cbor`**: a zstd context was created for every record. One context per
  thread is reused, and a record's buffer is sized from its frame header;
  the road network's log now reopens in 2.5 s against 2.4 s as `cbor`
  (was 4.6 s).

- **The Bolt idle timeout counted a running statement as idle time** (issue
  #730). `DREVO_IDLE_SESSION_TIMEOUT_MS` was measured from when a message
  arrived, so after a statement longer than the limit a client that took a
  few milliseconds before its next message had its connection closed and its
  transaction rolled back. Idleness is now measured from the last reply.

- **An aggregation inside another expression was refused** (issue #729).
  `size(collect(x))`, `toFloat(sum(x)) / count(x)`, `collect(x)[0]`,
  `collect(x)[0..3]`, `{c: count(*)}`, `[y IN collect(x) WHERE …]`,
  `any(y IN collect(x) WHERE …)` and `reduce(s = 0, y IN collect(x) | …)`
  failed with "unsupported Cypher feature"; the aggregation is now folded over
  the group and the expression evaluated around it, as in Neo4j.

- **Every write transaction copied the whole graph's adjacency** (issue
  #716). A transaction's copy of the store now shares the adjacency lists
  (in chunks of 64 nodes), embeddings and the kind / title indexes with the
  committed store until it writes them: one `SET` in an `execute_write` on
  a 112k-node, 210k-relationship graph went from +22 MB and 17 ms to
  +0.1 MB and 0.3 ms, with the store's own size unchanged.
- **`MATCH … WITH n LIMIT k` built every match first** (issue #714). A
  `MATCH` whose rows the next `WITH` / `RETURN` cuts to a constant `LIMIT`
  (no `ORDER BY`, `DISTINCT`, aggregation or `WITH … WHERE`) now stops once
  it has enough, and a one-node pattern projects only the nodes it keeps:
  `MATCH (n) WHERE n.c = 1 WITH n LIMIT 2000` on 50,000 nodes peaks at
  1.3 MB instead of 31 MB - the delete loop importers run (`… LIMIT 2000
  DETACH DELETE n`).
- **Memory not given back after deleting and rewriting a large graph**
  (issue #711). The Docker image sets `MALLOC_ARENA_MAX=2`: with one glibc
  arena per busy thread, the memory a delete and rewrite freed stayed
  resident (265 MB → 398 MB on a 112k-node road graph, 198 MB after a
  restart); with two arenas the process settles at 219 MB. drevo's own live
  heap returns to the graph's size. Set the variable too when running the
  binary on Linux outside the image.
- **`MATCH` by an indexed property inside a transaction scanned every
  node** (issue #686). In an explicit transaction (a driver's
  `execute_write`), and in auto-commit statements run as one transaction
  (triggers, existence constraints, restricted users), `MATCH (n:L {key:
  r.x})` read all nodes per row: 30 ms a row on 20,000 nodes. The label,
  property, path and text indexes now serve these statements whenever
  nothing was committed since the transaction began, completed with the
  nodes the transaction wrote; 300 `UNWIND` rows on 20,000 nodes take
  milliseconds instead of seconds.
- **Relationships lost in a fresh database** (issue #708). In a database
  that had never held relationships, the first ones created between nodes
  far apart in the id space (about 100 of 2,000 with 112,000 nodes) were
  written to the log but not visible: not from either endpoint, not by id,
  not after a restart. The id-indexed tables behind the adjacency lists
  hid an entry first stored as an outlier once the table grew past its id.
  The log always held every relationship, so restarting on a fixed build
  shows them all again - an importer that re-created the missing ones as
  a workaround will then see those twice.

- **Docs: three links pointed at headings that do not exist** (issue #882).
  The link to the container quick start in `PHASE-HISTORY.md`, the link to
  the aggregation section in the Cypher reference and the link from the
  migration guide to the CDC section of the admin guide opened the top of
  the page. `tests/docs_anchor_links_tests.rs` now checks every link between
  the repository's markdown files against the headings of its target.

- **Cypher: comparisons chain** (issue #889). `a < b <= c` was read as
  `(a < b) <= c`: a range test such as `WHERE 20 < p.age <= 30` failed with
  `type mismatch: expected comparable types, got Boolean vs Integer`, and a
  chain of `=` gave a wrong answer without failing (`1 = 1 = 1` was
  `false`). As in Neo4j a chain is now the conjunction of its neighbouring
  pairs: `a < b <= c` is `a < b AND b <= c`, with `=` and `<>` chaining the
  same way. **`a = b = c` changes its answer**: it used to compare the
  boolean `a = b` with `c`; write `(a = b) = c` for that.

### Changed

- **A prepared two-phase-commit transaction no longer pauses every write**
  (issue #749, slice 4). While a transaction is prepared, a Cypher statement
  or explicit transaction now waits (the same retryable
  `Neo.TransientError.Transaction.LockAcquisitionTimeout` / HTTP 503) only if
  it writes a node or relationship the prepared one wrote, links to a node it
  deleted, deletes a node its relationships need, or would break a declared
  constraint once it commits. Writes on other records commit as usual, and
  resolving the prepared transaction still cannot fail. Direct REST and
  embedded engine writes still wait whatever they touch.

- **Explicit transactions that touch different records no longer roll each
  other back** (issue #749). The default isolation is now *snapshot*: a
  transaction commits unless a transaction that committed after it began
  wrote a node or relationship it also wrote, or deleted an endpoint of a
  relationship it wrote; its writes are then applied on top of the others'.
  Before, any commit in between was a conflict. Eight writers running ten
  transactions each on different nodes no longer need retries. Updates are
  never lost and unique / existence constraints are checked on the combined
  result, but *write skew* is now possible: two transactions that each read
  what the other writes can both commit. To keep the old rule, set
  `DREVO_TX_ISOLATION=serializable`, or send `drevo.isolation: serializable`
  in one transaction's metadata (Python driver:
  `@unit_of_work(metadata={"drevo.isolation": "serializable"})`). Node and
  relationship ids now come from one counter shared by all transactions, so
  a rolled-back transaction leaves a gap in the ids. New metric
  `drevo_tx_merged_commits_total`; databases created with `CREATE DATABASE`
  now inherit the conflict-history size and the isolation.

- **An unsupported Cypher form is a client error over Bolt** (issue #733).
  An unknown function or an aggregation where none is allowed (for example
  in the body of a list comprehension) now fails with
  `Neo.ClientError.Statement.UnsupportedOperationError` instead of
  `Neo.DatabaseError.General.UnknownError`, and the message reads
  ``function call `triage.score` is not supported`` with no roadmap note.
  `ExecError::Unsupported` no longer has a `task` field.

- **Weighted path search reads relationships in place** (issue #684).
  `drevo.path.weighted` no longer copies every relationship record it
  visits: the new `GraphEngine::for_each_edge_of` (and
  `GraphSnapshot::for_each_edge_of`) hands each one by reference. On the
  Sofia road network a route is 11-23% faster (driving A* 90 → 80 ms,
  walking Dijkstra 137 → 105 ms), and reading every drivable junction's
  relationships takes 5 ms instead of 68 ms.
- **A writing auto-commit statement is one transaction** (issue #715).
  Its writes go to the log as one record with one fsync, and a statement
  that fails - an error, the statement timeout, `TERMINATE TRANSACTIONS` -
  leaves none of them, as in Neo4j (before, the writes made before the
  failure stayed). On a durable store, creating 2,000 nodes in one
  statement went from 11.5 s to 22 ms and deleting 2,000 from 16.6 s to
  43 ms. Concurrent auto-commit writers take turns.
- **drevo-core 0.2: `Properties` is a compact map** (issue #687). It is no
  longer a public `HashMap<String, serde_json::Value>` newtype: entries are
  a vector sorted by name and names are shared across every record, which
  cuts the heap of the restarted Sofia road graph by 11% (RSS by 14%). The
  map keeps the familiar methods (`get`, `insert`, `remove`,
  `contains_key`, `iter`, `keys`, `values`, `len`, …) with `&str` keys;
  build one with `Properties::new()`, `Properties::from(hash_map)`,
  `Properties::from([("k", value)])` or `collect()`. Serialized forms (WAL,
  dumps, HTTP) are unchanged.

### Added

- **The nodes nearest to a latitude/longitude: `CALL drevo.spatial.nearest(label,
  {lat, lon}, {k, maxMeters, where, lat, lon}) YIELD node, meters`** and
  **`CREATE POINT INDEX … FOR (n:Label) ON (n.lat, n.lon)`** (issue #764).
  The procedure returns the `k` nodes with `label` closest to a point by
  great-circle distance, nearest first, optionally within `maxMeters` and
  only those whose properties equal `where`. A point index keeps the
  positions in a grid that follows writes, survives a restart and stays on a
  lean database (`setSecondary(false)`); without one the call reads every
  node with the label. Snapping a point to the nearest of 243,049 junctions
  takes 20 µs at p95 through the index against ~120 ms by scan
  (`benches/spatial_nearest_bench.rs`). Also `NativeService::nearest` and
  `drevo_core::native_point_index`.

- **Every node within a cost budget: `CALL drevo.path.reachable(start,
  {maxCost, …}) YIELD node, cost, path`** (issue #763). One Dijkstra search
  from `start` returns each node it reaches within `maxCost`, at its least
  cost, cheapest first - isochrones, and the walk from a place to every
  nearby stop. It takes the `relTypes`, `direction` and `cost` options of
  `drevo.path.weighted`, plus `targets: {label}` (return only those nodes,
  search through all), `limit` and `path: true`. Also
  `NativeService::reachable` and `drevo::weighted_path::reachable`.
- **Public-transport routing: `CALL drevo.path.timetable(starts, ends,
  options) YIELD arriveAt, departAt, transfers, legs`** (issue #762). It
  plans "leave at 08:10 from near here, arrive there as early as possible"
  over a timetable stored in the graph: hop relationships between
  consecutive stops carry `dep` / `arr` / `trip` / `svc` lists, one entry per
  trip, and footpaths carry seconds. It returns one journey per number of
  transfers that arrives earlier than every journey with fewer, with its
  legs (access, rides with their hops, walks, egress). Options: `departAt`,
  service `days` with an offset (yesterday's trips past midnight),
  `minTransfer`, `maxTransfers`, `maxDuration`, and the relationship and
  property names. The native call is `NativeService::timetable`. On a
  synthetic city the size of Sofia's weekday feed, see
  `benches/timetable_bench.rs`.

- **Slow statements are logged** (issue #752). With `DREVO_SLOW_QUERY_MS`
  set, every statement that runs longer is logged once at WARN (target
  `drevo::slow_query`) with its duration, text, parameter names (never
  values), protocol, user and database, in auto-commit mode and in explicit
  transactions alike. It shows in the problem feed and the Web UI's
  notifications and is counted in `drevo_slow_statements_total`. The
  threshold can be changed at runtime from the Settings panel or
  `POST /config/slow-query`. Off by default.

- **An explicit transaction has a write limit** (issue #751). A transaction
  keeps every write in memory until it commits, so one `BEGIN` that never
  commits could grow the server until the OS killed it. `DREVO_MAX_TX_WRITES`
  (default 1,000,000; `0` = no limit) caps the writes one transaction may
  buffer. The statement that goes over fails with Neo4j's
  `Neo.ClientError.General.TransactionOutOfMemoryError` (HTTP 507, gRPC
  `RESOURCE_EXHAUSTED`, drevo-py `TransactionTooLarge`), which drivers do not
  retry, and the transaction is rolled back. `SHOW TRANSACTIONS` gains a
  `bufferedWrites` column, and drevo-py gets `Drevo.set_max_tx_writes()`.
  Auto-commit statements are not limited.

- **Rejected transaction commits are classified and counted** (issue #749,
  slice 1). Each database keeps the records the newest `DREVO_TX_CONFLICT_HISTORY`
  (default 10,000) commits wrote, deleted and depend on, and when an explicit
  transaction fails with `Transaction.Outdated` the engine records whether a
  commit it did not see touched the same nodes or relationships (`overlap`),
  none did (`would_pass`) or the transaction outlived the history (`history`).
  `drevo_tx_conflicts_total{reason}` on `/metrics` exposes the counts. The
  decision itself is unchanged: this slice measures how much a per-record rule
  would gain before one lands (design: `docs/rfc-per-entity-conflicts.md`).

- **Connection limits** (issue #750). A server serves at most
  `DREVO_MAX_CONNECTIONS` Bolt connections (default 512) and
  `DREVO_HTTP_MAX_IN_FLIGHT` HTTP requests (default 256) at once. A Bolt
  connection over the limit is refused at `HELLO` with
  `Neo.TransientError.Request.NoThreadsAvailable`, which the Neo4j drivers
  retry; an HTTP request over it gets `503` with `Retry-After: 1`, while
  `/health`, `/ready` and `/metrics` are always served. New metrics
  `drevo_connections_rejected_total{protocol}` and
  `drevo_connections_active{protocol}`; `0` turns a limit off.

- **Cypher reference: a _Concurrency_ section.** What happens when two
  transactions overlap, in one place: every statement and transaction reads
  one snapshot; writers never wait, so there are no deadlocks; an explicit
  transaction that commits after another one fails with the retryable
  `Neo.TransientError.Transaction.Outdated` (Python `TransactionConflict`)
  and the drivers' managed transactions retry it; auto-commit statements are
  retried by the server. With a "coming from PostgreSQL" table (`40P01`,
  `statement_timeout`, `pg_terminate_backend`, …) and a pointer from the
  admin guide's timeouts section.

- **The text-to-Cypher provider is set at runtime** (issue #747). The Web
  UI's Settings panel has a *Text-to-Cypher (Ask)* section - chat completions
  URL, write-only API key, model - backed by `GET`/`POST /config/text2cypher`.
  A save is kept in `<data dir>/text2cypher_config.json` (owner-only, sealed
  under encryption at rest, included in server backups and rekeyed with the
  other files), wins over `DREVO_TEXT2CYPHER_*` at the next start, and
  `drevo.cypher.fromText` uses it from the next call with no restart.

- **Admin guide: Memory footprint.** What a graph costs in memory, measured
  on a 524,368-entity road network: 512 B per entity for the graph itself
  and 1,489 B with every secondary index, the record layout behind those
  numbers, and the three things to do when a graph has to fit a small box.

- **`DREVO_WAL_FORMAT=cbor-compact` and `cbor-compact-zstd`** (issue #738).
  CBOR records whose built-in field names (`UpsertNode`, `id`, `kind`,
  `created_at`, …) are small integers; property names stay text. A road
  network's log of 518,828 small records went from 91.7 MB as `cbor` to
  59.2 MB; a knowledge graph's log of embeddings from 12.8 MB as
  `cbor-zstd` to 12.1 MB as `cbor-compact-zstd`. Same framing, checksums,
  recovery rules, compaction and encryption as the other binary formats;
  needs only the `format-cbor` feature (`wal-zstd` for the compressed one).

- **`DREVO_WAL_FORMAT=cbor-zstd`** (issue #688). CBOR records compressed one
  by one with zstd, behind the `wal-zstd` feature (in the Docker image). On
  a knowledge graph with 2,152 embeddings the compacted log measured 73.8 MB
  as JSON, 19.5 MB as CBOR and 12.8 MB as `cbor-zstd`; reopening took 195,
  259 and 277 ms. A compressed log keeps the framing, checksums and
  recovery rules of the other binary formats, works under encryption at
  rest, and is converted to or from any other format by compaction.

- **Admin guide: Upgrading a server.** The steps to move a data directory
  to a new image: copy it, choose `DREVO_AUTH` before the first start (an
  image that requires a login otherwise creates `neo4j` with a generated
  password and refuses clients without credentials), read the first-start
  log, compare the node count.

- **`elementId()`** (issue #707). `elementId(n)` / `elementId(r)` return
  the id as a string, the `element_id` Bolt 5 drivers see, and
  `MATCH (n) WHERE elementId(n) = $e` (or `IN $ids`) is a lookup by id.
- **`SHOW CONNECTIONS` / `TERMINATE CONNECTIONS`** (issue #669). Lists the
  open Bolt connections (with the driver's user agent and the logged-in
  user, idle ones included) and the Web UI's signed-in sessions;
  terminating closes a Bolt connection and rolls back its transaction, or
  logs a Web UI session out. Users see their own; admins see all.
  `SHOW TRANSACTIONS` now names the real `connectionId`.

- **TLS for the gRPC API and Arrow Flight** (issue #655). With
  `DREVO_TLS_CERT` / `DREVO_TLS_KEY` set, `DREVO_GRPC_PORT` and
  `DREVO_FLIGHT_PORT` serve gRPC over TLS (ALPN `h2`) with the HTTPS
  certificate, so `authorization` headers and session tokens no longer
  travel in plain text; a plain-text client gets no answer. In Rust:
  `grpc::serve_tls_with_security`, `flight::serve_tls_with_security`,
  `rpc_tls::incoming`.
- **Bolt 5.0-5.4** (issue #651). The handshake takes version ranges and
  picks the highest version both sides speak, so Neo4j 5.x drivers get
  Bolt 5.4; 4.4 / 4.3 clients are unchanged. Nodes and relationships carry
  `element_id`, `LOGON` / `LOGOFF` log a connection in and out (so
  `driver.verify_authentication()` and per-session `auth` work), and
  `TELEMETRY` is acknowledged.
- **Per-transaction and idle timeouts** (issue #646). Bolt honours the
  `tx_timeout` Neo4j drivers send on `BEGIN` and auto-commit `RUN`, and
  `POST /cypher` takes `timeout_ms`. Past it the statement stops and an
  explicit transaction is rolled back with
  `Neo.ClientError.Transaction.TransactionTimedOutClientConfiguration`;
  `DREVO_QUERY_TIMEOUT_MS` caps the client's value.
  `DREVO_IDLE_SESSION_TIMEOUT_MS` closes a Bolt connection that holds an
  open transaction and sends nothing, rolling the transaction back.
- **Encryption at rest on the server** (issues #645, #701). Built with the
  `encryption` feature (now in the Docker image), `drevo-server` encrypts
  every database's log and sidecars, `database_access.json`, the users
  (`security.json`), the embeddings settings (`embeddings_config.json`) and
  physical backups with the 256-bit key from `DREVO_ENCRYPTION_KEY_FILE` (or
  `DREVO_ENCRYPTION_KEY`). `drevo-server encrypt`, `decrypt` and
  `rotate-key --new-key-file FILE` convert a stopped server's data in place;
  in Rust, `NativeGraph::reencrypt`. Compared with the clear, one durable
  write costs about the same, a 1,000-node batch +10%, reopening a store
  +107%. Nothing in the data directory stays in the clear.
- **Encrypted sidecars in drevo-core** (issue #645). An encrypted store
  also seals `origin.json`, `tombstones.json`, the stamp log,
  `sequences.json` and its backup copies.
- **Encrypted write-ahead log in drevo-core** (issue #645, first part).
  With the `encryption` feature, `NativeGraph::open_durable_encrypted(path,
  format, key)` seals every log record with XChaCha20-Poly1305 under a
  caller-supplied `drevo_core::encryption::Key`: the log starts with a key
  check, so a wrong or missing key fails the open (never read as a torn
  tail), a changed record is refused, and compaction, transactions and
  backups stay encrypted.
- **Sequences** (issue #644). `CALL drevo.sequence.create('bug', {start: 1000,
  step: 1})`, `drevo.sequence.drop`, `drevo.sequence.list`, and the functions
  `drevo.sequence.next(name)` / `drevo.sequence.current(name)`: unique,
  increasing numbers handed out outside transactions, so writers never
  conflict over them; a rollback leaves a gap. Kept in `sequences.json` next to
  the log with block reservation, so a restart never reissues a value; included
  in backups. In Rust: `NativeGraph::sequences()` / `sequence_next`
  (`drevo_core::sequence`).
- **Lean databases** (issue #687). `CALL drevo.indexes.setSecondary(false)`
  drops a database's property-value index, value cache and full-text indexes
  and frees their memory; queries stay correct (property lookups scan,
  full-text procedures are unavailable) and the choice survives a restart.
  `setSecondary(true)` rebuilds them, `drevo.indexes.secondary()` reports
  it. The Sofia road graph after a restart: ~1 GB → ~450 MB.
- **Triggers** (issue #643). `CALL apoc.trigger.install(db, name, statement,
  {phase: 'before'|'after'|'afterAsync'}[, {params}])`, `apoc.trigger.list`,
  `stop` / `start`, `drop` / `dropAll`, and the APOC 4 `add` / `remove` /
  `removeAll` / `pause` / `resume`. The statement runs on every commit that
  changes something and sees `$createdNodes`, `$deletedNodes`,
  `$assignedNodeProperties`, `$removedLabels`, … as in APOC. A failing `before`
  trigger rolls the transaction back (Bolt
  `Neo.ClientError.Transaction.TransactionHookFailed`); a trigger's own writes
  do not fire triggers. Kept per database in `semantic.json`. Procedure names
  may now use keywords after a dot (`apoc.trigger.add`).
- **Weighted paths for routing** (issue #680). `CALL
  drevo.path.weighted(start, end, {relTypes, direction, cost, heuristic,
  maxCost}) YIELD path, cost` returns the path with the lowest summed cost of
  a numeric relationship property (`car_s`, `walk_s`, …), over several
  relationship types and one direction, once per input row. With
  `heuristic: {lat, lon, maxSpeedMps}` it is an A* search, otherwise a
  bidirectional Dijkstra; `maxCost` stops it at a budget, and a negative cost
  is an error. `NativeService::weighted_path` and
  `drevo::weighted_path::weighted_path` do the same in Rust.
- **Web UI: read-only databases** (issue #642). The database picker labels
  read-only databases and shows a `read-only` badge for the active one;
  Shrink is turned off there, and New database on a read-only server.
  `GET /databases` reports `read_only_server`.
- **Read-only databases** (issue #642). `ALTER DATABASE <name> SET ACCESS
  READ ONLY | READ WRITE` switches one database and is remembered across
  restarts (`<data_dir>/database_access.json`). `DREVO_READ_ONLY=true` serves
  every database read-only and writes nothing in the data directory, so it
  can be mounted read-only. Writes and schema changes fail with
  `Neo.ClientError.General.ForbiddenOnReadOnlyDatabase` (HTTP 403);
  `SHOW DATABASES` gains an `access` column and `GET /databases` an `access`
  map.
- **drevo-core: read-only stores** (issue #642).
  `NativeGraph::open_read_only(path)` replays a durable store without ever
  writing to it: no sidecar is created or rewritten and a torn tail stays in
  place, so it opens on read-only media or in a directory the process cannot
  write to. Read-only handles share a store; a writer and a read-only handle
  exclude each other. `set_read_only(true)` refuses writes on a writable
  store until it is switched back. Every write fails with
  `CoreError::ReadOnly` (and `ReadOnly` on the commit, prepare and resolve
  errors); the server answers it with HTTP 403 and Bolt
  `Neo.ClientError.General.ForbiddenOnReadOnlyDatabase`.
- **Web UI: physical backups** (issue #641). The Storage panel lists the
  newest backups (when, full or incremental, databases, size) and takes a
  full backup, or an incremental one that continues the newest.
- **Physical server backups** (issue #641). `POST /admin/backup` backs up
  every database, its schema sidecar, the users and the embeddings
  settings while the server keeps serving; `{"since": "<earlier>"}` makes it
  incremental per database. `GET /admin/backups` lists them;
  `DREVO_BACKUP_DIR` sets where they go (`<data_dir>/backups` by default).
  `drevo-server backup --to DIR [--since DIR]` backs up a stopped server and
  `drevo-server restore --from DIR … --to DATA_DIR` restores, checking every
  checksum and the chain first.
- **drevo-core: online physical backups** (issue #641).
  `NativeGraph::backup_to(dir, options)` copies the write-ahead log and its
  sidecars at a commit boundary while the store keeps serving, with a
  `manifest.json` of sizes and SHA-256 checksums. With `since`, only the log
  bytes written after that backup are copied; after a compaction the backup
  is taken in full and the manifest says why. `backup::restore(chain, wal)`
  checks every file and the chain, then writes a new store.
- **Change events over Server-Sent Events: `GET /events`** (issue #640).
  - Every node or relationship a committed write creates, changes or
    deletes is one event, in commit order. Rolled-back work never appears.
  - The SSE id is the change's cursor, so a client resumes from `?since=`
    or `Last-Event-ID` (which `EventSource` sends) without gaps.
  - A cursor older than the retained 10 000 changes, or one from before a
    restart, gets a `lagged` event telling the client to reload.
  - `labels=` narrows the stream by label or relationship type, and `db=`
    picks the database.
  - With logins required, the stream leaves out what the user may not
    traverse.
  - `CALL drevo.events.post(name, payload)` posts a named application
    event, once per row, delivered as a `posted` event when its statement
    or transaction commits; `names=` picks events by name. Stream
    positions read `<cursor>:<n>` once named events exist.
- **Web UI: Live overview** (issue #640). Ticking **Live** in the Graph
  panel reloads the overview when the graph changes (from any client),
  once per burst of changes. A query or search result on screen stays put
  and **Refresh** is highlighted instead. The setting is remembered per
  browser.

- **`SHOW TRANSACTIONS` and `TERMINATE TRANSACTIONS`** (issue #639).
  - The server lists every running statement and open explicit
    transaction, on every database, under Neo4j's ids
    (`drevo-transaction-42`). Each entry shows who runs it (user, client,
    protocol), the current query, and its start and elapsed time.
  - `TERMINATE TRANSACTIONS 'id', …` stops a statement at its next
    cancellation check with `Neo.ClientError.Transaction.Terminated`.
    An explicit transaction refuses its next statement and its commit, and
    is rolled back.
  - Over Bolt, HTTP, gRPC and Arrow Flight.
  - With logins required, users manage their own; `TRANSACTION MANAGEMENT`
    covers others'.
  - The Web UI's Storage panel lists them, refreshed every few seconds,
    with a Terminate button on each.

### Fixed

- **A long statement right after a write no longer holds up every other
  statement.** The first statement to see the indexes behind the graph
  brought them up to date and then ran under the same exclusive lock, so
  every other query waited for it. It now releases the lock before
  running.

- **Sign in with an identity provider** (issue #638, feature `oidc`, in the
  Docker image). With `DREVO_OIDC_ISSUER` and `DREVO_OIDC_AUDIENCE` set, the
  server accepts an OpenID Connect access token where it accepts a password:
  - HTTP `Authorization: Bearer`;
  - the Bolt `bearer` scheme (`neo4j.bearer_auth`);
  - gRPC and Arrow Flight `authorization` metadata.

  The provider's keys come from its discovery document over HTTPS.
  `DREVO_OIDC_USERNAME_CLAIM` (default `sub`) names the user, and
  `DREVO_OIDC_ROLES_CLAIM` (default `groups`) with `DREVO_OIDC_ROLE_MAP`
  (`admins=admin,devs=editor`) gives the roles. Such a user has no record in
  `security.json` and never gets a local user's privileges or password, even
  under the same name. `SHOW CURRENT USER` and `SHOW USER PRIVILEGES` answer
  from the token's roles. A refused token is audited with its reason. A
  provider makes logins required even with `DREVO_AUTH=none`. drevo-auth
  gains `PrivilegeFilter::Roles` and `AuthManager::security_context_for_roles`.

- **OIDC token validator in drevo-auth** (issue #638, feature `oidc`).
  `TokenValidator` checks a provider's JWT: an RS256 or ES256 signature
  against the provider's key set, then `iss`, `aud` (a string or a list),
  `exp` and `nbf`, with 60 s leeway. It refuses `none`, HMAC and other
  algorithms. Keys are cached by `kid`, and an unknown `kid` fetches the set
  again, at most once a minute. `JwksSource` supplies the key set, so the
  crate itself makes no network calls. `ClaimMapping` takes the user name
  from a claim and maps the groups in a list claim to roles
  (`parse_role_map("admins=admin,devs=editor")`), giving an `OidcPrincipal`
  with no local user record.

- **Security audit log** (issue #637). `DREVO_AUDIT_LOG=off|stdout|<path>`
  records the following, with time, user, client address, protocol, target,
  outcome and reason:
  - password logins, failed logins and lockouts;
  - logouts;
  - password changes;
  - user, role and privilege changes;
  - refusals for a missing privilege.

  A file is written as JSON lines, readable by its owner only, rotated at
  10 MiB with five old files kept. Events never carry a password or token.
  `DREVO_AUDIT_QUERY_TEXT=true` adds a refused statement's text, but never
  that of a user or role command. Failed logins and refusals also reach the
  Web UI's problem feed. drevo-auth gains the `audit` module (`AuditEvent`,
  `AuditSink`, `JsonLinesFile`, `Stdout`, `MemorySink`).

- **REST routes need the privileges they bypass** (issue #636). With logins
  required, the routes outside `/cypher` (which serve the graph unfiltered)
  answer `403 Neo.ClientError.Security.Forbidden` unless:
  - graph reads (`/export/…`, `/nodes…`, `/edges`, `/facets`,
    `/paths/shortest`, `/search/fts`): the user reads the whole graph;
  - REST writes and `/import/json`: the user reads and writes the whole
    graph;
  - creating or dropping a database: `DATABASE MANAGEMENT`;
  - server administration (`/storage/…`, `/config/…`,
    `/transactions/prepared…`, `/problems`, `/report`): `ALL DBMS
    PRIVILEGES`.

  The Web UI stops showing problem notifications to non-admins.

- **Reads filter by privilege** (issue #636). As in Neo4j, a node the
  signed-in user may not traverse is not matched, expanded, counted
  (`count(*)` included), returned, or found by search, vector and memory
  procedures. A relationship is hidden when its type or either of its nodes
  is. A property without `READ` reads as `null` and does not match in
  `WHERE` or patterns. `SHOW DATABASES` lists only accessible databases.

  Roles without graph denies (`reader`, `editor`, `admin`) skip filtering at
  no measurable cost. A role with denies is answered from a per-statement
  memo, about 1.6× on a 20 000-node scan where every node is filtered; see
  `benches/privilege_bench.rs`. Graph algorithms filter only their results,
  and the REST routes outside `/cypher` are not filtered yet.

- **Privileges are enforced on writes, schema, procedures and database access**
  (issue #636). When the server requires a login, every statement on Bolt,
  HTTP, gRPC and Flight runs with the signed-in user's privileges. A missing
  privilege fails the statement with `Neo.ClientError.Security.Forbidden`
  (HTTP 403, gRPC `PERMISSION_DENIED`) and nothing of it is written. Checked:
  - `ACCESS` to the database, and `DATABASE MANAGEMENT` for `CREATE DATABASE`;
  - `CREATE`, `DELETE`, `SET PROPERTY`, `SET LABEL` and `REMOVE LABEL`;
  - `INDEX` / `CONSTRAINT MANAGEMENT` for schema commands;
  - `EXECUTE PROCEDURE` for every `CALL`, and `EXECUTE ADMIN PROCEDURES` for
    the two-phase-commit resolvers.

  A writing statement of a user who may not write everywhere runs as one
  transaction. `NativeService::execute_as` / `execute_in_tx_as` take a
  `Restriction`, and `Security::context_for` caches each user's compiled
  context until roles change. Reads are not narrowed yet.
  - **Upgrading:** users created with `CREATE USER` hold only `PUBLIC`, so they
    can no longer write until given a role such as `editor`
    (`GRANT ROLE editor TO …`). Users from before roles existed were made
    `admin` when the catalog was upgraded. Clients such as drevo-mcp need a
    user with the roles their work needs.

- **`SecurityContext` in drevo-auth** (issue #636). A session's privileges
  are compiled once from the user's roles, and each check is answered from a
  cache:
  - `can_access`, `can_traverse_node`, `can_traverse_relationship` and
    `can_read_property`;
  - `can_write` (create, delete, labels, properties), `can_database`,
    `can_execute_procedure` / `can_execute_function` and `has_dbms`;
  - `reads_everything` / `writes_everything`, so roles such as `reader` and
    `editor` can skip filtering.

  `SecurityContext::unrestricted()` checks nothing.
  `AuthManager::security_context(user, home)` builds a user's context, and
  `AuthManager::generation()` moves on with every change, so a cached
  context can tell it is stale.

- **Role and privilege commands** (issue #635). These are Cypher over HTTP and Bolt, in
  auto-commit mode:
  - roles: `CREATE ROLE … [IF NOT EXISTS] [AS COPY OF …]`, `DROP ROLE`,
    `RENAME ROLE`, `GRANT ROLE[S] … TO …`, `REVOKE ROLE[S] … FROM …` and
    `SHOW [ALL | POPULATED] ROLES [WITH USERS]`;
  - privileges: `GRANT` / `DENY` / `REVOKE [GRANT | DENY]` on graphs,
    databases and the DBMS;
  - listing: `SHOW [ALL | ROLE r | USER [u]] PRIVILEGES [AS [REVOKE]
    COMMANDS]` and `SHOW SUPPORTED PRIVILEGES`.

  Running the `AS COMMANDS` output on a server with the same roles recreates
  the privileges. drevo-auth gains `Entry::to_revoke_command` and
  `Action::ALL`. The privileges are not enforced yet.

- **Roles and Neo4j-style privileges in drevo-auth** (issue #635). The new
  `privileges` module holds Neo4j's privilege model, with deny overriding
  grant:
  - graph privileges: `TRAVERSE`, `READ {…}`, `MATCH {…}`, `CREATE`, `DELETE`,
    `SET LABEL`, `REMOVE LABEL`, `SET PROPERTY {…}`, `MERGE {…}`, `WRITE` and
    `ALL GRAPH PRIVILEGES`, for nodes, relationships or elements;
  - database privileges: `ACCESS`, `START`, `STOP`, and index, constraint,
    name and transaction management;
  - DBMS privileges: user, role, privilege and database management, and
    `EXECUTE PROCEDURE`, `EXECUTE FUNCTION` and `EXECUTE ADMIN PROCEDURES`.

  The module parses `GRANT` / `DENY` / `REVOKE` commands, writes privileges
  back as commands, and decides requests. The user catalog (format 2) holds
  roles with their privileges, starting with Neo4j's built-in roles and
  their default privileges. Users have roles; `AuthManager` manages roles,
  role assignments and privileges, and decides requests per user. `SHOW
  USERS` lists each user's roles.
  - **Upgrading:** a format-1 `security.json` is upgraded on the first
    start, and its users get `admin`. Older drevo versions cannot read the
    upgraded file.

- **TLS for HTTP and Bolt** (issue #634). `DREVO_TLS_CERT` and `DREVO_TLS_KEY`
  (PEM) turn the HTTP port into HTTPS and the Bolt port into `bolt+s://`; the
  Web UI's session cookie is then `Secure`. Setting only one of the two, or a
  certificate the server cannot read, stops it at startup. `DREVO_BOLT_PORT`
  is now part of the server configuration. The Docker image is built with
  `bolt-tls`. New `drevo::https::TlsListener` serves an axum router over TLS.

- **gRPC and Arrow Flight login** (issue #634). With user management on,
  gRPC `Execute` and Flight `DoGet` need `authorization` metadata - `Basic`
  (user:password) or `Bearer <session token>` - else `UNAUTHENTICATED`
  (`RESOURCE_EXHAUSTED` after repeated failures, `PERMISSION_DENIED` for a
  user who must change the password). Flight `Handshake` trades a password
  for a session token (pyarrow `authenticate_basic_token`). gRPC `Health`
  needs no login.
  - **Upgrading:** gRPC and Flight clients of a server with logins need
    credentials too.

- **HTTP login and Web UI sign-in** (issue #634). With user management on,
  every HTTP request outside `/`, `/health`, `/ready`, `/status`, the Web UI's
  files and `POST /auth/login` needs `Authorization: Basic`, `Bearer <session
  token>` or the `drevo_session` cookie (HttpOnly, SameSite=Strict), else
  `401` with a `Bearer` challenge (no browser login box). `POST /auth/login`,
  `POST /auth/logout` and `GET /auth/me` manage the session; the Web UI shows
  a sign-in screen, the signed-in user with **Sign out** and **Change
  password**, and the forced password change. A user who must change the
  password reaches only that change (`403 CredentialsExpired`). drevo-auth:
  `Credentials::from_http_authorization`.
  - **Upgrading:** scripts calling the HTTP API (e.g. a restart script that
    probes `/v1/embeddings`) need credentials too, or `DREVO_AUTH=none`.

- **Bolt login** (issue #634). With user management on, a Bolt `HELLO` must
  log in as one of the server's users, with a password or a session token,
  unless `DREVO_AUTH=none`:
  - Refused logins get `Neo.ClientError.Security.Unauthorized` with one
    message for a wrong password, an unknown user and a suspended user.
    Three failures in a row lock the user for five seconds
    (`AuthenticationRateLimit`).
  - A user who must change the password can only run `ALTER CURRENT USER`
    until they do (`CredentialsExpired`). `SHOW CURRENT USER` and
    `ALTER CURRENT USER` act on the logged-in user.
  - drevo-auth: `AuthManager::authenticate`, session tokens with idle and
    total lifetimes (`SessionPolicy`), `LockoutPolicy`, `Principal`,
    `LoginError` and a `Clock` trait. Changing a password, suspending or
    dropping a user ends their sessions.
  - **Upgrading:** a server started without `DREVO_AUTH` now requires a Bolt
    login. Set `DREVO_AUTH=user/password` (or `none`) before upgrading.

- **Users** (issue #633). A server built with `auth` (the Docker image is)
  keeps its users in `<data dir>/security.json` and manages them with Neo4j's
  Cypher commands over HTTP and Bolt: `CREATE USER`, `ALTER USER`,
  `DROP USER`, `SHOW USERS`, `SHOW CURRENT USER` and
  `ALTER CURRENT USER SET PASSWORD`.
  - `DREVO_AUTH` creates the first user like `NEO4J_AUTH`: `user/password`,
    `none`, or unset for `neo4j` with a generated password that is logged
    once and must be changed.
  - Passwords are Argon2id-hashed, at least 8 characters, and never appear in
    results, errors or logs. The file is written atomically, readable by its
    owner only, and a damaged one stops the server.
  - drevo-auth: `catalog` (`Catalog`, `CatalogStore`, `FileStore`,
    `MemoryStore`) and `users` (`AuthManager`, `NewUser`, `AlterUser`,
    `PasswordPolicy`, `Bootstrap`).
  - These commands manage users only; logging in is not yet required.

- **`drevo-auth` crate** (issue #647). Authentication and role-based access
  control now live in a workspace crate of their own, publishable to
  crates.io and usable outside drevo:
  - `drevo_auth::authn`: the Argon2id `UserStore` with session tokens, plus
    `Credentials` (`Basic` or `Token`, built from a scheme / principal /
    credentials triple) and `AuthFailure`.
  - `drevo_auth::authz`: roles, permissions and the deny-overrides
    `AccessPolicy`.
  - drevo re-exports both as before (`drevo::authz`,
    `drevo::bolt::auth::UserStore`); its Cargo feature is now `auth`, with
    `bolt-auth` kept as an alias.
  - Session tokens are now 32 random bytes from the operating system; they
    were two time-ordered UUIDs, whose leading characters repeat between
    consecutive tokens.

- **Node menu** (issue #630). A right-click on a node in the Web UI graph
  opens a menu: **Expand neighbours**, **Show only its neighbourhood**,
  **Query its neighbours** (puts `MATCH (n)-[r]-(m) WHERE id(n) = 42 RETURN
  n, r, m` in the editor), **Copy Cypher**, **Copy id** and **Hide from the
  canvas** (the node stays in the database).

- **Request progress and Stop** (issue #628). While a Cypher query, a search
  or an Ask request runs, the Web UI status bar counts up (`Running Cypher…
  12.3s`) and a **Stop** button abandons the request in the browser; the
  server may still finish it (`DREVO_QUERY_TIMEOUT_MS` caps queries). A new
  request replaces a running one.

- **Graph labels at any zoom** (issue #626). In the Web UI graph, a node's
  size follows its number of connections on the canvas, and the 8 most
  connected nodes keep a readable label however far the view is zoomed out.
  Clicking a node labels it and its 8 most connected neighbours the same
  way until the background is clicked.

- **Colour nodes by a property** (issue #624). A **Colour by** select in the
  Web UI's left rail colours the graph by label (the default) or by a
  property such as `type` or `project`, with a legend of the values on the
  canvas. It offers string properties on at least 30% of the nodes whose 12
  most common values cover at least 60% of the nodes that have them. The
  choice is remembered per browser.

- **Readable inspector** (issue #622). The node and relationship inspector
  shows strings without quotes, `null` dimmed and every date as
  `YYYY-MM-DD HH:MM:SS UTC` (epoch numbers under time-like keys and ISO 8601
  strings alike, raw value in the tooltip). Text over 300 characters is
  clipped behind **Show more**, and a relationship's **from** / **to** are
  node links that open that node's neighbourhood.

- **Web UI label filter** (issue #620). The label chips show the 12 most
  common labels (plus the selected one) with **Show all N labels**, and a
  **Filter labels** box shows every label containing the typed text. On a
  window narrower than 1200px the top bar hides the server version to keep
  room for the query editor.

- **Ask in plain language** (issue #616). The Web UI's **Ask** button sends
  the editor's text to `drevo.cypher.fromText` and puts the generated Cypher
  in the editor to review; it never runs it. `GET /` reports
  `"text2cypher": {"model": …}` when an upstream is configured (`null`
  otherwise), and the button explains the setup until then.

- **Web UI query editor** (issue #615). The query bar takes several lines and
  grows with the text. Enter runs a one-line query, Shift+Enter adds a line,
  Ctrl/Cmd+Enter runs any query. Alt+↑ / Alt+↓ step through the last 50
  queries, which the ▾ button also lists; the history is kept in the browser.

- **Web UI result views** (issue #613). A Cypher result opens in the main area
  under **Graph**, **Table** and **JSON** tabs instead of a table in the left
  rail. A result with nodes opens as a graph, otherwise as a table. Table cells
  show strings without quotes, `null` dimmed, numbers right-aligned and nodes
  as clickable labels; the header stays visible while scrolling, and
  **Copy CSV** copies the rows.

- **`IS NOT NULL`, composite `IS UNIQUE` and `IS NODE KEY` constraints**
  (issue #606), in the Neo4j 5 `FOR … REQUIRE` and Neo4j 4 `ON … ASSERT`
  spellings (incl. `exists(n.p)`):
  - Uniqueness of a property tuple is checked on every write; presence at the
    end of the statement and at transaction commit. While a presence rule
    exists, each writing statement runs as one transaction, so
    `MERGE … ON CREATE SET` can fill a required property and a violating
    statement writes nothing.
  - `SHOW CONSTRAINTS` reports types `NODE_PROPERTY_EXISTENCE` and `NODE_KEY`
    and accepts multi-word filters (`SHOW NODE KEY CONSTRAINTS`).
  - drevo-core: `Constraint::UniqueNodeProperties`;
    `NativeGraph::has_existence_constraints`. `PropertyExists` and `NodeKey`
    now cover secondary labels and the `title`/`body` fields, treat `null` as
    missing, and are checked on writes outside a transaction too; a `NodeKey`
    duplicate is refused by the write itself.

- **UNIQUE constraints** (issue #604):
  - `CREATE CONSTRAINT [name] [IF NOT EXISTS] FOR (n:Label) REQUIRE n.prop IS
    UNIQUE` (and Neo4j 4's `ON … ASSERT …`), `DROP CONSTRAINT`, and
    `SHOW CONSTRAINTS` listing them.
  - Enforced on every node write through a value index.
  - A violation surfaces as Bolt `Neo.ClientError.Schema.ConstraintValidationFailed`,
    HTTP 409 with that `code`, and Python `ConstraintViolation`.
  - Definitions persist next to the WAL. Other constraint forms stay
    accepted no-ops.

### Fixed

- **User, role and privilege commands now need their DBMS privileges** (issue
  #636). With logins required, any signed-in user could run `CREATE USER`,
  `GRANT ROLE admin TO …` or `GRANT …` privileges. Now:
  - the user commands and `SHOW USERS` need `USER MANAGEMENT`;
  - the role commands and `SHOW ROLES` need `ROLE MANAGEMENT`;
  - privilege commands and `SHOW PRIVILEGES` need `PRIVILEGE MANAGEMENT`.

  A command without its privilege fails with
  `Neo.ClientError.Security.Forbidden` (HTTP 403) and changes nothing. Users
  may still look at and change themselves: `SHOW CURRENT USER`, `ALTER CURRENT
  USER SET PASSWORD`, and their own `SHOW USER PRIVILEGES`. `admin` holds all
  three.
  - `CALL drevo.tx.prepare` inside a Bolt transaction now needs `EXECUTE
    ADMIN PROCEDURES`, like the other `drevo.tx.*` procedures. A prepared
    transaction pauses every write until it is resolved.

- **Replica stamps survive a reopen** (issue #612). A durable store keeps
  each live node's and edge's causal stamp in `stamps.jsonl` next to the WAL,
  so after a restart its version vector is intact:
  - `delta_since(&VersionVector::new())` still carries every live record, so
    a new peer can bootstrap from a replica that restarted since its last write.
  - A local edit keeps its stamp, so a peer's older copy cannot overwrite it
    after the restart, and a peer's newer edit still wins.
  - A record without a saved stamp (a store from an earlier version, or a
    crash before the stamp reached disk) reopens with the lowest stamp: it
    is still sent to a new peer but loses to any real write.
  - The log is appended per stamped write without `fsync` and rewritten to one
    line per live record on open, on `compact_wal` and once it grows large.

- **Search, vector and schema statements inside explicit transactions**
  (issue #610). Inside Bolt `BEGIN` … `COMMIT` (the Neo4j drivers'
  `execute_read` / `execute_write`) and a Python `Transaction`:
  - Full-text, vector and fuzzy search, `keywords()`, `drevo.semantic.*`
    queries and status now work. Before, they failed with an error blaming a
    "KV storage engine". Hits resolve against the transaction's snapshot.
  - `SHOW INDEXES` / `SHOW CONSTRAINTS` list the schema (they were empty).
  - Nodes and relationships created in the transaction are auto-embedded.
  - Full-text search after the transaction (or the same statement) wrote fails
    with a message saying the index covers committed data only (Bolt
    `Neo.ClientError.Transaction.ForbiddenDueToTransactionType`).
  - Schema commands (`CREATE` / `DROP INDEX`, `CREATE` / `DROP CONSTRAINT`,
    `drevo.semantic.register*` / `reindex*`) take effect at once and cannot be
    rolled back, so they fail with that code and say to use auto-commit mode.
  - A query run without the server's services now says which one is missing
    instead of naming the removed KV engine.
  - drevo-core: `NativeGraph::tx_has_writes`.

- **Explicit transactions while a two-phase commit is prepared** (issue #608):
  - A transaction that only read now commits while a transaction is prepared
    (before, its `COMMIT` failed with the retryable "writes are paused"
    error). In drevo-core, a commit with an empty write set always succeeds
    and never reports a conflict.
  - `drevo.tx.commitPrepared` / `rollbackPrepared` / `heuristicRollback` /
    `listPrepared` inside an explicit transaction fail with
    `Neo.ClientError.Transaction.ForbiddenDueToTransactionType` and a message
    saying to call them in auto-commit mode, instead of an unknown error that
    blamed the storage engine.

### Changed

- **Node titles are no longer unique** (issue #595). Any number of nodes may
  share a title, as in Neo4j and Memgraph:
  - Cypher `CREATE` / `SET`, the HTTP API, the Python SDK, batch creates and
    imports no longer reject a repeat. HTTP `POST /nodes` no longer answers 409.
  - `get_node_by_title` returns the oldest node with the title; the new
    `nodes_by_title` returns all of them.
  - `DuplicateTitle` / `DuplicateTitleError` stay in the API so existing
    matches compile, but node writes no longer produce them.

### Added

- **CSR adjacency snapshot** (`drevo_core::csr::CsrAdjacency`, issue #382,
  Phase 8): a Compressed-Sparse-Row view of a `GraphSnapshot`'s out-adjacency
  (`GraphSnapshot::csr_out`) and in-adjacency (`GraphSnapshot::csr_in`) - a
  cache-friendly, contiguous layout with dense vertex indices, built off the
  immutable MVCC snapshot. The substrate for whole-graph parallel algorithms
  (#408, #412).
- **Morsel-driven parallel scan** (`CsrAdjacency::par_map`, issue #382): runs a
  per-vertex closure across worker threads over disjoint output slices - no
  locking, no contention, no new dependency (`std::thread::scope`). The
  parallel-execution primitive the analytics can fan out over (#411).

### Removed

- **drevo-auth's generic `authz` module** (and the `drevo::authz`
  re-export). The `privileges` module replaces its action/scope model with
  Neo4j's privilege model, which drevo enforces through `SecurityContext`.
  `drevo::privileges` re-exports it.

- **Duplicate CSR PageRank and weakly-connected-components** that had been added
  to `drevo_core::csr` in #409 and #410. **This was my (the assistant's)
  mistake:** I built second implementations of PageRank and WCC over the CSR
  layout without first checking that the crate already ships a complete graph
  analytics suite in `src/algorithms/` - `pagerank` (serial, `pagerank_parallel`,
  and `pagerank_native` over the native MVCC snapshot), `louvain`, `wcc`, `scc`,
  `triangles`, `betweenness`, `closeness` - the canonical, more capable versions
  (weighted edges, tolerance-based convergence, configurable damping), exposed as
  `CALL drevo.*` procedures. The csr.rs copies were weaker (unweighted,
  fixed-iteration), unused by anything, and pure duplication, so they are
  removed. Lesson recorded: grep `src/algorithms/` before implementing a graph
  algorithm; #382's actual intent is to give the *existing* algorithms a CSR
  layout for a real parallel speedup (as the `pagerank_native` doc comment
  already noted), not to reimplement them. The CSR layout and `par_map` above
  remain - those are the genuinely new, on-target contribution.
