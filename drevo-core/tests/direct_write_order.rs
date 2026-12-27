//! Writes made directly on the engine from several threads at once: the log,
//! the change feed and the sync stamps must follow the order in which the
//! writes reached the graph. Otherwise a reopened store, an index or a peer
//! ends up with a value another write had already replaced.
#![cfg(not(target_arch = "wasm32"))]

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Barrier;

use drevo_core::backup::{restore, BackupOptions};
use drevo_core::engine::GraphEngine;
use drevo_core::model::{NewEdge, NewNode, NodePatch, Properties};
use drevo_core::native::{NativeGraph, StampTarget, WalOp};

static NEXT: AtomicU64 = AtomicU64::new(0);
struct TmpDir(PathBuf);
impl TmpDir {
    fn new() -> Self {
        let p = std::env::temp_dir().join(format!(
            "drevo_direct_order_{}_{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&p).unwrap();
        TmpDir(p)
    }
    fn wal(&self) -> PathBuf {
        self.0.join("graph.wal")
    }
}
impl Drop for TmpDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

const WRITERS: usize = 8;

fn node(title: &str) -> NewNode {
    NewNode {
        kind: "note".into(),
        title: title.into(),
        body: String::new(),
        body_html: String::new(),
        properties: Properties::default(),
    }
}

fn link(from_id: u64, to_id: u64) -> NewEdge {
    NewEdge {
        from_id,
        to_id,
        kind: "LINKS".into(),
        weight: 1.0,
        properties: Properties::default(),
    }
}

fn titled(title: String) -> NodePatch {
    NodePatch {
        title: Some(title),
        ..Default::default()
    }
}

/// Run `write(round, writer)` on [`WRITERS`] threads, all of them released
/// together at the start of every round.
fn race(rounds: usize, write: impl Fn(usize, usize) + Sync) {
    let start = Barrier::new(WRITERS);
    std::thread::scope(|s| {
        for w in 0..WRITERS {
            let (start, write) = (&start, &write);
            s.spawn(move || {
                for r in 0..rounds {
                    start.wait();
                    write(r, w);
                }
            });
        }
    });
}

fn titles(g: &NativeGraph, ids: &[u64]) -> Vec<Option<String>> {
    ids.iter()
        .map(|id| g.get_node(*id).unwrap().map(|n| n.title.clone()))
        .collect()
}

fn differing<T: PartialEq>(a: &[T], b: &[T]) -> usize {
    a.iter().zip(b).filter(|(x, y)| x != y).count()
}

#[test]
fn a_reopened_store_has_the_value_the_running_one_had() {
    let dir = TmpDir::new();
    let path = dir.wal();
    let g = NativeGraph::open_durable(&path).unwrap();
    let ids: Vec<u64> = g
        .create_nodes((0..100).map(|_| node("start")).collect())
        .unwrap()
        .iter()
        .map(|n| n.id)
        .collect();
    race(ids.len(), |r, w| {
        g.update_node(ids[r], titled(format!("{r}-{w}"))).unwrap();
    });
    let running = titles(&g, &ids);
    drop(g);
    let reopened = titles(&NativeGraph::open_durable(&path).unwrap(), &ids);
    assert_eq!(differing(&running, &reopened), 0, "of {} nodes", ids.len());
}

#[test]
fn a_reopened_store_has_the_embedding_the_running_one_had() {
    let dir = TmpDir::new();
    let path = dir.wal();
    let g = NativeGraph::open_durable(&path).unwrap();
    let ids: Vec<u64> = g
        .create_nodes((0..100).map(|_| node("start")).collect())
        .unwrap()
        .iter()
        .map(|n| n.id)
        .collect();
    race(ids.len(), |r, w| {
        if w % 4 == 3 {
            g.delete_embedding(ids[r]).unwrap();
        } else {
            g.set_embedding(ids[r], vec![r as f32, w as f32]).unwrap();
        }
    });
    let all = |g: &NativeGraph| -> Vec<_> { ids.iter().map(|id| g.get_embedding(*id)).collect() };
    let running = all(&g);
    drop(g);
    let reopened = all(&NativeGraph::open_durable(&path).unwrap());
    assert_eq!(differing(&running, &reopened), 0, "of {} nodes", ids.len());
}

#[test]
fn the_change_feed_ends_with_the_value_in_the_graph() {
    let g = NativeGraph::new();
    let ids: Vec<u64> = (0..3000)
        .map(|_| g.create_node(node("start")).unwrap().id)
        .collect();
    let seen = g.change_head();
    race(ids.len(), |r, w| {
        g.update_node(ids[r], titled(format!("{r}-{w}"))).unwrap();
    });
    let mut last = std::collections::HashMap::new();
    for op in g.changes_since(seen).ops {
        if let WalOp::UpsertNode(n) = op {
            last.insert(n.id, n.title);
        }
    }
    let fed: Vec<Option<String>> = ids.iter().map(|id| last.remove(id)).collect();
    assert_eq!(differing(&titles(&g, &ids), &fed), 0, "of {}", ids.len());
}

#[test]
fn a_delete_racing_with_updates_reaches_the_peer() {
    let g = NativeGraph::new();
    let peer = NativeGraph::new();
    let ids: Vec<u64> = (0..3000)
        .map(|_| g.create_node(node("start")).unwrap().id)
        .collect();
    peer.apply_delta(&g.delta_since(&peer.version_vector()))
        .unwrap();
    assert_eq!(peer.node_count(), ids.len() as u64);
    race(ids.len(), |r, w| {
        if w == 0 {
            g.delete_node(ids[r]).unwrap();
        } else {
            // Fails when the delete came first.
            let _ = g.update_node(ids[r], titled(format!("{r}-{w}")));
        }
    });
    assert_eq!(g.node_count(), 0);
    let stamped = ids
        .iter()
        .filter(|id| g.stamp_of(StampTarget::Node(**id)).is_some())
        .count();
    peer.apply_delta(&g.delta_since(&peer.version_vector()))
        .unwrap();
    assert_eq!((stamped, peer.node_count()), (0, 0), "of {}", ids.len());
}

#[test]
fn a_delete_racing_with_relationship_updates_reaches_the_peer() {
    let g = NativeGraph::new();
    let peer = NativeGraph::new();
    let a = g.create_node(node("a")).unwrap().id;
    let b = g.create_node(node("b")).unwrap().id;
    let ids: Vec<u64> = (0..3000)
        .map(|_| g.create_edge(link(a, b)).unwrap().id)
        .collect();
    peer.apply_delta(&g.delta_since(&peer.version_vector()))
        .unwrap();
    race(ids.len(), |r, w| {
        if w == 0 {
            g.delete_edge(ids[r]).unwrap();
        } else {
            let _ = g.update_edge(
                ids[r],
                drevo_core::model::EdgePatch {
                    weight: Some(w as f32),
                    ..Default::default()
                },
            );
        }
    });
    assert_eq!(g.edge_count(), 0);
    peer.apply_delta(&g.delta_since(&peer.version_vector()))
        .unwrap();
    assert_eq!(peer.edge_count(), 0, "of {}", ids.len());
}

#[test]
fn an_older_change_from_a_peer_does_not_replace_a_newer_local_one() {
    let mut replaced = 0;
    for _ in 0..20 {
        let peer = NativeGraph::new();
        let g = NativeGraph::new();
        let made: Vec<u64> = (0..300)
            .map(|_| peer.create_node(node("start")).unwrap().id)
            .collect();
        g.apply_delta(&peer.delta_since(&g.version_vector()))
            .unwrap();
        for id in &made {
            peer.update_node(*id, titled("peer".into())).unwrap();
        }
        let older = peer.delta_since(&g.version_vector());
        // Later than every stamp in `older`.
        std::thread::sleep(std::time::Duration::from_millis(2));
        let ids: Vec<u64> = g.all_nodes().unwrap().iter().map(|n| n.id).collect();
        let start = Barrier::new(2);
        std::thread::scope(|s| {
            s.spawn(|| {
                start.wait();
                g.apply_delta(&older).unwrap();
            });
            s.spawn(|| {
                start.wait();
                for id in &ids {
                    g.update_node(*id, titled("local".into())).unwrap();
                }
            });
        });
        replaced += titles(&g, &ids)
            .iter()
            .filter(|t| t.as_deref() != Some("local"))
            .count();
    }
    assert_eq!(replaced, 0, "of 6000 nodes");
}

#[test]
fn a_reopened_store_remembers_every_racing_delete() {
    let dir = TmpDir::new();
    let path = dir.wal();
    let g = NativeGraph::open_durable(&path).unwrap();
    let peer = NativeGraph::new();
    let mut g = Some(g);
    for _ in 0..10 {
        let live = g.take().unwrap();
        let ids: Vec<u64> = live
            .create_nodes((0..WRITERS).map(|_| node("start")).collect())
            .unwrap()
            .iter()
            .map(|n| n.id)
            .collect();
        peer.apply_delta(&live.delta_since(&peer.version_vector()))
            .unwrap();
        race(1, |_, w| live.delete_node(ids[w]).unwrap());
        drop(live);
        let back = NativeGraph::open_durable(&path).unwrap();
        peer.apply_delta(&back.delta_since(&peer.version_vector()))
            .unwrap();
        g = Some(back);
    }
    assert_eq!(peer.node_count(), 0, "deletes the peer never heard of");
}

#[test]
fn a_merged_relationship_never_points_to_a_node_deleted_meanwhile() {
    let mut dangling = 0;
    for _ in 0..20 {
        let peer = NativeGraph::new();
        let g = NativeGraph::new();
        let made: Vec<u64> = (0..300)
            .map(|_| peer.create_node(node("start")).unwrap().id)
            .collect();
        g.apply_delta(&peer.delta_since(&g.version_vector()))
            .unwrap();
        for id in &made {
            peer.create_edge(link(*id, *id)).unwrap();
        }
        let links = peer.delta_since(&g.version_vector());
        let ids: Vec<u64> = g.all_nodes().unwrap().iter().map(|n| n.id).collect();
        let start = Barrier::new(2);
        std::thread::scope(|s| {
            s.spawn(|| {
                start.wait();
                g.apply_delta(&links).unwrap();
            });
            s.spawn(|| {
                start.wait();
                for id in &ids {
                    g.delete_node(*id).unwrap();
                }
            });
        });
        dangling += g.edge_count();
    }
    assert_eq!(dangling, 0, "of 6000 relationships");
}

#[test]
fn one_change_merged_by_two_threads_makes_one_record() {
    let mut extra = 0;
    for _ in 0..20 {
        let peer = NativeGraph::new();
        let g = NativeGraph::new();
        for _ in 0..300 {
            peer.create_node(node("start")).unwrap();
        }
        let delta = peer.delta_since(&g.version_vector());
        race(1, |_, _| {
            g.apply_delta(&delta).unwrap();
        });
        extra += g.node_count() - 300;
    }
    assert_eq!(extra, 0, "copies of 6000 nodes");
}

#[test]
fn a_backup_taken_during_writes_has_no_stamp_without_its_value() {
    let dir = TmpDir::new();
    let g = NativeGraph::open_durable(dir.wal()).unwrap();
    let id = g.create_node(node("start")).unwrap().id;
    let mut torn = 0;
    for b in 0..25 {
        let to = dir.0.join(format!("backup{b}"));
        let start = Barrier::new(WRITERS + 1);
        std::thread::scope(|s| {
            for w in 0..WRITERS {
                let (start, g) = (&start, &g);
                s.spawn(move || {
                    start.wait();
                    g.update_node(id, titled(format!("{b}-{w}"))).unwrap();
                });
            }
            start.wait();
            g.backup_to(&to, &BackupOptions::default()).unwrap();
        });
        // The writers are done: the store has the last value and its stamp.
        let (value, stamp) = (titles(&g, &[id]), g.stamp_of(StampTarget::Node(id)));
        let copy = dir.0.join(format!("restored{b}")).join("graph.wal");
        std::fs::create_dir_all(copy.parent().unwrap()).unwrap();
        restore(&[&to], &copy).unwrap();
        let copy = NativeGraph::open_durable(&copy).unwrap();
        if copy.stamp_of(StampTarget::Node(id)) == stamp && titles(&copy, &[id]) != value {
            torn += 1;
        }
    }
    assert_eq!(torn, 0, "of 25 backups");
}

#[test]
fn a_tombstone_of_a_delete_the_log_lost_is_dropped() {
    // The machine stopped after the tombstone file was written and before
    // the log had the delete: the record is back, so it is not deleted.
    let (dir, crashed) = (TmpDir::new(), TmpDir::new());
    let g = NativeGraph::open_durable(dir.wal()).unwrap();
    let id = g.create_node(node("kept")).unwrap().id;
    for file in std::fs::read_dir(&dir.0).unwrap() {
        let file = file.unwrap();
        std::fs::copy(file.path(), crashed.0.join(file.file_name())).unwrap();
    }
    g.delete_node(id).unwrap();
    let name = "graph.wal.tombstones.json";
    std::fs::copy(dir.0.join(name), crashed.0.join(name)).unwrap();

    let back = NativeGraph::open_durable(crashed.wal()).unwrap();
    assert_eq!(back.node_count(), 1);
    let peer = NativeGraph::new();
    peer.apply_delta(&back.delta_since(&peer.version_vector()))
        .unwrap();
    assert_eq!(peer.node_count(), 1, "the peer was told it is deleted");
}
