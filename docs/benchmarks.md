# Benchmarks - drevo vs. competitors

This guide describes the benches in
[`benches/`](https://github.com/ice1x/drevo/tree/main/benches), each with a
reference run, and a cross-engine workload written as Cypher that runs the same
way on drevo, Neo4j and Memgraph (and as Python for KuzuDB). The whole point is
**reproducibility**: every drevo number here is printed by a bench or a query you
can run on *your* machine, and a comparison is something you *run* - never a
figure copied from a vendor slide.

## Why this exists

The README's positioning table carries **approximate** competitor figures
derived from published benchmarks and vendor claims. Those are fine for a rough
"where does drevo sit" sketch, but they are not measured, not version-pinned, and
not run on the same hardware - so they cannot be trusted as a head-to-head. This
guide replaces "trust the slide" with "run the workload."

A fair cross-engine benchmark must hold three things constant: **the same
graph**, **the same operations**, and **the same machine**. This guide fixes the
first two precisely and tells you how to fix the third.

## The standard workload

A sparse social graph - the shape KuzuDB, Memgraph, and Neo4j all publish numbers
for:

| Property | Value |
|----------|-------|
| Nodes | 10,000 `Person` nodes |
| Edges | ~40,000 `KNOWS` edges (out-degree 4) |
| Indexed string | unique `title` (`person_00000000` …) |
| Indexed property | `city` ∈ 8 values (low cardinality), `age` ∈ [20, 80) |
| Full-text body | a per-node token (`identifier_00000123`) + a token shared by every node (`searchable`) |

The operations measured, and what each is meant to expose:

| Operation | What it probes |
|-----------|----------------|
| **Bulk load** | write throughput incl. index maintenance |
| **Point lookup by id** | primary-key access |
| **Point lookup by indexed title** | unique secondary-index access |
| **Lookup by indexed property** (`city = 'Berlin'`) | low-cardinality equality scan (≈1,250 rows) |
| **1-hop neighbours** | single-hop expansion |
| **2-hop BFS** | multi-hop traversal |
| **FTS - selective** | full-text query returning one row |
| **FTS - broad** | full-text query matching every node (worst case) |

## Running the benches

Each bench below is run with `cargo bench --bench <name>` and prints its own
table. The benches on real data read the path to their input from an
environment variable named in their section and print how to get the data when
it is not set. Benches run only under `cargo bench`, never under `cargo test`,
so they stay out of the checks of a pull request. The nightly
[`bench.yml`](https://github.com/ice1x/drevo/tree/main/.github/workflows/bench.yml)
workflow runs `cargo bench --all-features` every day at 04:00 UTC on a
GitHub-hosted runner and keeps the criterion reports for 90 days; it has no data
files, so the real-data benches exit there, and its timings are a coarse signal
rather than numbers to quote.

### The cross-engine workload on drevo

The standard workload runs on drevo through Bolt, exactly as on Neo4j and
Memgraph: start a server, for example

```bash
docker run --rm -p 7687:7687 -p 8080:8080 \
  -e DREVO_AUTH=neo4j/choose-a-password ice1x/drevo:latest
```

then log in as `neo4j` with that password, load the graph and time the eight
queries with the same client and the same statements as in [Reproducing against competitors](#reproducing-against-competitors).
drevo indexes every property on its own; the `CREATE CONSTRAINT` and
`CREATE INDEX` statements of the recipe are accepted, so one script serves all
three servers.

## Routing on a real road network

[`benches/sofia_routing_bench.rs`](https://github.com/ice1x/drevo/tree/main/benches/sofia_routing_bench.rs)
loads the streets of Sofia from OpenStreetMap and times
[`drevo.path.weighted`](cypher-reference.md#weighted-paths) between fixed pairs
of junctions 3 km or more apart. Every OSM node on a street or footway is a
`Junction` with `lat`/`lon`; every stretch between two of them is a `ROAD`
(with `car_s`, and `walk_s` unless it is a motorway, in each direction cars may
drive it) or a `PATH` (`walk_s` only). Driving routes follow `ROAD`s
`OUTGOING` by `car_s`; walking routes follow `ROAD`s and `PATH`s in `BOTH`
directions by `walk_s`. Download the extract, then run:

```sh
curl -A drevo-bench -o sofia-roads.json --data-urlencode \
  'data=[out:json][timeout:600];way["highway"](42.62,23.20,42.77,23.42);(._;>;);out body;' \
  https://overpass-api.de/api/interpreter
DREVO_OSM_JSON=sofia-roads.json cargo bench --bench sofia_routing_bench
```

Before timing, the bench routes every pair with A* and with Dijkstra and stops
if the costs differ. Map data © OpenStreetMap contributors, ODbL.

### Reference run

Apple Silicon, `--release`, in-memory `NativeService`, OSM data of 2026-10-20:
242,947 junctions, 396,551 relationships (143,781 junctions drivable), loaded
in 2.8 s. Times are per route, the mean over 8 routes of 243-589 junctions.
**Illustrative - re-run on your hardware before quoting them.**

| Workload | Time per route |
|----------|---------------:|
| Driving, A* (`maxSpeedMps` 38.9, the fastest road) | ~80 ms |
| Driving, bidirectional Dijkstra | ~46 ms |
| Driving, A* through `CALL drevo.path.weighted` | ~83 ms |
| Driving, `shortest_path` (one-directional Dijkstra over `weight`) | ~83 ms |
| Walking, A* (`maxSpeedMps` 1.4) | ~42 ms |
| Walking, bidirectional Dijkstra | ~105 ms |

| Adjacency read, every drivable junction once | Time |
|----------------------------------------------|-----:|
| Outgoing relationships copied as full records (`edges_of`) | ~68 ms |
| Outgoing relationships by reference (`for_each_edge_of`, what the search uses) | ~5 ms |
| Outgoing neighbour ids only (`neighbor_ids`) | ~21 ms |

The search reads each relationship by reference instead of copying its
record (#684): on the same data, per-route times dropped 11-23% (driving A*
90 → 80 ms, Dijkstra 53 → 46 ms; walking A* 51 → 42 ms, Dijkstra 137 →
105 ms).

What the numbers show:

- **A* pays off when the speed bound is tight.** On foot every relationship
  moves at the bound, the estimate is close to the real remaining cost, and A*
  takes half the time. For cars the bound has to be the fastest road in the city; most streets
  are much slower, the estimate is weak, and the bidirectional Dijkstra is
  faster. Leave `heuristic` out for networks whose speeds vary a lot.
- **Cypher adds nothing measurable** on top of the native call.
- **Reading relationships by reference is cheap.** Visiting every drivable
  junction's relationships in place costs a quarter of collecting neighbour
  ids and a fourteenth of copying the records; what a route costs now is
  mostly the search's own bookkeeping.

## Public-transport routing

[`benches/timetable_bench.rs`](https://github.com/ice1x/drevo/tree/main/benches/timetable_bench.rs)
times [`drevo.path.timetable`](cypher-reference.md#timetable-routing) on a
synthetic city the size of Sofia's weekday GTFS feed: a grid of 4,900 stops
250 m apart, 540 bus line patterns of 19 stops with 31 trips each (16,740
trips, 318,060 stop times, 9,720 `HOP` relationships) and 132,196 `WALK`
footpaths between stops up to 750 m apart. Each of 1,000 queries goes at
least 3 km, between 06:00 and 20:00, from the 20 stops nearest the origin to
the 20 nearest the destination (each within a 15-minute walk), with a 60 s
transfer, at most 4 transfers and 2 hours. No external data is needed:

```sh
cargo bench --bench timetable_bench
```

### Reference run

Apple M1 Max, `--release`, in-memory `NativeService`, on a shared machine
under load. **Illustrative - re-run on your hardware before quoting them.**

| Workload | p50 | p95 | p99 | max |
|----------|----:|----:|----:|----:|
| `NativeService::timetable` | 67 ms | 102 ms | 110 ms | 144 ms |
| `NativeService::timetable_arrive_by` (`arriveBy` = the forward query's latest arrival) | 74 ms | 112 ms | 122 ms | 146 ms |
| `CALL drevo.path.timetable` (stops looked up by an indexed property) | 72 ms | 114 ms | 143 ms | 241 ms |

Run of 2026-11-25. 931 of the 1,000 queries find a journey within two hours;
the fastest uses 0 / 1 / 2 / 3 / 4 transfers in 182 / 315 / 239 / 143 / 52
of them. Asked the other way - be there by `departAt + 2 h`, leave as late as
possible - the same 931 find one, at 1.1× the time of the forward search.
Cypher and the native call return the same arrivals for every query. A query keeps only
what it reads - the stops it reaches and their labels - and frees it when it
returns; nothing is kept between queries.

## Everything within a walk

[`benches/reachable_bench.rs`](https://github.com/ice1x/drevo/tree/main/benches/reachable_bench.rs)
times [`drevo.path.reachable`](cypher-reference.md#reachable-nodes) on a
synthetic road grid the size of Sofia's OpenStreetMap road graph: 243,049
junctions and 281,257 `ROAD` relationships (a street between grid neighbours
kept at random, 10-40 m long, walked at 1.4 m/s). One junction in fifty is
also a `StopAccess`. Each of 1,000 queries starts at a random junction with a
street and walks for up to 15 minutes (`maxCost: 900`) in both directions,
returning every junction (*isochrone*) or only the `StopAccess` ones
(*stops*, `targets: {label: 'StopAccess'}`). No external data is needed:

```sh
cargo bench --bench reachable_bench
```

### Reference run

Apple M1 Max, `--release`, in-memory `NativeService`, on a shared machine
under load. **Illustrative - re-run on your hardware before quoting them.**

| Workload | p50 | p95 | p99 | max |
|----------|----:|----:|----:|----:|
| `NativeService::reachable`, isochrone | 2.0 ms | 2.8 ms | 3.1 ms | 4.3 ms |
| `CALL drevo.path.reachable`, isochrone | 4.1 ms | 5.2 ms | 5.8 ms | 7.3 ms |
| `NativeService::reachable`, stops | 2.6 ms | 3.5 ms | 4.0 ms | 5.8 ms |
| `CALL drevo.path.reachable`, stops | 2.6 ms | 3.5 ms | 3.8 ms | 4.7 ms |

A 15-minute walk reaches 2,755 junctions at the median (3,383 at p95), and
55 stop entrances. Cypher adds a cost per returned row: ~2 ms on top of
the native call for the isochrone's ~2,750 rows, next to nothing for the 55
stops. The first Cypher statement of a run takes ~0.7 s
of one-time setup and is timed separately. Cypher and the native call return
the same number of nodes for every query.

## The nearest junction to a point

[`benches/spatial_nearest_bench.rs`](https://github.com/ice1x/drevo/tree/main/benches/spatial_nearest_bench.rs)
times [`drevo.spatial.nearest`](cypher-reference.md#nearest-nodes-to-a-point)
on a synthetic city the size of Sofia's OpenStreetMap road graph: 243,049
junctions at random points in Sofia's bounding box (85% drivable, `r: 1`) and
4,800 stops, each label with a [point index](cypher-reference.md#point-indexes).
Each of 1,000 queries is a random point in the box, snapped to the nearest
drivable junction (*junction*, `where: {r: 1}`) or to the five nearest stops
within 500 m (*stops*, `k: 5, maxMeters: 500`). The junction lookups also run
without a point index for comparison. No external data is needed:

```sh
cargo bench --bench spatial_nearest_bench
```

### Reference run

Apple M1 Max, `--release`, in-memory `NativeService`, on a shared machine
under load. **Illustrative - re-run on your hardware before quoting them.**

| Workload | p50 | p95 | p99 | max |
|----------|----:|----:|----:|----:|
| `NativeService::nearest`, junction | 3.5 µs | 20 µs | 23 µs | 38 µs |
| `CALL drevo.spatial.nearest`, junction | 6.1 µs | 22 µs | 24 µs | 15 ms |
| `NativeService::nearest`, stops | 3.2 µs | 5.3 µs | 6.5 µs | 18 µs |
| `CALL drevo.spatial.nearest`, stops | 8.8 µs | 11 µs | 12 µs | 30 µs |
| `NativeService::nearest`, junction, no index | 121 ms | 128 ms | - | 830 ms |

The first lookup after loading the city brings the point indexes up to date
with every node and takes ~0.8 s; later lookups read a few grid cells.
Without an index every lookup
reads all 247,849 nodes (20 queries). Cypher and the native call return the
same nodes for every query.

## Graph-RAG pipeline

[`benches/rag_retrieve_bench.rs`](https://github.com/ice1x/drevo/tree/main/benches/rag_retrieve_bench.rs)
times each stage of [`drevo.rag.context`](cypher-reference.md#graph-rag-retrieval)
alone and then the whole call, on a GraphML copy of real data. The embedder is a
stub that answers at once with a stored embedding, so the numbers are drevo's
work, not the embedding service's:

| Case | What runs |
|------|-----------|
| `hybrid_seeds_k8` | `drevo.search.hybrid`, `k: 8`, `candidates: 20` - BM25 and a cosine scan of every embedding of the label, fused |
| `expand_2_hops` | `drevo.graph.expand` from those 8 seeds: 2 hops, `perNodeLimit: 25`, `maxNodes: 200` |
| `ppr_over_expanded` | Personalized PageRank over the expanded nodes and the relationships between them |
| `serialize_2000_tokens` | the ranked subgraph written as a 2000-token markdown context |
| `rag_context_end_to_end` | `drevo.rag.context(question, {label})` with every other default |

```sh
DREVO_BASELINE_GRAPHML=$HOME/drevo_backups/pre-0.0.79-20261109-023451.graphml \
    cargo bench --bench rag_retrieve_bench
```

`DREVO_BASELINE_HYBRID_QUERY` sets the question (default `memory`). With the
`embeddings-proxy` feature and `DREVO_EMBEDDINGS_UPSTREAM` set, a separate
`rag_context_real_embedder` case embeds the question through that service.

### Reference run

Apple M1 Max, `--release`, in-memory `NativeService`, 2026-11-09. The graph is a
drevo knowledge-graph export: 4,357 nodes (each `Entity` with a 1536-dimension
`embedding`) and 10,134 relationships, 77 MB of GraphML. The question `memory`
found 8 seeds; the expansion reached 135 nodes with 243 relationships between
them; the context held 19 of them in 1,993 tokens. The p50 and p95 are over
criterion's 20 samples, each the mean of many runs. **Illustrative - re-run on
your hardware before quoting them.**

| Case | p50 | p95 |
|------|----:|----:|
| `hybrid_seeds_k8` | 27.8 ms | 28.8 ms |
| `expand_2_hops` | 139 µs | 143 µs |
| `ppr_over_expanded` | 56 µs | 58 µs |
| `serialize_2000_tokens` | 523 µs | 565 µs |
| `rag_context_end_to_end` | 29.9 ms | 37.2 ms |

The seeds take almost all of the time: the vector leg compares the question
with every one of the 4,357 embeddings. Expansion, ranking and writing the text
add under a millisecond together. To see whether that time buys better
contexts on your data, score the strategies with
[`drevo.rag.evaluate`](cypher-reference.md#evaluate-strategies).

### Seeds for a question in plain language

The BM25 leg of the seed search takes a node holding any word of the question
(`ftsMode: 'any'`, the default of `drevo.rag.*`) or only a node holding all of
it (`ftsMode: 'all'`). [`drevo.rag.evaluateSummary`](cypher-reference.md#evaluate-strategies)
on a copy of a drevo knowledge-graph export - 4,568 nodes, 10,886
relationships, no embedder, `tokenBudget: 2000`, release build, 2026-11-24 -
with a gold set made from the graph itself: every 18th of the 1,136 `Entity`
nodes whose name has four or more words, 60 in all, each expected in the
context of a query about it.

- **keywords** - the words of the name that have three or more letters
  (`send group message cmd`);
- **question** - the same words inside a sentence (`what do we know about send
  group message cmd and why does it matter`).

| Query | `ftsMode` | Strategy | hit rate | recall | MRR | p50 | p95 |
|-------|-----------|----------|---------:|-------:|----:|----:|----:|
| keywords | `'all'` | `fts`, `hybrid` | 0.967 | 0.967 | 0.942 | < 1 ms | < 1 ms |
| keywords | `'all'` | `rag` | 0.967 | 0.967 | 0.942 | < 1 ms | 4 ms |
| keywords | `'any'` | `fts`, `hybrid` | 1.000 | 1.000 | 0.975 | < 1 ms | 1 ms |
| keywords | `'any'` | `rag` | 1.000 | 1.000 | 0.975 | 3 ms | 6 ms |
| question | `'all'` | every strategy | 0.000 | 0.000 | 0.000 | < 1 ms | < 1 ms |
| question | `'any'` | `fts`, `hybrid` | 1.000 | 1.000 | 0.917 | 1 ms | 1 ms |
| question | `'any'` | `rag` | 1.000 | 1.000 | 0.917 | 3 ms | 6 ms |

`hybrid+expand` scores as `rag` does. Without an embedder `hybrid` is the BM25
ranking alone, so it scores as `fts`. With every word required, a question
finds no seed at all - no node holds "what", "know" and "matter" next to the
name - and nothing downstream can make up for it. With any word enough, the
node sharing the most, and the rarest, words comes first; on keywords alone
`'all'` finds 58 of the 60 and `'any'` all of them.
The gold set is generated, not written by people: it shows that a question
reaches the node it names, not how well a real question is answered. **Score
your own questions before relying on these numbers.**

## Write transactions

A write transaction works on its own copy of the store. The copy shares
everything with the committed store - node and relationship records, the
adjacency lists (in chunks of 64 nodes), embeddings, and the kind and title
indexes - and a write copies only what it touches, so a small transaction
costs the same on a large graph as on a small one.

One `SET` on one node in an explicit transaction (`execute_write`), on
112,000 junctions and 210,000 roads, release build, counting allocator:

| | peak heap | time |
|---|---:|---:|
| before (whole adjacency, embeddings and indexes copied) | +22.4 MB | 16.7 ms |
| now | **+0.1 MB** | **0.27 ms** |

The store itself is the same size (102 MB vs 103 MB). The test
`drevo-core/tests/tx_copy_cost.rs` keeps the peak under 1 MB on 50,000
junctions with embeddings.

## The Pokec social network

[`benches/pokec_bench.rs`](https://github.com/ice1x/drevo/tree/main/benches/pokec_bench.rs)
loads the public Pokec social network from SNAP (1,632,803 users, 30,622,564
directed friendships) and measures what graph databases usually publish for it:
the memory and build time of the index that serves range queries, and read
latencies. Every user becomes `:User {id, age, gender, region,
completion_percentage}` (fields the user left empty are left out) and every
friendship a `:FRIEND` relationship. A size `N` is the users `1..=N` with the
friendships between them.

```bash
curl -O https://snap.stanford.edu/data/soc-pokec-profiles.txt.gz
curl -O https://snap.stanford.edu/data/soc-pokec-relationships.txt.gz
DREVO_POKEC_DIR=$PWD DREVO_POKEC_SIZES=100000,1000000 cargo bench --bench pokec_bench
```

`DREVO_POKEC_SIZES` takes user counts and `all` (default `100000,1000000,all`),
`DREVO_POKEC_STORAGE` `memory`, `disk` or both, `DREVO_POKEC_QUERIES` the queries
of each kind (default 300), and `DREVO_POKEC_STORE` the directory the stores are
written to. Scaled up from the 1,000,000-user run below, the whole network
needs about 20 GB of free disk for one store at a time and, in memory, about
16 GB of RAM.

drevo indexes every top-level node property on its own, so the range index is
the property index; `CREATE INDEX` on a property is accepted and does nothing.
The bench measures that index over users with only `id` and `age` (the cost of
one range index) and over users with every field, and times its build. The
read mix, with the same seeded users and 5-year age ranges on every run:

| Query | Statement |
|-------|-----------|
| point lookup | `MATCH (u:User {id: $id}) RETURN u` |
| age range, count | `MATCH (u:User) WHERE u.age >= $lo AND u.age < $hi RETURN count(u) AS n` |
| age range, 100 rows | `... RETURN u.id LIMIT 100` |
| friends | `MATCH (:User {id: $id})-[:FRIEND]->(f) RETURN count(DISTINCT f) AS n` |
| friends of friends | `MATCH (:User {id: $id})-[:FRIEND]->()-[:FRIEND]->(f) RETURN count(DISTINCT f) AS n` |
| regions in an age range | `... RETURN u.region AS region, count(*) AS n ORDER BY n DESC LIMIT 10` |

### Reference run

Apple M1 Max, 32 GB, macOS 26.7, release build, drevo 62cf5c09 with the bench of
#994; 300 queries of each kind.

The property index:

| Users | `id` and `age` | every field | built in (every field) |
|------:|---------------:|------------:|-----------------------:|
| 100,000 | 18.6 MB | 33.3 MB | 0.14 s |
| 1,000,000 | 204 MB | 352 MB | 2.5 s |

Loading and opening, 1,000,000 users and 25,769,131 friendships:

| | memory | disk |
|---|---:|---:|
| load | 345 s | 308 s |
| first open after the load (compacts the log) | 258 s | 545 s |
| reopen | 219 s | 245 s |
| heap of the open server | 11.6 GB | 0.87 GB |
| log / all store files | 5.2 GB / 8.3 GB | 5.2 GB / 10.9 GB |

Reads, 1,000,000 users (p50 / p99):

| Query | memory | disk | rows (median) |
|-------|-------:|-----:|------:|
| point lookup | 41 us / 113 us | 235 us / 609 us | 1 |
| age range, count | 24.5 ms / 246 ms | 19.3 ms / 441 ms | 15,335 |
| age range, 100 rows | 3.8 ms / 35.6 ms | 5.0 ms / 70.9 ms | 100 |
| friends | 57 us / 238 us | 688 us / 3.7 ms | 18 |
| friends of friends | 1.3 ms / 15.8 ms | 7.5 ms / 103 ms | 618 |
| regions in an age range | 22.3 ms / 275 ms | 17.2 ms / 307 ms | 10 |

## Reproducing against competitors

Each competitor runs the **same** graph and the **same** eight operations. Use a
fresh, default-configured instance of a pinned version, on the same machine you
ran drevo on, and warm the cache before timing.

### Building the graph (Neo4j / Memgraph - Bolt + Cypher)

Both speak Bolt and openCypher, so the load is identical:

```cypher
UNWIND range(0, 9999) AS i
CREATE (p:Person {
  title: 'person_' + apoc.text.lpad(toString(i), 8, '0'),
  city: ['London','Paris','Berlin','Tokyo','Cairo','Lima','Oslo','Delhi'][i % 8],
  age: 20 + (i % 60),
  body: 'member profile graph node identifier_' + apoc.text.lpad(toString(i), 8, '0') + ' searchable'
});
```

```cypher
MATCH (p:Person) WITH p, toInteger(substring(p.title, 7)) AS i
UNWIND range(1, 4) AS j
MATCH (q:Person {title: 'person_' + apoc.text.lpad(toString((i + j) % 10000), 8, '0')})
CREATE (p)-[:KNOWS]->(q);
```

Create the indexes the workload assumes (drevo indexes `title` and properties
automatically):

```cypher
CREATE CONSTRAINT person_title IF NOT EXISTS FOR (p:Person) REQUIRE p.title IS UNIQUE;
CREATE INDEX person_city IF NOT EXISTS FOR (p:Person) ON (p.city);
CREATE FULLTEXT INDEX person_body IF NOT EXISTS FOR (p:Person) ON EACH [p.body];
```

The eight timed queries:

```cypher
// point lookup by id (use the engine's internal id captured at load)
MATCH (p) WHERE id(p) = $id RETURN p;
// point lookup by indexed title
MATCH (p:Person {title: 'person_00005000'}) RETURN p;
// lookup by indexed property
MATCH (p:Person {city: 'Berlin'}) RETURN p;
// 1-hop neighbours
MATCH (p:Person {title: 'person_00000000'})-[:KNOWS]->(n) RETURN n;
// 2-hop BFS
MATCH (p:Person {title: 'person_00000000'})-[:KNOWS*1..2]->(n) RETURN DISTINCT n;
// FTS selective / broad
CALL db.index.fulltext.queryNodes('person_body', 'identifier_00005000') YIELD node RETURN node LIMIT 10;
CALL db.index.fulltext.queryNodes('person_body', 'searchable') YIELD node RETURN node LIMIT 10;
```

> Memgraph's full-text support differs by version (label-property index +
> `text_search` module); consult its docs for the exact `CALL` and substitute it
> for the `db.index.fulltext` calls above. Everything else is identical.

### KuzuDB

KuzuDB is embedded (no server) and uses its own Cypher dialect with a typed
schema. Define the table, bulk-load from a generated CSV, and time the same eight
operations through the Python API:

```python
import kuzu
db = kuzu.Database("bench.kuzu")
conn = kuzu.Connection(db)
conn.execute("CREATE NODE TABLE Person(title STRING, city STRING, age INT64, body STRING, PRIMARY KEY(title))")
conn.execute("CREATE REL TABLE KNOWS(FROM Person TO Person)")
conn.execute('COPY Person FROM "person.csv"')   # generate with the same 10k rows
conn.execute('COPY KNOWS FROM "knows.csv"')
# then time: MATCH (p:Person {title:'person_00005000'}) RETURN p;  etc.
```

KuzuDB has no built-in full-text index comparable to drevo's trigram FTS, so the
two FTS rows are not directly comparable - note that asymmetry rather than forcing
a number.

## Honesty rules

- **Never copy a vendor number into the drevo column, or vice-versa.** A row is
  only filled by a run you did, on one machine, with pinned versions.
- **Pin and record versions** (drevo commit, Neo4j/Memgraph/KuzuDB release) next
  to any table you publish.
- **Report the storage mode.** drevo keeps a database in memory or on disk
  (`DREVO_STORAGE=memory|disk`), with different memory and latency profiles;
  say which one a number came from.
- **Note capability gaps** (e.g. KuzuDB FTS) instead of fabricating parity.

See the [SDK reference](sdk-reference.md) for the drevo APIs the benches call and
the [Cypher reference](cypher-reference.md) for drevo's query surface.
