//! A drevo database deletes and writes the same data again without
//! growing: the server merges with no peers, so it keeps no tombstones of
//! deleted records (issue #941).

use std::collections::HashMap;
use std::path::Path;

use drevo::cypher::parser::parse;
use drevo::model::{NewNode, Properties};
use drevo::native_service::NativeService;
use drevo_core::delta::VersionVector;

fn run(db: &NativeService, q: &str) {
    db.execute(&parse(q).unwrap(), HashMap::new()).unwrap();
}

fn tombstones_bytes(dir: &Path) -> u64 {
    std::fs::read_dir(dir)
        .unwrap()
        .filter_map(Result::ok)
        .filter(|e| e.file_name().to_string_lossy().contains("tombstones"))
        .map(|e| e.metadata().unwrap().len())
        .sum()
}

/// One day of a stop list kept up to date over the REST API: every stop
/// written, then each deleted before the next day's (`DELETE /nodes/{id}`).
/// Cypher writes through a transaction and leaves no tombstone; it is
/// checked too.
fn day(db: &NativeService) {
    let ids: Vec<u64> = (0..1_000)
        .map(|i| {
            db.create_node(NewNode {
                kind: "Stop".into(),
                title: format!("Stop {i}"),
                body: String::new(),
                body_html: String::new(),
                properties: Properties::default(),
            })
            .unwrap()
            .id
        })
        .collect();
    for id in ids {
        db.delete_node(id).unwrap();
    }
    run(
        db,
        "UNWIND range(1, 1000) AS i CREATE (:Hop {i: i})-[:NEXT]->(:Hop {i: -i})",
    );
    run(db, "MATCH (h:Hop) DETACH DELETE h");
}

#[test]
fn a_database_that_deletes_and_writes_again_keeps_no_tombstones() {
    let d = tempfile::tempdir().unwrap();
    let wal = d.path().join("native.wal");
    let db = NativeService::open(&wal).unwrap();
    let mut sizes = Vec::new();
    for _ in 0..3 {
        day(&db);
        db.graph().compact_wal().unwrap();
        sizes.push(tombstones_bytes(d.path()));
    }
    eprintln!("tombstones after each day: {sizes:?} bytes");
    assert!(sizes.iter().all(|&b| b < 1_000), "{sizes:?} bytes");
    assert!(db
        .graph()
        .delta_since(&VersionVector::new())
        .changes
        .is_empty());
}
