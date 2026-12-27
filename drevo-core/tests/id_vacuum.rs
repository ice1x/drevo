//! Ids are handed out once, unless the graph is told to reuse them
//! (`docs/rfc-page-store.md`, section 4.8, decision D5):
//! [`NativeGraph::vacuum_ids`] makes the ids of deleted records reusable,
//! lowest first, and raises the graph's id epoch. It never renumbers a live
//! record, waits for a moment with no open transaction, leaves alone the ids
//! whose tombstones are still kept for merging, and its free ids survive a
//! restart, a compaction and a backup without one ever naming two records.
//!
//! The data is an IT task manager: tasks, and which task depends on which.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use drevo_core::backup::{restore, BackupOptions};
use drevo_core::engine::GraphEngine;
use drevo_core::model::{NewEdge, NewNode, Properties};
use drevo_core::native::{
    sidecar_path, NativeGraph, ReusableIds, Storage, VacuumError, ValueCache,
};
use drevo_core::wal_format::WalFormat;
use serde_json::json;

fn task(i: u64) -> NewNode {
    let mut p = Properties::new();
    p.insert("estimate", json!(i % 5 + 1));
    NewNode {
        kind: "Task".into(),
        title: format!("Task {i}"),
        body: String::new(),
        body_html: String::new(),
        properties: p,
    }
}

fn depends(from: u64, to: u64) -> NewEdge {
    NewEdge {
        from_id: from,
        to_id: to,
        kind: "DEPENDS_ON".into(),
        weight: 1.0,
        properties: Properties::new(),
    }
}

fn storages() -> Vec<(&'static str, Storage)> {
    vec![
        ("memory", Storage::Memory),
        ("disk", Storage::Disk(ValueCache::new(1 << 20))),
    ]
}

/// A store at `path`, which keeps no tombstones (as the server runs it),
/// so the ids of deleted records can be reused after a vacuum.
fn open(path: &Path, storage: &Storage) -> NativeGraph {
    let g = NativeGraph::open_durable_with_storage(path, WalFormat::default(), storage.clone())
        .unwrap();
    g.set_tombstone_retention(Some(Duration::ZERO));
    g
}

/// A directory of its own under the system's temporary directory, removed
/// when dropped.
struct TmpDir(PathBuf);

impl TmpDir {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let p = std::env::temp_dir().join(format!(
            "drevo_id_vacuum_{}_{}",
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

fn wal(dir: &TmpDir, name: &str) -> PathBuf {
    dir.path().join(format!("{name}.wal"))
}

/// Tasks 1 to 10, each depending on the next (relationships 1 to 9); then
/// tasks 3, 4 and 10 are deleted with their relationships (2, 3, 4 and 9),
/// and relationship 7 alone. Ids 3 and 4 of nodes and 2, 3, 4 and 7 of
/// relationships are left behind; 10 and 9 are the last handed out.
fn board(g: &NativeGraph) {
    for i in 1..=10 {
        assert_eq!(g.create_node(task(i)).unwrap().id, i);
    }
    for i in 1..=9 {
        assert_eq!(g.create_edge(depends(i, i + 1)).unwrap().id, i);
    }
    for id in [3, 4, 10] {
        GraphEngine::delete_node(g, id).unwrap();
    }
    GraphEngine::delete_edge(g, 7).unwrap();
}

fn reusable(nodes: u64, relationships: u64, epoch: u64) -> ReusableIds {
    let mut r = ReusableIds::default();
    r.node_ids = nodes;
    r.relationship_ids = relationships;
    r.epoch = epoch;
    r
}

#[test]
fn ids_are_not_reused_without_a_vacuum() {
    for (name, storage) in storages() {
        let dir = TmpDir::new();
        let path = wal(&dir, name);
        {
            let g = open(&path, &storage);
            board(&g);
            g.compact_wal().unwrap();
            assert_eq!(g.reusable_ids(), reusable(0, 0, 0), "{name}");
        }
        let g = open(&path, &storage);
        assert_eq!(g.id_epoch(), 0, "{name}");
        assert_eq!(g.create_node(task(11)).unwrap().id, 11, "{name}");
        assert_eq!(g.create_edge(depends(1, 2)).unwrap().id, 10, "{name}");
    }
}

#[test]
fn a_vacuum_hands_out_the_ids_of_deleted_records_lowest_first() {
    for (name, storage) in storages() {
        let dir = TmpDir::new();
        let g = open(&wal(&dir, name), &storage);
        board(&g);
        let report = g.vacuum_ids().unwrap();
        assert_eq!(report, reusable(2, 4, 1), "{name}: the last ids stay taken");
        assert_eq!(g.id_epoch(), 1);
        assert_eq!(g.reusable_ids(), report);
        // Live records keep their ids.
        assert_eq!(g.get_node(5).unwrap().unwrap().title, "Task 5", "{name}");
        assert_eq!(g.get_edge(8).unwrap().unwrap().from_id, 8, "{name}");
        let nodes: Vec<u64> = (20..23)
            .map(|i| g.create_node(task(i)).unwrap().id)
            .collect();
        assert_eq!(nodes, [3, 4, 11], "{name}");
        let edges: Vec<u64> = (0..5)
            .map(|_| g.create_edge(depends(1, 2)).unwrap().id)
            .collect();
        assert_eq!(edges, [2, 3, 4, 7, 10], "{name}");
        assert_eq!(g.get_node(3).unwrap().unwrap().title, "Task 20", "{name}");
        assert_eq!(g.reusable_ids(), reusable(0, 0, 1), "{name}");
    }
}

/// A graph with no log vacuums too: its free ids last as long as it does.
#[test]
fn a_graph_in_memory_vacuums_too() {
    let g = NativeGraph::new();
    g.set_tombstone_retention(Some(Duration::ZERO));
    board(&g);
    assert_eq!(g.vacuum_ids().unwrap(), reusable(2, 4, 1));
    assert_eq!(g.create_node(task(30)).unwrap().id, 3);
}

/// A transaction may hold an id it took and has not written yet, or a
/// record about to be deleted: the vacuum waits until none is open.
#[test]
fn a_vacuum_waits_for_open_and_prepared_transactions() {
    let dir = TmpDir::new();
    let g = open(&wal(&dir, "tx"), &Storage::Memory);
    board(&g);
    let tx = g.tx_begin();
    g.tx_engine(tx).unwrap().create_node(task(40)).unwrap();
    match g.vacuum_ids() {
        Err(VacuumError::TransactionsOpen(1)) => {}
        other => panic!("{other:?}"),
    }
    g.tx_prepare(tx, "deploy-42").unwrap();
    match g.vacuum_ids() {
        Err(VacuumError::PreparedTransactionPending(gids)) => assert_eq!(gids, ["deploy-42"]),
        other => panic!("{other:?}"),
    }
    g.rollback_prepared("deploy-42").unwrap();
    assert_eq!(g.vacuum_ids().unwrap().epoch, 1);
    assert_eq!(g.id_epoch(), 1);
    // The rolled-back transaction took id 11, the last one now: 10, deleted
    // with the board, is free with 3 and 4.
    assert_eq!(g.reusable_ids().node_ids, 3);
}

#[test]
fn what_a_vacuum_frees_survives_a_restart_and_a_compaction() {
    for (name, storage) in storages() {
        let dir = TmpDir::new();
        let path = wal(&dir, name);
        {
            let g = open(&path, &storage);
            board(&g);
            g.vacuum_ids().unwrap();
            assert_eq!(g.create_node(task(50)).unwrap().id, 3, "{name}");
        }
        {
            let g = open(&path, &storage);
            assert_eq!(g.id_epoch(), 1, "{name}");
            assert_eq!(g.reusable_ids(), reusable(1, 4, 1), "{name}");
            assert_eq!(g.get_node(3).unwrap().unwrap().title, "Task 50", "{name}");
            assert_eq!(g.create_edge(depends(3, 5)).unwrap().id, 2, "{name}");
            g.compact_wal().unwrap();
        }
        let g = open(&path, &storage);
        assert_eq!(g.reusable_ids(), reusable(1, 3, 1), "{name}");
        assert_eq!(g.create_node(task(51)).unwrap().id, 4, "{name}");
        assert_eq!(g.create_node(task(52)).unwrap().id, 11, "{name}");
        assert_eq!(g.create_edge(depends(1, 2)).unwrap().id, 3, "{name}");
    }
}

/// An id taken from the free ids and freed again before the next vacuum is
/// not handed out again, even when the store stops before it compacts.
#[test]
fn an_id_freed_again_waits_for_the_next_vacuum() {
    for (name, storage) in storages() {
        let dir = TmpDir::new();
        let path = wal(&dir, name);
        {
            let g = open(&path, &storage);
            board(&g);
            g.vacuum_ids().unwrap();
            let id = g.create_node(task(60)).unwrap().id;
            assert_eq!(id, 3);
            GraphEngine::delete_node(&g, id).unwrap();
            assert_eq!(g.create_node(task(61)).unwrap().id, 4, "{name}");
            GraphEngine::delete_node(&g, 4).unwrap();
        }
        let g = open(&path, &storage);
        assert_eq!(g.reusable_ids(), reusable(0, 4, 1), "{name}");
        assert_eq!(g.create_node(task(62)).unwrap().id, 11, "{name}");
        // 11 is the last id now, so 10 is freed with 3 and 4.
        assert_eq!(g.vacuum_ids().unwrap(), reusable(3, 4, 2), "{name}");
        assert_eq!(g.create_node(task(63)).unwrap().id, 3, "{name}");
    }
}

/// Tombstones kept for merging with peers name the ids of deleted records:
/// those ids stay taken until the tombstones are pruned. A relationship
/// deleted with its node leaves no tombstone of its own (the node's covers
/// it), so its id is free at once.
#[test]
fn ids_with_tombstones_stay_taken() {
    let dir = TmpDir::new();
    let g = NativeGraph::open_durable(wal(&dir, "peer")).unwrap();
    board(&g);
    // Nodes 3 and 4 and relationship 7 have tombstones; relationships 2, 3
    // and 4 went with nodes 3 and 4.
    assert_eq!(g.vacuum_ids().unwrap(), reusable(0, 3, 1));
    g.set_tombstone_retention(Some(Duration::ZERO));
    assert_eq!(g.vacuum_ids().unwrap(), reusable(2, 4, 2));
}

#[test]
fn a_store_open_for_reading_does_not_vacuum() {
    let dir = TmpDir::new();
    let path = wal(&dir, "ro");
    {
        let g = open(&path, &Storage::Memory);
        board(&g);
        g.vacuum_ids().unwrap();
    }
    let g = NativeGraph::open_read_only(&path).unwrap();
    assert_eq!(g.id_epoch(), 1);
    match g.vacuum_ids() {
        Err(VacuumError::ReadOnly) => {}
        other => panic!("{other:?}"),
    }
}

#[test]
fn a_backup_carries_the_epoch_and_the_free_ids() {
    let dir = TmpDir::new();
    let path = wal(&dir, "backlog");
    {
        let g = open(&path, &Storage::Memory);
        board(&g);
        g.vacuum_ids().unwrap();
        assert_eq!(g.create_node(task(70)).unwrap().id, 3);
        g.backup_to(&dir.path().join("monday"), &BackupOptions::default())
            .unwrap();
    }
    let restored = dir.path().join("restored").join("native.wal");
    std::fs::create_dir_all(restored.parent().unwrap()).unwrap();
    restore(&[dir.path().join("monday")], &restored).unwrap();
    let g = open(&restored, &Storage::Memory);
    assert_eq!(g.reusable_ids(), reusable(1, 4, 1));
    assert_eq!(g.create_node(task(71)).unwrap().id, 4);
}

/// Without its free ids a store could hand out an id twice or lower its
/// epoch: a damaged file fails the open instead.
#[test]
fn a_damaged_id_file_fails_the_open() {
    let dir = TmpDir::new();
    let path = wal(&dir, "damaged");
    {
        let g = open(&path, &Storage::Memory);
        board(&g);
        g.vacuum_ids().unwrap();
    }
    let ids = sidecar_path(&path, "ids");
    assert!(ids.exists());
    std::fs::write(&ids, b"{not json").unwrap();
    assert!(NativeGraph::open_durable(&path).is_err());
}

/// Random creates, deletes, vacuums, compactions and restarts: an id is
/// handed out either above every id before it, or from the ids the latest
/// vacuum freed and not handed out since; no two live records share one.
#[test]
fn ids_are_handed_out_once_per_epoch_through_restarts() {
    for (name, storage) in storages() {
        let dir = TmpDir::new();
        let path = wal(&dir, name);
        let mut g = open(&path, &storage);
        let mut seed: u64 = 0x05ee_d1d5;
        let mut next = || {
            seed = seed
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            seed >> 33
        };
        let mut live: BTreeSet<u64> = BTreeSet::new();
        let mut highest = 0u64;
        // The ids the latest vacuum freed that are not handed out yet.
        let mut freed: BTreeSet<u64> = BTreeSet::new();
        for step in 0..600u64 {
            match next() % 100 {
                0..=56 => {
                    let id = g.create_node(task(step)).unwrap().id;
                    assert!(live.insert(id), "{name} step {step}: {id} is live");
                    if id > highest {
                        highest = id;
                    } else {
                        assert!(
                            freed.remove(&id),
                            "{name} step {step}: {id} handed out again"
                        );
                    }
                }
                57..=95 if !live.is_empty() => {
                    let pick = next() as usize % live.len();
                    let id = *live.iter().nth(pick).unwrap();
                    GraphEngine::delete_node(&g, id).unwrap();
                    live.remove(&id);
                }
                96..=97 => {
                    let report = g.vacuum_ids().unwrap();
                    freed = (1..highest).filter(|id| !live.contains(id)).collect();
                    assert_eq!(report.node_ids, freed.len() as u64, "{name} step {step}");
                }
                98 => {
                    g.compact_wal().unwrap();
                }
                _ => {
                    drop(g);
                    g = open(&path, &storage);
                    // A restart may only forget free ids, never add any.
                    let left = g.reusable_ids().node_ids;
                    assert!(left <= freed.len() as u64, "{name} step {step}");
                }
            }
        }
        assert_eq!(g.count_nodes().unwrap(), live.len() as u64, "{name}");
    }
}

/// On an encrypted store the free ids are sealed with the store's key:
/// the file reads as random bytes, and the store reopens with its key.
#[cfg(feature = "encryption")]
#[test]
fn an_encrypted_store_seals_its_free_ids() {
    use drevo_core::encryption::Key;
    let key = || Key::from_bytes([0x5a; 32]);
    let dir = TmpDir::new();
    let path = wal(&dir, "sealed");
    {
        let g = NativeGraph::open_durable_encrypted(&path, WalFormat::default(), key()).unwrap();
        g.set_tombstone_retention(Some(Duration::ZERO));
        board(&g);
        assert_eq!(g.vacuum_ids().unwrap(), reusable(2, 4, 1));
    }
    let bytes = std::fs::read(sidecar_path(&path, "ids")).unwrap();
    assert!(!bytes.windows(5).any(|w| w == b"epoch"), "sealed");
    let g = NativeGraph::open_durable_encrypted(&path, WalFormat::default(), key()).unwrap();
    assert_eq!(g.reusable_ids(), reusable(2, 4, 1));
    assert_eq!(g.create_node(task(80)).unwrap().id, 3);
    drop(g);
    assert!(
        NativeGraph::open_durable(&path).is_err(),
        "no key, no store"
    );
}

/// A prepared transaction that took a freed id holds it through a restart:
/// the id is not handed out again before the transaction is resolved.
#[test]
fn a_prepared_transaction_keeps_a_freed_id_through_a_restart() {
    let dir = TmpDir::new();
    let path = wal(&dir, "prepared");
    {
        let g = open(&path, &Storage::Memory);
        board(&g);
        g.vacuum_ids().unwrap();
        let tx = g.tx_begin();
        let held = g.tx_engine(tx).unwrap().create_node(task(90)).unwrap().id;
        assert_eq!(held, 3);
        g.tx_prepare(tx, "release-12").unwrap();
    }
    let g = open(&path, &Storage::Memory);
    assert_eq!(g.reusable_ids(), reusable(1, 4, 1), "3 is held");
    let tx = g.tx_begin();
    let id = g.tx_engine(tx).unwrap().create_node(task(91)).unwrap().id;
    assert_eq!(id, 4);
    g.tx_commit(tx).unwrap();
    g.commit_prepared("release-12").unwrap();
    assert_eq!(g.get_node(3).unwrap().unwrap().title, "Task 90");
}
