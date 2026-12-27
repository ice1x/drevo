//! What a list of numbers costs in a property map: a timetable relationship
//! carries departures, arrivals, trips and services as lists, and each
//! number should take the bytes of a number, not of a JSON value.

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicIsize, Ordering};

use drevo_core::model::{Numbers, Properties};
use serde_json::{json, Value};

struct Counting;

static LIVE: AtomicIsize = AtomicIsize::new(0);

// SAFETY: every call is forwarded to `System` unchanged; the counter is
// bookkeeping only.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        LIVE.fetch_add(layout.size() as isize, Ordering::Relaxed);
        // SAFETY: forwarded with the caller's layout.
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        LIVE.fetch_sub(layout.size() as isize, Ordering::Relaxed);
        // SAFETY: `ptr` came from this allocator with this layout.
        unsafe { System.dealloc(ptr, layout) };
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        LIVE.fetch_add(
            new_size as isize - layout.size() as isize,
            Ordering::Relaxed,
        );
        // SAFETY: forwarded with the caller's arguments.
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

/// The counter is process-wide: one test at a time, or another test's
/// allocations land in this one's count.
static MEASURE: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn alone() -> std::sync::MutexGuard<'static, ()> {
    MEASURE.lock().unwrap_or_else(|e| e.into_inner())
}

const MAPS: usize = 5_000;
const LEN: usize = 10;

/// A hop: four lists of `LEN` numbers made by `number`.
fn hop(i: usize, number: impl Fn(usize) -> Value) -> Properties {
    let list = |k: usize| Value::Array((0..LEN).map(|j| number(i * 40 + k * LEN + j)).collect());
    let mut p = Properties::new();
    p.insert("dep", list(0));
    p.insert("arr", list(1));
    p.insert("trip", list(2));
    p.insert("svc", list(3));
    p
}

/// Live heap bytes per number of `MAPS` maps made by `make`, and the maps'
/// own estimate of the same.
fn bytes_per_number(make: impl Fn(usize) -> Properties) -> (f64, f64) {
    // Intern the names before counting.
    drop(make(0));
    let before = LIVE.load(Ordering::Relaxed);
    let maps: Vec<Properties> = (0..MAPS).map(make).collect();
    let bytes = LIVE.load(Ordering::Relaxed) - before;
    let estimate: usize = maps.iter().map(Properties::heap_bytes).sum();
    let numbers = (MAPS * 4 * LEN) as f64;
    (bytes as f64 / numbers, estimate as f64 / numbers)
}

#[test]
fn small_whole_numbers_take_four_bytes_each_plus_the_map() {
    let _one = alone();
    let (live, estimate) = bytes_per_number(|i| hop(i, |n| json!(n % 90_000)));
    eprintln!("small whole numbers: {live:.1} bytes each (estimate {estimate:.1})");
    // 4 bytes a number, plus each map's entries and list headers.
    assert!(live <= 10.0, "{live:.1} bytes per number");
    assert!(
        (estimate - live).abs() <= live * 0.25,
        "estimate {estimate:.1}, live {live:.1}"
    );
}

#[test]
fn large_whole_numbers_and_fractions_take_eight_bytes_each_plus_the_map() {
    let _one = alone();
    for (what, number) in [
        (
            "large",
            (|n| json!(5_000_000_000_i64 + n as i64)) as fn(usize) -> Value,
        ),
        ("negative large", |n| json!(-5_000_000_000_i64 - n as i64)),
        ("fractions", |n| json!(n as f64 + 0.5)),
    ] {
        let (live, estimate) = bytes_per_number(|i| hop(i, number));
        eprintln!("{what}: {live:.1} bytes each (estimate {estimate:.1})");
        assert!(live <= 14.0, "{what}: {live:.1} bytes per number");
        assert!(
            (estimate - live).abs() <= live * 0.25,
            "{what}: estimate {estimate:.1}, live {live:.1}"
        );
    }
}

#[test]
fn lists_read_back_from_a_stored_record_are_packed_too() {
    let _one = alone();
    let stored: Vec<String> = (0..MAPS)
        .map(|i| serde_json::to_string(&hop(i, |n| json!(n % 90_000))).unwrap())
        .collect();
    let (live, _) = bytes_per_number(|i| serde_json::from_str(&stored[i]).unwrap());
    assert!(live <= 10.0, "JSON read back: {live:.1} bytes per number");
    let encoded: Vec<Vec<u8>> = (0..MAPS)
        .map(|i| {
            bincode::serde::encode_to_vec(
                hop(i, |n| json!(n % 90_000)),
                bincode::config::standard(),
            )
            .unwrap()
        })
        .collect();
    let (live, _) = bytes_per_number(|i| {
        bincode::serde::decode_from_slice(&encoded[i], bincode::config::standard())
            .unwrap()
            .0
    });
    assert!(
        live <= 10.0,
        "bincode read back: {live:.1} bytes per number"
    );
}

#[test]
fn a_packed_list_reads_as_the_numbers_it_holds() {
    let _one = alone();
    let mut p = Properties::new();
    p.insert("dep", json!([28_800, 30_600, -1]));
    p.insert("big", json!([5_000_000_000_i64, i64::MIN, i64::MAX]));
    p.insert("km", json!([1.5, -0.0, 2.0]));
    assert_eq!(p.numbers("dep"), Some(Numbers::I32(&[28_800, 30_600, -1])));
    assert_eq!(
        p.numbers("big"),
        Some(Numbers::I64(&[5_000_000_000, i64::MIN, i64::MAX]))
    );
    assert_eq!(p.numbers("km"), Some(Numbers::F64(&[1.5, -0.0, 2.0])));
    assert_eq!(p.numbers("missing"), None);
}
