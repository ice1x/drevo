//! An id is never handed out twice: not after the record that had it was
//! deleted, the log compacted and the store reopened. A bug tracker keeps
//! the ids of closed tickets in links elsewhere; a new ticket must never
//! take one of them.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use drevo_core::engine::GraphEngine;
use drevo_core::model::{NewEdge, NewNode, Properties};
use drevo_core::native::{NativeGraph, Storage, ValueCache};
use drevo_core::wal_format::WalFormat;

static NEXT: AtomicU64 = AtomicU64::new(0);

struct TmpDir(PathBuf);

impl TmpDir {
    fn new() -> Self {
        let p = std::env::temp_dir().join(format!(
            "drevo_ids_after_compaction_{}_{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&p).unwrap();
        TmpDir(p)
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

fn ticket(n: u64) -> NewNode {
    NewNode {
        kind: "Ticket".into(),
        title: format!("Ticket {n}"),
        body: String::new(),
        body_html: String::new(),
        properties: Properties::new(),
    }
}

fn link(from: u64, to: u64) -> NewEdge {
    NewEdge {
        from_id: from,
        to_id: to,
        kind: "BLOCKS".into(),
        weight: 1.0,
        properties: Properties::new(),
    }
}

/// Five tickets and a link between each pair in a row; the last ticket and
/// the last link are deleted, the log compacted, the store reopened.
fn closed_and_reopened(storage: Storage) -> (Vec<u64>, u64, u64, u64) {
    let dir = TmpDir::new();
    let (tickets, last_link) = {
        let g = open(&dir.0, storage.clone());
        let tickets: Vec<u64> = g
            .create_nodes((0..5).map(ticket).collect())
            .unwrap()
            .iter()
            .map(|n| n.id)
            .collect();
        let links = g
            .create_edges(tickets.windows(2).map(|w| link(w[0], w[1])).collect())
            .unwrap();
        let last_link = links.last().unwrap().id;
        GraphEngine::delete_node(&g, *tickets.last().unwrap()).unwrap();
        g.compact_wal().unwrap();
        (tickets, last_link)
    };
    let g = open(&dir.0, storage);
    let new_ticket = g.create_nodes(vec![ticket(9)]).unwrap()[0].id;
    let new_link = g.create_edges(vec![link(tickets[0], tickets[2])]).unwrap()[0].id;
    (tickets, last_link, new_ticket, new_link)
}

#[test]
fn a_deleted_id_is_not_handed_out_again_after_compaction_in_memory() {
    let (tickets, last_link, new_ticket, new_link) = closed_and_reopened(Storage::Memory);
    assert!(
        !tickets.contains(&new_ticket),
        "ticket id {new_ticket} was handed out again"
    );
    assert!(
        new_link > last_link,
        "link id {new_link} was handed out again (last was {last_link})"
    );
}

#[test]
fn a_deleted_id_is_not_handed_out_again_after_compaction_on_disk() {
    let (tickets, last_link, new_ticket, new_link) =
        closed_and_reopened(Storage::Disk(ValueCache::new(1 << 20)));
    assert!(
        !tickets.contains(&new_ticket),
        "ticket id {new_ticket} was handed out again"
    );
    assert!(
        new_link > last_link,
        "link id {new_link} was handed out again (last was {last_link})"
    );
}

/// Only the last link is deleted; its tickets stay. The store is compacted
/// and reopened three times.
#[test]
fn a_deleted_link_id_is_not_handed_out_again_and_leaves_nothing_behind() {
    let dir = TmpDir::new();
    let (tickets, last_link) = {
        let g = open(&dir.0, Storage::Memory);
        let tickets: Vec<u64> = g
            .create_nodes((0..3).map(ticket).collect())
            .unwrap()
            .iter()
            .map(|n| n.id)
            .collect();
        let links = g
            .create_edges(tickets.windows(2).map(|w| link(w[0], w[1])).collect())
            .unwrap();
        let last_link = links.last().unwrap().id;
        GraphEngine::delete_edge(&g, last_link).unwrap();
        (tickets, last_link)
    };
    for storage in [
        Storage::Memory,
        Storage::Disk(ValueCache::new(1 << 20)),
        Storage::Memory,
    ] {
        let g = open(&dir.0, storage);
        g.compact_wal().unwrap();
        assert_eq!(GraphEngine::count_nodes(&g).unwrap(), 3);
        assert_eq!(GraphEngine::all_edges(&g).unwrap().len(), 1);
        for id in &tickets {
            let n = GraphEngine::get_node(&g, *id).unwrap().unwrap();
            assert_eq!(n.kind, "Ticket");
            let ends = GraphEngine::edges_of(&g, *id, drevo_core::model::Direction::Both)
                .unwrap()
                .len();
            assert!(ends <= 1, "ticket {id} has {ends} links");
        }
        assert!(GraphEngine::nodes_by_kind(&g, "", 10, 0)
            .unwrap()
            .is_empty());
    }
    let g = open(&dir.0, Storage::Memory);
    let new_link = g.create_edges(vec![link(tickets[0], tickets[2])]).unwrap()[0].id;
    assert!(
        new_link > last_link,
        "link id {new_link} was handed out again"
    );
    let new_ticket = g.create_nodes(vec![ticket(7)]).unwrap()[0].id;
    assert!(
        new_ticket > tickets[2],
        "ticket id {new_ticket} was handed out again"
    );
}
