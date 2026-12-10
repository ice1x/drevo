//! Deleting a node deletes its relationships, and the full-text index on
//! relationships must forget them too. The index follows the change feed,
//! so the feed has to say that those relationships are gone.

use drevo_core::engine::GraphEngine;
use drevo_core::model::{NewEdge, NewNode, Properties};
use drevo_core::native::NativeGraph;
use drevo_core::native_fts::NativeFtsRelIndex;

fn node(g: &NativeGraph, title: &str) -> u64 {
    g.create_node(NewNode {
        kind: "Stop".into(),
        title: title.into(),
        body: String::new(),
        body_html: String::new(),
        properties: Properties::default(),
    })
    .expect("node")
    .id
}

fn hop(g: &NativeGraph, from: u64, to: u64, note: &str) -> u64 {
    let mut props = Properties::default();
    props.insert("note", serde_json::Value::String(note.into()));
    g.create_edge(NewEdge {
        from_id: from,
        to_id: to,
        kind: "HOP".into(),
        weight: 1.0,
        properties: props,
    })
    .expect("edge")
    .id
}

/// A stop with a relationship out and one in, both with text, plus one
/// relationship between two other stops that stays.
fn graph() -> (NativeGraph, u64, u64) {
    let g = NativeGraph::new();
    let a = node(&g, "a");
    let b = node(&g, "b");
    let c = node(&g, "c");
    hop(&g, a, b, "express to the harbour");
    hop(&g, c, a, "night bus from the harbour");
    let kept = hop(&g, b, c, "tram along the harbour");
    (g, a, kept)
}

fn index(g: &NativeGraph) -> NativeFtsRelIndex {
    let mut fts = NativeFtsRelIndex::new();
    fts.sync(g);
    fts
}

fn assert_only(fts: &NativeFtsRelIndex, kept: u64) {
    assert_eq!(
        fts.len(),
        1,
        "the deleted node's relationships are still indexed"
    );
    let hits: Vec<u64> = fts.search("harbour", 10).into_iter().map(|h| h.0).collect();
    assert_eq!(hits, vec![kept]);
}

#[test]
fn deleting_a_node_drops_its_relationships_from_the_index() {
    let (g, a, kept) = graph();
    let mut fts = index(&g);
    g.delete_node(a).expect("delete");
    fts.sync(&g);
    assert_only(&fts, kept);
}

#[test]
fn deleting_nodes_in_a_batch_drops_their_relationships_from_the_index() {
    let (g, a, kept) = graph();
    let mut fts = index(&g);
    g.delete_nodes(&[a]).expect("delete");
    fts.sync(&g);
    assert_only(&fts, kept);
}

#[test]
fn deleting_a_node_in_a_transaction_drops_its_relationships_from_the_index() {
    let (g, a, kept) = graph();
    let mut fts = index(&g);
    let tx = g.tx_begin();
    g.tx_engine(tx)
        .expect("open")
        .delete_node(a)
        .expect("delete");
    g.tx_commit(tx).expect("commit");
    fts.sync(&g);
    assert_only(&fts, kept);
}

#[test]
fn deleting_a_node_in_an_embedded_transaction_drops_its_relationships_from_the_index() {
    let (g, a, kept) = graph();
    let mut fts = index(&g);
    let mut tx = g.begin();
    tx.delete_node(a).expect("delete");
    tx.commit().expect("commit");
    fts.sync(&g);
    assert_only(&fts, kept);
}
