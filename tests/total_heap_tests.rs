//! The whole heap of a database stays in proportion to the data it holds.
//!
//! A transit timetable is loaded through Cypher into a database on disk:
//! stops, hops between them that carry lists of departure and arrival
//! times, and walking links. A counting allocator measures every byte the
//! process holds, so these tests see what the server as a whole keeps
//! (records, indexes, change feed, conflict history, caches), not one
//! structure at a time:
//!
//! - deleting everything gives the memory back, and does so on every
//!   round, so delete and rewrite cycles do not pile memory up;
//! - writing the timetable again takes no more than writing it the first
//!   time;
//! - reopening the store takes no more than writing it did, both
//!   measured without the change feed.

use std::alloc::{GlobalAlloc, Layout, System};
use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::{AtomicIsize, Ordering};
use std::sync::Mutex;

use drevo::cypher::executor::{ExecResult, Value};
use drevo::cypher::parser::parse;
use drevo::native_service::NativeService;

/// The system allocator, counting the bytes currently allocated.
struct Counting;

static LIVE: AtomicIsize = AtomicIsize::new(0);

// SAFETY: every call is forwarded to `System` unchanged; the counter is
// bookkeeping only.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        // SAFETY: forwarded with the caller's layout.
        let p = unsafe { System.alloc(layout) };
        if !p.is_null() {
            LIVE.fetch_add(layout.size() as isize, Ordering::Relaxed);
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
            LIVE.fetch_add(
                new_size as isize - layout.size() as isize,
                Ordering::Relaxed,
            );
        }
        p
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

/// One test at a time: the counter is shared by every thread of the
/// process, so a test running next to another would count its bytes too.
static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());

fn live() -> isize {
    LIVE.load(Ordering::Relaxed)
}

fn mb(bytes: isize) -> f64 {
    bytes as f64 / 1_048_576.0
}

/// A small xorshift generator, so the timetable is the same on every run.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn range(&mut self, lo: u64, hi: u64) -> u64 {
        lo + self.next() % (hi - lo)
    }
}

/// A hop from one stop to another, with the departure times, arrival
/// times, trip numbers and service days of every run along it.
struct Hop {
    from: usize,
    to: usize,
    dep: Vec<i64>,
    arr: Vec<i64>,
    trip: Vec<i64>,
    svc: Vec<i64>,
}

struct Timetable {
    stops: usize,
    hops: Vec<Hop>,
    walks: Vec<(usize, usize)>,
}

const STOPS: usize = 1_600;
const HOPS: usize = 9_900;
const WALKS: usize = 1_400;

fn timetable() -> Timetable {
    let mut r = Rng(7);
    let hops = (0..HOPS)
        .map(|_| {
            let runs = r.range(4, 17) as usize;
            let mut dep: Vec<i64> = (0..runs).map(|_| r.range(18_000, 86_400) as i64).collect();
            dep.sort_unstable();
            let arr = dep.iter().map(|d| d + r.range(60, 900) as i64).collect();
            let trip = dep.iter().map(|_| r.range(0, 70_000) as i64).collect();
            let svc = dep.iter().map(|_| r.range(0, 2_400) as i64).collect();
            Hop {
                from: r.range(0, STOPS as u64) as usize,
                to: r.range(0, STOPS as u64) as usize,
                dep,
                arr,
                trip,
                svc,
            }
        })
        .collect();
    let walks = (0..WALKS)
        .map(|_| {
            (
                r.range(0, STOPS as u64) as usize,
                r.range(0, STOPS as u64) as usize,
            )
        })
        .collect();
    Timetable {
        stops: STOPS,
        hops,
        walks,
    }
}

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

fn ints(values: &[i64]) -> Value {
    Value::List(values.iter().map(|v| Value::Integer(*v)).collect())
}

/// Writes the whole timetable, in batches as an importer would.
fn load(db: &NativeService, t: &Timetable) {
    let mut ids = vec![0i64; t.stops];
    let stops: Vec<usize> = (0..t.stops).collect();
    for chunk in stops.chunks(500) {
        let rows = chunk
            .iter()
            .map(|i| {
                map(vec![
                    ("stop", Value::Integer(*i as i64)),
                    ("lat", Value::Float(46.1234)),
                    ("lon", Value::Float(7.1234)),
                    ("title", Value::String(format!("Stop {i} Bahnhof"))),
                ])
            })
            .collect();
        let created = run(
            db,
            "UNWIND $rows AS r \
             CREATE (n:Stop {c: 1, stop: r.stop, lat: r.lat, lon: r.lon, title: r.title}) \
             RETURN r.stop AS stop, id(n) AS id",
            rows,
        );
        for row in created.rows {
            if let (Value::Integer(stop), Value::Integer(id)) = (&row[0], &row[1]) {
                ids[*stop as usize] = *id;
            }
        }
    }
    for chunk in t.hops.chunks(200) {
        let rows = chunk
            .iter()
            .map(|h| {
                map(vec![
                    ("src", Value::Integer(ids[h.from])),
                    ("dst", Value::Integer(ids[h.to])),
                    ("dep", ints(&h.dep)),
                    ("arr", ints(&h.arr)),
                    ("trip", ints(&h.trip)),
                    ("svc", ints(&h.svc)),
                ])
            })
            .collect();
        run(
            db,
            "UNWIND $rows AS r \
             MATCH (a) WHERE id(a) = r.src WITH a, r \
             MATCH (b) WHERE id(b) = r.dst \
             CREATE (a)-[:HOP {route: 1, pattern: 2, i: 3, \
                               dep: r.dep, arr: r.arr, trip: r.trip, svc: r.svc}]->(b)",
            rows,
        );
    }
    for chunk in t.walks.chunks(500) {
        let rows = chunk
            .iter()
            .map(|(a, b)| {
                map(vec![
                    ("src", Value::Integer(ids[*a])),
                    ("dst", Value::Integer(ids[*b])),
                ])
            })
            .collect();
        run(
            db,
            "UNWIND $rows AS r \
             MATCH (a) WHERE id(a) = r.src WITH a, r \
             MATCH (b) WHERE id(b) = r.dst \
             CREATE (a)-[:WALK {s: 100}]->(b)",
            rows,
        );
    }
}

/// Deletes every stop with its hops and walks, in batches.
fn delete_all(db: &NativeService) {
    loop {
        let r = run(
            db,
            "MATCH (n:Stop) WHERE n.c = 1 WITH n LIMIT 500 DETACH DELETE n RETURN count(*)",
            vec![],
        );
        if r.rows[0][0] == Value::Integer(0) {
            return;
        }
    }
}

fn count(db: &NativeService, q: &str) -> i64 {
    match run(db, q, vec![]).rows[0][0] {
        Value::Integer(n) => n,
        ref other => panic!("`{q}`: {other:?}"),
    }
}

fn store(dir: &Path) -> std::path::PathBuf {
    dir.join("native.wal")
}

/// Open the store as the server does: it merges with no peers, so its
/// writes and deletes leave neither stamps nor tombstones in memory.
fn open(dir: &Path) -> NativeService {
    let db = NativeService::open(store(dir)).unwrap();
    db.graph()
        .set_tombstone_retention(Some(std::time::Duration::ZERO));
    db
}

#[test]
fn deleting_everything_gives_the_memory_back_on_every_round() {
    let _one = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    let t = timetable();
    let dir = tempfile::tempdir().unwrap();
    let base = live();
    let db = open(dir.path());
    load(&db, &t);
    let written = live() - base;
    let mut left = Vec::new();
    let mut rewritten = Vec::new();
    for _ in 0..3 {
        delete_all(&db);
        assert_eq!(count(&db, "MATCH (n) RETURN count(n)"), 0);
        left.push(live() - base);
        load(&db, &t);
        rewritten.push(live() - base);
    }
    let shown = |v: &[isize]| {
        v.iter()
            .map(|b| format!("{:.1}", mb(*b)))
            .collect::<Vec<_>>()
    };
    eprintln!(
        "written {:.1} MB; left after each delete {:?} MB; rewritten {:?} MB",
        mb(written),
        shown(&left),
        shown(&rewritten)
    );
    // What stays after deleting everything is the empty database itself,
    // a small part of what the data took (3.1 MB of 20.7 MB written; the
    // lists are packed, so the data takes less than it did and the empty
    // database is a larger share of it).
    for (round, bytes) in left.iter().enumerate() {
        assert!(
            *bytes < written / 5,
            "round {}: {:.1} MB left after deleting everything, written was {:.1} MB",
            round + 1,
            mb(*bytes),
            mb(written)
        );
    }
    // The rounds do not pile up: the last delete leaves no more than the
    // first one did.
    let slack = written / 50;
    assert!(
        left[2] <= left[0] + slack,
        "left after each delete grows: {:?} MB",
        shown(&left)
    );
    // Writing the same data again takes what writing it the first time did.
    assert!(
        rewritten[2] <= written + written / 10,
        "rewritten {:.1} MB, written the first time {:.1} MB",
        mb(rewritten[2]),
        mb(written)
    );
}

#[test]
fn reopening_a_store_takes_no_more_memory_than_writing_it() {
    let _one = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    let t = timetable();
    let dir = tempfile::tempdir().unwrap();
    let base = live();
    let written = {
        let db = open(dir.path());
        load(&db, &t);
        assert_eq!(count(&db, "MATCH (n:Stop {stop: 1}) RETURN count(n)"), 1);
        // The change feed keeps the latest writes for readers that follow
        // it; a reopened store starts with an empty one. Both sides are
        // measured without it, so the data itself is compared.
        db.set_event_history(0);
        live() - base
    };
    let db = open(dir.path());
    assert_eq!(count(&db, "MATCH (n:Stop {stop: 1}) RETURN count(n)"), 1);
    assert_eq!(
        count(&db, "MATCH ()-[h:HOP]->() RETURN count(h)"),
        HOPS as i64
    );
    db.set_event_history(0);
    let reopened = live() - base;
    eprintln!(
        "written {:.1} MB, reopened {:.1} MB",
        mb(written),
        mb(reopened)
    );
    assert!(
        reopened <= written + written / 20,
        "reopened {:.1} MB, written {:.1} MB",
        mb(reopened),
        mb(written)
    );
}
