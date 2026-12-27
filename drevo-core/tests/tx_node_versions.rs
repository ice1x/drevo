//! A transaction that writes one node several times in a row (the items of
//! one `SET n.a = .., n.b = ..`) keeps only the node's latest version for
//! its commit: every version is the whole record, so the latest alone gives
//! the same graph. Writes are still counted one by one, and the committed
//! graph, reopened from its log, is the one the writes made.

use std::collections::HashSet;
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use drevo_core::engine::GraphEngine;
use drevo_core::model::{NewNode, NodePatch, Properties};
use drevo_core::native::NativeGraph;
use serde_json::json;

// std-only temp dir (drevo-core is dependency-light; no `tempfile` dev-dep).
static NEXT: AtomicU64 = AtomicU64::new(0);
struct TmpDir(PathBuf);
impl TmpDir {
    fn new() -> Self {
        let p = std::env::temp_dir().join(format!(
            "drevo_tx_versions_{}_{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&p).unwrap();
        TmpDir(p)
    }
    fn wal(&self) -> PathBuf {
        self.0.join("native.wal")
    }
}
impl Drop for TmpDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn place(title: &str) -> NewNode {
    NewNode {
        kind: "Place".to_string(),
        title: title.to_string(),
        body: String::new(),
        body_html: String::new(),
        properties: Properties::default(),
    }
}

/// `node`'s properties with `key` set to `value`.
fn with(g: &dyn GraphEngine, id: u64, key: &str, value: serde_json::Value) -> NodePatch {
    let mut props = g.get_node(id).unwrap().unwrap().properties.clone();
    props.insert(key, value);
    NodePatch {
        properties: Some(props),
        ..NodePatch::default()
    }
}

/// How many writes the transaction keeps for its commit: the cursor
/// `tx_index_overlay_since` returns counts them.
fn kept(g: &NativeGraph, tx: drevo_core::native::NativeTxId) -> usize {
    g.tx_index_overlay_since(tx, 0, &mut HashSet::new())
        .unwrap()
}

#[test]
fn writes_of_one_node_in_a_row_keep_its_latest_version() {
    let g = NativeGraph::new();
    let tx = g.tx_begin();
    let engine = g.tx_engine(tx).unwrap();
    let a = engine.create_node(place("a")).unwrap();
    for j in 0..40 {
        let patch = with(&engine, a.id, &format!("p{j}"), json!(format!("v{j}")));
        engine.update_node(a.id, patch).unwrap();
    }
    assert_eq!(g.tx_write_count(tx), Some(41), "every write is counted");
    assert_eq!(kept(&g, tx), 1, "one version of the node is kept");
    g.tx_commit(tx).unwrap();
    let node = g.get_node(a.id).unwrap().unwrap();
    assert_eq!(node.properties.len(), 40);
    assert_eq!(
        node.properties.get("p39").map(|v| v.into_owned()),
        Some(json!("v39"))
    );
}

#[test]
fn writes_of_different_nodes_keep_each_in_order() {
    let g = NativeGraph::new();
    let tx = g.tx_begin();
    let engine = g.tx_engine(tx).unwrap();
    let a = engine.create_node(place("a")).unwrap();
    let b = engine.create_node(place("b")).unwrap();
    engine
        .update_node(a.id, with(&engine, a.id, "x", json!(1)))
        .unwrap();
    engine
        .update_node(b.id, with(&engine, b.id, "x", json!(2)))
        .unwrap();
    engine
        .update_node(a.id, with(&engine, a.id, "y", json!(3)))
        .unwrap();
    assert_eq!(g.tx_write_count(tx), Some(5));
    // a, b, a, b, a: no two writes of one node in a row, so all are kept.
    assert_eq!(kept(&g, tx), 5);
    g.tx_commit(tx).unwrap();
    let a = g.get_node(a.id).unwrap().unwrap();
    assert_eq!(
        (
            a.properties.get("x").map(|v| v.into_owned()),
            a.properties.get("y").map(|v| v.into_owned())
        ),
        (Some(json!(1)), Some(json!(3)))
    );
    assert_eq!(
        g.get_node(b.id)
            .unwrap()
            .unwrap()
            .properties
            .get("x")
            .map(|v| v.into_owned()),
        Some(json!(2))
    );
}

#[test]
fn the_committed_versions_survive_a_reopen() {
    let tmp = TmpDir::new();
    let (a_id, b_id) = {
        let g = NativeGraph::open_durable(tmp.wal()).unwrap();
        let tx = g.tx_begin();
        let engine = g.tx_engine(tx).unwrap();
        let a = engine.create_node(place("a")).unwrap();
        for j in 0..10 {
            engine
                .update_node(a.id, with(&engine, a.id, &format!("p{j}"), json!(j)))
                .unwrap();
        }
        let b = engine.create_node(place("b")).unwrap();
        engine
            .update_node(b.id, with(&engine, b.id, "q", json!("b")))
            .unwrap();
        engine
            .update_node(
                a.id,
                NodePatch {
                    title: Some("a2".to_string()),
                    ..NodePatch::default()
                },
            )
            .unwrap();
        assert_eq!(kept(&g, tx), 3);
        g.tx_commit(tx).unwrap();
        (a.id, b.id)
    };
    let g = NativeGraph::open_durable(tmp.wal()).unwrap();
    let a = g.get_node(a_id).unwrap().unwrap();
    assert_eq!(a.title, "a2");
    assert_eq!(a.properties.len(), 10);
    assert_eq!(
        a.properties.get("p9").map(|v| v.into_owned()),
        Some(json!(9))
    );
    let b = g.get_node(b_id).unwrap().unwrap();
    assert_eq!(
        b.properties.get("q").map(|v| v.into_owned()),
        Some(json!("b"))
    );
}

#[test]
fn a_rolled_back_transaction_leaves_nothing() {
    let g = NativeGraph::new();
    let before = g.create_node(place("kept")).unwrap();
    let tx = g.tx_begin();
    let engine = g.tx_engine(tx).unwrap();
    for j in 0..5 {
        engine
            .update_node(before.id, with(&engine, before.id, "p", json!(j)))
            .unwrap();
    }
    g.tx_rollback(tx);
    let node = g.get_node(before.id).unwrap().unwrap();
    assert!(node.properties.is_empty());
}
