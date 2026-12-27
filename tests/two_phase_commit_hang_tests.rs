//! Resolving a prepared transaction with `CALL drevo.tx.commitPrepared` must
//! never leave the database waiting on itself (issue #1026).

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::time::Duration;

use drevo::cypher::parser::parse;
use drevo::native_service::NativeService;

fn run(db: &NativeService, q: &str) {
    db.execute(&parse(q).unwrap(), HashMap::new()).unwrap();
}

/// Prepare a transaction that creates one `:Payment`, under `gid`.
fn prepare(db: &NativeService, gid: &str) {
    let tx = db.begin_tx();
    let q = parse("CREATE (:Payment {state: 'paid'})").unwrap();
    db.execute_in_tx(tx, &q, HashMap::new()).unwrap();
    db.prepare_tx(tx, gid).unwrap();
}

/// Run `work` on a thread of its own and fail if it hangs: a deadlocked
/// thread cannot be joined, so it is left behind.
fn finishes(what: &str, work: impl FnOnce() + Send + 'static) {
    let (done, wait) = mpsc::channel();
    std::thread::spawn(move || {
        work();
        let _ = done.send(());
    });
    assert!(
        wait.recv_timeout(Duration::from_secs(20)) != Err(mpsc::RecvTimeoutError::Timeout),
        "{what} hangs"
    );
}

/// An `after` trigger runs as a statement of its own once the transaction is
/// committed.
#[test]
fn a_trigger_after_commit_prepared_does_not_wait_for_its_own_statement() {
    let db = Arc::new(NativeService::in_memory());
    run(
        &db,
        "CALL apoc.trigger.install('drevo', 'audit', \
         \"UNWIND $createdNodes AS n CREATE (:Audit)\", {phase: 'after'})",
    );
    prepare(&db, "g1");
    finishes("commitPrepared with an after trigger", {
        let db = Arc::clone(&db);
        move || run(&db, "CALL drevo.tx.commitPrepared('g1')")
    });
    let count = parse("MATCH (a:Audit) RETURN count(a)").unwrap();
    let rows = db.execute(&count, HashMap::new()).unwrap().rows;
    assert_eq!(format!("{:?}", rows[0][0]), "Integer(1)");
}

/// The transaction stays committed when the statement fails after it, so its
/// triggers run all the same, once each and in order.
#[test]
fn triggers_run_for_what_a_failed_statement_committed() {
    let db = NativeService::in_memory();
    run(
        &db,
        "CALL apoc.trigger.install('drevo', 'audit', \
         \"UNWIND $createdNodes AS n CREATE (:Audit)\", {phase: 'after'})",
    );
    prepare(&db, "g1");
    prepare(&db, "g2");
    let q = "UNWIND ['g1', 'g2', 'unknown'] AS gid \
             CALL drevo.tx.commitPrepared(gid) YIELD gid AS done RETURN done";
    assert!(db.execute(&parse(q).unwrap(), HashMap::new()).is_err());
    let count = parse("MATCH (a:Audit) RETURN count(a)").unwrap();
    let rows = db.execute(&count, HashMap::new()).unwrap().rows;
    assert_eq!(format!("{:?}", rows[0][0]), "Integer(2)");
}

/// The commit that reaches the compaction threshold compacts the log and
/// trims the change feed while other clients read and write.
#[test]
fn commit_prepared_compacts_while_others_run_statements() {
    let d = tempfile::tempdir().unwrap();
    // Every commit is due for a compaction.
    let db = NativeService::open_with_compact_threshold(d.path().join("native.wal"), 1).unwrap();
    let db = Arc::new(db);
    finishes("commitPrepared among other statements", move || {
        let stop = AtomicBool::new(false);
        std::thread::scope(|scope| {
            for _ in 0..4 {
                scope.spawn(|| {
                    while !stop.load(Ordering::SeqCst) {
                        run(&db, "MATCH (p:Payment) RETURN count(p)");
                    }
                });
            }
            for i in 0..150 {
                prepare(&db, &format!("g{i}"));
                run(&db, &format!("CALL drevo.tx.commitPrepared('g{i}')"));
            }
            stop.store(true, Ordering::SeqCst);
        });
    });
}
