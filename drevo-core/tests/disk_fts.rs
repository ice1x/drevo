//! A full-text index can keep its postings on disk, next to the log of the
//! graph it follows: it answers every search exactly as the index kept in
//! memory, and its heap no longer grows with the text it indexes.
//!
//! The corpus is a knowledge base of notes: titles, bodies of a few dozen
//! to a few hundred words, and a string property or two, written, edited and
//! deleted the way a notebook is. A counting allocator measures the heap of
//! the whole process.

use std::alloc::{GlobalAlloc, Layout, System};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicIsize, AtomicU64, Ordering};
use std::sync::Mutex;

use drevo_core::engine::GraphEngine;
use drevo_core::model::{EdgePatch, NewEdge, NewNode, NodePatch, Properties};
use drevo_core::native::{NativeGraph, Storage, ValueCache};
use drevo_core::native_fts::{FtsMatch, NativeFtsIndex, NativeFtsRelIndex};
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

fn mb(bytes: isize) -> f64 {
    bytes as f64 / 1_048_576.0
}

/// A directory under the system temp dir, removed when dropped.
struct TmpDir(PathBuf);

impl TmpDir {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "drevo_disk_fts_{}_{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        TmpDir(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }

    /// The files in the directory, by name.
    fn files(&self) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(&self.0)
            .unwrap()
            .filter_map(Result::ok)
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }
}

impl Drop for TmpDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn open(dir: &Path, storage: Storage) -> NativeGraph {
    NativeGraph::open_durable_with_storage(dir.join("native.wal"), WalFormat::Json, storage)
        .unwrap()
}

fn disk() -> Storage {
    Storage::Disk(ValueCache::new(1 << 20))
}

/// Words a notebook is written in.
const WORDS: &[&str] = &[
    "lighthouse",
    "keeper",
    "storm",
    "harbour",
    "market",
    "bread",
    "rye",
    "sourdough",
    "oven",
    "anxiety",
    "thought",
    "record",
    "evidence",
    "balanced",
    "chapter",
    "villain",
    "dragon",
    "kingdom",
    "sprint",
    "ticket",
    "deploy",
    "rollback",
    "invoice",
    "ledger",
    "warehouse",
    "shipment",
    "supplier",
    "регистр",
    "склад",
    "накладная",
    "dragón",
    "über",
    "naïve",
    "café",
    "東京",
    "駅",
    "graph",
    "vertex",
    "edge",
    "planner",
    "index",
    "posting",
    "trigram",
    "journal",
    "reframe",
    "distortion",
    "catastrophizing",
    "morning",
    "evening",
    "coffee",
];

/// A deterministic pseudo-random sequence.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }

    fn words(&mut self, count: u64) -> String {
        (0..count)
            .map(|_| {
                let w = WORDS[self.below(WORDS.len() as u64) as usize];
                // Now and then a word with a number, so the vocabulary grows.
                if self.below(9) == 0 {
                    format!("{w}{}", self.below(500))
                } else {
                    w.to_string()
                }
            })
            .collect::<Vec<_>>()
            .join(" ")
    }
}

fn note(rng: &mut Rng, i: u64) -> NewNode {
    let mut p = Properties::new();
    p.insert("tag", json!(rng.words(2)));
    p.insert("n", json!(i));
    if i % 3 == 0 {
        p.insert("summary", json!(rng.words(12)));
    }
    NewNode {
        kind: if i % 17 == 0 { "ImportJob" } else { "Note" }.into(),
        title: format!("Note {i} {}", rng.words(3)),
        body: {
            let n = 20 + rng.below(200);
            rng.words(n)
        },
        body_html: String::new(),
        properties: p,
    }
}

fn link(rng: &mut Rng, from: u64, to: u64) -> NewEdge {
    let mut p = Properties::new();
    let n = 1 + rng.below(8);
    p.insert("why", json!(rng.words(n)));
    p.insert("seen", json!([rng.words(1), rng.words(2)]));
    NewEdge {
        from_id: from,
        to_id: to,
        kind: "MENTIONS".into(),
        weight: 1.0,
        properties: p,
    }
}

/// Every query a notebook's search is asked: words, word pairs, prefixes,
/// words that are not there, and a question.
fn queries() -> Vec<String> {
    let mut q: Vec<String> = WORDS.iter().map(|w| (*w).to_string()).collect();
    q.extend(
        WORDS
            .windows(2)
            .step_by(4)
            .map(|w| format!("{} {}", w[0], w[1])),
    );
    q.extend(
        WORDS
            .iter()
            .step_by(3)
            .filter(|w| w.chars().count() > 4)
            .map(|w| w.chars().take(4).collect()),
    );
    q.extend(
        [
            "keeper37",
            "ledger 12",
            "zzzz",
            "who watched the storm from the lighthouse",
        ]
        .map(String::from),
    );
    q
}

/// Asserts two rankings name the same records with the same scores.
fn same(what: &str, memory: &[(u64, f32)], disk: &[(u64, f32)]) {
    let close = |a: f32, b: f32| (a - b).abs() <= 1e-4 * a.abs().max(1.0);
    assert_eq!(
        memory.len(),
        disk.len(),
        "{what}: memory found {} records, disk {}",
        memory.len(),
        disk.len()
    );
    let mut m = memory.to_vec();
    let mut d = disk.to_vec();
    m.sort_by_key(|h| h.0);
    d.sort_by_key(|h| h.0);
    for (a, b) in m.iter().zip(&d) {
        assert!(
            a.0 == b.0 && close(a.1, b.1),
            "{what}: memory has {a:?}, disk {b:?}"
        );
    }
}

fn same_answers(what: &str, memory: &NativeFtsIndex, disk: &NativeFtsIndex) {
    assert_eq!(memory.len(), disk.len(), "{what}: indexed nodes");
    assert_eq!(memory.doc_count(), disk.doc_count(), "{what}: doc count");
    for q in queries() {
        let (m, d) = (memory.search(&q, 10_000), disk.search(&q, 10_000));
        same(&format!("{what}, all of {q:?}"), &m, &d);
        // The top ten agree in order, not just as sets.
        let top = |hits: &[(u64, f32)]| hits.iter().take(10).map(|h| h.0).collect::<Vec<_>>();
        assert_eq!(top(&m), top(&d), "{what}: top ten for {q:?}");
        same(
            &format!("{what}, any of {q:?}"),
            &memory.search_matching(&q, 10_000, FtsMatch::Any),
            &disk.search_matching(&q, 10_000, FtsMatch::Any),
        );
        let tg = drevo_core::tokenizer::trigrams(&q);
        assert_eq!(
            memory.trigram_df(&tg),
            disk.trigram_df(&tg),
            "{what}: df of {q:?}"
        );
    }
}

fn same_rel_answers(what: &str, memory: &NativeFtsRelIndex, disk: &NativeFtsRelIndex) {
    assert_eq!(memory.len(), disk.len(), "{what}: indexed relationships");
    for q in queries() {
        same(
            &format!("{what}, all of {q:?}"),
            &memory.search(&q, 10_000),
            &disk.search(&q, 10_000),
        );
        same(
            &format!("{what}, any of {q:?}"),
            &memory.search_matching(&q, 10_000, FtsMatch::Any),
            &disk.search_matching(&q, 10_000, FtsMatch::Any),
        );
    }
}

/// The node index of `g`, kept where `g` says an index may keep its data.
fn on_disk(g: &NativeGraph, name: &str) -> NativeFtsIndex {
    let path = g
        .disk_index_path(name)
        .expect("a disk graph has a place for indexes");
    NativeFtsIndex::without_labels(["ImportJob"])
        .on_disk(path)
        .unwrap()
}

/// Writes `count` notes and links between them; returns the note ids.
fn write_notes(g: &NativeGraph, rng: &mut Rng, first: u64, count: u64) -> Vec<u64> {
    let ids: Vec<u64> = g
        .create_nodes((first..first + count).map(|i| note(rng, i)).collect())
        .unwrap()
        .iter()
        .map(|n| n.id)
        .collect();
    let links: Vec<NewEdge> = (0..count)
        .map(|i| {
            let from = ids[i as usize];
            let to = ids[rng.below(count) as usize];
            link(rng, from, to)
        })
        .collect();
    g.create_edges(links).unwrap();
    ids
}

#[test]
fn a_disk_index_answers_every_search_like_the_memory_index() {
    let _one = serial();
    let dir = TmpDir::new();
    let g = open(dir.path(), disk());
    let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
    let mut memory = NativeFtsIndex::without_labels(["ImportJob"]);
    let mut disk = on_disk(&g, "fts-nodes");

    // Enough text that the disk index merges its changes into new segments
    // several times on the way.
    let mut ids = write_notes(&g, &mut rng, 0, 1_500);
    memory.sync(&g);
    disk.sync(&g);
    same_answers("written", &memory, &disk);

    // Edits, deletes and new notes, synced in small steps and in one go.
    for round in 0..3u64 {
        for k in 0..300u64 {
            let id = ids[rng.below(ids.len() as u64) as usize];
            let patch = NodePatch {
                body: {
                    let n = 5 + rng.below(120);
                    Some(rng.words(n))
                },
                title: (k % 2 == 0).then(|| format!("Edited {round} {}", rng.words(2))),
                ..NodePatch::default()
            };
            g.update_node(id, patch).unwrap();
            if k % 50 == 0 {
                memory.sync(&g);
                disk.sync(&g);
            }
        }
        let gone: Vec<u64> = ids.drain(..150).collect();
        g.delete_nodes(&gone).unwrap();
        ids.extend(write_notes(&g, &mut rng, 10_000 * (round + 1), 200));
        memory.sync(&g);
        disk.sync(&g);
        same_answers(&format!("round {round}"), &memory, &disk);
    }

    // A transaction's own changes complete both indexes the same way.
    let tx = g.tx_begin();
    {
        let eng = g.tx_engine(tx).unwrap();
        eng.create_node(note(&mut rng, 99_999)).unwrap();
        eng.update_node(
            ids[7],
            NodePatch {
                body: Some("lighthouse keeper storm".into()),
                ..NodePatch::default()
            },
        )
        .unwrap();
        eng.delete_node(ids[8]).unwrap();
    }
    let changes = g.tx_changes(tx).unwrap();
    for q in queries() {
        same(
            &format!("in a transaction, {q:?}"),
            &memory.search_with_changes(&q, 10_000, &changes.nodes),
            &disk.search_with_changes(&q, 10_000, &changes.nodes),
        );
        same(
            &format!("in a transaction, any of {q:?}"),
            &memory.search_matching_with_changes(&q, 10_000, FtsMatch::Any, &changes.nodes),
            &disk.search_matching_with_changes(&q, 10_000, FtsMatch::Any, &changes.nodes),
        );
    }
    g.tx_rollback(tx);
}

/// A notebook written one note per commit, the index catching up after each
/// one as the server does after every statement. The index file grows past
/// 16 MB, where the changes it keeps before a merge grow with the file
/// (#984); the answers stay those of the index in memory.
#[test]
fn a_large_notebook_written_note_by_note_is_searched_like_in_memory() {
    let _one = serial();
    let dir = TmpDir::new();
    let g = open(dir.path(), disk());
    let mut rng = Rng(0x5eed_0984);
    let mut memory = NativeFtsIndex::without_labels(["ImportJob"]);
    let path = g.disk_index_path("fts-nodes").unwrap();
    let mut disk = NativeFtsIndex::without_labels(["ImportJob"])
        .on_disk(path.clone())
        .unwrap();
    let mut ids = Vec::new();
    for i in 0..3_000u64 {
        ids.push(g.create_node(note(&mut rng, i)).unwrap().id);
        disk.sync(&g);
        if i % 500 == 499 {
            // Someone tidies up: an old note is rewritten, another deleted.
            let id = ids[rng.below(ids.len() as u64) as usize];
            g.update_node(
                id,
                NodePatch {
                    body: Some(rng.words(40)),
                    ..NodePatch::default()
                },
            )
            .unwrap();
            let gone = ids.swap_remove(rng.below(ids.len() as u64) as usize);
            g.delete_node(gone).unwrap();
            disk.sync(&g);
        }
    }
    memory.sync(&g);
    let size = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
    assert!(
        size > 16 << 20,
        "the index file is {size} bytes, too small to reach a larger budget"
    );
    same_answers("note by note", &memory, &disk);
}

#[test]
fn a_disk_index_that_fell_behind_the_feed_rebuilds_the_same() {
    let _one = serial();
    let dir = TmpDir::new();
    let g = open(dir.path(), disk());
    let mut rng = Rng(42);
    let mut memory = NativeFtsIndex::without_labels(["ImportJob"]);
    let mut disk = on_disk(&g, "fts-nodes");
    let ids = write_notes(&g, &mut rng, 0, 600);
    memory.sync(&g);
    disk.sync(&g);
    // The feed moves on and is trimmed past both cursors: both rebuild.
    g.delete_nodes(&ids[..200]).unwrap();
    write_notes(&g, &mut rng, 1_000, 300);
    g.trim_before(g.change_head());
    memory.sync(&g);
    disk.sync(&g);
    same_answers("rebuilt", &memory, &disk);
}

#[test]
fn a_disk_relationship_index_answers_like_the_memory_index() {
    let _one = serial();
    let dir = TmpDir::new();
    let g = open(dir.path(), disk());
    let mut rng = Rng(7);
    let mut memory = NativeFtsRelIndex::new();
    let path = g.disk_index_path("fts-rels").unwrap();
    let mut disk = NativeFtsRelIndex::new().on_disk(path).unwrap();
    write_notes(&g, &mut rng, 0, 2_000);
    memory.sync(&g);
    disk.sync(&g);
    same_rel_answers("written", &memory, &disk);
    let edges: Vec<u64> = g.all_edges().unwrap().iter().map(|e| e.id).collect();
    for (k, id) in edges.iter().enumerate().take(600) {
        if k % 3 == 0 {
            g.delete_edge(*id).unwrap();
        } else {
            let mut p = Properties::new();
            p.insert("why", json!(rng.words(3)));
            g.update_edge(
                *id,
                EdgePatch {
                    properties: Some(p),
                    ..EdgePatch::default()
                },
            )
            .unwrap();
        }
    }
    memory.sync(&g);
    disk.sync(&g);
    same_rel_answers("edited", &memory, &disk);
    let tx = g.tx_begin();
    g.tx_engine(tx).unwrap().delete_edge(edges[700]).unwrap();
    let changes = g.tx_changes(tx).unwrap();
    for q in queries() {
        same(
            &format!("in a transaction, {q:?}"),
            &memory.search_with_changes(&q, 10_000, &changes.edges),
            &disk.search_with_changes(&q, 10_000, &changes.edges),
        );
    }
    g.tx_rollback(tx);
}

#[test]
fn a_disk_index_keeps_its_postings_off_the_heap() {
    let _one = serial();
    let dir = TmpDir::new();
    let g = open(dir.path(), disk());
    let mut rng = Rng(1234);
    write_notes(&g, &mut rng, 0, 3_000);
    g.trim_before(g.change_head());

    let base = live();
    let mut memory = NativeFtsIndex::without_labels(["ImportJob"]);
    memory.sync(&g);
    let in_memory = live() - base;
    drop(memory);

    let base = live();
    let mut disk = on_disk(&g, "fts-nodes");
    disk.sync(&g);
    let on_disk = live() - base;
    eprintln!(
        "the index of 3,000 notes takes {:.2} MB in memory, {:.2} MB on disk",
        mb(in_memory),
        mb(on_disk)
    );
    assert!(
        on_disk * 10 < in_memory,
        "on disk the index still takes {:.2} MB of heap ({:.2} MB in memory)",
        mb(on_disk),
        mb(in_memory)
    );
    assert!(disk.search("lighthouse keeper", 5).len() == 5);
}

#[test]
fn a_disk_index_leaves_no_file_behind() {
    let _one = serial();
    let dir = TmpDir::new();
    let g = open(dir.path(), disk());
    let before = dir.files();
    let mut rng = Rng(5);
    write_notes(&g, &mut rng, 0, 1_500);
    let written = dir.files();
    {
        let mut nodes = on_disk(&g, "fts-nodes");
        let mut rels = NativeFtsRelIndex::new()
            .on_disk(g.disk_index_path("fts-rels").unwrap())
            .unwrap();
        nodes.sync(&g);
        rels.sync(&g);
        assert!(
            dir.files().len() > written.len(),
            "the indexes keep files: {:?}",
            dir.files()
        );
    }
    assert_eq!(
        dir.files(),
        written,
        "the indexes left files behind (before: {before:?})"
    );
}

#[test]
fn only_a_plain_disk_graph_has_a_place_for_indexes() {
    let _one = serial();
    let dir = TmpDir::new();
    // Values in memory: the indexes stay there too.
    let memory = open(dir.path(), Storage::Memory);
    assert_eq!(memory.disk_index_path("fts-nodes"), None);
    drop(memory);
    // A graph without a log has no disk.
    assert_eq!(NativeGraph::new().disk_index_path("fts-nodes"), None);
    // On disk: next to the log, a new file for every index asked for.
    let g = open(dir.path(), disk());
    let a = g.disk_index_path("fts-nodes").unwrap();
    let b = g.disk_index_path("fts-nodes").unwrap();
    assert_ne!(a, b, "two indexes must not share a file");
    assert_eq!(a.parent(), Some(dir.path()));
}

#[cfg(feature = "encryption")]
#[test]
fn an_encrypted_graph_keeps_its_indexes_in_memory() {
    let _one = serial();
    let dir = TmpDir::new();
    let key = drevo_core::encryption::Key::from_bytes([7; 32]);
    let g = NativeGraph::open_durable_encrypted_with_storage(
        dir.path().join("native.wal"),
        WalFormat::Json,
        key,
        disk(),
    )
    .unwrap();
    // Trigrams of the text would be plaintext on disk.
    assert_eq!(g.disk_index_path("fts-nodes"), None);
}
