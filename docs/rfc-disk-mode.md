# RFC: Disk-backed storage mode (#927)

**Status:** accepted; decisions taken (section 6): D1 packed number lists, done as drevo-core
0.3 (#958); D2 values first; D3 one cache per server. Phases 1 to 3 done: values on disk behind
one cache, `DREVO_STORAGE=disk` (#940), storage chosen per database (#957), full-text postings
on disk (#943), a smaller property index (#954), a cache sized to the data (#959). Phase 4,
topology on disk, is [RFC: Relationships on disk in a page store](rfc-page-store.md).

**Motivation:** a database keeps every record, every property value and every index in memory; the
log on disk is only replayed into memory on open. The memory a server needs therefore grows with
the data, and a small host has no knob to trade speed for memory. #927 reports a 3.8 GB host
whose server held 900 MB resident plus 868 MB of swap for a 245 MB data directory, until the host
thrashed.

## 1. Where the memory goes today (evidence)

The graph of #927: 16,000 `Stop` nodes, 99,000 `HOP` relationships each carrying four integer
lists (departures, arrivals, trips, services; 4 to 16 elements, 3.96 million numbers in all),
14,000 `WALK` relationships. Raw payload 17 MB. Written through `NativeService`, durable, release
build, live heap counted by a counting allocator, main fc241cfd (after #928, #930, #932, #934 and #936):

| | live heap |
|---|---:|
| written | 256 MB |
| deleted, rounds 1 / 2 / 3 | 4.1 / 4.1 / 4.2 MB (was 33 / 56 / 88 MB) |
| written again, round 3 | 258 MB (was about 300 MB) |
| reopened | 261 MB (was 299 MB) |

Of the 256 MB:

| part | MB | what it is |
|---|---:|---|
| core graph (`NativeGraph`, feed trimmed) | 191 | records, adjacency, title and kind indexes |
| of which: list elements | 121 | 3.96 M numbers as `serde_json::Value`, 32 bytes each (an `i64` needs 8) |
| service indexes and caches | 65 | full-text on nodes and relationships, property, label, path indexes, value cache, change feed |

So the waste fixes made memory stable, but it is still proportional to the data: about 15 times
the payload here, and three quarters of the core is property values.

## 2. Goals

- G1. A database can be opened in a mode where its memory is bounded by configuration, not by the
  size of its data: a cache of a configured size plus what is proportional to the topology only
  (ids, adjacency), see G3.
- G2. Everything that works in memory works on disk: Cypher, transactions and their isolation
  levels, two-phase commit, the change feed, replicas, backup, encryption at rest.
- G3. The first version may keep topology (ids, kinds, adjacency) in memory: on #927 it is a small
  share (estimated below 40 MB); traversal speed depends on it.
- G4. The in-memory mode stays the default and keeps its speed.

Non-goals for the first version: topology on disk, a buffer pool shared across databases, larger
than memory indexes for vectors.

## 3. Design

### 3.1 Property values and texts go to a value store

A record in memory keeps its fixed fields (id, uuid, kind, timestamps, endpoints, weight) and,
instead of its `Properties`, `title`, `body` and `body_html`, a **value reference**: segment
number, offset, length. The values live in **value segments**, append-only files next to the log
(`native.wal.values.<n>`), one encoded `Properties` plus texts per record version, sealed like the
log when the database is encrypted.

Reading a record (`get_node`, `get_edge`, the executor's property access) looks the reference up
in a **value cache**: a bounded LRU of decoded values keyed by reference, sized by
`DREVO_VALUE_CACHE_MB` (per database or per server, see D3). A miss reads the bytes with `pread`
and decodes them. The public API is unchanged: `get_node` and `get_edge` return owned records
already, and the executor's internal `Arc<Node>` fast path becomes "record from the cache".

### 3.2 Writes, the log and recovery

The log stays the source of truth for recent writes: a commit appends its ops with values inline,
exactly as today, and the in-memory record of a value written since the last compaction keeps the
value itself (an inline reference). Memory for those is bounded by the compaction threshold.

Compaction (today `compact_wal`, which rewrites the log as one record per live entity) writes the
values of every live record into a new value segment, fsyncs it, then writes the compacted log
whose records carry references instead of values, fsyncs and renames it into place. A crash before
the rename leaves the old log, which still has every value: recovery is the same as today. Old
segments are deleted only after the rename and once no open snapshot can still read them (3.3).

Reopening replays the compacted log (references only, so no property is decoded) plus the tail
written since. This is what makes reopening cheap in memory and in time.

### 3.3 Snapshots, transactions and MVCC

A transaction or a snapshot holds an `Arc<Inner>`; with this design an `Inner` holds references,
and a reference never changes meaning (segments are append-only, a new value is a new reference).
So every isolation level keeps working unchanged. The one new rule: a segment may be deleted only
when no live `Inner` refers to it. Compaction bumps a segment generation; each `Inner` remembers
the generation it was built on; a segment is removed when the oldest live generation is newer.
The registry of open transactions from #930 (`active_bases`) is the natural place to track the
oldest live generation; embedded `NativeTx` and snapshot readers hold it the same way.

### 3.4 Indexes

The service indexes (full-text, property, label, path, point, text, vector) follow the change
feed and read values when they index a change, so they work unchanged; only their own memory
stays. They are 65 MB on #927, a quarter of the whole. Phase 3 bounds them: per database switches
to drop the indexes a database does not use, and an on-disk layout for the large ones
(full-text postings, property postings) behind the same cache.

### 3.5 Configuration

- `storage` per database: `memory` (default) or `disk`, set at creation and changeable by a
  `CALL drevo.storage.set('disk')` that compacts into the new layout.
- `DREVO_STORAGE` default for new databases; `DREVO_VALUE_CACHE_MB` (default 64).
- `drevo.info()` reports the mode, the cache size, its hit rate and the segment bytes.

## 4. Expected effect on #927

With values on disk, the 121 MB of lists and the other property values and titles leave the heap;
what stays is topology, the indexes and the cache. Estimate, to be measured in phase 1: 256 MB
written becomes about 120 MB plus the cache (55 MB topology and records without values, 65 MB indexes), and that figure no longer grows with the property
payload. Reads that touch a cold record pay one `pread` and one decode; the 2-hop read from #927
(22 ms) touches a few hundred records.

## 5. Phases (one PR each, every phase measured on the #927 graph)

1. Value segments and references in core, `storage: disk` behind a `NativeGraph` setting, the
   value cache; compaction writes segments; recovery and reopen tests (crash between segment and
   log rename, encrypted database, replica tailing, backup and restore).
2. Server switch (`DREVO_STORAGE`, per database `storage`, `drevo.info()`), docs.
3. Index memory: per database index switches, on-disk postings for full-text and property
   indexes.
4. (Only if measurements call for it) topology on disk.

## 6. Decisions for the maintainer

- **D1. Compact property values in memory first?** Storing integer and float lists packed (8
  bytes per element instead of 32, or less with delta encoding) would take about 90 MB off the 256
  MB of #927 in both modes, without any disk read. It changes the drevo-core public API:
  `Properties::get` returns `&serde_json::Value` today and would return a value or a borrowed view
  instead, a breaking change of drevo-core (0.x minor). #687 decided to keep the API where it is.
  Proposal: do it, as a drevo-core 0.3 change, before phase 1. Alternative: skip it; the disk mode
  alone bounds memory, the in-memory mode keeps 32 bytes per number.
- **D2. Scope of the first disk mode:** values and texts on disk, topology and indexes in memory
  (this RFC), or topology on disk as well from the start (much larger: a new adjacency store and
  page cache, slower traversals). Proposal: values first.
- **D3. Cache per database or per server?** Per server (one budget shared by all databases) suits
  #927's four databases on a small host; per database is simpler. Proposal: per server.

## 7. Risks

- Scans that filter on a property without an index read every record's values: on disk they pay
  a `pread` per record not cached. Mitigation: the property index, and the planner already prefers
  it.
- Compaction now writes values twice (segment and log); it runs in the background at a threshold,
  so its cost is amortized.
- Encryption at rest must cover the segments with the same key and rotate them with
  `drevo.encryption.rotate`.
