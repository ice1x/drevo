//! A compaction leaves a checkpoint next to the log. A store opened on disk
//! loads it and reads only the log written after it, instead of reading and
//! decoding the whole log, and ends up with the same graph.
//!
//! The data is an IT task manager: projects, tasks with an estimate history,
//! dependencies between tasks, and embeddings of some tasks.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use drevo_core::engine::GraphEngine;
use drevo_core::model::{Direction, Edge, NewEdge, NewNode, Node, NodePatch, Properties};
use drevo_core::native::{NativeGraph, Storage, ValueCache};
use drevo_core::wal_format::WalFormat;
use serde_json::json;

static NEXT: AtomicU64 = AtomicU64::new(0);

struct TmpDir(PathBuf);

impl TmpDir {
    fn new() -> Self {
        let p = std::env::temp_dir().join(format!(
            "drevo_checkpoint_open_{}_{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&p).unwrap();
        TmpDir(p)
    }

    fn wal(&self) -> PathBuf {
        self.0.join("native.wal")
    }
}

impl Drop for TmpDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

const PROJECTS: u64 = 5;
const TASKS: u64 = 400;

fn disk() -> Storage {
    Storage::Disk(ValueCache::new(1 << 20))
}

fn open(wal: &Path, storage: Storage) -> NativeGraph {
    NativeGraph::open_durable_with_storage(wal, WalFormat::Json, storage).unwrap()
}

fn node(kind: &str, title: String, props: serde_json::Value) -> NewNode {
    let mut p = Properties::new();
    for (k, v) in props.as_object().unwrap() {
        p.insert(k, v.clone());
    }
    NewNode {
        kind: kind.into(),
        title,
        body: String::new(),
        body_html: String::new(),
        properties: p,
    }
}

fn edge(from: u64, to: u64, kind: &str) -> NewEdge {
    NewEdge {
        from_id: from,
        to_id: to,
        kind: kind.into(),
        weight: 1.0,
        properties: Properties::new(),
    }
}

/// Projects, tasks in them, dependencies between tasks, embeddings of every
/// tenth task. Returns the task ids.
fn write(g: &NativeGraph) -> Vec<u64> {
    let projects: Vec<u64> = g
        .create_nodes(
            (0..PROJECTS)
                .map(|p| node("Project", format!("Project {p}"), json!({"code": p})))
                .collect(),
        )
        .unwrap()
        .iter()
        .map(|n| n.id)
        .collect();
    let tasks: Vec<u64> = g
        .create_nodes(
            (0..TASKS)
                .map(|t| {
                    node(
                        "Task",
                        format!("Task {t}"),
                        json!({"status": "open", "estimates": [t, t + 1, t + 2]}),
                    )
                })
                .collect(),
        )
        .unwrap()
        .iter()
        .map(|n| n.id)
        .collect();
    g.create_edges(
        tasks
            .iter()
            .enumerate()
            .map(|(i, t)| edge(*t, projects[i % PROJECTS as usize], "IN"))
            .collect(),
    )
    .unwrap();
    g.create_edges(
        tasks
            .windows(2)
            .filter(|w| w[0] % 3 == 0)
            .map(|w| edge(w[1], w[0], "DEPENDS_ON"))
            .collect(),
    )
    .unwrap();
    for t in tasks.iter().step_by(10) {
        g.set_embedding(*t, vec![*t as f32, 1.0, 0.5]).unwrap();
    }
    tasks
}

/// Edits after the checkpoint: a task done, a dependency dropped, a task
/// deleted, a new task depending on the first.
fn edit(g: &NativeGraph, tasks: &[u64]) {
    let mut p = Properties::new();
    p.insert("status", json!("done"));
    GraphEngine::update_node(
        g,
        tasks[1],
        NodePatch {
            title: Some("Task 1 (done)".into()),
            properties: Some(p),
            ..Default::default()
        },
    )
    .unwrap();
    let dep = GraphEngine::edges_of(g, tasks[4], Direction::Outgoing)
        .unwrap()
        .into_iter()
        .find(|e| e.kind == "DEPENDS_ON")
        .unwrap();
    GraphEngine::delete_edge(g, dep.id).unwrap();
    GraphEngine::delete_node(g, tasks[7]).unwrap();
    let new = g
        .create_nodes(vec![node(
            "Task",
            "Task new".into(),
            json!({"status": "open"}),
        )])
        .unwrap()[0]
        .id;
    g.create_edges(vec![edge(new, tasks[0], "DEPENDS_ON")])
        .unwrap();
}

/// Everything a reader can see of the graph, in a form to compare.
fn state(g: &NativeGraph) -> serde_json::Value {
    let mut nodes: Vec<Node> = GraphEngine::all_nodes(g)
        .unwrap()
        .into_iter()
        .map(|n| (*n).clone())
        .collect();
    nodes.sort_by_key(|n| n.id);
    let mut edges: Vec<Edge> = GraphEngine::all_edges(g).unwrap();
    edges.sort_by_key(|e| e.id);
    let around: Vec<(u64, Vec<u64>, Vec<u64>)> = nodes
        .iter()
        .map(|n| {
            let ids = |d| -> Vec<u64> {
                let mut v = GraphEngine::neighbor_ids(g, n.id, d, None).unwrap();
                v.sort_unstable();
                v
            };
            (n.id, ids(Direction::Outgoing), ids(Direction::Incoming))
        })
        .collect();
    let by_kind = |k: &str| GraphEngine::node_ids_by_kind(g, k).unwrap();
    let titles: Vec<Vec<u64>> = ["Task 1 (done)", "Task 3", "Project 2", "Task new"]
        .iter()
        .map(|t| g.nodes_by_title(t).iter().map(|n| n.id).collect())
        .collect();
    let embeddings: Vec<(u64, Option<Vec<f32>>)> = nodes
        .iter()
        .map(|n| (n.id, g.get_embedding(n.id)))
        .collect();
    json!({
        "nodes": nodes,
        "edges": edges,
        "around": around,
        "projects": by_kind("Project"),
        "tasks": by_kind("Task"),
        "titles": titles,
        "embeddings": embeddings,
    })
}

/// The graph as reading the whole log gives it: opened in memory, which
/// never loads a checkpoint.
fn whole_log_state(wal: &Path) -> serde_json::Value {
    let g = open(wal, Storage::Memory);
    assert!(!g.open_report().from_checkpoint);
    state(&g)
}

#[test]
fn a_compacted_store_opens_on_disk_from_its_checkpoint() {
    let dir = TmpDir::new();
    {
        let g = open(&dir.wal(), disk());
        write(&g);
        g.compact_wal().unwrap();
    }
    let expected = whole_log_state(&dir.wal());
    let g = open(&dir.wal(), disk());
    let report = g.open_report();
    assert!(report.checkpoint, "{report:?}");
    assert!(report.from_checkpoint, "{report:?}");
    assert_eq!(report.ops_since_checkpoint, 0, "{report:?}");
    assert_eq!(state(&g), expected);
}

#[test]
fn writes_after_the_checkpoint_are_read_from_the_log() {
    let dir = TmpDir::new();
    let tasks = {
        let g = open(&dir.wal(), disk());
        let tasks = write(&g);
        g.compact_wal().unwrap();
        tasks
    };
    {
        let g = open(&dir.wal(), disk());
        edit(&g, &tasks);
    }
    let expected = whole_log_state(&dir.wal());
    for round in 0..2 {
        let g = open(&dir.wal(), disk());
        let report = g.open_report();
        assert!(report.from_checkpoint, "round {round}: {report:?}");
        assert!(
            report.ops_since_checkpoint >= 5,
            "round {round}: {report:?}"
        );
        assert_eq!(state(&g), expected, "round {round}");
    }
    // A write after a reopen lands in the log as well.
    let g = open(&dir.wal(), disk());
    let more = g
        .create_nodes(vec![node("Task", "Task later".into(), json!({}))])
        .unwrap()[0]
        .id;
    drop(g);
    let expected = whole_log_state(&dir.wal());
    let g = open(&dir.wal(), disk());
    assert_eq!(
        GraphEngine::get_node(&g, more).unwrap().unwrap().title,
        "Task later"
    );
    assert_eq!(state(&g), expected);
}

#[test]
fn a_store_in_memory_reads_its_whole_log_but_knows_the_checkpoint() {
    let dir = TmpDir::new();
    let tasks = {
        let g = open(&dir.wal(), Storage::Memory);
        let tasks = write(&g);
        g.compact_wal().unwrap();
        tasks
    };
    let g = open(&dir.wal(), Storage::Memory);
    let report = g.open_report();
    assert!(report.checkpoint, "{report:?}");
    assert!(!report.from_checkpoint, "{report:?}");
    assert_eq!(report.ops_since_checkpoint, 0, "{report:?}");
    edit(&g, &tasks);
    drop(g);
    let report = open(&dir.wal(), Storage::Memory).open_report();
    assert!(
        report.checkpoint && report.ops_since_checkpoint >= 5,
        "{report:?}"
    );
}

#[test]
fn a_store_never_compacted_has_no_checkpoint() {
    let dir = TmpDir::new();
    {
        let g = open(&dir.wal(), disk());
        write(&g);
    }
    let expected = whole_log_state(&dir.wal());
    let g = open(&dir.wal(), disk());
    let report = g.open_report();
    assert!(!report.checkpoint && !report.from_checkpoint, "{report:?}");
    assert!(report.ops_since_checkpoint > 0, "{report:?}");
    assert_eq!(state(&g), expected);
}

/// A checkpoint that does not belong to the log: another store's log copied
/// over this one, as a restore by hand would.
#[test]
fn a_checkpoint_of_another_log_is_not_used() {
    let (a, b) = (TmpDir::new(), TmpDir::new());
    for (dir, extra) in [(&a, false), (&b, true)] {
        let g = open(&dir.wal(), disk());
        let tasks = write(&g);
        if extra {
            edit(&g, &tasks);
        }
        g.compact_wal().unwrap();
    }
    std::fs::copy(b.wal(), a.wal()).unwrap();
    let g = open(&a.wal(), disk());
    let report = g.open_report();
    assert!(!report.checkpoint && !report.from_checkpoint, "{report:?}");
    assert_eq!(state(&g), whole_log_state(&b.wal()));
}

#[test]
fn a_damaged_checkpoint_is_not_used() {
    let dir = TmpDir::new();
    {
        let g = open(&dir.wal(), disk());
        write(&g);
        g.compact_wal().unwrap();
    }
    let checkpoint = drevo_core::native::sidecar_path(&dir.wal(), "checkpoint");
    let mut bytes = std::fs::read(&checkpoint).expect("the compaction wrote a checkpoint");
    let at = bytes.len() / 2;
    bytes[at] ^= 0xff;
    bytes.truncate(bytes.len() - 3);
    std::fs::write(&checkpoint, bytes).unwrap();
    let expected = whole_log_state(&dir.wal());
    let g = open(&dir.wal(), disk());
    assert!(!g.open_report().from_checkpoint, "{:?}", g.open_report());
    assert_eq!(state(&g), expected);
}

/// The last task and its link are deleted before the compaction; their ids
/// are never handed out again, also when the store opens from its
/// checkpoint.
#[test]
fn ids_opened_from_a_checkpoint_are_not_handed_out_again() {
    let dir = TmpDir::new();
    let (last_task, last_link) = {
        let g = open(&dir.wal(), disk());
        let tasks = write(&g);
        let last_task = *tasks.last().unwrap();
        let last_link = g
            .create_edges(vec![edge(last_task, tasks[0], "DEPENDS_ON")])
            .unwrap()[0]
            .id;
        GraphEngine::delete_node(&g, last_task).unwrap();
        g.compact_wal().unwrap();
        (last_task, last_link)
    };
    let g = open(&dir.wal(), disk());
    assert!(g.open_report().from_checkpoint);
    let task = g
        .create_nodes(vec![node("Task", "T".into(), json!({}))])
        .unwrap()[0]
        .id;
    let link = g
        .create_edges(vec![edge(task, task, "DEPENDS_ON")])
        .unwrap()[0]
        .id;
    assert!(task > last_task, "task id {task} was handed out again");
    assert!(link > last_link, "link id {link} was handed out again");
}

#[cfg(feature = "encryption")]
#[test]
fn an_encrypted_store_opens_from_a_sealed_checkpoint() {
    let dir = TmpDir::new();
    let key = || drevo_core::encryption::Key::from_bytes([7u8; 32]);
    {
        let g = NativeGraph::open_durable_encrypted_with_storage(
            &dir.wal(),
            WalFormat::Json,
            key(),
            disk(),
        )
        .unwrap();
        write(&g);
        g.compact_wal().unwrap();
    }
    let checkpoint = drevo_core::native::sidecar_path(&dir.wal(), "checkpoint");
    let bytes = std::fs::read(&checkpoint).expect("the compaction wrote a checkpoint");
    assert!(
        !bytes.windows(b"Project 2".len()).any(|w| w == b"Project 2"),
        "the checkpoint keeps titles in the clear"
    );
    let g = NativeGraph::open_durable_encrypted_with_storage(
        &dir.wal(),
        WalFormat::Json,
        key(),
        disk(),
    )
    .unwrap();
    assert!(g.open_report().from_checkpoint, "{:?}", g.open_report());
    assert_eq!(g.nodes_by_title("Project 2").len(), 1);
}

/// A crash in the middle of an append leaves a torn record at the end of
/// the log: it is dropped, and the checkpoint still serves.
#[test]
fn a_torn_tail_after_the_checkpoint_is_dropped() {
    let dir = TmpDir::new();
    let tasks = {
        let g = open(&dir.wal(), disk());
        let tasks = write(&g);
        g.compact_wal().unwrap();
        edit(&g, &tasks);
        tasks
    };
    let expected = whole_log_state(&dir.wal());
    {
        use std::io::Write;
        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .open(dir.wal())
            .unwrap();
        f.write_all(br#"{"UpsertNode":{"id":99999,"ti"#).unwrap();
    }
    let g = open(&dir.wal(), disk());
    assert!(g.open_report().from_checkpoint, "{:?}", g.open_report());
    assert_eq!(state(&g), expected);
    assert_eq!(
        GraphEngine::get_node(&g, tasks[1]).unwrap().unwrap().title,
        "Task 1 (done)"
    );
}

/// The identity of the log file: a compaction writes a new file and renames
/// it over the old one.
#[cfg(unix)]
fn inode(wal: &Path) -> u64 {
    use std::os::unix::fs::MetadataExt;
    std::fs::metadata(wal).unwrap().ino()
}

/// A commit of many records is one record in the log. A few such commits
/// after the checkpoint are read as they are; the log is compacted on open
/// only once they hold many records.
#[cfg(unix)]
#[test]
fn a_short_tail_of_commits_is_not_compacted_on_open() {
    let dir = TmpDir::new();
    {
        let g = open(&dir.wal(), disk());
        write(&g);
        g.compact_wal().unwrap();
    }
    let compacted = inode(&dir.wal());
    {
        let g = open(&dir.wal(), disk());
        g.create_nodes(
            (0..30)
                .map(|t| node("Task", format!("Sprint task {t}"), json!({})))
                .collect(),
        )
        .unwrap();
    }
    let expected = whole_log_state(&dir.wal());
    let g = open(&dir.wal(), disk());
    assert!(g.open_report().from_checkpoint, "{:?}", g.open_report());
    assert_eq!(
        inode(&dir.wal()),
        compacted,
        "the log was rewritten on open"
    );
    assert_eq!(state(&g), expected);
    drop(g);
    // A commit of 5000 records is worth a compaction.
    {
        let g = open(&dir.wal(), disk());
        g.create_nodes(
            (0..5000)
                .map(|t| node("Task", format!("Imported task {t}"), json!({})))
                .collect(),
        )
        .unwrap();
    }
    let g = open(&dir.wal(), disk());
    assert_ne!(
        inode(&dir.wal()),
        compacted,
        "a long tail of commits was not compacted"
    );
    drop(g);
    assert_eq!(
        open(&dir.wal(), disk()).open_report().ops_since_checkpoint,
        0
    );
}

/// A restore into a directory that still holds the checkpoint of a store
/// that was there before removes it: it belongs to another log.
#[test]
fn a_restore_removes_a_checkpoint_left_by_another_store() {
    let (a, b) = (TmpDir::new(), TmpDir::new());
    let backup = a.0.join("backup");
    {
        let g = open(&a.wal(), disk());
        write(&g);
        g.backup_to(&backup, &drevo_core::backup::BackupOptions::default())
            .unwrap();
    }
    {
        let g = open(&b.wal(), disk());
        let tasks = write(&g);
        edit(&g, &tasks);
        g.compact_wal().unwrap();
    }
    let left = drevo_core::native::sidecar_path(&b.wal(), "checkpoint");
    assert!(left.exists());
    // The old store goes, its checkpoint stays behind.
    for entry in std::fs::read_dir(&b.0).unwrap() {
        let path = entry.unwrap().path();
        if path != left {
            std::fs::remove_file(path).unwrap();
        }
    }
    drevo_core::backup::restore(&[backup], &b.wal()).unwrap();
    assert!(
        !left.exists(),
        "the other store's checkpoint is still there"
    );
    let expected = whole_log_state(&a.wal());
    let g = open(&b.wal(), disk());
    assert!(!g.open_report().checkpoint, "{:?}", g.open_report());
    assert_eq!(state(&g), expected);
}
