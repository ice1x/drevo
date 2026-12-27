//! A snapshot of the graph is the whole graph or an error, never a part of
//! it that looks whole.
//!
//! A replica that fell behind the source's change feed rebuilds itself from
//! a snapshot of the source. When a record of the source cannot be read back
//! from disk, the rebuild fails instead of leaving a replica without that
//! record (and every one after it) that reports itself in sync.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use drevo_core::model::{NewEdge, NewNode, Properties};
use drevo_core::native::{NativeGraph, Relationships, Storage, ValueCache};
use drevo_core::replica::NativeReplica;
use drevo_core::wal_format::WalFormat;
use serde_json::json;

static NEXT: AtomicU64 = AtomicU64::new(0);

struct TmpDir(PathBuf);

impl TmpDir {
    fn new() -> Self {
        let p = std::env::temp_dir().join(format!(
            "drevo_dump_unreadable_{}_{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&p).unwrap();
        TmpDir(p)
    }

    fn wal(&self) -> PathBuf {
        self.0.join("native.wal")
    }

    fn rels(&self) -> PathBuf {
        drevo_core::native::sidecar_path(&self.wal(), "rels")
    }
}

impl Drop for TmpDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

const ISSUES: u64 = 500;
const LINKS: u64 = 3_000;

fn open(dir: &TmpDir) -> NativeGraph {
    NativeGraph::open_durable_with_layout(
        dir.wal(),
        WalFormat::Json,
        Storage::Disk(ValueCache::new(256 * 1024)),
        Relationships::Disk,
    )
    .unwrap()
}

/// Issues linked to each other, compacted so the links live in the
/// relationship store on disk.
fn tracker(dir: &TmpDir) {
    let g = open(dir);
    let ids: Vec<u64> = g
        .create_nodes(
            (0..ISSUES)
                .map(|i| {
                    let mut p = Properties::new();
                    p.insert("number", json!(i));
                    NewNode {
                        kind: "Issue".into(),
                        title: format!("Issue {i}"),
                        body: String::new(),
                        body_html: String::new(),
                        properties: p,
                    }
                })
                .collect(),
        )
        .unwrap()
        .iter()
        .map(|n| n.id)
        .collect();
    g.create_edges(
        (0..LINKS)
            .map(|l| {
                let mut p = Properties::new();
                p.insert("note", json!(format!("found while triaging {l}")));
                NewEdge {
                    from_id: ids[(l % ISSUES) as usize],
                    to_id: ids[((l * 7 + 1) % ISSUES) as usize],
                    kind: "BLOCKS".into(),
                    weight: 1.0,
                    properties: p,
                }
            })
            .collect(),
    )
    .unwrap();
    g.compact_wal().unwrap();
}

#[test]
fn a_replica_does_not_resync_from_a_source_with_an_unreadable_record() {
    let dir = TmpDir::new();
    tracker(&dir);
    let source = open(&dir);
    // A page of the relationship store changes on disk after the source
    // opened it.
    let mut bytes = std::fs::read(dir.rels()).unwrap();
    bytes[8192 * 2 + 100] ^= 0xff;
    std::fs::write(dir.rels(), &bytes).unwrap();
    // The replica has fallen behind the feed, so it rebuilds from a snapshot.
    source.trim_before(source.change_head());
    let mut replica = NativeReplica::new();
    let synced = replica.sync_from(&source);
    let mirrored = replica.graph().edge_count();
    assert!(
        synced.is_err() || mirrored == LINKS,
        "sync_from returned {synced:?} with {mirrored} of {LINKS} relationships"
    );
}

#[test]
fn try_dump_wal_reports_an_unreadable_record() {
    let dir = TmpDir::new();
    tracker(&dir);
    let source = open(&dir);
    assert_eq!(
        source.try_dump_wal().unwrap().len() as u64,
        ISSUES + LINKS,
        "a readable store dumps every record"
    );
    let mut bytes = std::fs::read(dir.rels()).unwrap();
    bytes[8192 * 2 + 100] ^= 0xff;
    std::fs::write(dir.rels(), &bytes).unwrap();
    assert!(source.try_dump_wal().is_err());
}
