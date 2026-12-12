//! A database opened with values on disk (`DREVO_STORAGE=disk`) answers
//! every query as one in memory does, and holds less memory: the values of
//! its records stay in the write-ahead log and are read back through a
//! cache shared by every database of the server.
//!
//! The data is a transit timetable loaded through Cypher: stops, hops that
//! carry lists of departure and arrival times, and walking links. A
//! counting allocator measures the heap of the whole process.

use std::alloc::{GlobalAlloc, Layout, System};
use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::{AtomicIsize, Ordering};
use std::sync::Mutex;

use drevo::cypher::executor::{ExecResult, Value};
use drevo::cypher::parser::parse;
use drevo::native_service::NativeService;
use drevo_core::native::{Storage, ValueCache};

/// The system allocator, counting the bytes currently allocated.
struct Counting;

static LIVE: AtomicIsize = AtomicIsize::new(0);
/// The most `LIVE` has been since [`reset_peak`].
static PEAK: AtomicIsize = AtomicIsize::new(0);

// SAFETY: every call is forwarded to `System` unchanged; the counter is
// bookkeeping only.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        // SAFETY: forwarded with the caller's layout.
        let p = unsafe { System.alloc(layout) };
        if !p.is_null() {
            let now = LIVE.fetch_add(layout.size() as isize, Ordering::Relaxed);
            PEAK.fetch_max(now + layout.size() as isize, Ordering::Relaxed);
        }
        p
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: `ptr` came from this allocator with this layout.
        unsafe { System.dealloc(ptr, layout) };
        LIVE.fetch_sub(layout.size() as isize, Ordering::Relaxed);
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        // SAFETY: forwarded with the caller's arguments.
        let p = unsafe { System.realloc(ptr, layout, new_size) };
        if !p.is_null() {
            let grow = new_size as isize - layout.size() as isize;
            let now = LIVE.fetch_add(grow, Ordering::Relaxed);
            PEAK.fetch_max(now + grow, Ordering::Relaxed);
        }
        p
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

/// One test at a time: the counter and the server's storage setting are
/// shared by the whole process.
static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());

fn serial() -> std::sync::MutexGuard<'static, ()> {
    ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner())
}

fn live() -> isize {
    LIVE.load(Ordering::Relaxed)
}

/// Start measuring the peak from the current heap.
fn reset_peak() {
    PEAK.store(live(), Ordering::Relaxed);
}

fn peak() -> isize {
    PEAK.load(Ordering::Relaxed)
}

fn mb(bytes: isize) -> f64 {
    bytes as f64 / 1_048_576.0
}

const STOPS: i64 = 800;
const HOPS: i64 = 5_000;
const RUNS: i64 = 12;
const CACHE: usize = 512 * 1024;

fn run(db: &NativeService, q: &str, rows: Vec<Value>) -> ExecResult {
    let params = HashMap::from([("rows".to_string(), Value::List(rows))]);
    db.execute(&parse(q).unwrap(), params)
        .unwrap_or_else(|e| panic!("`{q}`: {e}"))
}

fn map(entries: Vec<(&str, Value)>) -> Value {
    Value::Map(
        entries
            .into_iter()
            .map(|(k, v)| (k.to_string(), v))
            .collect(),
    )
}

fn ints(values: impl Iterator<Item = i64>) -> Value {
    Value::List(values.map(Value::Integer).collect())
}

/// Writes the timetable through Cypher, in batches as an importer would.
fn load(db: &NativeService) {
    let stops: Vec<Value> = (0..STOPS)
        .map(|i| {
            map(vec![
                ("stop", Value::Integer(i)),
                ("title", Value::String(format!("Stop {i} Bahnhof"))),
            ])
        })
        .collect();
    for chunk in stops.chunks(400) {
        run(
            db,
            "UNWIND $rows AS r CREATE (:Stop {c: 1, stop: r.stop, title: r.title})",
            chunk.to_vec(),
        );
    }
    let hops: Vec<Value> = (0..HOPS)
        .map(|h| {
            let start = 18_000 + h * 7;
            map(vec![
                ("a", Value::Integer(h % STOPS)),
                ("b", Value::Integer((h * 7 + 1) % STOPS)),
                ("h", Value::Integer(h)),
                ("dep", ints((0..RUNS).map(|r| start + r * 60))),
                ("arr", ints((0..RUNS).map(|r| start + r * 60 + 300))),
            ])
        })
        .collect();
    for chunk in hops.chunks(500) {
        run(
            db,
            "UNWIND $rows AS r \
             MATCH (a:Stop {stop: r.a}), (b:Stop {stop: r.b}) \
             CREATE (a)-[:HOP {h: r.h, dep: r.dep, arr: r.arr}]->(b)",
            chunk.to_vec(),
        );
    }
}

/// What a routing client asks: rows that must come out the same whatever
/// the storage.
fn answers(db: &NativeService) -> Vec<Vec<Value>> {
    let queries = [
        "MATCH (n:Stop) RETURN count(n)",
        "MATCH ()-[h:HOP]->() RETURN count(h), sum(size(h.dep))",
        "MATCH (a:Stop {stop: 1})-[h:HOP]->(b)-[h2:HOP]->(c) RETURN count(*)",
        "MATCH (a:Stop {stop: 3})-[h:HOP]->(b) RETURN b.title, h.dep[0], h.arr[11] ORDER BY h.h LIMIT 5",
        "MATCH (n:Stop) WHERE n.title = 'Stop 42 Bahnhof' RETURN n.stop",
        "MATCH ()-[h:HOP]->() WHERE h.h = 4321 RETURN h.dep",
    ];
    queries
        .iter()
        .flat_map(|q| run(db, q, vec![]).rows)
        .collect()
}

fn open(dir: &Path, storage: Storage) -> NativeService {
    NativeService::set_default_storage(storage);
    let db = NativeService::open(dir.join("native.wal")).unwrap();
    NativeService::set_default_storage(Storage::Memory);
    db
}

/// The heap of a database once loaded, compacted, with its change feed
/// trimmed (the feed holds the latest writes for readers that follow it,
/// whatever the storage).
fn loaded(dir: &Path, storage: Storage) -> (NativeService, isize) {
    let base = live();
    let db = open(dir, storage);
    load(&db);
    db.graph().compact_wal().unwrap();
    db.set_event_history(0);
    answers(&db);
    (db, live() - base)
}

#[test]
fn a_database_on_disk_answers_as_one_in_memory() {
    let _one = serial();
    let (m, d) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let (memory, _) = loaded(m.path(), Storage::Memory);
    let (disk, _) = loaded(d.path(), Storage::Disk(ValueCache::new(CACHE)));
    assert_eq!(answers(&disk), answers(&memory));
    assert!(disk.graph().value_cache_stats().misses > 0);
    // And again after a reopen.
    drop(disk);
    let disk = open(d.path(), Storage::Disk(ValueCache::new(CACHE)));
    assert_eq!(answers(&disk), answers(&memory));
}

#[test]
fn a_database_on_disk_holds_less_memory() {
    let _one = serial();
    let (m, d) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let (memory, in_memory) = loaded(m.path(), Storage::Memory);
    drop(memory);
    let (disk, on_disk) = loaded(d.path(), Storage::Disk(ValueCache::new(CACHE)));
    eprintln!(
        "loaded: memory {:.2} MB, disk {:.2} MB, {:?}",
        mb(in_memory),
        mb(on_disk),
        disk.graph().value_cache_stats()
    );
    // In memory the lists are packed (4 bytes a number), so the values are
    // a smaller share than they were; on disk what stays is the topology,
    // the indexes and the 0.5 MB cache. Keeping every value as well would
    // bring it level with memory.
    assert!(
        on_disk * 3 < in_memory * 2,
        "on disk {:.2} MB, in memory {:.2} MB",
        mb(on_disk),
        mb(in_memory)
    );
}

#[test]
fn reopening_a_database_on_disk_leaves_the_values_on_disk() {
    let _one = serial();
    let d = tempfile::tempdir().unwrap();
    drop(loaded(d.path(), Storage::Memory));
    let base = live();
    let in_memory = {
        let _db = open(d.path(), Storage::Memory);
        live() - base
    };
    let base = live();
    let db = open(d.path(), Storage::Disk(ValueCache::new(CACHE)));
    let on_disk = live() - base;
    eprintln!(
        "reopened: memory {:.2} MB, disk {:.2} MB",
        mb(in_memory),
        mb(on_disk)
    );
    assert!(
        on_disk * 2 < in_memory,
        "reopened on disk {:.2} MB, in memory {:.2} MB",
        mb(on_disk),
        mb(in_memory)
    );
    assert_eq!(
        run(&db, "MATCH ()-[h:HOP]->() RETURN count(h)", vec![]).rows,
        vec![vec![Value::Integer(HOPS)]]
    );
}

#[test]
fn every_database_of_the_server_shares_one_cache() {
    let _one = serial();
    let (a, b) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let cache = ValueCache::new(CACHE);
    let (da, _) = loaded(a.path(), Storage::Disk(cache.clone()));
    let (db, _) = loaded(b.path(), Storage::Disk(cache.clone()));
    assert_eq!(da.graph().value_cache_stats(), cache.stats());
    assert_eq!(db.graph().value_cache_stats(), cache.stats());
    assert!(cache.stats().bytes <= CACHE, "{:?}", cache.stats());
}

/// Words a journal is written in.
const JOURNAL: &[&str] = &[
    "anxious",
    "thoughts",
    "about",
    "work",
    "deadline",
    "manager",
    "evidence",
    "against",
    "balanced",
    "reframe",
    "morning",
    "walk",
    "coffee",
    "lighthouse",
    "storm",
    "keeper",
    "harbour",
    "sleep",
    "worry",
    "catastrophizing",
    "friend",
    "called",
    "dinner",
    "relief",
];

/// A journal: entries with a long text, and links between them that say
/// why, written through Cypher.
fn write_journal(db: &NativeService) {
    let words = |seed: i64, count: i64| -> String {
        (0..count)
            .map(|k| JOURNAL[((seed * 31 + k * 17 + k * k) % JOURNAL.len() as i64) as usize])
            .collect::<Vec<_>>()
            .join(" ")
    };
    let entries: Vec<Value> = (0..1_500)
        .map(|i| {
            map(vec![
                ("i", Value::Integer(i)),
                ("title", Value::String(format!("Entry {i} {}", words(i, 3)))),
                ("body", Value::String(words(i, 40 + i % 160))),
                ("mood", Value::String(words(i + 7, 2))),
            ])
        })
        .collect();
    for chunk in entries.chunks(300) {
        run(
            db,
            "UNWIND $rows AS r CREATE (:Entry {i: r.i, title: r.title, body: r.body, mood: r.mood})",
            chunk.to_vec(),
        );
    }
    let links: Vec<Value> = (0..1_500)
        .map(|i| {
            map(vec![
                ("a", Value::Integer(i)),
                ("b", Value::Integer((i * 7 + 3) % 1_500)),
                ("why", Value::String(words(i + 3, 6))),
            ])
        })
        .collect();
    for chunk in links.chunks(300) {
        run(
            db,
            "UNWIND $rows AS r MATCH (a:Entry {i: r.a}), (b:Entry {i: r.b}) \
             CREATE (a)-[:RECALLS {why: r.why}]->(b)",
            chunk.to_vec(),
        );
    }
}

/// What a journal's search is asked.
fn searches(db: &NativeService) -> Vec<Vec<Value>> {
    let queries = [
        "CALL fts.search('anxious thoughts', 20) YIELD node, score RETURN node.i, score",
        "CALL fts.search('lighthouse storm keeper', 20) YIELD node, score RETURN node.i, score",
        "CALL fts.search('who called about the deadline', 20, {ftsMode: 'any'}) YIELD node, score RETURN node.i, score",
        "CALL fts.searchRelationships('reframe evidence', 20) YIELD rel, score RETURN rel.why, score",
    ];
    queries
        .iter()
        .flat_map(|q| run(db, q, vec![]).rows)
        .collect()
}

/// The heap the secondary indexes of a journal take: with them, less
/// without them.
fn index_heap(dir: &Path, storage: Storage) -> (NativeService, isize) {
    let db = open(dir, storage);
    write_journal(&db);
    db.graph().compact_wal().unwrap();
    db.set_event_history(0);
    run(&db, "CALL drevo.indexes.setSecondary(false)", vec![]);
    answers_journal(&db);
    let without = live();
    run(&db, "CALL drevo.indexes.setSecondary(true)", vec![]);
    answers_journal(&db);
    (db, live() - without)
}

fn answers_journal(db: &NativeService) {
    run(db, "MATCH (e:Entry) RETURN count(e)", vec![]);
}

#[test]
fn on_disk_the_full_text_indexes_stay_off_the_heap() {
    let _one = serial();
    let (m, d) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let (memory, in_memory) = index_heap(m.path(), Storage::Memory);
    let (disk, on_disk) = index_heap(d.path(), Storage::Disk(ValueCache::new(CACHE)));
    eprintln!(
        "secondary indexes of the journal: memory {:.2} MB, disk {:.2} MB",
        mb(in_memory),
        mb(on_disk)
    );
    assert_eq!(searches(&disk), searches(&memory));
    assert!(
        on_disk * 3 < in_memory,
        "on disk the secondary indexes take {:.2} MB, in memory {:.2} MB",
        mb(on_disk),
        mb(in_memory)
    );
}

#[test]
fn reopening_a_database_on_disk_never_holds_all_its_values() {
    let _one = serial();
    let d = tempfile::tempdir().unwrap();
    drop(loaded(d.path(), Storage::Memory));
    let base = live();
    reset_peak();
    let in_memory = {
        let _db = open(d.path(), Storage::Memory);
        peak() - base
    };
    let base = live();
    reset_peak();
    let db = open(d.path(), Storage::Disk(ValueCache::new(CACHE)));
    let (on_disk, after) = (peak() - base, live() - base);
    eprintln!(
        "reopening: memory peaks at {:.2} MB; disk peaks at {:.2} MB and keeps {:.2} MB",
        mb(in_memory),
        mb(on_disk),
        mb(after)
    );
    // Reading every value together would add their size to what stays.
    // The peak above it is the build's own working room (2.5 MB here):
    // under half of what a reopen in memory peaks at. Holding every record
    // at once would add about as much again (2.4 MB) and cross it.
    assert!(
        (on_disk - after) * 2 < in_memory,
        "reopening on disk peaks {:.2} MB above what it keeps ({:.2} MB in memory)",
        mb(on_disk - after),
        mb(in_memory)
    );
    assert_eq!(
        run(&db, "MATCH ()-[h:HOP]->() RETURN count(h)", vec![]).rows,
        vec![vec![Value::Integer(HOPS)]]
    );
}

/// The rows `q` answers and the most the heap grew while it ran.
fn scan_peak(db: &NativeService, q: &str) -> (isize, Vec<Vec<Value>>) {
    let base = live();
    reset_peak();
    let rows = run(db, q, vec![]).rows;
    (peak() - base, rows)
}

#[test]
fn a_scan_on_disk_holds_only_the_rows_it_keeps() {
    let _one = serial();
    let d = tempfile::tempdir().unwrap();
    {
        let db = open(d.path(), Storage::Memory);
        write_journal(&db);
        db.graph().compact_wal().unwrap();
    }
    let db = open(d.path(), Storage::Disk(ValueCache::new(CACHE)));
    let (all, rows) = scan_peak(&db, "MATCH (e:Entry) RETURN e.body");
    assert_eq!(rows.len(), 1_500);
    // No index answers `size(...)`: each statement reads every entry.
    for q in [
        "MATCH (e) WHERE size(e.body) < 0 RETURN count(e)",
        "MATCH (e:Entry) WHERE size(e.body) < 0 RETURN count(e)",
        "MATCH (e:Entry)-[r:RECALLS]->(f) WHERE size(f.body) < 0 RETURN count(r)",
        "MATCH (e:Entry) WHERE size(e.body) < 0 RETURN e.title LIMIT 3",
    ] {
        let (held, rows) = scan_peak(&db, q);
        eprintln!("{q}: {:.2} MB (every body {:.2} MB)", mb(held), mb(all));
        assert!(
            rows.len() <= 1 && rows.iter().all(|r| r == &[Value::Integer(0)]),
            "{q}: {rows:?}"
        );
        assert!(
            held * 4 < all,
            "{q} holds {:.2} MB while it reads, returning every body {:.2} MB",
            mb(held),
            mb(all)
        );
    }
}

/// Without a point index, `drevo.spatial.nearest` checks the nodes of its
/// label one at a time and keeps the nearest `k` (#942): it never holds the
/// graph, nor the nodes of other labels.
#[test]
fn nearest_without_a_point_index_holds_only_what_it_keeps() {
    let _one = serial();
    for storage in [Storage::Memory, Storage::Disk(ValueCache::new(CACHE))] {
        let d = tempfile::tempdir().unwrap();
        {
            let db = open(d.path(), Storage::Memory);
            write_journal(&db);
            run(
                &db,
                "UNWIND range(0, 1999) AS i \
                 CREATE (:Stop {i: i, lat: 46.0 + i / 10000.0, lon: 7.0 + i / 7000.0, \
                                name: 'Stop ' + toString(i) + ' ' + reduce(s = '', x IN range(1, 40) | s + 'Platz ')})",
                vec![],
            );
            db.graph().compact_wal().unwrap();
        }
        let db = open(d.path(), storage);
        let (all, _) = scan_peak(&db, "MATCH (n) WITH n RETURN count(n)");
        let q = "CALL drevo.spatial.nearest('Stop', {lat: 46.05, lon: 7.07}, {k: 3}) \
                 YIELD node RETURN node.i ORDER BY node.i";
        let (held, rows) = scan_peak(&db, q);
        eprintln!(
            "{q}: {:.2} MB (every node kept {:.2} MB)",
            mb(held),
            mb(all)
        );
        assert_eq!(rows.len(), 3, "{rows:?}");
        assert!(
            held * 4 < all,
            "nearest holds {:.2} MB, keeping every node {:.2} MB",
            mb(held),
            mb(all)
        );
        let near = db
            .nearest(
                "Stop",
                (46.05, 7.07),
                &drevo::spatial::NearestOptions {
                    k: 3,
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(near.len(), 3);
    }
}

/// A `RETURN` right after the `MATCH`, sorted or not, holds what it returns
/// and its sort keys, not the records the rows were made of.
#[test]
fn a_return_on_disk_holds_only_what_it_returns() {
    let _one = serial();
    let d = tempfile::tempdir().unwrap();
    {
        let db = open(d.path(), Storage::Memory);
        write_journal(&db);
        db.graph().compact_wal().unwrap();
    }
    let db = open(d.path(), Storage::Disk(ValueCache::new(CACHE)));
    // A `WITH` keeps every row before the `RETURN`: what holding them costs.
    let (all, rows) = scan_peak(&db, "MATCH (e:Entry) WITH e RETURN e.i");
    assert_eq!(rows.len(), 1_500);
    for q in [
        "MATCH (e:Entry) RETURN e.i",
        "MATCH (e:Entry) RETURN e.i ORDER BY e.i DESC",
        "MATCH (e:Entry) RETURN e.i AS i ORDER BY size(e.body), i",
        "MATCH (e:Entry)-[:RECALLS]->(f) RETURN e.i, f.i ORDER BY f.i, e.i",
        "MATCH (e:Entry) RETURN DISTINCT e.i % 10 AS k ORDER BY k",
    ] {
        let (held, rows) = scan_peak(&db, q);
        eprintln!("{q}: {:.2} MB (every row kept {:.2} MB)", mb(held), mb(all));
        assert!(!rows.is_empty(), "{q}");
        assert!(
            held * 4 < all,
            "{q} holds {:.2} MB, keeping every row {:.2} MB",
            mb(held),
            mb(all)
        );
    }
}

#[test]
fn an_aggregate_on_disk_holds_none_of_the_rows_it_folds() {
    let _one = serial();
    let d = tempfile::tempdir().unwrap();
    drop(loaded(d.path(), Storage::Memory));
    let db = open(d.path(), Storage::Disk(ValueCache::new(CACHE)));
    // A `WITH` keeps every row before the `RETURN`: what holding them costs.
    let (all, rows) = scan_peak(&db, "MATCH ()-[h:HOP]->() WITH h RETURN h.dep");
    assert_eq!(rows.len(), HOPS as usize);
    // Every row passes the WHERE and is folded into one count or a few
    // groups: none of them has to stay.
    for (q, want) in [
        (
            "MATCH ()-[h:HOP]->() WHERE size(h.dep) = 12 RETURN count(h)",
            vec![vec![Value::Integer(HOPS)]],
        ),
        (
            "MATCH (a:Stop)-[h:HOP]->() RETURN count(*), sum(size(h.dep)), min(h.h), max(h.h)",
            vec![vec![
                Value::Integer(HOPS),
                Value::Integer(HOPS * RUNS),
                Value::Integer(0),
                Value::Integer(HOPS - 1),
            ]],
        ),
        (
            "MATCH ()-[h:HOP]->() WITH h.h % 2 AS odd, count(h) AS n RETURN odd, n ORDER BY odd",
            vec![
                vec![Value::Integer(0), Value::Integer(HOPS / 2)],
                vec![Value::Integer(1), Value::Integer(HOPS / 2)],
            ],
        ),
        // An aggregate inside an expression folds too.
        (
            "MATCH ()-[h:HOP]->() RETURN count(h) + 1, \
               CASE WHEN max(h.h) > 0 THEN 'many' ELSE 'one' END, size(collect(h.h))",
            vec![vec![
                Value::Integer(HOPS + 1),
                Value::String("many".into()),
                Value::Integer(HOPS),
            ]],
        ),
        (
            "MATCH ()-[h:HOP]->() RETURN h.h % 2 AS odd, count(h) * 10 + 1 ORDER BY odd",
            vec![
                vec![Value::Integer(0), Value::Integer(HOPS / 2 * 10 + 1)],
                vec![Value::Integer(1), Value::Integer(HOPS / 2 * 10 + 1)],
            ],
        ),
    ] {
        let (held, rows) = scan_peak(&db, q);
        eprintln!("{q}: {:.2} MB (every row kept {:.2} MB)", mb(held), mb(all));
        assert_eq!(rows, want, "{q}");
        assert!(
            held * 4 < all,
            "{q} holds {:.2} MB, keeping every row {:.2} MB",
            mb(held),
            mb(all)
        );
    }
}
