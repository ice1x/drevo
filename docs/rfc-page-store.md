# RFC: Relationships on disk in a page store

**Status:** accepted 2026-12-13, decisions D1 to D5 taken (section 7). Phases 1 to 5
done (issues #967, #969, #971, #973, #975).

**Follows:** [RFC: Disk-backed storage mode](https://github.com/ice1x/drevo/pull/938), whose
phases 1 to 3 shipped: record values on disk behind one cache (`DREVO_STORAGE=disk`), storage
chosen per database, packed number lists, a value cache sized to the data. Its phase 4, topology
on disk "only if measurements call for it", is this RFC.

## 1. What stays in memory today (evidence)

The graph of #927 at scale 4: 64,000 `Stop` nodes, 396,000 `HOP` and 56,000 `WALK`
relationships, 3.96 million departures. `ice1x/drevo:0.0.105`, `DREVO_STORAGE=disk`,
`DREVO_VALUE_CACHE_MB=128`:

| | RSS |
|---|---:|
| written | 304 MB |
| after three delete + rewrite rounds | 314 / 326 / 333 MB |
| after a restart | 149 MB |
| after counting every `HOP` | 323 MB |

Heap of a reopened store, counted by a counting allocator (release build, same graph):

| part | MB |
|---|---:|
| core graph without values (records, neighbour lists, stamps, title and kind indexes) | 79.6 |
| property index | 35.1 |
| full-text indexes (postings already on disk) | 0.9 |

After #962 a relationship keeps 100 bytes in the core graph: where its values are and the node
it starts from (40), its entry in the neighbour list of each end (20 each), its change stamp (16).
At scale 4 that is about 45 MB, and it grows with every relationship.

Opening the same store (251 MB log) on this machine: 4.9 to 5.4 s on disk, 7.4 s with the
indexes rebuilt, 2.3 s for the core in memory. Opening reads the whole log once, so it grows
with the store.

## 2. Goals

- G1. In a database created with relationships on disk, the memory for relationships is a page
  cache of a configured size, not a share of every relationship.
- G2. Opening reads a checkpoint and the log written since, not the whole log: its time no
  longer grows with the store. Rebuilding the in-memory indexes is the part that still does
  (section 4.6).
- G3. Everything that works today keeps working: Cypher, transactions at every isolation level,
  snapshots, two-phase commit, the change feed, replicas, backup and restore, encryption at rest.
- G4. Memory storage, and disk storage with relationships in memory, keep their speed and stay
  available. The layout is chosen when a database is created.

Non-goals: indexes on disk (they stay in memory and are rebuilt on open; losing them in a crash
loses nothing), changing the layout of an existing database in place, nodes on disk in the first
version (64,000 nodes take about 6 MB of slots, stamps and list heads at scale 4; they follow
only if measured).

## 3. How Neo4j does it, and what to take

Neo4j's record store, from its documentation:

- **Fixed-size records.** A node record is 15 bytes, a relationship record 34. A record's place
  in its file is its id times the record size, so no map from id to place is kept in memory.
- **Relationships chained on disk.** A node record points to its first relationship; each
  relationship record points to the next one of each of its two ends. Traversal follows the
  chain; nothing about adjacency is held outside the page cache. Neo4j 5's block format instead
  keeps a node's relationships together in blocks, for fewer page reads per node.
- **One page cache for every store file**: nodes, relationships, properties and its native
  indexes. Its documentation advises a page cache the size of the store; by default it takes
  about half of the memory left after the heap. A store larger than its cache traverses from disk.
- **Checkpoint and transaction log.** A checkpoint writes dirty pages; recovery replays only the
  log written since the last checkpoint.
- **Ids are reused.** A deleted record's id goes back to a free list; files do not grow with
  deletes.

What drevo takes from it: fixed-size records addressed by id, adjacency in pages behind one page
cache, checkpoint plus log tail. What drevo cannot take as is: id reuse, since drevo promises an
id is never handed out twice (decision D1).

## 4. Design

### 4.1 Files

A database created with relationships on disk keeps, next to its log:

- `rels.store`: one fixed record per relationship id: in use, the node it starts from, the node
  it ends at, its kind (interned `u32`), its weight, where its values are in the log or the value
  segment. 48 bytes; the record of id `n` is at `n * 48` (or through the id map, see D1).
- `adj.store`: the neighbour lists, in blocks of 8 KB pages. A node's outgoing list and incoming
  list are each a run of 20-byte entries (relationship id, neighbour id, kind id), sorted by kind
  then neighbour as today, so a kind filter stays one binary search. A list that outgrows its
  block moves to a larger one; the old block goes to a free list. This follows Neo4j 5's blocks
  rather than its chains: a routing fan-out reads one block instead of one record per
  relationship (decision D3).
- `nodes.adj`: per node id, where its two lists are (block and length): 16 bytes, also id
  addressed.
- `checkpoint`: the log position the store files reflect, written last at a checkpoint.

### 4.2 Page cache

Store files are read in 8 KB pages through one page cache per server, with the CLOCK eviction
the value cache already uses. Its budget joins the value cache's: one number for the memory disk
databases may hold, split by use (decision D2).

### 4.3 Writes and checkpoints

The log stays the source of truth. A commit appends to the log and fsyncs, exactly as today; the
relationships it created, changed or deleted go to an in-memory overlay on top of the store
files. A checkpoint, at a size threshold or on a timer, writes the overlay into new pages,
fsyncs the store files, then writes `checkpoint` and truncates the log before that position.
The overlay is what a database holds for relationships between checkpoints; the threshold bounds
it.

### 4.4 Snapshots and transactions

A transaction or snapshot today holds an `Arc<Inner>` that never changes under it. With a page
store it holds the overlay as of its start and the checkpoint generation it read from. A
checkpoint never writes over a page that an older generation can still read: it writes changed
pages to new places (shadow paging) and frees the old ones when no reader of that generation is
left. The registry of open transactions already knows the oldest one.

### 4.5 Recovery

Opening reads `checkpoint`, then replays the log from that position into the overlay. A crash
during a checkpoint, before `checkpoint` is written, leaves the previous checkpoint and the whole
log: recovery is the same as today's.

### 4.6 Indexes

Indexes stay in memory and are rebuilt on open from the store, as today. That rebuild reads every
record that has an indexed property, so opening still grows with the store when there are
indexes: about 2 s of the 7.4 s at scale 4. Saving an index image at each checkpoint would remove it;
it is left for later, as the indexes are cheap to lose.

### 4.7 Configuration

- Cypher, at creation only:
  `CREATE DATABASE transit OPTIONS {storage: 'disk', relationships: 'disk'}`. The choice is saved
  in `storage.json` with the database.
- Server: `DREVO_RELATIONSHIPS=disk|memory`, the default for new disk databases.
- Library: a new `Storage` variant or options struct (section 6).
- Web UI: the create database dialog offers storage and relationships; an existing database shows
  its layout without a switch.
- `drevo.info()` and the storage report show the layout, the page cache budget and its hit rate.

### 4.8 Vacuum: ids reused only on request

Ids are never handed out twice unless the database is told to. Sparse files give back whole
empty pages, but scattered deletes leave pages half used, and the id range keeps growing.
`CALL drevo.storage.vacuum()` is the one way to reuse ids, and it is explicit:

- It takes only ids freed before a horizon: no open transaction or snapshot is older, every
  replica has applied the delete, and the tombstones of those ids have been pruned. Those ids go
  to a free list; new records take them first, so half-used pages fill up again.
- It never renumbers a live record: an id that names a record keeps naming it.
- It raises the database's id epoch, reported by `drevo.info()` and in its own result, and logs a
  warning: an id kept outside the database from before this epoch may now name another record.
  An application that stores ids keeps the epoch next to them, or stores `uuid` instead.
- It returns how many node and relationship ids became reusable.

Vacuum frees the ids of deleted records and nothing else; live records are never moved or
renumbered.

## 5. Expected effect

At scale 4 the 45 MB of relationships leave the heap; the page cache holds the hot part. With a
128 MB budget shared by values and pages, RSS after the write is expected near 260 MB instead of
304: the property index (35 MB) and the server stay. Traversals that fit in the page cache run
close to today's speed; a store larger than its cache traverses from disk, as Neo4j does.

## 6. Compatibility and migration

- Existing databases keep their layout; nothing converts on upgrade. An upgrade with this change
  needs no migration.
- A database created with relationships on disk cannot be opened by an older server. Its
  `storage.json` names the layout and a format version; an older server refuses it with a clear
  error instead of misreading it.
- Moving a database between layouts is an export and an import (GraphML or JSON).
- drevo-core: `Storage` is not `#[non_exhaustive]`, so a new variant is a breaking change: drevo-core
  0.4. Proposed: make `Storage` and a new `DiskOptions` non-exhaustive in the same release, so
  later options are not breaking.

## 7. Decisions

- **D1. Ids.** Decided 2026-12-13: drevo keeps its promise that an id is never handed out
  twice, except through the explicit vacuum (D5). A fixed record addressed by id then leaves a
  hole for every deleted relationship, and #927's daily rewrite adds 113,000 holes a day (5.4 MB of
  `rels.store`). Options: (a) keep ids, address records through an on-disk id map (a B-tree),
  one more page read per lookup; (b) keep ids, address directly and reclaim whole empty pages
  with sparse files (hole punching), file size grows but disk use does not; (c) reuse ids like
  Neo4j, breaking a documented promise. Taken: (b).
- **D2. One memory budget or two.** One budget for values and pages (simpler to size, the cache
  serves whatever is hot) or two (predictable for each). Taken: one.
- **D3. Adjacency layout.** Blocks per node (proposed above, one read per fan-out) or chains as
  in Neo4j's record format (simpler writes, one read per relationship). Taken: blocks per node.
- **D4. Default.** Relationships on disk by default for new disk databases (`DREVO_RELATIONSHIPS`
  unset means `disk`), existing ones unchanged. Taken: yes. Changed 2026-12-15: existing
  databases on disk take the default too, as nothing converts (phase 4).

- **D5. Vacuum.** Offer the explicit vacuum of 4.8 (ids reused after a safe horizon, with an id
  epoch and a warning), or never reuse ids. Taken: offer it, as its own phase; without a call
  nothing changes.

## 8. Phases (one PR each, each measured on the #927 graph)

1. Checkpoint and log tail for today's layout: an image of the in-memory graph at a checkpoint,
   opened instead of replaying the whole log. Useful alone (G2), and the recovery base the next
   phases need. Done (issue #967): a compaction writes `<log>.checkpoint`; a database on disk
   opens from it in 0.55 s against 2.3 s on the #927 graph at scale 4, and the server compacts
   at start only a log without a checkpoint, in another format, or 4096 operations past it.
2. `rels.store` and the page cache: relationship slots leave memory. Done (issue #969),
   with a simpler shape than sections 4.3 and 4.4 describe: the store is
   `<log>.rels`, written whole by every compaction next to the checkpoint and never
   changed after, so a snapshot keeps the file it was taken from open and no page is
   ever written under a reader. A record is 40 bytes (the weight is an `f32`), 204 to an
   8 KB page with a SHA-256 at its end. Pages go through the value cache (D2). What is
   written after a compaction stays in memory on top of the store until the next one.
   The log stays the source of truth: the store is tied to the compacted log by its
   length and fingerprint, and a database whose store is missing or does not match
   opens as before, so the layout needs no format change and an older version opens
   the database. Encrypted databases keep relationships in memory, as their indexes.
   On the #927 graph at scale 4: heap 41.8 MB instead of 60.2 MB, 59 bytes per
   relationship instead of 100, open 0.6 s and fan-out unchanged, reading
   relationships with their values from cold pages about 40% slower, compaction 3.2 s
   instead of 2.8 s. Library only (`Relationships::Disk`); the server's option is phase 4.
3. `adj.store`: neighbour lists leave memory. Done (issue #971), in the shape of phase
   2: `<log>.adj` is written whole by every compaction, before the new log replaces
   the old one (a page that cannot be read fails the compaction with the old log in
   place). Each node's outgoing then incoming list, 20-byte entries in kind and
   neighbour order, 408 to a page, behind an index of 16-byte records by node id (start,
   outgoing length, incoming length), 510 to a page. Instead of moving a list that
   outgrows its block, a list changed after a compaction is copied into memory whole
   and written back by the next compaction. A relationship keeps its 16-byte stamp in
   memory and nothing else. On the #927 graph at scale 4: heap 20.5 MB instead of
   60.2 MB with everything in memory, open 0.52 s, fan-out from every node 0.10 to
   0.12 s instead of 0.03 s, a two-hop walk from a quarter of the nodes 0.08 s instead
   of 0.07 s, compaction 3.1 s, file 19 MB.
4. Options in Cypher, server, library and web UI; docs. Done (issue #973):
   `DREVO_RELATIONSHIPS=memory|disk`, `disk` unless set; `CREATE DATABASE ... OPTIONS
   {storage: 'disk', relationships: ...}`, kept in `storage.json`; `POST /databases` takes
   both, `GET /databases` reports each database's `layout`; the Web UI's New database
   dialog offers both and its Storage panel shows the layout. D4 changed in one point,
   decided 2026-12-15: the default applies to every database on disk, those created
   before included, since phases 2 and 3 need no conversion and an earlier version
   opens such a database (section 6 assumed a format change). `drevo.info()` stays
   build information; the layout is in `GET /databases`.
5. Vacuum (4.8). Done (issue #975): `CALL drevo.storage.vacuum() YIELD nodeIds,
   relationshipIds, epoch`, for administrators; `CALL drevo.storage.ids()` reads the epoch
   and the ids left; `NativeGraph::vacuum_ids` in the library. The free ids and the epoch
   are kept in `<log>.ids`, written by the vacuum and by every compaction; at open every id
   the log mentions is taken from them, so an id taken and freed again waits for the next
   vacuum. Amended from 4.8, decided 2026-12-15 with the phase: the horizon is "no
   transaction open or prepared" (snapshots are transactions); replicas need no wait, as
   they apply the log in order, a delete before the record that reuses its id; the epoch
   is reported by `drevo.storage.ids()`, since `drevo.info()` is build information. On
   the #927 graph with 6,400 nodes deleted, finding the free ids takes 0.07 s and the
   vacuum is one compaction; `<log>.ids` is 1.2 MB for 6,399 node ids and 85,657
   relationship ids, and reopening takes 0.49 s.
6. (Only if measured) nodes on disk, index images at checkpoints.

## 9. Risks

- Snapshots over a changing store (4.4) are the hardest part: a reader must never see a page a
  checkpoint is writing.
- A checkpoint writes the changed pages once more: write amplification on rewrite-heavy loads.
- The test matrix grows: memory, disk with relationships in memory, disk with relationships on
  disk, each with encryption, replicas and backup.
- Routing over a store larger than its page cache is disk-bound. This is a property of disk
  storage, not something the design can remove.
