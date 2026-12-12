//! A deleted node or relationship leaves a tombstone so that a peer merging
//! with [`NativeGraph::delta_since`] / [`NativeGraph::apply_delta`] learns of
//! the delete. A store with a tombstone retention forgets tombstones older
//! than it, so deleting and writing the same data again does not grow the
//! store without bound (issue #941).

use std::path::{Path, PathBuf};
use std::time::Duration;

use drevo_core::delta::{StampedChange, VersionVector};
use drevo_core::engine::GraphEngine;
use drevo_core::model::{NewNode, Properties};
use drevo_core::native::NativeGraph;

fn stop(i: u64) -> NewNode {
    let mut p = Properties::new();
    p.insert("stop", serde_json::json!(i));
    NewNode {
        kind: "Stop".into(),
        title: format!("Stop {i}"),
        body: String::new(),
        body_html: String::new(),
        properties: p,
    }
}

fn tombstones_bytes(wal: &Path) -> u64 {
    std::fs::read_dir(wal.parent().unwrap())
        .unwrap()
        .filter_map(Result::ok)
        .filter(|e| e.file_name().to_string_lossy().contains("tombstones"))
        .map(|e| e.metadata().unwrap().len())
        .sum()
}

/// The deletes a peer that has seen nothing would be sent.
fn deletes_for_a_new_peer(g: &NativeGraph) -> usize {
    g.delta_since(&VersionVector::new())
        .changes
        .iter()
        .filter(|c| {
            matches!(
                c,
                StampedChange::DeleteNode(..) | StampedChange::DeleteEdge(..)
            )
        })
        .count()
}

/// Create 2,000 stops and delete them all.
fn round(g: &NativeGraph) {
    let ids: Vec<u64> = g
        .create_nodes((0..2_000).map(stop).collect())
        .unwrap()
        .iter()
        .map(|n| n.id)
        .collect();
    g.delete_nodes(&ids).unwrap();
}

struct TmpDir(PathBuf);

impl TmpDir {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("drevo_tomb_{name}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        TmpDir(dir)
    }
}

impl Drop for TmpDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn with_no_retention_deleting_and_writing_again_does_not_pile_up_tombstones() {
    let dir = TmpDir::new("zero");
    let wal = dir.0.join("native.wal");
    let g = NativeGraph::open_durable(&wal).unwrap();
    g.set_tombstone_retention(Some(Duration::ZERO));
    let mut sizes = Vec::new();
    for _ in 0..4 {
        round(&g);
        g.compact_wal().unwrap();
        sizes.push(tombstones_bytes(&wal));
    }
    eprintln!("tombstones after each round: {sizes:?} bytes");
    assert!(
        sizes[3] <= sizes[0] + sizes[0] / 10 && sizes[3] < 1_000,
        "the tombstones grow with every round: {sizes:?} bytes"
    );
    assert_eq!(deletes_for_a_new_peer(&g), 0);
    // And after a reopen.
    drop(g);
    let g = NativeGraph::open_durable(&wal).unwrap();
    assert_eq!(deletes_for_a_new_peer(&g), 0);
}

#[test]
fn an_in_memory_graph_with_no_retention_keeps_no_tombstones() {
    let g = NativeGraph::new();
    g.set_tombstone_retention(Some(Duration::ZERO));
    round(&g);
    round(&g);
    assert_eq!(deletes_for_a_new_peer(&g), 0);
}

#[test]
fn by_default_a_store_keeps_its_tombstones_for_peers() {
    let dir = TmpDir::new("default");
    let wal = dir.0.join("native.wal");
    let g = NativeGraph::open_durable(&wal).unwrap();
    round(&g);
    g.compact_wal().unwrap();
    assert_eq!(deletes_for_a_new_peer(&g), 2_000);
}

#[test]
fn a_tombstone_younger_than_the_retention_stays() {
    let dir = TmpDir::new("hour");
    let wal = dir.0.join("native.wal");
    let g = NativeGraph::open_durable(&wal).unwrap();
    g.set_tombstone_retention(Some(Duration::from_secs(3_600)));
    round(&g);
    g.compact_wal().unwrap();
    assert_eq!(deletes_for_a_new_peer(&g), 2_000);
    // Shortening the retention forgets them at once.
    g.set_tombstone_retention(Some(Duration::ZERO));
    assert_eq!(deletes_for_a_new_peer(&g), 0);
    drop(g);
    let g = NativeGraph::open_durable(&wal).unwrap();
    assert_eq!(deletes_for_a_new_peer(&g), 0);
}
