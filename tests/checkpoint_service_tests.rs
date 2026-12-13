//! A server opening a database compacts its log only when that pays: the
//! log has no checkpoint, is in another format, or grew by the compaction
//! threshold since its checkpoint. A CBT journal restarted many times a day
//! is not rewritten on every start, and a database on disk opens from its
//! checkpoint.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use drevo::cypher::executor::{ExecResult, Value};
use drevo::cypher::parser::parse;
use drevo::native_service::NativeService;

fn run(db: &NativeService, q: &str) -> ExecResult {
    db.execute(&parse(q).unwrap(), HashMap::new())
        .unwrap_or_else(|e| panic!("`{q}`: {e}"))
}

fn count(db: &NativeService, q: &str) -> i64 {
    match &run(db, q).rows[0][0] {
        Value::Integer(i) => *i,
        other => panic!("not a count: {other:?}"),
    }
}

fn wal(dir: &Path) -> PathBuf {
    dir.join("journal.wal")
}

fn open(dir: &Path) -> NativeService {
    NativeService::open_with_storage(wal(dir), NativeService::disk_storage()).unwrap()
}

/// The identity of the log file: a compaction writes a new file and renames
/// it over the old one.
#[cfg(unix)]
fn inode(dir: &Path) -> u64 {
    use std::os::unix::fs::MetadataExt;
    std::fs::metadata(wal(dir)).unwrap().ino()
}

fn write_entries(db: &NativeService, day: i64) {
    run(
        db,
        &format!(
            "UNWIND range(1, 20) AS n \
             CREATE (e:Entry {{day: {day}, n: n, thought: 'thought ' + toString(n)}}) \
             MERGE (d:Distortion {{name: CASE n % 3 WHEN 0 THEN 'catastrophizing' \
               WHEN 1 THEN 'mind reading' ELSE 'labeling' END}}) \
             CREATE (e)-[:SHOWS]->(d)"
        ),
    );
}

#[cfg(unix)]
#[test]
fn a_restart_does_not_rewrite_a_log_compacted_on_the_last_start() {
    let d = tempfile::tempdir().unwrap();
    // A new database is compacted on its first start: the log gets its
    // checkpoint.
    let compacted = {
        let db = open(d.path());
        write_entries(&db, 1);
        inode(d.path())
    };
    for day in 2..=4 {
        let db = open(d.path());
        let report = db.graph().open_report();
        assert!(report.from_checkpoint, "day {day}: {report:?}");
        assert_eq!(
            inode(d.path()),
            compacted,
            "day {day}: the log was rewritten on start"
        );
        write_entries(&db, day);
    }
    let db = open(d.path());
    assert_eq!(count(&db, "MATCH (e:Entry) RETURN count(e)"), 80);
    assert_eq!(count(&db, "MATCH (d:Distortion) RETURN count(d)"), 3);
    assert_eq!(
        count(
            &db,
            "MATCH (:Entry {day: 3})-[:SHOWS]->(d:Distortion {name: 'labeling'}) RETURN count(d)"
        ),
        7,
        "n = 2, 5, 8, 11, 14, 17, 20"
    );
}

#[cfg(unix)]
#[test]
fn a_restart_compacts_a_log_grown_past_the_threshold() {
    let d = tempfile::tempdir().unwrap();
    let open_small =
        |dir: &Path| NativeService::open_with_compact_threshold(wal(dir), 1_000_000).unwrap();
    drop(open_small(d.path()));
    let before = inode(d.path());
    {
        let db = open_small(d.path());
        write_entries(&db, 1);
    }
    // 20 entries and their links are far below a threshold of 1 000 000.
    drop(open_small(d.path()));
    assert_eq!(inode(d.path()), before);
    // With a threshold of 10, the same tail is enough to compact.
    let db = NativeService::open_with_compact_threshold(wal(d.path()), 10).unwrap();
    assert_ne!(inode(d.path()), before, "the grown log was not compacted");
    assert_eq!(count(&db, "MATCH (e:Entry) RETURN count(e)"), 20);
    drop(db);
    let db = open(d.path());
    assert_eq!(db.graph().open_report().ops_since_checkpoint, 0);
}
