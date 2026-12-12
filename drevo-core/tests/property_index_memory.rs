//! What the property-value index costs per value it indexes: a store of
//! stops, each with a few distinct numbers and a title, keeps an index whose
//! size is the values', not several copies of each.

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicIsize, Ordering};

use drevo_core::model::{NewNode, Properties};
use drevo_core::native::NativeGraph;
use drevo_core::native_property_index::NativePropertyIndex;
use serde_json::json;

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

const STOPS: u64 = 20_000;

fn stop(i: u64) -> NewNode {
    let mut p = Properties::new();
    p.insert("c", json!(1));
    p.insert("stop", json!(i));
    p.insert("lat", json!(45.8 + i as f64 / 1e5));
    p.insert("lon", json!(5.9 + i as f64 / 7e4));
    NewNode {
        kind: "Stop".into(),
        title: format!("Stop {i} Bahnhof"),
        body: String::new(),
        body_html: String::new(),
        properties: p,
    }
}

#[test]
fn the_property_index_costs_little_more_than_its_values() {
    let g = NativeGraph::new();
    g.create_nodes((0..STOPS).map(stop).collect()).unwrap();
    let before = LIVE.load(Ordering::Relaxed);
    let mut index = NativePropertyIndex::new();
    index.sync(&g);
    let bytes = LIVE.load(Ordering::Relaxed) - before;
    // Five values per stop: `c`, `stop`, `lat`, `lon` and the title.
    let per_value = bytes as f64 / (STOPS * 5) as f64;
    eprintln!(
        "property index: {:.1} MB, {per_value:.0} bytes per indexed value",
        bytes as f64 / 1_048_576.0
    );
    assert_eq!(index.node_ids("stop", &json!(7)), vec![8]);
    assert!(per_value <= 140.0, "{per_value:.0} bytes per indexed value");
}
