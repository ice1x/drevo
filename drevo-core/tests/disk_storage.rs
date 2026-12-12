//! A durable graph opened with [`Storage::Disk`] keeps the values of its
//! records (properties, titles, bodies) on disk, in its log, and reads them
//! through a cache of a fixed size: its memory no longer grows with the
//! payload of the data, and every read still returns what was written.
//!
//! The data is a transit timetable: stops, and hops between them that carry
//! lists of departure and arrival times. A counting allocator measures the
//! heap of the whole process.

use std::alloc::{GlobalAlloc, Layout, System};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicIsize, AtomicU64, Ordering};
use std::sync::Mutex;

use drevo_core::model::{Direction, EdgePatch, NewEdge, NewNode, NodePatch, Properties};
use drevo_core::native::{NativeGraph, Storage, ValueCache};
use drevo_core::wal_format::WalFormat;
use serde_json::json;

/// The system allocator, counting the bytes currently allocated.
struct Counting;

static LIVE: AtomicIsize = AtomicIsize::new(0);
/// The most `LIVE` has been since [`reset_peak`].
static PEAK: AtomicIsize = AtomicIsize::new(0);
/// How many allocations were made, ever.
static ALLOCS: AtomicU64 = AtomicU64::new(0);

// SAFETY: every call is forwarded to `System` unchanged; the counter is
// bookkeeping only.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        // SAFETY: forwarded with the caller's layout.
        let p = unsafe { System.alloc(layout) };
        ALLOCS.fetch_add(1, Ordering::Relaxed);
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
        ALLOCS.fetch_add(1, Ordering::Relaxed);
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

/// One test at a time: the counter is shared by every thread, so a test
/// running next to a measuring one would count its bytes too.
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

const STOPS: u64 = 300;
const HOPS: u64 = 3_000;
const RUNS: i64 = 60;
const CACHE: usize = 256 * 1024;

fn disk() -> Storage {
    Storage::Disk(ValueCache::new(CACHE))
}

fn stop(i: u64) -> NewNode {
    let mut p = Properties::new();
    p.insert("stop", json!(i));
    p.insert("lat", json!(46.0 + i as f64 / 1000.0));
    NewNode {
        kind: "Stop".into(),
        title: format!("Stop {i} Bahnhof"),
        body: format!("Platform list of stop {i}"),
        body_html: String::new(),
        properties: p,
    }
}

/// The departures of hop `h`: `RUNS` times, a minute apart from a start
/// that depends on the hop, so every hop has its own list.
fn departures(h: u64) -> Vec<i64> {
    (0..RUNS).map(|r| 18_000 + h as i64 * 7 + r * 60).collect()
}

fn hop(h: u64, ids: &[u64]) -> NewEdge {
    let dep = departures(h);
    let arr: Vec<i64> = dep.iter().map(|d| d + 300).collect();
    let mut p = Properties::new();
    p.insert("hop", json!(h));
    p.insert("dep", json!(dep));
    p.insert("arr", json!(arr));
    NewEdge {
        from_id: ids[(h % STOPS) as usize],
        to_id: ids[((h * 7 + 1) % STOPS) as usize],
        kind: "HOP".into(),
        weight: 1.0,
        properties: p,
    }
}

/// Writes the timetable; returns the stop ids in order.
fn write(g: &NativeGraph) -> Vec<u64> {
    let ids: Vec<u64> = g
        .create_nodes((0..STOPS).map(stop).collect())
        .unwrap()
        .iter()
        .map(|n| n.id)
        .collect();
    for chunk in (0..HOPS).collect::<Vec<_>>().chunks(500) {
        g.create_edges(chunk.iter().map(|h| hop(*h, &ids)).collect())
            .unwrap();
    }
    // The change feed keeps the latest writes for its readers; it is not
    // what this measures.
    g.trim_before(g.change_head());
    ids
}

// std-only temp dir (drevo-core is dependency-light; no `tempfile` dev-dep).
static NEXT: AtomicU64 = AtomicU64::new(0);

struct TmpDir(PathBuf);

impl TmpDir {
    fn new() -> Self {
        let p = std::env::temp_dir().join(format!(
            "drevo_disk_storage_{}_{}",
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

fn wal(dir: &Path) -> PathBuf {
    dir.join("native.wal")
}

fn open(dir: &Path, storage: Storage) -> NativeGraph {
    NativeGraph::open_durable_with_storage(wal(dir), WalFormat::Json, storage).unwrap()
}

/// Every hop as it reads back: its number, departures and arrivals.
fn hops(g: &NativeGraph) -> Vec<(u64, Vec<i64>, Vec<i64>)> {
    let mut out: Vec<_> = drevo_core::engine::GraphEngine::all_edges(g)
        .unwrap()
        .into_iter()
        .map(|e| {
            let list = |k: &str| -> Vec<i64> {
                e.properties
                    .get(k)
                    .and_then(|v| {
                        v.as_array()
                            .map(|a| a.iter().filter_map(serde_json::Value::as_i64).collect())
                    })
                    .unwrap_or_default()
            };
            let n = e.properties.get("hop").and_then(|v| v.as_u64());
            (n.unwrap_or(u64::MAX), list("dep"), list("arr"))
        })
        .collect();
    out.sort();
    out
}

fn expected_hops() -> Vec<(u64, Vec<i64>, Vec<i64>)> {
    (0..HOPS)
        .map(|h| {
            let dep = departures(h);
            let arr = dep.iter().map(|d| d + 300).collect();
            (h, dep, arr)
        })
        .collect()
}

/// The heap a graph holds once written and compacted, in either storage.
fn written_heap(storage: Storage) -> isize {
    let dir = TmpDir::new();
    let base = live();
    let g = open(dir.path(), storage);
    write(&g);
    g.compact_wal().unwrap();
    let held = live() - base;
    drop(g);
    held
}

#[test]
fn a_store_opened_in_memory_reports_memory_storage() {
    let _one = serial();
    let dir = TmpDir::new();
    let g = NativeGraph::open_durable(wal(dir.path())).unwrap();
    assert_eq!(g.storage(), Storage::Memory);
    let dir2 = TmpDir::new();
    let cache = ValueCache::new(CACHE);
    let g2 = open(dir2.path(), Storage::Disk(cache.clone()));
    assert_eq!(g2.storage(), Storage::Disk(cache));
    assert_eq!(NativeGraph::new().storage(), Storage::Memory);
}

#[test]
fn after_a_compaction_the_values_leave_the_heap() {
    let _one = serial();
    let memory = written_heap(Storage::Memory);
    let on_disk = written_heap(disk());
    eprintln!(
        "written and compacted: memory {:.2} MB, disk {:.2} MB",
        mb(memory),
        mb(on_disk)
    );
    // The lists are most of the payload: on disk the heap keeps the
    // topology and a cache of a quarter of a megabyte.
    assert!(
        on_disk * 4 < memory,
        "disk storage holds {:.2} MB, memory storage {:.2} MB",
        mb(on_disk),
        mb(memory)
    );
}

#[test]
fn reopening_in_disk_storage_leaves_the_values_on_disk() {
    let _one = serial();
    let dir = TmpDir::new();
    {
        let g = open(dir.path(), Storage::Memory);
        write(&g);
    }
    let base = live();
    let reopened_in_memory = {
        let _g = open(dir.path(), Storage::Memory);
        live() - base
    };
    let base = live();
    let g = open(dir.path(), disk());
    let reopened_on_disk = live() - base;
    eprintln!(
        "reopened: memory {:.2} MB, disk {:.2} MB",
        mb(reopened_in_memory),
        mb(reopened_on_disk)
    );
    assert!(
        reopened_on_disk * 4 < reopened_in_memory,
        "reopened on disk {:.2} MB, in memory {:.2} MB",
        mb(reopened_on_disk),
        mb(reopened_in_memory)
    );
    assert_eq!(hops(&g), expected_hops());
}

#[test]
fn reading_everything_stays_within_the_cache() {
    let _one = serial();
    let dir = TmpDir::new();
    {
        let g = open(dir.path(), disk());
        write(&g);
    }
    let g = open(dir.path(), disk());
    let base = live();
    for e in drevo_core::engine::GraphEngine::all_edges(&g).unwrap() {
        let _ = g.get_edge_arc(e.id);
    }
    let after_reads = live() - base;
    let stats = g.value_cache_stats();
    eprintln!(
        "after reading every hop twice: {:.2} MB, {stats:?}",
        mb(after_reads)
    );
    assert!(stats.bytes <= CACHE, "{stats:?}");
    assert!(stats.misses > 0, "{stats:?}");
    assert!(
        after_reads < (CACHE as isize) * 2,
        "{:.2} MB held after reading, the cache is {:.2} MB",
        mb(after_reads),
        mb(CACHE as isize)
    );
}

/// A path search reads the same relationships again and again (#942): a
/// record the cache holds is handed back as it is, without the cache
/// allocating to note that it was used.
#[test]
fn reading_records_the_cache_holds_allocates_nothing() {
    let _one = serial();
    let dir = TmpDir::new();
    let stops = {
        let g = open(dir.path(), disk());
        write(&g)
    };
    let g = open(dir.path(), Storage::Disk(ValueCache::new(64 << 20)));
    let read_all = |g: &NativeGraph| {
        let mut runs = 0;
        for id in &stops {
            drevo_core::engine::GraphEngine::for_each_edge_of(
                g,
                *id,
                Direction::Outgoing,
                &mut |e| {
                    // The packed numbers, lent without a copy.
                    runs += e.properties.numbers("dep").map_or(0, |d| d.len());
                },
            )
            .unwrap();
        }
        runs
    };
    assert_eq!(read_all(&g), (HOPS * RUNS as u64) as usize);
    let misses = g.value_cache_stats().misses;
    let before = ALLOCS.load(Ordering::Relaxed);
    for _ in 0..5 {
        read_all(&g);
    }
    let allocs = ALLOCS.load(Ordering::Relaxed) - before;
    let stats = g.value_cache_stats();
    assert_eq!(stats.misses, misses, "every record was cached: {stats:?}");
    assert!(
        allocs < 100,
        "{allocs} allocations to read {} cached records",
        5 * HOPS
    );
}

#[test]
fn reads_in_disk_storage_return_what_was_written() {
    let _one = serial();
    let dir = TmpDir::new();
    let g = open(dir.path(), disk());
    let ids = write(&g);
    g.compact_wal().unwrap();
    assert_eq!(hops(&g), expected_hops());
    let n = drevo_core::engine::GraphEngine::get_node(&g, ids[5])
        .unwrap()
        .unwrap();
    assert_eq!(n.title, "Stop 5 Bahnhof");
    assert_eq!(n.body, "Platform list of stop 5");
    assert_eq!(n.properties.get("stop").as_deref(), Some(&json!(5)));
    assert_eq!(
        g.get_node_by_title("Stop 7 Bahnhof").map(|n| n.id),
        Some(ids[7])
    );
    // Every hop out of stop 1 leads to stop 8.
    let next: Vec<String> = g
        .neighbors_arc(ids[1], drevo_core::model::Direction::Outgoing, Some("HOP"))
        .iter()
        .map(|n| n.title.clone())
        .collect();
    assert_eq!(next, vec!["Stop 8 Bahnhof".to_string()]);
    let out = drevo_core::engine::GraphEngine::edges_of(
        &g,
        ids[1],
        drevo_core::model::Direction::Outgoing,
    )
    .unwrap();
    assert_eq!(out.len(), (0..HOPS).filter(|h| h % STOPS == 1).count());
    assert!(out.iter().all(|e| e.properties.get("dep").is_some()));
}

#[test]
fn updates_and_deletes_after_a_compaction_read_back() {
    let _one = serial();
    let dir = TmpDir::new();
    let g = open(dir.path(), disk());
    let ids = write(&g);
    g.compact_wal().unwrap();
    let first = drevo_core::engine::GraphEngine::all_edges(&g).unwrap()[0].clone();
    let mut p = Properties::new();
    p.insert("dep", json!([1, 2, 3]));
    drevo_core::engine::GraphEngine::update_edge(
        &g,
        first.id,
        EdgePatch {
            properties: Some(p),
            ..EdgePatch::default()
        },
    )
    .unwrap();
    drevo_core::engine::GraphEngine::update_node(
        &g,
        ids[3],
        NodePatch {
            title: Some("Stop 3 Dorf".into()),
            ..NodePatch::default()
        },
    )
    .unwrap();
    drevo_core::engine::GraphEngine::delete_node(&g, ids[4]).unwrap();
    for round in 0..2 {
        let e = g.get_edge_arc(first.id).unwrap();
        assert_eq!(
            e.properties.get("dep").as_deref(),
            Some(&json!([1, 2, 3])),
            "round {round}"
        );
        assert_eq!(e.properties.get("hop"), None, "round {round}");
        assert_eq!(g.get_node_arc(ids[3]).unwrap().title, "Stop 3 Dorf");
        assert!(g.get_node_arc(ids[4]).is_none());
        assert_eq!(g.get_node_arc(ids[6]).unwrap().title, "Stop 6 Bahnhof");
        g.compact_wal().unwrap();
    }
    drop(g);
    let g = open(dir.path(), disk());
    assert_eq!(g.get_node_arc(ids[3]).unwrap().title, "Stop 3 Dorf");
    assert!(g.get_node_arc(ids[4]).is_none());
    assert_eq!(
        g.get_edge_arc(first.id)
            .unwrap()
            .properties
            .get("dep")
            .as_deref(),
        Some(&json!([1, 2, 3]))
    );
}

#[test]
fn a_snapshot_taken_before_a_compaction_still_reads_its_values() {
    let _one = serial();
    let dir = TmpDir::new();
    let g = open(dir.path(), disk());
    let ids = write(&g);
    g.compact_wal().unwrap();
    let before = g.snapshot();
    drevo_core::engine::GraphEngine::update_node(
        &g,
        ids[2],
        NodePatch {
            title: Some("Stop 2 Post".into()),
            ..NodePatch::default()
        },
    )
    .unwrap();
    // The log the snapshot's records point into is replaced, twice.
    g.compact_wal().unwrap();
    g.compact_wal().unwrap();
    assert_eq!(before.get_node(ids[2]).unwrap().title, "Stop 2 Bahnhof");
    assert_eq!(before.get_node(ids[9]).unwrap().title, "Stop 9 Bahnhof");
    assert_eq!(g.get_node_arc(ids[2]).unwrap().title, "Stop 2 Post");
}

#[test]
fn a_transaction_reads_and_writes_values_kept_on_disk() {
    let _one = serial();
    let dir = TmpDir::new();
    let g = open(dir.path(), disk());
    let ids = write(&g);
    g.compact_wal().unwrap();
    let mut tx = g.begin();
    assert_eq!(tx.get_node(ids[8]).unwrap().title, "Stop 8 Bahnhof");
    tx.update_node(
        ids[8],
        NodePatch {
            title: Some("Stop 8 Kirche".into()),
            ..NodePatch::default()
        },
    )
    .unwrap();
    g.compact_wal().unwrap();
    tx.commit().unwrap();
    assert_eq!(g.get_node_arc(ids[8]).unwrap().title, "Stop 8 Kirche");
    g.compact_wal().unwrap();
    drop(g);
    let g = open(dir.path(), disk());
    assert_eq!(g.get_node_arc(ids[8]).unwrap().title, "Stop 8 Kirche");
}

#[test]
fn writing_new_values_again_and_again_keeps_the_heap_flat() {
    let _one = serial();
    let dir = TmpDir::new();
    let base = live();
    let g = open(dir.path(), disk());
    write(&g);
    g.compact_wal().unwrap();
    let first = live() - base;
    let edges: Vec<u64> = drevo_core::engine::GraphEngine::all_edges(&g)
        .unwrap()
        .iter()
        .map(|e| e.id)
        .collect();
    let mut last = first;
    let mut after = Vec::new();
    for round in 1..=3i64 {
        // Every hop gets a new timetable, in one transaction: the old
        // values must not stay.
        let mut tx = g.begin();
        for id in &edges {
            let mut p = Properties::new();
            p.insert(
                "dep",
                json!((0..RUNS).map(|r| r * round).collect::<Vec<_>>()),
            );
            tx.update_edge(
                *id,
                EdgePatch {
                    properties: Some(p),
                    ..EdgePatch::default()
                },
            )
            .unwrap();
        }
        tx.commit().unwrap();
        g.trim_before(g.change_head());
        g.compact_wal().unwrap();
        last = live() - base;
        after.push(last);
    }
    eprintln!(
        "written {:.2} MB, after 3 new timetables {:.2} MB, {:?}",
        mb(first),
        mb(last),
        g.value_cache_stats()
    );

    // The first round fills the cache (the updates read every hop); after
    // that nothing piles up.
    assert!(
        after[2] <= after[0] + first / 20,
        "after each new timetable: {:?} MB",
        after.iter().map(|b| mb(*b)).collect::<Vec<_>>()
    );
    assert!(
        last <= first + 2 * CACHE as isize,
        "{:.2} MB then {:.2} MB, the cache is {:.2} MB",
        mb(first),
        mb(last),
        mb(CACHE as isize)
    );
    let e = g.get_edge_arc(edges[10]).unwrap();
    assert_eq!(
        e.properties.get("dep").as_deref(),
        Some(&json!((0..RUNS).map(|r| r * 3).collect::<Vec<_>>()))
    );
}

#[test]
fn deleting_everything_and_writing_again_in_disk_storage_reads_back() {
    let _one = serial();
    let dir = TmpDir::new();
    let g = open(dir.path(), disk());
    write(&g);
    g.compact_wal().unwrap();
    for _ in 0..2 {
        let ids: Vec<u64> = drevo_core::engine::GraphEngine::all_nodes(&g)
            .unwrap()
            .iter()
            .map(|n| n.id)
            .collect();
        drevo_core::engine::GraphEngine::delete_nodes(&g, &ids).unwrap();
        assert!(drevo_core::engine::GraphEngine::all_edges(&g)
            .unwrap()
            .is_empty());
        write(&g);
        g.compact_wal().unwrap();
        assert_eq!(hops(&g), expected_hops());
    }
    drop(g);
    let g = open(dir.path(), disk());
    assert_eq!(hops(&g), expected_hops());
}

#[cfg(feature = "encryption")]
#[test]
fn an_encrypted_store_keeps_its_values_on_disk_sealed() {
    let _one = serial();
    use drevo_core::encryption::Key;
    let dir = TmpDir::new();
    let key = Key::from_bytes([5; 32]);
    {
        let g = NativeGraph::open_durable_encrypted_with_storage(
            wal(dir.path()),
            WalFormat::Json,
            key.clone(),
            disk(),
        )
        .unwrap();
        write(&g);
        g.compact_wal().unwrap();
        assert_eq!(hops(&g), expected_hops());
    }
    let bytes = std::fs::read(wal(dir.path())).unwrap();
    assert!(
        !bytes.windows(7).any(|w| w == b"Bahnhof"),
        "a title is readable in the encrypted log"
    );
    let g = NativeGraph::open_durable_encrypted_with_storage(
        wal(dir.path()),
        WalFormat::Json,
        key,
        disk(),
    )
    .unwrap();
    assert_eq!(hops(&g), expected_hops());
    assert!(g.value_cache_stats().misses > 0);
}

#[test]
fn a_reader_of_the_change_feed_sees_the_values() {
    let _one = serial();
    let dir = TmpDir::new();
    let g = open(dir.path(), disk());
    let ids = write(&g);
    g.compact_wal().unwrap();
    let cursor = g.change_head();
    drevo_core::engine::GraphEngine::update_node(
        &g,
        ids[1],
        NodePatch {
            body: Some("moved".into()),
            ..NodePatch::default()
        },
    )
    .unwrap();
    let batch = g.changes_since(cursor);
    let seen = batch.ops.iter().any(|op| {
        matches!(op, drevo_core::native::WalOp::UpsertNode(n)
            if n.id == ids[1] && n.title == "Stop 1 Bahnhof" && n.body == "moved")
    });
    assert!(seen, "{:?}", batch.ops);
}

#[test]
fn graphs_opened_with_one_cache_share_its_budget() {
    let _one = serial();
    let cache = ValueCache::new(CACHE);
    let (a, b) = (TmpDir::new(), TmpDir::new());
    let ga = open(a.path(), Storage::Disk(cache.clone()));
    let gb = open(b.path(), Storage::Disk(cache.clone()));
    for g in [&ga, &gb] {
        write(g);
        g.compact_wal().unwrap();
    }
    assert_eq!(hops(&ga), expected_hops());
    let after_a = cache.stats().misses;
    assert_eq!(hops(&gb), expected_hops());
    let stats = cache.stats();
    assert!(stats.misses > after_a, "{stats:?}");
    assert!(stats.bytes <= CACHE, "{stats:?}");
    assert_eq!(ga.value_cache_stats(), stats);
    assert_eq!(gb.value_cache_stats(), stats);
}

#[test]
fn the_cache_counts_what_its_records_take() {
    let _one = serial();
    // Hops shaped like a real timetable: a few scalars and four short lists.
    let dir = TmpDir::new();
    let cache = ValueCache::new(64 << 20);
    let g = open(dir.path(), Storage::Disk(cache.clone()));
    let ids: Vec<u64> = g
        .create_nodes((0..STOPS).map(stop).collect())
        .unwrap()
        .iter()
        .map(|n| n.id)
        .collect();
    let edges: Vec<NewEdge> = (0..HOPS)
        .map(|h| {
            let runs = 4 + (h % 13) as i64;
            let dep: Vec<i64> = (0..runs).map(|r| 18_000 + r * 600).collect();
            let mut p = Properties::new();
            p.insert("route", json!(h % 1000));
            p.insert("pattern", json!(h % 5000));
            p.insert("i", json!(h % 40));
            p.insert(
                "arr",
                json!(dep.iter().map(|d| d + 300).collect::<Vec<_>>()),
            );
            p.insert("trip", json!(dep.iter().map(|d| d / 7).collect::<Vec<_>>()));
            p.insert(
                "svc",
                json!(dep.iter().map(|d| d % 2400).collect::<Vec<_>>()),
            );
            p.insert("dep", json!(dep));
            NewEdge {
                from_id: ids[(h % STOPS) as usize],
                to_id: ids[((h * 7 + 1) % STOPS) as usize],
                kind: "HOP".into(),
                weight: 1.0,
                properties: p,
            }
        })
        .collect();
    let edge_ids: Vec<u64> = g
        .create_edges(edges)
        .unwrap()
        .iter()
        .map(|e| e.id)
        .collect();
    g.trim_before(g.change_head());
    g.compact_wal().unwrap();
    let before = cache.stats().bytes as isize;
    let base = live();
    for id in &edge_ids {
        drop(g.get_edge_arc(*id));
    }
    let held = live() - base;
    let counted = cache.stats().bytes as isize - before;
    eprintln!(
        "the cache holds {:.2} MB and counts {:.2} MB",
        mb(held),
        mb(counted)
    );
    assert!(
        (held - counted).abs() * 10 < held,
        "the cache holds {:.2} MB but counts {:.2} MB",
        mb(held),
        mb(counted)
    );
}

#[test]
fn records_of_a_log_nothing_points_into_leave_the_cache() {
    let _one = serial();
    let cache = ValueCache::new(64 << 20);
    let dir = TmpDir::new();
    let g = open(dir.path(), Storage::Disk(cache.clone()));
    write(&g);
    g.compact_wal().unwrap();
    assert_eq!(hops(&g), expected_hops());
    assert!(cache.stats().entries > 0, "{:?}", cache.stats());
    // A compaction moves every record into a new log.
    g.compact_wal().unwrap();
    assert_eq!(cache.stats().entries, 0, "{:?}", cache.stats());
    assert_eq!(cache.stats().bytes, 0, "{:?}", cache.stats());
    // A snapshot keeps the old log, and its records may stay cached.
    assert_eq!(hops(&g), expected_hops());
    let snapshot = g.snapshot();
    g.compact_wal().unwrap();
    assert!(snapshot.get_node(1).is_some());
    drop(snapshot);
    assert_eq!(cache.stats().entries, 0, "{:?}", cache.stats());
    // Closing the graph empties the cache it shared.
    assert_eq!(hops(&g), expected_hops());
    assert!(cache.stats().entries > 0);
    drop(g);
    assert_eq!(cache.stats().entries, 0, "{:?}", cache.stats());
    assert_eq!(cache.stats().bytes, 0, "{:?}", cache.stats());
}

#[test]
fn visiting_a_graph_on_disk_holds_one_record_at_a_time() {
    let _one = serial();
    let dir = TmpDir::new();
    let g = open(dir.path(), disk());
    write(&g);
    g.compact_wal().unwrap();
    g.trim_before(g.change_head());

    let base = live();
    reset_peak();
    let all = drevo_core::engine::GraphEngine::all_edges(&g).unwrap();
    let held = peak() - base;
    drop(all);

    let base = live();
    reset_peak();
    let (mut edges, mut departures) = (0u64, 0usize);
    g.for_each_edge(|e| {
        edges += 1;
        departures += e.properties.numbers("dep").map_or(0, |d| d.len());
    });
    let mut nodes = 0u64;
    g.for_each_node(|n| {
        assert!(n.title.starts_with("Stop "));
        nodes += 1;
    });
    let visiting = peak() - base;
    eprintln!(
        "every relationship at once {:.2} MB, one at a time {:.2} MB",
        mb(held),
        mb(visiting)
    );
    assert_eq!((nodes, edges), (STOPS, HOPS));
    assert_eq!(departures, (HOPS * RUNS as u64) as usize);
    assert!(
        visiting * 5 < held,
        "visiting peaks at {:.2} MB, all at once at {:.2} MB",
        mb(visiting),
        mb(held)
    );
}
