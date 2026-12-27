//! A range with both bounds on one property (`n.age >= $lo AND n.age < $hi`)
//! is one bounded scan of the property index: the work and the memory follow
//! the rows in the range, not the rows on either side of one bound.
//!
//! The memory a query allocates at its peak is measured with a counting
//! allocator, so the check does not depend on the machine's speed.

use std::alloc::{GlobalAlloc, Layout, System};
use std::collections::HashMap;
use std::sync::atomic::{AtomicIsize, Ordering};

use serde_json::Value as Json;

use drevo::cypher::executor::Value;
use drevo::cypher::parser::parse;
use drevo::model::{NewNode, Properties};
use drevo::native_service::NativeService;

struct Counting;

static LIVE: AtomicIsize = AtomicIsize::new(0);
static PEAK: AtomicIsize = AtomicIsize::new(0);

// SAFETY: every call is forwarded to `System` unchanged; the counters are only
// bookkeeping.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        // SAFETY: forwarded with the caller's layout.
        let p = unsafe { System.alloc(layout) };
        if !p.is_null() {
            let now =
                LIVE.fetch_add(layout.size() as isize, Ordering::Relaxed) + layout.size() as isize;
            PEAK.fetch_max(now, Ordering::Relaxed);
        }
        p
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: `ptr` came from `alloc` / `realloc` with this layout.
        unsafe { System.dealloc(ptr, layout) };
        LIVE.fetch_sub(layout.size() as isize, Ordering::Relaxed);
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        // SAFETY: forwarded unchanged.
        let p = unsafe { System.realloc(ptr, layout, new_size) };
        if !p.is_null() {
            let now = LIVE.fetch_add(
                new_size as isize - layout.size() as isize,
                Ordering::Relaxed,
            ) + new_size as isize
                - layout.size() as isize;
            PEAK.fetch_max(now, Ordering::Relaxed);
        }
        p
    }
}

#[global_allocator]
static ALLOC: Counting = Counting;

const USERS: i64 = 200_000;

/// `:User {age: i}` for `i` in `0..USERS`, with the property index built.
fn users() -> NativeService {
    let svc = NativeService::in_memory();
    for start in (0..USERS).step_by(20_000) {
        let batch = (start..start + 20_000)
            .map(|i| {
                let mut p = Properties::default();
                p.insert("age", Json::from(i));
                NewNode {
                    kind: "User".into(),
                    title: String::new(),
                    body: String::new(),
                    body_html: String::new(),
                    properties: p,
                }
            })
            .collect();
        svc.graph().create_nodes(batch).unwrap();
    }
    // The first query brings the indexes up to date; it is not measured.
    svc.execute(
        &parse("MATCH (u:User {age: 1}) RETURN count(u)").unwrap(),
        HashMap::new(),
    )
    .unwrap();
    svc
}

/// The count `query` answers and the most heap it held at once above what
/// was live before it, in bytes.
fn count_and_peak(svc: &NativeService, query: &str, lo: i64, hi: i64) -> (i64, isize) {
    let statement = parse(query).unwrap();
    let params = HashMap::from([
        ("lo".to_string(), Value::Integer(lo)),
        ("hi".to_string(), Value::Integer(hi)),
    ]);
    let before = LIVE.load(Ordering::Relaxed);
    PEAK.store(before, Ordering::Relaxed);
    let result = svc.execute(&statement, params).unwrap();
    let peak = PEAK.load(Ordering::Relaxed) - before;
    let count = match result.rows.as_slice() {
        [row] => match row.as_slice() {
            [Value::Integer(n)] => *n,
            other => panic!("{query}: {other:?}"),
        },
        other => panic!("{query}: {other:?}"),
    };
    (count, peak)
}

/// One test, so no other test allocates while a query is measured.
#[test]
fn a_range_with_both_bounds_holds_memory_for_its_rows_only() {
    let svc = users();
    // 100 users of 200,000 are in the range; either bound alone admits
    // about half of them.
    let (lo, hi) = (USERS / 2, USERS / 2 + 100);
    let limit = 256 * 1024;
    for query in [
        "MATCH (u:User) WHERE u.age >= $lo AND u.age < $hi RETURN count(u)",
        "MATCH (u:User) WHERE $lo <= u.age AND u.age < $hi RETURN count(u)",
        "MATCH (u:User) WHERE u.age < $hi AND u.age >= $lo RETURN count(u)",
        "MATCH (u:User) WHERE u.age > $lo - 1 AND u.age <= $hi - 1 RETURN count(u)",
        "MATCH (u:User) WHERE u.age >= 100000 AND u.age < 100100 RETURN count(u)",
    ] {
        let (count, peak) = count_and_peak(&svc, query, lo, hi);
        assert_eq!(count, 100, "{query}");
        assert!(
            peak < limit,
            "{query}: held {peak} bytes at its peak for 100 rows (limit {limit})"
        );
    }
    // The answers stay exact at the edges of the range and when it is empty.
    let edges = "MATCH (u:User) WHERE u.age >= $lo AND u.age <= $hi RETURN count(u)";
    assert_eq!(count_and_peak(&svc, edges, 0, 0).0, 1);
    assert_eq!(count_and_peak(&svc, edges, USERS - 1, USERS + 5).0, 1);
    assert_eq!(count_and_peak(&svc, edges, 10, 9).0, 0);
    let open = "MATCH (u:User) WHERE u.age > $lo AND u.age < $hi RETURN count(u)";
    assert_eq!(count_and_peak(&svc, open, 10, 11).0, 0);
    assert_eq!(count_and_peak(&svc, open, 10, 12).0, 1);
}
