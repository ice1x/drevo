//! A graph opened with [`Storage::Disk`] keeps record values on disk; what
//! stays in memory for each relationship is its place in the graph: where
//! its values are, its two ends, and its entries in the neighbour lists of
//! both ends. This measures those bytes per relationship.
//!
//! The data is a transit timetable: stops, and hops between them. A
//! counting allocator measures the heap of the whole process.

use std::alloc::{GlobalAlloc, Layout, System};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicIsize, AtomicU64, Ordering};
use std::sync::Mutex;

use drevo_core::engine::GraphEngine;
use drevo_core::model::{Direction, NewEdge, NewNode, Properties};
use drevo_core::native::{NativeGraph, Storage, ValueCache};
use drevo_core::wal_format::WalFormat;
use serde_json::json;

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

/// One test at a time: the counter is shared by every thread.
static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());

fn serial() -> std::sync::MutexGuard<'static, ()> {
    ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner())
}

fn live() -> isize {
    LIVE.load(Ordering::Relaxed)
}

const STOPS: u64 = 2_000;
const HOPS: u64 = 40_000;

fn disk() -> Storage {
    Storage::Disk(ValueCache::new(64 * 1024))
}

fn stop(i: u64) -> NewNode {
    let mut p = Properties::new();
    p.insert("stop", json!(i));
    NewNode {
        kind: "Stop".into(),
        title: format!("Stop {i}"),
        body: String::new(),
        body_html: String::new(),
        properties: p,
    }
}

/// Hop `h`: from stop `h % STOPS` to a stop further along, of one of two
/// kinds, carrying its departures.
fn hop(h: u64, ids: &[u64]) -> NewEdge {
    let mut p = Properties::new();
    p.insert("hop", json!(h));
    p.insert("dep", json!([18_000 + h, 18_600 + h, 19_200 + h]));
    NewEdge {
        from_id: ids[(h % STOPS) as usize],
        to_id: ids[((h * 7 + 1) % STOPS) as usize],
        kind: if h % 5 == 0 { "WALK" } else { "HOP" }.into(),
        weight: 1.0,
        properties: p,
    }
}

static NEXT: AtomicU64 = AtomicU64::new(0);

struct TmpDir(PathBuf);

impl TmpDir {
    fn new() -> Self {
        let p = std::env::temp_dir().join(format!(
            "drevo_relationship_memory_{}_{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&p).unwrap();
        TmpDir(p)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TmpDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn open(dir: &Path) -> NativeGraph {
    NativeGraph::open_durable_with_storage(dir.join("native.wal"), WalFormat::Json, disk()).unwrap()
}

/// Writes `hops` hops between the stops, in batches; returns the stop ids.
fn write(dir: &Path, hops: u64) -> Vec<u64> {
    let g = open(dir);
    let ids: Vec<u64> = g
        .create_nodes((0..STOPS).map(stop).collect())
        .unwrap()
        .iter()
        .map(|n| n.id)
        .collect();
    for chunk in (0..hops).collect::<Vec<_>>().chunks(1_000) {
        g.create_edges(chunk.iter().map(|h| hop(*h, &ids)).collect())
            .unwrap();
    }
    g.compact_wal().unwrap();
    ids
}

/// The heap a reopened store of `hops` hops holds.
fn reopened_heap(hops: u64) -> isize {
    let dir = TmpDir::new();
    write(dir.path(), hops);
    let base = live();
    let g = open(dir.path());
    let held = live() - base;
    drop(g);
    held
}

#[test]
fn a_relationship_on_disk_keeps_few_bytes_in_memory() {
    let _one = serial();
    let stops_only = reopened_heap(0);
    let with_hops = reopened_heap(HOPS);
    let per_hop = (with_hops - stops_only) as f64 / HOPS as f64;
    eprintln!(
        "reopened on disk: {} stops {stops_only} B, with {HOPS} hops {with_hops} B, {per_hop:.1} B per hop",
        STOPS
    );
    // Where it was, the neighbour entries at both ends and the version
    // stamp, without spare room: 161 B before the lists were trimmed and
    // the entries packed.
    assert!(per_hop <= 104.0, "{per_hop:.1} B per hop");
}

#[test]
fn neighbours_read_back_after_reopening() {
    let _one = serial();
    let dir = TmpDir::new();
    let ids = write(dir.path(), HOPS);
    let g = open(dir.path());
    for (i, id) in ids.iter().enumerate().step_by(97) {
        let mut out: Vec<u64> = GraphEngine::edges_of(&g, *id, Direction::Outgoing)
            .unwrap()
            .iter()
            .filter(|e| e.kind == "HOP")
            .map(|e| e.properties.get("hop").and_then(|v| v.as_u64()).unwrap())
            .collect();
        out.sort_unstable();
        let expected: Vec<u64> = (0..HOPS)
            .filter(|h| h % STOPS == i as u64 && h % 5 != 0)
            .collect();
        assert_eq!(out, expected, "stop {i}");
    }
}

#[test]
fn deleting_relationships_after_reopening_updates_both_ends() {
    let _one = serial();
    let dir = TmpDir::new();
    let ids = write(dir.path(), HOPS);
    let gone: Vec<u64> = {
        let g = open(dir.path());
        let gone: Vec<u64> = GraphEngine::edges_of(&g, ids[3], Direction::Outgoing)
            .unwrap()
            .iter()
            .map(|e| e.id)
            .collect();
        assert!(!gone.is_empty());
        for id in &gone {
            g.delete_edge(*id).unwrap();
        }
        gone
    };
    for _ in 0..2 {
        let g = open(dir.path());
        assert!(GraphEngine::edges_of(&g, ids[3], Direction::Outgoing)
            .unwrap()
            .is_empty());
        let incoming: Vec<u64> = ids
            .iter()
            .flat_map(|id| GraphEngine::edges_of(&g, *id, Direction::Incoming).unwrap())
            .map(|e| e.id)
            .collect();
        assert!(gone.iter().all(|id| !incoming.contains(id)));
        assert_eq!(incoming.len() as u64, HOPS - gone.len() as u64);
    }
}
