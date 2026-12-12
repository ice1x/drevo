//! A value cache sized to the data: its budget is a share of the values of
//! the graphs opened with it, never below a floor. Disk storage keeps memory
//! down, so the share is a part of the values, not all of them: a cache that
//! held everything would take what memory storage takes.
//!
//! The data is an IT task tracker: tasks whose descriptions are a few
//! kilobytes of text, and links between them.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use drevo_core::engine::GraphEngine;
use drevo_core::model::{NewEdge, NewNode, NodePatch, Properties};
use drevo_core::native::{NativeGraph, Storage, ValueCache};
use drevo_core::wal_format::WalFormat;
use serde_json::json;

const MB: usize = 1 << 20;
/// The length of a task's description.
const BODY: usize = 4_000;

fn task(i: usize) -> NewNode {
    let mut p = Properties::new();
    p.insert("key", json!(format!("OPS-{i}")));
    p.insert("estimate", json!(i % 13));
    NewNode {
        kind: "Task".into(),
        title: format!("Task {i}"),
        body: format!("{i:>6} ").repeat(BODY / 7),
        body_html: String::new(),
        properties: p,
    }
}

/// Writes `n` tasks and a chain of links between them; returns their ids.
fn write(g: &NativeGraph, n: usize) -> Vec<u64> {
    let ids: Vec<u64> = g
        .create_nodes((0..n).map(task).collect())
        .unwrap()
        .iter()
        .map(|t| t.id)
        .collect();
    let links = ids
        .windows(2)
        .map(|w| NewEdge {
            from_id: w[0],
            to_id: w[1],
            kind: "BLOCKS".into(),
            weight: 1.0,
            properties: Properties::new(),
        })
        .collect();
    g.create_edges(links).unwrap();
    ids
}

// std-only temp dir (drevo-core is dependency-light; no `tempfile` dev-dep).
static NEXT: AtomicU64 = AtomicU64::new(0);

struct TmpDir(PathBuf);

impl TmpDir {
    fn new() -> Self {
        let p = std::env::temp_dir().join(format!(
            "drevo_cache_sized_{}_{}",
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

fn open(dir: &Path, storage: Storage) -> NativeGraph {
    NativeGraph::open_durable_with_storage(dir.join("native.wal"), WalFormat::Json, storage)
        .unwrap()
}

/// A store of `n` tasks written in memory and closed.
fn store(n: usize) -> TmpDir {
    let dir = TmpDir::new();
    write(&open(dir.path(), Storage::Memory), n);
    dir
}

fn capacity(cache: &ValueCache) -> usize {
    cache.stats().capacity
}

#[test]
fn a_cache_sized_to_data_starts_at_its_floor() {
    let cache = ValueCache::sized_to_data(3 * MB, 25);
    assert_eq!(capacity(&cache), 3 * MB);
}

#[test]
fn opening_a_store_on_disk_counts_its_values() {
    let dir = store(2_000);
    let g = open(dir.path(), Storage::Disk(ValueCache::new(MB)));
    let bytes = g.disk_value_bytes();
    // Each task keeps a description of BODY bytes and a little more.
    assert!(
        (2_000 * BODY..=2_000 * (BODY + 2_000)).contains(&bytes),
        "{bytes} bytes for 2,000 tasks of {BODY} bytes"
    );
    let g = open(&store(10).0, Storage::Memory);
    assert_eq!(
        g.disk_value_bytes(),
        0,
        "a store in memory keeps none on disk"
    );
}

#[test]
fn opening_a_store_grows_the_budget_by_its_share() {
    let dir = store(2_000);
    let cache = ValueCache::sized_to_data(MB, 25);
    let g = open(dir.path(), Storage::Disk(cache.clone()));
    let share = g.disk_value_bytes() / 4;
    assert!(share > MB, "the share {share} is above the floor");
    assert_eq!(capacity(&cache), share);
}

#[test]
fn the_floor_holds_while_the_share_is_smaller() {
    let dir = store(100);
    let cache = ValueCache::sized_to_data(8 * MB, 25);
    let g = open(dir.path(), Storage::Disk(cache.clone()));
    assert!(g.disk_value_bytes() / 4 < 8 * MB);
    assert_eq!(capacity(&cache), 8 * MB);
}

#[test]
fn stores_opened_with_one_cache_add_their_shares() {
    let (a, b) = (store(2_000), store(1_000));
    let cache = ValueCache::sized_to_data(MB, 25);
    let ga = open(a.path(), Storage::Disk(cache.clone()));
    let gb = open(b.path(), Storage::Disk(cache.clone()));
    let both = (ga.disk_value_bytes() + gb.disk_value_bytes()) / 4;
    assert_eq!(capacity(&cache), both);
}

#[test]
fn a_closed_store_gives_its_share_back() {
    let (a, b) = (store(2_000), store(1_000));
    let cache = ValueCache::sized_to_data(MB, 25);
    let ga = open(a.path(), Storage::Disk(cache.clone()));
    let gb = open(b.path(), Storage::Disk(cache.clone()));
    let only_b = gb.disk_value_bytes() / 4;
    // A snapshot (what a reader holds) still reads the values: it keeps
    // the share.
    let reader = ga.snapshot();
    drop(ga);
    assert!(capacity(&cache) > only_b);
    drop(reader);
    assert_eq!(capacity(&cache), only_b);
    drop(gb);
    assert_eq!(capacity(&cache), MB);
}

#[test]
fn a_store_reopened_counts_once() {
    let dir = store(2_000);
    let cache = ValueCache::sized_to_data(MB, 25);
    let first = open(dir.path(), Storage::Disk(cache.clone())).disk_value_bytes();
    let g = open(dir.path(), Storage::Disk(cache.clone()));
    assert_eq!(g.disk_value_bytes(), first);
    assert_eq!(capacity(&cache), first / 4);
}

#[test]
fn rewritten_and_deleted_records_count_as_what_is_left() {
    let whole = {
        let dir = store(1_000);
        open(dir.path(), Storage::Disk(ValueCache::new(MB))).disk_value_bytes()
    };
    assert!(whole > 1_000 * BODY, "{whole} bytes for 1,000 tasks");
    let dir = TmpDir::new();
    {
        let g = open(dir.path(), Storage::Memory);
        let ids = write(&g, 2_000);
        // Every task is rewritten four times, a round per transaction,
        // then half of them are deleted: the log holds ten times what is
        // left.
        for round in 0..4 {
            let mut tx = g.begin();
            for id in &ids {
                tx.update_node(
                    *id,
                    NodePatch {
                        title: Some(format!("Task {id} round {round}")),
                        ..NodePatch::default()
                    },
                )
                .unwrap();
            }
            tx.commit().unwrap();
        }
        let mut tx = g.begin();
        for id in &ids[1_000..] {
            tx.delete_node(*id).unwrap();
        }
        tx.commit().unwrap();
    }
    // Replaying a rewrite reads the record it replaces; a cache that holds
    // a whole commit of the log keeps that quick.
    let g = open(dir.path(), Storage::Disk(ValueCache::new(64 * MB)));
    let left = g.disk_value_bytes();
    assert!(
        left * 10 >= whole * 9 && left * 10 <= whole * 11,
        "{left} bytes left of 1,000 tasks, {whole} for 1,000 written once"
    );
}

#[test]
fn a_fixed_cache_keeps_its_budget() {
    let dir = store(2_000);
    let cache = ValueCache::new(MB);
    let g = open(dir.path(), Storage::Disk(cache.clone()));
    assert!(g.disk_value_bytes() > 4 * MB);
    assert_eq!(capacity(&cache), MB);
}

#[test]
fn reads_through_a_cache_sized_to_data_return_what_was_written() {
    let dir = store(500);
    let cache = ValueCache::sized_to_data(MB, 25);
    let g = open(dir.path(), Storage::Disk(cache.clone()));
    for round in 0..2 {
        let mut tasks = g.all_nodes().unwrap();
        tasks.sort_by_key(|t| t.id);
        assert_eq!(tasks.len(), 500, "round {round}");
        for (i, t) in tasks.iter().enumerate() {
            assert_eq!(t.body, task(i).body, "round {round}");
            assert_eq!(
                t.properties.get_str("key"),
                Some(format!("OPS-{i}").as_str())
            );
        }
    }
    let stats = cache.stats();
    assert!(stats.bytes <= stats.capacity, "{stats:?}");
}
