//! Opening a store on disk whose log holds a large commit and later
//! rewrites of its records: replaying a rewrite reads the record it
//! replaces through the value cache, and a miss decodes the whole log
//! record that holds it. With a log record larger than the cache, every
//! rewrite decodes it again.
//!
//! The data is an IT task tracker: 2,000 tasks of a few kilobytes created
//! in one import, then a sprint close that sets the status of every task,
//! four times.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use drevo_core::model::{NewNode, NodePatch, Properties};
use drevo_core::native::{NativeGraph, Storage, ValueCache};
use drevo_core::wal_format::WalFormat;
use serde_json::json;

const TASKS: usize = 2_000;

fn task(i: usize) -> NewNode {
    let mut p = Properties::new();
    p.insert("key", json!(format!("OPS-{i}")));
    NewNode {
        kind: "Task".into(),
        title: format!("Task {i}"),
        body: format!("{i:>6} ").repeat(4_000 / 7),
        body_html: String::new(),
        properties: p,
    }
}

static NEXT: AtomicU64 = AtomicU64::new(0);

struct TmpDir(PathBuf);

impl TmpDir {
    fn new() -> Self {
        let p = std::env::temp_dir().join(format!(
            "drevo_replay_rewrites_{}_{}",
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

#[test]
fn reopening_on_disk_reads_each_replaced_record_without_decoding_the_log_again() {
    let dir = TmpDir::new();
    {
        let g = open(dir.path(), Storage::Memory);
        let ids: Vec<u64> = g
            .create_nodes((0..TASKS).map(task).collect())
            .unwrap()
            .iter()
            .map(|t| t.id)
            .collect();
        for status in ["todo", "doing", "review", "done"] {
            let mut tx = g.begin();
            for id in &ids {
                tx.update_node(
                    *id,
                    NodePatch {
                        title: Some(format!("Task {id} ({status})")),
                        ..NodePatch::default()
                    },
                )
                .unwrap();
            }
            tx.commit().unwrap();
        }
    }
    let cache = ValueCache::new(1 << 20);
    let started = Instant::now();
    let g = open(dir.path(), Storage::Disk(cache.clone()));
    let took = started.elapsed();
    let stats = cache.stats();
    let last = g.get_node_arc(1).expect("task 1");
    assert!(last.title.ends_with("(done)"), "{}", last.title);
    assert_eq!(
        stats.misses, 0,
        "opening went to the log {} times through the cache and took {took:?}",
        stats.misses
    );
}
