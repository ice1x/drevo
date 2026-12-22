//! A statement that sets many properties of each row's node holds one copy
//! of the node per row until it commits, not one copy per `SET` item: the
//! memory of `UNWIND $rows ... SET n.a = r.a, n.b = r.b, ...` follows the
//! rows and the size of their nodes, not rows x items x properties.
//!
//! The memory a statement allocates at its peak is measured with a counting
//! allocator, so the check does not depend on the machine's speed.

use std::alloc::{GlobalAlloc, Layout, System};
use std::collections::HashMap;
use std::sync::atomic::{AtomicIsize, Ordering};

use drevo::cypher::executor::Value;
use drevo::cypher::parser::parse;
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

const ROWS: usize = 500;
const PROPS: usize = 40;

/// `p0 = r.p0, p1 = r.p1, ...` for the first `items` properties.
fn set_list(items: usize) -> String {
    (0..items)
        .map(|j| format!("n.p{j} = r.p{j}"))
        .collect::<Vec<_>>()
        .join(", ")
}

/// One row per place: its key and `PROPS` text properties, `round` making
/// the values differ between writes.
fn rows(round: usize) -> Value {
    Value::List(
        (0..ROWS)
            .map(|i| {
                let mut row: HashMap<String, Value> = (0..PROPS)
                    .map(|j| {
                        (
                            format!("p{j}"),
                            Value::String(format!("place {i} name {j} round {round}")),
                        )
                    })
                    .collect();
                row.insert("k".to_string(), Value::Integer(i as i64));
                Value::Map(row.into_iter().collect())
            })
            .collect(),
    )
}

/// `ROWS` places with `PROPS` text properties each.
fn places() -> NativeService {
    let svc = NativeService::in_memory();
    let create = format!(
        "UNWIND $rows AS r CREATE (n:Place {{k: r.k}}) SET {}",
        set_list(PROPS)
    );
    svc.execute(
        &parse(&create).unwrap(),
        HashMap::from([("rows".to_string(), rows(0))]),
    )
    .unwrap();
    svc
}

/// The most heap `SET`-ting the first `items` properties of every place held
/// at once above what was live before, in bytes.
fn peak_of_set(svc: &NativeService, items: usize, round: usize) -> isize {
    let query = format!(
        "UNWIND $rows AS r MATCH (n:Place {{k: r.k}}) SET {}",
        set_list(items)
    );
    let statement = parse(&query).unwrap();
    let params = HashMap::from([("rows".to_string(), rows(round))]);
    // A read first brings the indexes up to date with the previous writes,
    // so the measured statement pays only for its own.
    svc.execute(
        &parse("MATCH (n:Place {k: 1}) RETURN count(n)").unwrap(),
        HashMap::new(),
    )
    .unwrap();
    let before = LIVE.load(Ordering::Relaxed);
    PEAK.store(before, Ordering::Relaxed);
    let result = svc.execute(&statement, params).unwrap();
    let peak = PEAK.load(Ordering::Relaxed) - before;
    assert_eq!(result.stats.properties_set, ROWS * items, "{query}");
    peak
}

/// One test, so no other test allocates while a statement is measured.
#[test]
fn setting_every_property_holds_one_copy_of_each_node() {
    let svc = places();
    let one = peak_of_set(&svc, 1, 1);
    let all = peak_of_set(&svc, PROPS, 2);
    // Each of the `PROPS` items evaluates and stores one more value per row,
    // and the statement's parameters carry all of them either way; holding a
    // copy of the whole node for every item would cost `PROPS` times the
    // nodes instead.
    assert!(
        all < 4 * one,
        "setting {PROPS} properties of {ROWS} nodes held {all} bytes at its peak, \
         setting one held {one}"
    );
    // The values are the ones written last.
    let check = svc
        .execute(
            &parse("MATCH (n:Place {k: 7}) RETURN n.p0, n.p39").unwrap(),
            HashMap::new(),
        )
        .unwrap();
    assert_eq!(
        check.rows,
        vec![vec![
            Value::String("place 7 name 0 round 2".into()),
            Value::String("place 7 name 39 round 2".into()),
        ]]
    );
}
