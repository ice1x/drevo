//! The working memory of `drevo.path.timetable` (#942): a search keeps what
//! it reads of each stop it reaches, so on a large network its peak grows
//! with the departures it reads. Each departure should cost a few dozen
//! bytes, not a map entry and a vector of its own.

use std::alloc::{GlobalAlloc, Layout, System};
use std::collections::HashMap;
use std::sync::atomic::{AtomicIsize, Ordering};

use drevo::cypher::executor::Value;
use drevo::cypher::parser::parse;
use drevo::native_service::NativeService;

/// The system allocator, counting the bytes currently allocated.
struct Counting;

static LIVE: AtomicIsize = AtomicIsize::new(0);
/// The most `LIVE` has been since the last reset.
static PEAK: AtomicIsize = AtomicIsize::new(0);

// SAFETY: every call is forwarded to `System` unchanged; the counters are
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

/// A small deterministic generator, so the network is the same every run.
struct Lcg(u64);

impl Lcg {
    fn below(&mut self, n: u64) -> i64 {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        ((self.0 >> 33) % n) as i64
    }
}

fn run(db: &NativeService, q: &str, params: HashMap<String, Value>) -> Vec<Vec<Value>> {
    db.execute(&parse(q).expect("parse"), params)
        .unwrap_or_else(|e| panic!("`{q}`: {e:?}"))
        .rows
}

fn ints(v: impl IntoIterator<Item = i64>) -> Value {
    Value::List(v.into_iter().map(Value::Integer).collect())
}

/// A regional network shaped like the #927 timetable: `stops` stops, hops
/// between random stops with 4 to 16 trips each, footpaths between random
/// stops. Returns the number of departures written.
fn network(db: &NativeService, stops: i64, hops: usize, walks: usize) -> usize {
    let mut r = Lcg(942);
    run(
        db,
        "UNWIND range(0, $n - 1) AS i CREATE (:Stop {stop: i, name: 'Stop ' + toString(i)})",
        HashMap::from([("n".to_string(), Value::Integer(stops))]),
    );
    run(db, "CREATE INDEX FOR (s:Stop) ON (s.stop)", HashMap::new());
    let mut departures = 0;
    let mut rows = Vec::new();
    for h in 0..hops {
        let k = 4 + r.below(13) as usize;
        let mut dep: Vec<i64> = (0..k).map(|_| 5 * 3600 + r.below(19 * 3600)).collect();
        dep.sort_unstable();
        let arr: Vec<i64> = dep.iter().map(|d| d + 60 + r.below(840)).collect();
        departures += k;
        rows.push(Value::Map(
            [
                ("a".to_string(), Value::Integer(r.below(stops as u64))),
                ("b".to_string(), Value::Integer(r.below(stops as u64))),
                ("trip".to_string(), ints((0..k).map(|_| r.below(70_000)))),
                ("svc".to_string(), ints((0..k).map(|_| r.below(2_400)))),
                ("dep".to_string(), ints(dep)),
                ("arr".to_string(), ints(arr)),
            ]
            .into_iter()
            .collect(),
        ));
        if rows.len() == 500 || h + 1 == hops {
            run(
                db,
                "UNWIND $rows AS r MATCH (a:Stop {stop: r.a}), (b:Stop {stop: r.b}) \
                 CREATE (a)-[:HOP {dep: r.dep, arr: r.arr, trip: r.trip, svc: r.svc}]->(b)",
                HashMap::from([("rows".to_string(), Value::List(std::mem::take(&mut rows)))]),
            );
        }
    }
    let walks: Vec<Value> = (0..walks)
        .map(|_| {
            ints([
                r.below(stops as u64),
                r.below(stops as u64),
                60 + r.below(540),
            ])
        })
        .collect();
    run(
        db,
        "UNWIND $rows AS r MATCH (a:Stop {stop: r[0]}), (b:Stop {stop: r[1]}) \
         CREATE (a)-[:WALK {s: r[2]}]->(b)",
        HashMap::from([("rows".to_string(), Value::List(walks))]),
    );
    departures
}

#[test]
fn a_timetable_search_holds_tens_of_bytes_per_departure_it_reads() {
    let db = NativeService::in_memory();
    let departures = network(&db, 3_000, 18_000, 2_500);
    let q = "MATCH (a:Stop {stop: 1}), (b:Stop {stop: 2}) \
             CALL drevo.path.timetable([{node: a, cost: 0}], [{node: b, cost: 0}], \
               {departAt: 28800, days: [{offset: 0, services: range(0, 2399)}], \
                walk: {relTypes: ['WALK'], cost: 's'}, minTransfer: 60, maxTransfers: 3}) \
             YIELD arriveAt, transfers RETURN arriveAt, transfers";
    let before = LIVE.load(Ordering::Relaxed);
    PEAK.store(before, Ordering::Relaxed);
    let rows = run(&db, q, HashMap::new());
    let held = PEAK.load(Ordering::Relaxed) - before;
    let per = held as f64 / departures as f64;
    eprintln!(
        "{} journeys; peak {:.2} MB for {departures} departures: {per:.0} B each",
        rows.len(),
        held as f64 / 1e6
    );
    assert!(
        !rows.is_empty(),
        "the network is connected enough to plan a journey"
    );
    assert!(
        per < 90.0,
        "a search holds {per:.0} B per departure in the network"
    );
}
