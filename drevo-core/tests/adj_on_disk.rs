//! A graph opened with [`Storage::Disk`] and [`Relationships::Disk`] keeps
//! the neighbour lists of its nodes in a store file next to the log
//! (`<log>.adj`): each node's outgoing and incoming lists, in the order the
//! graph keeps them (kind, then neighbour), behind an index by node id, read
//! in pages through the value cache. A compaction writes the file; a list
//! changed after it is held in memory until the next compaction. With the
//! relationship store (`<log>.rels`), a relationship then keeps in memory
//! only its version stamp.
//!
//! The data is a story editor: characters and scenes, characters who know
//! or follow each other and appear in scenes. A counting allocator measures
//! the heap of the whole process.

use std::alloc::{GlobalAlloc, Layout, System};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicIsize, AtomicU64, Ordering};
use std::sync::Mutex;

use drevo_core::engine::GraphEngine;
use drevo_core::model::{Direction, EdgePatch, NewEdge, NewNode, Properties};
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
            "drevo_adj_on_disk_{}_{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&p).unwrap();
        TmpDir(p)
    }

    fn wal(&self) -> PathBuf {
        self.0.join("native.wal")
    }

    fn adj(&self) -> PathBuf {
        drevo_core::native::sidecar_path(&self.wal(), "adj")
    }
}

impl Drop for TmpDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

const PEOPLE: u64 = 1_500;
const SCENES: u64 = 500;
const LINKS: u64 = 40_000;
const KINDS: [&str; 3] = ["KNOWS", "FOLLOWS", "APPEARS_IN"];

fn cache() -> Storage {
    Storage::Disk(ValueCache::new(256 * 1024))
}

fn open(wal: &Path) -> NativeGraph {
    NativeGraph::open_durable_with_layout(wal, WalFormat::Json, cache(), Relationships::Disk)
        .unwrap()
}

fn node(kind: &str, i: u64) -> NewNode {
    let mut p = Properties::new();
    p.insert("n", json!(i));
    NewNode {
        kind: kind.into(),
        title: format!("{kind} {i}"),
        body: String::new(),
        body_html: String::new(),
        properties: p,
    }
}

/// Link `l` between the nodes `ids`: a character who knows or follows
/// another, or appears in a scene.
fn link(l: u64, ids: &[u64]) -> NewEdge {
    let kind = KINDS[(l % 3) as usize];
    let people = PEOPLE as usize;
    let from = ids[(l as usize * 13) % people];
    let to = match kind {
        "APPEARS_IN" => ids[people + (l as usize * 7) % SCENES as usize],
        _ => ids[(l as usize * 31 + 1) % people],
    };
    let mut p = Properties::new();
    p.insert("chapter", json!(l % 40));
    NewEdge {
        from_id: from,
        to_id: to,
        kind: kind.into(),
        weight: 1.0,
        properties: p,
    }
}

/// Writes the characters, the scenes and `links` links, then compacts.
/// Returns the node ids, characters first.
fn write(g: &NativeGraph, links: u64) -> Vec<u64> {
    let mut news: Vec<NewNode> = (0..PEOPLE).map(|i| node("Character", i)).collect();
    news.extend((0..SCENES).map(|i| node("Scene", i)));
    let ids: Vec<u64> = g.create_nodes(news).unwrap().iter().map(|n| n.id).collect();
    for chunk in (0..links).collect::<Vec<_>>().chunks(1_000) {
        g.create_edges(chunk.iter().map(|l| link(*l, &ids)).collect())
            .unwrap();
    }
    g.compact_wal().unwrap();
    ids
}

/// Every neighbour list of the nodes `ids` as the graph reads them: ids of
/// neighbours each way and of each kind, and the relationships of each way.
type Lists = Vec<(u64, Vec<Vec<u64>>)>;

fn lists(g: &NativeGraph, ids: &[u64]) -> Lists {
    let kinds = [
        None,
        Some("KNOWS"),
        Some("FOLLOWS"),
        Some("APPEARS_IN"),
        Some("NONE"),
    ];
    ids.iter()
        .map(|id| {
            let mut all = Vec::new();
            for dir in [Direction::Outgoing, Direction::Incoming, Direction::Both] {
                for kind in kinds {
                    all.push(GraphEngine::neighbor_ids(g, *id, dir, kind).unwrap());
                }
                let edges = GraphEngine::edges_of(g, *id, dir).unwrap();
                all.push(edges.iter().map(|e| e.id).collect());
            }
            (*id, all)
        })
        .collect()
}

/// The lists as a store opened in memory reads them from its whole log.
/// Opened before the store under test: one handle at a time.
fn whole_log_lists(wal: &Path, ids: &[u64]) -> Lists {
    let g = NativeGraph::open_durable_with_storage(wal, WalFormat::Json, Storage::Memory).unwrap();
    lists(&g, ids)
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
fn a_relationship_in_the_stores_keeps_only_its_stamp_in_memory() {
    let _one = serial();
    let nodes_only = reopened_heap(0);
    let with_links = reopened_heap(LINKS);
    let per_link = (with_links - nodes_only) as f64 / LINKS as f64;
    eprintln!(
        "reopened with neighbour lists on disk: {nodes_only} B without links, \
         {with_links} B with {LINKS}, {per_link:.1} B per link"
    );
    // The version stamp, 16 B. With the neighbour lists in memory as well,
    // 59 B.
    assert!(per_link <= 24.0, "{per_link:.1} B per link");
}

#[test]
fn a_compaction_writes_the_lists_and_a_reopened_graph_reads_them() {
    let _one = serial();
    let dir = TmpDir::new();
    let ids = {
        let g = open(&dir.wal());
        write(&g, LINKS)
    };
    assert!(dir.adj().exists(), "no neighbour store after compaction");
    let expected = whole_log_lists(&dir.wal(), &ids);
    let g = open(&dir.wal());
    assert_eq!(lists(&g, &ids), expected);
}

#[test]
fn lists_changed_after_the_compaction_read_back_before_and_after_the_next() {
    let _one = serial();
    let dir = TmpDir::new();
    let ids = {
        let g = open(&dir.wal());
        write(&g, 12_000)
    };
    {
        let g = open(&dir.wal());
        // A new link of a character, a link that changes kind (its entries
        // move in both lists), a link deleted, a character deleted with all
        // of its links, a new character with links.
        g.create_edge(link(99_001, &ids)).unwrap();
        let out = GraphEngine::edges_of(&g, ids[2], Direction::Outgoing).unwrap();
        let moved = &out[0];
        let other = KINDS.iter().find(|k| **k != moved.kind).unwrap();
        g.update_edge(
            moved.id,
            EdgePatch {
                kind: Some((*other).into()),
                weight: None,
                properties: None,
            },
        )
        .unwrap();
        g.delete_edge(out.last().unwrap().id).unwrap();
        GraphEngine::delete_node(&g, ids[5]).unwrap();
        assert!(GraphEngine::neighbor_ids(&g, ids[5], Direction::Both, None)
            .unwrap()
            .is_empty());
        let newcomer = GraphEngine::create_node(&g, node("Character", 9_999)).unwrap();
        for to in [ids[1], ids[2], ids[PEOPLE as usize]] {
            let mut l = link(3, &ids);
            l.from_id = newcomer.id;
            l.to_id = to;
            g.create_edge(l).unwrap();
        }
    }
    let mut all = ids.clone();
    all.push(*ids.last().unwrap() + 1);
    let expected = whole_log_lists(&dir.wal(), &all);
    for compact in [false, true] {
        let g = open(&dir.wal());
        assert_eq!(lists(&g, &all), expected, "compacted: {compact}");
        if compact {
            g.compact_wal().unwrap();
            assert_eq!(lists(&g, &all), expected);
        }
    }
    let g = open(&dir.wal());
    assert_eq!(lists(&g, &all), expected);
}

#[test]
fn a_snapshot_keeps_reading_the_lists_it_was_taken_from() {
    let _one = serial();
    let dir = TmpDir::new();
    let ids = {
        let g = open(&dir.wal());
        write(&g, 6_000)
    };
    let g = open(&dir.wal());
    let before: Vec<Vec<u64>> = ids
        .iter()
        .take(200)
        .map(|id| GraphEngine::neighbor_ids(&g, *id, Direction::Both, None).unwrap())
        .collect();
    let snapshot = g.snapshot();
    for id in ids.iter().take(100) {
        GraphEngine::delete_node(&g, *id).unwrap();
    }
    g.compact_wal().unwrap();
    for (id, was) in ids.iter().take(200).zip(&before) {
        assert_eq!(&snapshot.neighbor_ids(*id, Direction::Both, None), was);
    }
    assert!(GraphEngine::neighbor_ids(&g, ids[0], Direction::Both, None)
        .unwrap()
        .is_empty());
}

#[test]
fn a_store_of_another_log_or_with_a_damaged_head_is_not_used() {
    let _one = serial();
    let (a, b) = (TmpDir::new(), TmpDir::new());
    {
        let g = open(&a.wal());
        write(&g, 3_000);
    }
    let ids = {
        let g = open(&b.wal());
        write(&g, 4_000)
    };
    let expected = whole_log_lists(&b.wal(), &ids);
    let own = std::fs::read(b.adj()).unwrap();
    std::fs::copy(a.adj(), b.adj()).unwrap();
    {
        let g = open(&b.wal());
        assert_eq!(lists(&g, &ids), expected, "the other log's lists");
    }
    let mut damaged = own;
    damaged[30] ^= 0xff;
    std::fs::write(b.adj(), &damaged).unwrap();
    let g = open(&b.wal());
    assert_eq!(lists(&g, &ids), expected, "a damaged head");
}

#[test]
fn a_compaction_never_drops_lists_it_cannot_read() {
    let _one = serial();
    let dir = TmpDir::new();
    let ids = {
        let g = open(&dir.wal());
        write(&g, 3_000)
    };
    let expected = whole_log_lists(&dir.wal(), &ids);
    let g = open(&dir.wal());
    // The last page holds neighbour entries; it changes on disk after the
    // store was opened.
    let mut bytes = std::fs::read(dir.adj()).unwrap();
    let at = bytes.len() - 8192 + 100;
    bytes[at] ^= 0xff;
    std::fs::write(dir.adj(), &bytes).unwrap();
    assert!(
        g.compact_wal().is_err(),
        "compacted without unreadable lists"
    );
    drop(g);
    std::fs::remove_file(dir.adj()).unwrap();
    let g = open(&dir.wal());
    assert_eq!(lists(&g, &ids), expected);
}

#[test]
fn a_restore_removes_lists_left_by_another_log() {
    let _one = serial();
    let (a, b) = (TmpDir::new(), TmpDir::new());
    let backup = a.0.join("backup");
    let ids = {
        let g = open(&a.wal());
        let ids = write(&g, 2_000);
        g.backup_to(&backup, &drevo_core::backup::BackupOptions::default())
            .unwrap();
        ids
    };
    {
        let g = open(&b.wal());
        write(&g, 3_000);
    }
    let left = b.adj();
    assert!(left.exists());
    for entry in std::fs::read_dir(&b.0).unwrap() {
        let path = entry.unwrap().path();
        if path != left {
            std::fs::remove_file(path).unwrap();
        }
    }
    drevo_core::backup::restore(&[backup], &b.wal()).unwrap();
    assert!(!left.exists(), "the other store's lists are still there");
    let expected = whole_log_lists(&a.wal(), &ids);
    let g = open(&b.wal());
    assert_eq!(lists(&g, &ids), expected);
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

#[test]
fn a_story_on_the_stores_matches_one_in_memory_through_compactions_and_restarts() {
    let _one = serial();
    let dir = TmpDir::new();
    let mut rng = Lcg(0xad5);
    let memory = NativeGraph::new();
    let mut store = Some(open(&dir.wal()));
    let mut nodes: Vec<u64> = Vec::new();
    let mut links: Vec<u64> = Vec::new();
    for step in 0..4_000u64 {
        let g = store.as_ref().unwrap();
        match rng.below(10) {
            0 | 1 => {
                let a = GraphEngine::create_node(&memory, node("Character", step)).unwrap();
                let b = GraphEngine::create_node(g, node("Character", step)).unwrap();
                assert_eq!(a.id, b.id);
                nodes.push(a.id);
            }
            2..=5 if nodes.len() >= 2 => {
                let new = NewEdge {
                    from_id: nodes[rng.below(nodes.len() as u64) as usize],
                    to_id: nodes[rng.below(nodes.len() as u64) as usize],
                    kind: KINDS[rng.below(3) as usize].into(),
                    weight: 1.0,
                    properties: Properties::new(),
                };
                let a = GraphEngine::create_edge(&memory, new.clone()).unwrap();
                let b = GraphEngine::create_edge(g, new).unwrap();
                assert_eq!(a.id, b.id);
                links.push(a.id);
            }
            6 if !links.is_empty() => {
                let id = links[rng.below(links.len() as u64) as usize];
                let patch = EdgePatch {
                    kind: Some(KINDS[rng.below(3) as usize].into()),
                    weight: None,
                    properties: None,
                };
                let a = GraphEngine::update_edge(&memory, id, patch.clone()).is_ok();
                let b = GraphEngine::update_edge(g, id, patch).is_ok();
                assert_eq!(a, b, "update {id}");
            }
            7 if !links.is_empty() => {
                let id = links.swap_remove(rng.below(links.len() as u64) as usize);
                let a = GraphEngine::delete_edge(&memory, id).is_ok();
                let b = GraphEngine::delete_edge(g, id).is_ok();
                assert_eq!(a, b, "delete {id}");
            }
            8 if nodes.len() > 10 => {
                let id = nodes.swap_remove(rng.below(nodes.len() as u64) as usize);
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
            assert_eq!(lists(g, &nodes), lists(&memory, &nodes), "step {step}");
        }
    }
    drop(store);
    let g = open(&dir.wal());
    assert_eq!(lists(&g, &nodes), lists(&memory, &nodes));
}
