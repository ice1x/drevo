//! A write made in a transaction reaches sync peers like the same write made
//! on its own (issue #1025): a commit stamps what it wrote and leaves a
//! tombstone for what it deleted; a rolled-back transaction leaves neither.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use drevo_core::delta::{StampedChange, VersionVector};
use drevo_core::engine::GraphEngine;
use drevo_core::model::{NewEdge, NewNode, NodePatch, Properties};
use drevo_core::native::{NativeGraph, StampTarget};

static NEXT: AtomicU64 = AtomicU64::new(0);
struct TmpDir(PathBuf);
impl TmpDir {
    fn new() -> Self {
        let p = std::env::temp_dir().join(format!(
            "drevo_tx_sync_{}_{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&p).unwrap();
        TmpDir(p)
    }
    fn wal(&self) -> PathBuf {
        self.0.join("native.wal")
    }
    fn tombstones(&self) -> String {
        std::fs::read_to_string(self.0.join("native.wal.tombstones.json")).unwrap_or_default()
    }
}
impl Drop for TmpDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn node(title: &str) -> NewNode {
    NewNode {
        kind: "Note".into(),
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

fn title(to: &str) -> NodePatch {
    NodePatch {
        title: Some(to.into()),
        ..Default::default()
    }
}

/// Commit what `f` writes as one transaction.
fn tx<T>(g: &NativeGraph, f: impl FnOnce(&dyn GraphEngine) -> T) -> T {
    let id = g.tx_begin();
    let made = f(&g.tx_engine(id).unwrap());
    g.tx_commit(id).unwrap();
    made
}

/// Send `to` what it misses from `from`; how many changes that was.
fn sync(from: &NativeGraph, to: &NativeGraph) -> usize {
    let delta = from.delta_since(&to.version_vector());
    to.apply_delta(&delta).unwrap();
    delta.changes.len()
}

fn state(g: &NativeGraph) -> (Vec<String>, usize) {
    let nodes = GraphEngine::all_nodes(g).unwrap();
    let mut titles: Vec<String> = nodes.iter().map(|n| n.title.clone()).collect();
    titles.sort();
    (titles, GraphEngine::all_edges(g).unwrap().len())
}

#[test]
fn a_transaction_reaches_the_peer() {
    let (a, b) = (NativeGraph::new(), NativeGraph::new());
    let (one, two, edge) = tx(&a, |t| {
        let one = t.create_node(node("one")).unwrap().id;
        let two = t.create_node(node("two")).unwrap().id;
        (one, two, t.create_edge(link(one, two)).unwrap().id)
    });
    assert_eq!(sync(&a, &b), 3);
    assert_eq!(state(&b), (vec!["one".into(), "two".into()], 1));

    tx(&a, |t| t.update_node(one, title("first")).unwrap());
    assert_eq!(sync(&a, &b), 1);
    assert_eq!(state(&b).0, ["first", "two"]);

    tx(&a, |t| t.delete_edge(edge).unwrap());
    sync(&a, &b);
    assert_eq!(state(&b).1, 0);

    tx(&a, |t| t.delete_node(two).unwrap());
    sync(&a, &b);
    sync(&b, &a);
    assert_eq!(state(&b).0, ["first"]);
    assert_eq!(state(&a).0, ["first"]);
    assert_eq!(sync(&a, &b), 0, "nothing is sent twice");
}

/// Both ways to commit: on the state the transaction began from, and merged
/// over what others committed meanwhile.
#[test]
fn a_transaction_merged_over_another_commit_reaches_the_peer() {
    let (a, b) = (NativeGraph::new(), NativeGraph::new());
    let gone = a.create_node(node("gone")).unwrap().id;
    sync(&a, &b);
    let id = a.tx_begin();
    {
        let t = a.tx_engine(id).unwrap();
        t.create_node(node("mine")).unwrap();
        t.delete_node(gone).unwrap();
    }
    a.create_node(node("theirs")).unwrap();
    a.tx_commit(id).unwrap();
    sync(&a, &b);
    assert_eq!(state(&b).0, ["mine", "theirs"]);
}

#[test]
fn a_rolled_back_transaction_leaves_no_trace() {
    let g = NativeGraph::new();
    let kept = g.create_node(node("kept")).unwrap().id;
    let before = g.stamp_of(StampTarget::Node(kept));
    let id = g.tx_begin();
    {
        let t = g.tx_engine(id).unwrap();
        t.create_node(node("draft")).unwrap();
        t.delete_node(kept).unwrap();
    }
    g.tx_rollback(id);
    assert_eq!(g.stamp_of(StampTarget::Node(kept)), before);
    let peer = NativeGraph::new();
    assert_eq!(sync(&g, &peer), 1);
    assert_eq!(state(&peer).0, ["kept"]);
}

/// A record made and deleted in one transaction was never seen outside it.
#[test]
fn a_record_made_and_deleted_in_one_transaction_is_not_sent() {
    let g = NativeGraph::new();
    let id = tx(&g, |t| {
        let id = t.create_node(node("scratch")).unwrap().id;
        t.delete_node(id).unwrap();
        id
    });
    assert_eq!(g.stamp_of(StampTarget::Node(id)), None);
    assert_eq!(sync(&g, &NativeGraph::new()), 0);
}

#[test]
fn transaction_writes_survive_a_restart() {
    let d = TmpDir::new();
    let peer = NativeGraph::new();
    let (kept, gone) = {
        let g = NativeGraph::open_durable(d.wal()).unwrap();
        let made = tx(&g, |t| {
            (
                t.create_node(node("v1")).unwrap().id,
                t.create_node(node("gone")).unwrap().id,
            )
        });
        assert_eq!(sync(&g, &peer), 2);
        made
    };
    {
        let g = NativeGraph::open_durable(d.wal()).unwrap();
        tx(&g, |t| {
            t.update_node(kept, title("v2")).unwrap();
            t.delete_node(gone).unwrap();
        });
    }
    let g = NativeGraph::open_durable(d.wal()).unwrap();
    sync(&g, &peer);
    assert_eq!(state(&peer).0, ["v2"]);
}

/// Prepared, then committed after a restart: sent on the commit, not before.
#[test]
fn a_prepared_transaction_is_sent_once_it_commits() {
    let d = TmpDir::new();
    let peer = NativeGraph::new();
    {
        let g = NativeGraph::open_durable(d.wal()).unwrap();
        let gone = g.create_node(node("gone")).unwrap().id;
        sync(&g, &peer);
        let id = g.tx_begin();
        {
            let t = g.tx_engine(id).unwrap();
            t.create_node(node("paid")).unwrap();
            t.delete_node(gone).unwrap();
        }
        g.tx_prepare(id, "order-1").unwrap();
        assert_eq!(sync(&g, &peer), 0);
    }
    let g = NativeGraph::open_durable(d.wal()).unwrap();
    g.commit_prepared("order-1").unwrap();
    sync(&g, &peer);
    assert_eq!(state(&peer).0, ["paid"]);
}

/// A store that merges with nobody pays for neither stamps nor tombstones
/// of its transactions.
#[test]
fn a_store_without_peers_keeps_no_versions_of_its_transactions() {
    let d = TmpDir::new();
    let g = NativeGraph::open_durable(d.wal()).unwrap();
    assert_eq!(g.tombstone_retention(), None);
    g.set_tombstone_retention(Some(Duration::ZERO));
    assert_eq!(g.tombstone_retention(), Some(Duration::ZERO));
    for _ in 0..3 {
        let id = tx(&g, |t| t.create_node(node("stop")).unwrap().id);
        assert_eq!(g.stamp_of(StampTarget::Node(id)), None);
        tx(&g, |t| t.delete_node(id).unwrap());
    }
    assert!(d.tombstones().len() <= 2, "{}", d.tombstones());
}

/// An imported dump is a local write too.
#[test]
fn an_imported_dump_reaches_the_peer() {
    let old = NativeGraph::new();
    let one = old.create_node(node("one")).unwrap().id;
    let two = old.create_node(node("two")).unwrap().id;
    old.create_edge(link(one, two)).unwrap();

    let (a, b) = (NativeGraph::new(), NativeGraph::new());
    a.apply_dump(old.export_dump().unwrap()).unwrap();
    assert_eq!(sync(&a, &b), 3);
    assert_eq!(state(&b), state(&old));
}

/// A peer that asks for news without a pause while transactions and direct
/// writes run misses none of them: no stamp comes to light after a later one
/// was sent. Many short rounds: on a small graph the peer asks more often.
#[test]
fn a_peer_syncing_during_the_writes_misses_none() {
    for round in 0..30 {
        assert_eq!(news_during_writes(8, 60), 8 * 60, "round {round}");
    }
}

/// How many of the nodes that `writers` threads create, `each` per thread, a
/// peer asking all the while is sent.
fn news_during_writes(writers: u64, each: usize) -> usize {
    let g = NativeGraph::new();
    let running = AtomicU64::new(writers);
    let (mut seen, mut got) = (VersionVector::new(), 0);
    let mut ask = || {
        for change in g.delta_since(&seen).changes {
            match change {
                StampedChange::Node(_, stamp) => seen.observe(stamp),
                other => panic!("only nodes are written: {other:?}"),
            }
            got += 1;
        }
    };
    std::thread::scope(|scope| {
        for w in 0..writers {
            let (g, running) = (&g, &running);
            scope.spawn(move || {
                for _ in 0..each {
                    if w % 2 == 0 {
                        g.create_node(node("direct")).unwrap();
                    } else {
                        tx(g, |t| t.create_node(node("tx")).unwrap());
                    }
                }
                running.fetch_sub(1, Ordering::SeqCst);
            });
        }
        while running.load(Ordering::SeqCst) > 0 {
            ask();
        }
    });
    ask();
    got
}
