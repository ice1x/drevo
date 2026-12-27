//! `CALL drevo.storage.vacuum()` and `CALL drevo.storage.ids()`
//! (`docs/rfc-page-store.md`, section 4.8): a database hands out the ids of
//! deleted records again only after a vacuum, which raises its id epoch;
//! the epoch and the free ids survive a restart. The vacuum waits for open
//! transactions, is refused on a read-only database, and is not a reading
//! procedure. Data from an IT task manager.
#![cfg(all(feature = "http", not(target_arch = "wasm32")))]

use std::collections::HashMap;
use std::path::Path;

use drevo::cypher::executor::{Value, READ_PROCEDURES};
use drevo::cypher::parser::parse;
use drevo::native_service::NativeService;

fn run(db: &NativeService, q: &str) -> Result<(Vec<String>, Vec<Vec<Value>>), String> {
    db.execute(&parse(q).unwrap(), HashMap::new())
        .map(|r| (r.columns, r.rows))
        .map_err(|e| format!("{e:?}"))
}

fn ok(db: &NativeService, q: &str) -> Vec<Vec<Value>> {
    run(db, q).unwrap_or_else(|e| panic!("`{q}`: {e}")).1
}

/// Open the store as the server does: it merges with no peers, so deleted
/// records leave no tombstones, which would keep their ids taken.
fn open(dir: &Path) -> NativeService {
    let db = NativeService::open(dir.join("native.wal")).unwrap();
    db.graph()
        .set_tombstone_retention(Some(std::time::Duration::ZERO));
    db
}

/// Ten tasks, each depending on the next; tasks 3 and 4 are done and
/// deleted with what depends on them.
fn board(db: &NativeService) {
    ok(
        db,
        "UNWIND range(1, 10) AS n CREATE (:Task {n: n, title: 'Task ' + toString(n)})",
    );
    ok(
        db,
        "MATCH (a:Task), (b:Task) WHERE b.n = a.n + 1 CREATE (a)-[:DEPENDS_ON]->(b)",
    );
    ok(db, "MATCH (t:Task) WHERE t.n IN [3, 4] DETACH DELETE t");
}

fn ints(rows: &[Vec<Value>]) -> Vec<i64> {
    rows.iter()
        .flatten()
        .map(|v| match v {
            Value::Integer(i) => *i,
            other => panic!("{other:?}"),
        })
        .collect()
}

#[test]
fn a_vacuum_lets_new_records_take_the_ids_of_deleted_ones() {
    let dir = tempfile::tempdir().unwrap();
    {
        let db = open(dir.path());
        board(&db);
        let before = ok(&db, "MATCH (t:Task {n: 5}) RETURN id(t)");
        let (columns, rows) = run(
            &db,
            "CALL drevo.storage.vacuum() YIELD nodeIds, relationshipIds, epoch \
             RETURN nodeIds, relationshipIds, epoch",
        )
        .unwrap();
        assert_eq!(columns, ["nodeIds", "relationshipIds", "epoch"]);
        // Nodes 3 and 4, and the relationships 2, 3 and 4 that touched them.
        assert_eq!(ints(&rows), [2, 3, 1]);
        assert_eq!(ok(&db, "MATCH (t:Task {n: 5}) RETURN id(t)"), before);
        let new = ok(
            &db,
            "CREATE (t:Task {n: 11, title: 'Task 11'}) RETURN id(t)",
        );
        assert_eq!(ints(&new), [3]);
        let ids = ok(
            &db,
            "CALL drevo.storage.ids() YIELD epoch, nodeIds, relationshipIds \
             RETURN epoch, nodeIds, relationshipIds",
        );
        assert_eq!(ints(&ids), [1, 1, 3]);
    }
    let db = open(dir.path());
    let ids = ok(
        &db,
        "CALL drevo.storage.ids() YIELD epoch, nodeIds, relationshipIds \
         RETURN epoch, nodeIds, relationshipIds",
    );
    assert_eq!(ints(&ids), [1, 1, 3], "after a restart");
    let new = ok(&db, "CREATE (t:Task {n: 12}) RETURN id(t)");
    assert_eq!(ints(&new), [4]);
}

#[test]
fn a_vacuum_waits_for_open_transactions() {
    let dir = tempfile::tempdir().unwrap();
    let db = open(dir.path());
    board(&db);
    let tx = db.graph().tx_begin();
    let err = run(&db, "CALL drevo.storage.vacuum()").expect_err("a transaction is open");
    assert!(err.contains("open"), "{err}");
    db.graph().tx_rollback(tx);
    ok(&db, "CALL drevo.storage.vacuum()");
}

#[test]
fn a_read_only_database_does_not_vacuum() {
    let dir = tempfile::tempdir().unwrap();
    let db = open(dir.path());
    board(&db);
    db.set_read_only(true).unwrap();
    let err = run(&db, "CALL drevo.storage.vacuum()").expect_err("read-only");
    assert!(err.contains("ReadOnly"), "{err}");
    assert_eq!(
        ints(&ok(
            &db,
            "CALL drevo.storage.ids() YIELD epoch RETURN epoch"
        )),
        [0]
    );
}

#[test]
fn reading_the_id_epoch_is_a_reading_procedure_and_vacuuming_is_not() {
    assert!(READ_PROCEDURES.contains(&"drevo.storage.ids"));
    assert!(!READ_PROCEDURES.contains(&"drevo.storage.vacuum"));
    let db = NativeService::in_memory();
    let names = ok(
        &db,
        "SHOW PROCEDURES YIELD name WHERE name STARTS WITH 'drevo.storage' RETURN name",
    );
    let names: Vec<String> = names
        .iter()
        .flatten()
        .map(|v| match v {
            Value::String(s) => s.clone(),
            other => panic!("{other:?}"),
        })
        .collect();
    assert_eq!(names, ["drevo.storage.ids", "drevo.storage.vacuum"]);
}

/// A program that merges its stores with peers keeps the tombstones, and a
/// vacuum leaves the ids they name taken: the deletes are still to be sent.
#[test]
fn a_vacuum_spares_the_ids_a_peer_has_yet_to_hear_of() {
    let dir = tempfile::tempdir().unwrap();
    let db = NativeService::open(dir.path().join("native.wal")).unwrap();
    board(&db);
    let freed = "CALL drevo.storage.vacuum() YIELD nodeIds, relationshipIds \
                 RETURN nodeIds, relationshipIds";
    assert_eq!(ints(&ok(&db, freed)), [0, 0]);
    db.graph()
        .set_tombstone_retention(Some(std::time::Duration::ZERO));
    assert_eq!(ints(&ok(&db, freed)), [2, 3]);
}
