//! A graph opened with [`Storage::Disk`] and [`Relationships::Disk`] keeps
//! its relationships in a store file next to the log (`<log>.rels`): one
//! record of fixed size per relationship id, read in pages through the value
//! cache. A compaction writes the file; what is written after it stays in
//! memory on top of it until the next compaction. So a relationship keeps in
//! memory only its entries in the neighbour lists of its two ends and its
//! version stamp.
//!
//! The data is a bug tracker: issues, and links between them (one issue
//! blocks another, duplicates it, or relates to it), with a note on each
//! link. A counting allocator measures the heap of the whole process.

use std::alloc::{GlobalAlloc, Layout, System};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicIsize, AtomicU64, Ordering};
use std::sync::Mutex;

use drevo_core::engine::GraphEngine;
use drevo_core::model::{Direction, Edge, EdgePatch, NewEdge, NewNode, Properties};
use drevo_core::native::{NativeGraph, Relationships, Storage, ValueCache};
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

static NEXT: AtomicU64 = AtomicU64::new(0);

struct TmpDir(PathBuf);

impl TmpDir {
    fn new() -> Self {
        let p = std::env::temp_dir().join(format!(
            "drevo_rels_on_disk_{}_{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&p).unwrap();
        TmpDir(p)
    }

    fn wal(&self) -> PathBuf {
        self.0.join("native.wal")
    }

    fn rels(&self) -> PathBuf {
        drevo_core::native::sidecar_path(&self.wal(), "rels")
    }
}

impl Drop for TmpDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

const ISSUES: u64 = 2_000;
const LINKS: u64 = 40_000;

fn cache() -> Storage {
    Storage::Disk(ValueCache::new(256 * 1024))
}

fn open_with(wal: &Path, relationships: Relationships) -> NativeGraph {
    NativeGraph::open_durable_with_layout(wal, WalFormat::Json, cache(), relationships).unwrap()
}

fn open(wal: &Path) -> NativeGraph {
    open_with(wal, Relationships::Disk)
}

fn issue(i: u64) -> NewNode {
    let mut p = Properties::new();
    p.insert("number", json!(i));
    NewNode {
        kind: "Issue".into(),
        title: format!("Issue {i}"),
        body: String::new(),
        body_html: String::new(),
        properties: p,
    }
}

/// Link `l`: from issue `l % ISSUES` to another issue, of one of three
/// kinds, with a note.
fn link(l: u64, ids: &[u64]) -> NewEdge {
    let mut p = Properties::new();
    p.insert("link", json!(l));
    p.insert("note", json!(format!("found while triaging {l}")));
    NewEdge {
        from_id: ids[(l % ISSUES) as usize],
        to_id: ids[((l * 7 + 1) % ISSUES) as usize],
        kind: ["BLOCKS", "DUPLICATES", "RELATES"][(l % 3) as usize].into(),
        weight: (l % 10) as f32,
        properties: p,
    }
}

/// Writes the issues and `links` links in batches, then compacts. Returns
/// the issue ids.
fn write(g: &NativeGraph, links: u64) -> Vec<u64> {
    let ids: Vec<u64> = g
        .create_nodes((0..ISSUES).map(issue).collect())
        .unwrap()
        .iter()
        .map(|n| n.id)
        .collect();
    for chunk in (0..links).collect::<Vec<_>>().chunks(1_000) {
        g.create_edges(chunk.iter().map(|l| link(*l, &ids)).collect())
            .unwrap();
    }
    g.compact_wal().unwrap();
    ids
}

/// Every relationship, as the graph hands it out one at a time.
fn edges(g: &NativeGraph) -> Vec<Edge> {
    let mut all = Vec::new();
    g.for_each_edge(|e| all.push(e.clone()));
    all
}

/// The graph's relationships as a store opened in memory reads them from
/// its whole log. Opened before the store under test: one handle at a time.
fn whole_log_edges(wal: &Path) -> Vec<Edge> {
    let g = NativeGraph::open_durable_with_storage(wal, WalFormat::Json, Storage::Memory).unwrap();
    edges(&g)
}

/// Every relationship read alone, by id, and through the lists of both
/// ends, agrees with `expected`.
fn assert_reads(g: &NativeGraph, expected: &[Edge]) {
    assert_eq!(edges(g), expected, "a pass over every relationship");
    assert_eq!(g.edge_count(), expected.len() as u64);
    for e in expected.iter().step_by(37) {
        assert_eq!(
            GraphEngine::get_edge(g, e.id).unwrap().as_ref(),
            Some(e),
            "relationship {}",
            e.id
        );
        let out = GraphEngine::edges_of(g, e.from_id, Direction::Outgoing).unwrap();
        assert!(out.contains(e), "{} missing from its start", e.id);
        let inc = GraphEngine::edges_of(g, e.to_id, Direction::Incoming).unwrap();
        assert!(inc.contains(e), "{} missing from its end", e.id);
    }
}

/// The heap a reopened store of `links` links holds.
fn reopened_heap(links: u64) -> isize {
    let dir = TmpDir::new();
    {
        let g = open(&dir.wal());
        write(&g, links);
    }
    let base = live();
    let g = open(&dir.wal());
    let held = live() - base;
    drop(g);
    held
}

#[test]
fn a_relationship_in_the_store_keeps_only_its_list_entries_and_stamp_in_memory() {
    let _one = serial();
    let issues_only = reopened_heap(0);
    let with_links = reopened_heap(LINKS);
    let per_link = (with_links - issues_only) as f64 / LINKS as f64;
    eprintln!(
        "reopened with relationships on disk: {ISSUES} issues {issues_only} B, \
         with {LINKS} links {with_links} B, {per_link:.1} B per link"
    );
    // Two neighbour entries of 20 B and a stamp of 16 B: 56 B. With the
    // relationship's slot in memory as well, 100 B.
    assert!(per_link <= 64.0, "{per_link:.1} B per link");
}

#[test]
fn a_compaction_writes_the_store_and_a_reopened_graph_reads_from_it() {
    let _one = serial();
    let dir = TmpDir::new();
    {
        let g = open(&dir.wal());
        write(&g, LINKS);
    }
    assert!(
        dir.rels().exists(),
        "no relationship store after compaction"
    );
    let expected = whole_log_edges(&dir.wal());
    assert_eq!(expected.len() as u64, LINKS);
    let g = open(&dir.wal());
    assert_eq!(g.relationships(), Relationships::Disk);
    assert_reads(&g, &expected);
}

#[test]
fn relationships_in_memory_write_no_store() {
    let _one = serial();
    let dir = TmpDir::new();
    {
        let g = open_with(&dir.wal(), Relationships::Memory);
        write(&g, 3_000);
        assert_eq!(g.relationships(), Relationships::Memory);
    }
    assert!(!dir.rels().exists());
    let expected = whole_log_edges(&dir.wal());
    let g = open_with(&dir.wal(), Relationships::Memory);
    assert_reads(&g, &expected);
}

#[test]
fn values_in_memory_keep_relationships_in_memory() {
    let _one = serial();
    let dir = TmpDir::new();
    let g = NativeGraph::open_durable_with_layout(
        dir.wal(),
        WalFormat::Json,
        Storage::Memory,
        Relationships::Disk,
    )
    .unwrap();
    write(&g, 1_000);
    assert_eq!(g.relationships(), Relationships::Memory);
    assert!(!dir.rels().exists());
}

#[test]
fn writes_after_the_compaction_go_on_top_of_the_store() {
    let _one = serial();
    let dir = TmpDir::new();
    let ids = {
        let g = open(&dir.wal());
        write(&g, 10_000)
    };
    {
        let g = open(&dir.wal());
        // A new link, a link changed, a link deleted, an issue deleted with
        // every link it has: all of them on links in the store.
        let new = g.create_edge(link(77_777, &ids)).unwrap();
        let changed = g
            .update_edge(
                5,
                EdgePatch {
                    kind: Some("DUPLICATES".into()),
                    weight: Some(42.0),
                    properties: Some(Properties::new()),
                },
            )
            .unwrap();
        g.delete_edge(9).unwrap();
        GraphEngine::delete_node(&g, ids[11]).unwrap();
        assert_eq!(GraphEngine::get_edge(&g, 9).unwrap(), None);
        assert_eq!(
            GraphEngine::get_edge(&g, 5).unwrap().as_ref(),
            Some(&changed)
        );
        assert_eq!(
            GraphEngine::get_edge(&g, new.id).unwrap().as_ref(),
            Some(&new)
        );
        assert!(GraphEngine::edges_of(&g, ids[11], Direction::Both)
            .unwrap()
            .is_empty());
        assert!(g.delete_edge(9).is_err(), "deleted twice");
        assert!(new.id > 10_000, "id {} handed out again", new.id);
    }
    // Read back from the store and the log written after it, then from a
    // new store after a compaction.
    let expected = whole_log_edges(&dir.wal());
    assert!(expected.iter().all(|e| e.id != 9));
    for compact in [false, true] {
        let g = open(&dir.wal());
        assert_reads(&g, &expected);
        if compact {
            g.compact_wal().unwrap();
            assert_reads(&g, &expected);
        }
    }
    let g = open(&dir.wal());
    assert_reads(&g, &expected);
}

#[test]
fn a_transaction_changes_relationships_in_the_store() {
    let _one = serial();
    let dir = TmpDir::new();
    {
        let g = open(&dir.wal());
        write(&g, 5_000);
    }
    let g = open(&dir.wal());
    let mut tx = g.begin();
    tx.delete_edge(20).unwrap();
    tx.update_edge(
        21,
        EdgePatch {
            kind: None,
            weight: Some(7.5),
            properties: None,
        },
    )
    .unwrap();
    assert_eq!(tx.get_edge(20), None);
    tx.commit().unwrap();
    let mut rolled = g.begin();
    rolled.delete_edge(22).unwrap();
    rolled.rollback();
    assert_eq!(GraphEngine::get_edge(&g, 20).unwrap(), None);
    assert_eq!(GraphEngine::get_edge(&g, 21).unwrap().unwrap().weight, 7.5);
    assert!(GraphEngine::get_edge(&g, 22).unwrap().is_some());
    assert_eq!(g.edge_count(), 4_999);
}

#[test]
fn a_snapshot_keeps_reading_the_store_it_was_taken_from() {
    let _one = serial();
    let dir = TmpDir::new();
    {
        let g = open(&dir.wal());
        write(&g, 5_000);
    }
    let g = open(&dir.wal());
    let before = edges(&g);
    let snapshot = g.snapshot();
    for id in 1..=100 {
        g.delete_edge(id).unwrap();
    }
    // A new store replaces the one the snapshot reads.
    g.compact_wal().unwrap();
    assert_eq!(g.edge_count(), 4_900);
    for e in before.iter().take(150) {
        assert_eq!(snapshot.get_edge(e.id).as_ref(), Some(e), "{}", e.id);
    }
    assert_eq!(GraphEngine::get_edge(&g, 50).unwrap(), None);
}

#[test]
fn a_store_of_another_log_is_not_used() {
    let _one = serial();
    let (a, b) = (TmpDir::new(), TmpDir::new());
    {
        let g = open(&a.wal());
        write(&g, 3_000);
    }
    {
        let g = open(&b.wal());
        write(&g, 4_000);
    }
    std::fs::copy(a.rels(), b.rels()).unwrap();
    let expected = whole_log_edges(&b.wal());
    let g = open(&b.wal());
    assert_reads(&g, &expected);
}

#[test]
fn a_store_with_a_damaged_head_is_not_used() {
    let _one = serial();
    let dir = TmpDir::new();
    {
        let g = open(&dir.wal());
        write(&g, 3_000);
    }
    let mut bytes = std::fs::read(dir.rels()).unwrap();
    bytes[20] ^= 0xff;
    std::fs::write(dir.rels(), &bytes).unwrap();
    let expected = whole_log_edges(&dir.wal());
    let g = open(&dir.wal());
    assert_reads(&g, &expected);
}

#[test]
fn a_compaction_never_drops_relationships_it_cannot_read() {
    let _one = serial();
    let dir = TmpDir::new();
    {
        let g = open(&dir.wal());
        write(&g, 3_000);
    }
    let expected = whole_log_edges(&dir.wal());
    // A page of records changes on disk after the store was opened.
    let g = open(&dir.wal());
    let mut bytes = std::fs::read(dir.rels()).unwrap();
    let page = 8192 * 2 + 100;
    bytes[page] ^= 0xff;
    std::fs::write(dir.rels(), &bytes).unwrap();
    assert!(
        g.compact_wal().is_err(),
        "compacted without unreadable records"
    );
    drop(g);
    // The log still holds every relationship.
    std::fs::remove_file(dir.rels()).unwrap();
    let g = open(&dir.wal());
    assert_reads(&g, &expected);
}

#[test]
fn a_restore_removes_a_store_left_by_another_log() {
    let _one = serial();
    let (a, b) = (TmpDir::new(), TmpDir::new());
    let backup = a.0.join("backup");
    {
        let g = open(&a.wal());
        write(&g, 2_000);
        g.backup_to(&backup, &drevo_core::backup::BackupOptions::default())
            .unwrap();
    }
    {
        let g = open(&b.wal());
        write(&g, 3_000);
    }
    let left = b.rels();
    assert!(left.exists());
    for entry in std::fs::read_dir(&b.0).unwrap() {
        let path = entry.unwrap().path();
        if path != left {
            std::fs::remove_file(path).unwrap();
        }
    }
    drevo_core::backup::restore(&[backup], &b.wal()).unwrap();
    assert!(
        !left.exists(),
        "the other store's relationships are still there"
    );
    let expected = whole_log_edges(&a.wal());
    let g = open(&b.wal());
    assert_reads(&g, &expected);
}

/// A small generator of the next pseudo-random number: the same sequence
/// on every run.
struct Lcg(u64);

impl Lcg {
    fn below(&mut self, n: u64) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        (self.0 >> 33) % n.max(1)
    }
}

/// What two graphs that ran the same writes agree on for a relationship:
/// all but its uuid and when it was created.
type Link = (u64, u64, u64, String, f32, serde_json::Value);

/// Every relationship of `g` with both lists of every issue in `issues`.
fn whole(g: &NativeGraph, issues: &[u64]) -> (Vec<Link>, Vec<Vec<u64>>) {
    let lists = issues
        .iter()
        .map(|id| {
            let mut ids: Vec<u64> = GraphEngine::edges_of(g, *id, Direction::Both)
                .unwrap()
                .iter()
                .map(|e| e.id)
                .collect();
            ids.sort_unstable();
            ids
        })
        .collect();
    let links = edges(g)
        .into_iter()
        .map(|e| {
            let props = serde_json::to_value(&e.properties).unwrap();
            (e.id, e.from_id, e.to_id, e.kind, e.weight, props)
        })
        .collect();
    (links, lists)
}

#[test]
fn a_tracker_on_the_store_matches_one_in_memory_through_compactions_and_restarts() {
    let _one = serial();
    let dir = TmpDir::new();
    let mut rng = Lcg(0x5eed);
    let memory = NativeGraph::new();
    let mut store = Some(open(&dir.wal()));
    let mut issues: Vec<u64> = Vec::new();
    let mut links: Vec<u64> = Vec::new();
    for step in 0..4_000u64 {
        let g = store.as_ref().unwrap();
        match rng.below(10) {
            0 | 1 => {
                let a = GraphEngine::create_node(&memory, issue(step)).unwrap();
                let b = GraphEngine::create_node(g, issue(step)).unwrap();
                assert_eq!(a.id, b.id);
                issues.push(a.id);
            }
            2..=5 if issues.len() >= 2 => {
                let from = issues[rng.below(issues.len() as u64) as usize];
                let to = issues[rng.below(issues.len() as u64) as usize];
                let mut props = Properties::new();
                props.insert("note", json!(format!("seen in step {step}")));
                let new = NewEdge {
                    from_id: from,
                    to_id: to,
                    kind: "BLOCKS".into(),
                    weight: 1.0,
                    properties: props,
                };
                let a = GraphEngine::create_edge(&memory, new.clone()).unwrap();
                let b = GraphEngine::create_edge(g, new).unwrap();
                assert_eq!(a.id, b.id);
                links.push(a.id);
            }
            6 if !links.is_empty() => {
                let id = links[rng.below(links.len() as u64) as usize];
                let patch = EdgePatch {
                    kind: Some(["BLOCKS", "RELATES"][(step % 2) as usize].into()),
                    weight: Some(step as f32),
                    properties: None,
                };
                let a = GraphEngine::update_edge(&memory, id, patch.clone()).map(|e| e.weight);
                let b = GraphEngine::update_edge(g, id, patch).map(|e| e.weight);
                assert_eq!(a.is_ok(), b.is_ok(), "update {id}");
            }
            7 if !links.is_empty() => {
                let id = links.swap_remove(rng.below(links.len() as u64) as usize);
                let a = GraphEngine::delete_edge(&memory, id).is_ok();
                let b = GraphEngine::delete_edge(g, id).is_ok();
                assert_eq!(a, b, "delete {id}");
            }
            8 if issues.len() > 10 => {
                let id = issues.swap_remove(rng.below(issues.len() as u64) as usize);
                GraphEngine::delete_node(&memory, id).unwrap();
                GraphEngine::delete_node(g, id).unwrap();
            }
            _ => {}
        }
        if step % 700 == 699 {
            g.compact_wal().unwrap();
        }
        if step % 1_100 == 1_099 {
            // One handle at a time: the old one goes first.
            drop(store.take());
            store = Some(open(&dir.wal()));
        }
        if step % 500 == 499 {
            let g = store.as_ref().unwrap();
            assert_eq!(whole(g, &issues), whole(&memory, &issues), "step {step}");
            assert_eq!(g.edge_count(), memory.edge_count(), "step {step}");
        }
    }
    drop(store);
    let g = open(&dir.wal());
    assert_eq!(whole(&g, &issues), whole(&memory, &issues));
}
