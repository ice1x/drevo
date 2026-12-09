//! The commit history keeps only what an open transaction can still ask
//! about. A commit is checked against the commits made after its
//! transaction began, so the history keeps the commits after the oldest open
//! transaction began, and none when no transaction is open. Before, it kept
//! the last 10,000 commits whatever their size: an import that deletes and
//! writes a large graph left tens of megabytes of write sets behind.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use drevo_core::engine::GraphEngine;
use drevo_core::model::{NewNode, NodePatch, Properties};
use drevo_core::native::NativeGraph;

fn note(title: &str) -> NewNode {
    NewNode {
        title: title.to_string(),
        kind: "note".to_string(),
        body: String::new(),
        body_html: String::new(),
        properties: Properties::default(),
    }
}

fn touch(body: &str) -> NodePatch {
    NodePatch {
        body_html: Some(body.to_string()),
        ..Default::default()
    }
}

#[test]
fn with_no_transaction_open_the_history_keeps_no_commit() {
    let g = NativeGraph::new();
    for i in 0..50 {
        g.create_node(note(&i.to_string())).unwrap();
    }
    assert_eq!(g.conflict_history_len(), 0);
}

#[test]
fn the_history_keeps_the_commits_after_the_oldest_open_transaction_began() {
    let g = NativeGraph::new();
    for i in 0..10 {
        g.create_node(note(&format!("before {i}"))).unwrap();
    }
    let old = g.tx_begin();
    for i in 0..3 {
        g.create_node(note(&format!("after old {i}"))).unwrap();
    }
    let young = g.begin();
    for i in 0..2 {
        g.create_node(note(&format!("after young {i}"))).unwrap();
    }
    assert_eq!(g.conflict_history_len(), 5, "the commits since `old` began");

    assert!(g.tx_rollback(old));
    assert_eq!(
        g.conflict_history_len(),
        2,
        "the commits since `young` began"
    );

    drop(young);
    assert_eq!(g.conflict_history_len(), 0);
}

#[test]
fn a_finished_transaction_of_any_kind_lets_the_history_go() {
    let g = NativeGraph::new();
    let n = g.create_node(note("n")).unwrap();

    let committed = g.tx_begin();
    g.create_node(note("other")).unwrap();
    g.tx_engine(committed)
        .unwrap()
        .update_node(n.id, touch("committed"))
        .unwrap();
    g.tx_commit(committed).unwrap();
    assert_eq!(g.conflict_history_len(), 0, "after a commit");

    let mut embedded = g.begin();
    g.create_node(note("other 2")).unwrap();
    embedded.update_node(n.id, touch("embedded")).unwrap();
    embedded.commit().unwrap();
    assert_eq!(g.conflict_history_len(), 0, "after an embedded commit");

    let prepared = g.tx_begin();
    g.create_node(note("other 3")).unwrap();
    g.tx_engine(prepared)
        .unwrap()
        .update_node(n.id, touch("prepared"))
        .unwrap();
    g.tx_prepare(prepared, "gid-1").unwrap();
    assert_eq!(g.conflict_history_len(), 0, "after a prepare");
    g.commit_prepared("gid-1").unwrap();
}

#[test]
fn a_transaction_begun_while_others_commit_still_finds_every_commit_it_needs() {
    // A transaction that begins while other writers commit must find every
    // commit made after its start in the history; if one were dropped, its
    // commit would be rejected as older than the history.
    let g = Arc::new(NativeGraph::new());
    let mine: Vec<u64> = (0..64)
        .map(|i| g.create_node(note(&format!("mine {i}"))).unwrap().id)
        .collect();
    let done = Arc::new(AtomicBool::new(false));
    let writer = {
        let g = Arc::clone(&g);
        let done = Arc::clone(&done);
        std::thread::spawn(move || {
            for i in 0..2_000 {
                g.create_node(note(&format!("theirs {i}"))).unwrap();
            }
            done.store(true, Ordering::Relaxed);
        })
    };
    let mut round = 0;
    while round < 200 || !done.load(Ordering::Relaxed) {
        let tx = g.tx_begin();
        let id = mine[round % mine.len()];
        g.tx_engine(tx)
            .unwrap()
            .update_node(id, touch(&round.to_string()))
            .unwrap();
        g.tx_commit(tx).unwrap();
        round += 1;
    }
    writer.join().unwrap();
    assert_eq!(g.conflict_stats().history, 0);
}
