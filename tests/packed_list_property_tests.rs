//! Lists of numbers in properties are stored packed (4 or 8 bytes a number)
//! and must come back through Cypher exactly as written: whole numbers as
//! integers, numbers written with a fraction as floats, mixed lists as they
//! were, in memory and on disk, before and after a reopen.
//!
//! The data is an IT task manager: a task carries the hours logged per day,
//! the ratios of its estimates, the ids of its commits and its tags.

#![cfg(not(target_arch = "wasm32"))]

use std::collections::HashMap;
use std::path::Path;

use drevo::cypher::executor::Value;
use drevo::cypher::parser::parse;
use drevo::native_service::NativeService;
use drevo_core::native::{Storage, ValueCache};

fn run(db: &NativeService, q: &str) -> Vec<Vec<Value>> {
    db.execute(&parse(q).unwrap(), HashMap::new())
        .unwrap_or_else(|e| panic!("`{q}`: {e}"))
        .rows
}

fn ints(v: &[i64]) -> Value {
    Value::List(v.iter().map(|&i| Value::Integer(i)).collect())
}

fn floats(v: &[f64]) -> Value {
    Value::List(v.iter().map(|&f| Value::Float(f)).collect())
}

const READ: &str = "MATCH (t:Task {key: 'IT-7'}) \
    RETURN t.hours, t.ratios, t.commits, t.mixed, t.tags, t.empty, size(t.hours)";

fn expected(hours: &[i64]) -> Vec<Vec<Value>> {
    vec![vec![
        ints(hours),
        floats(&[0.5, 1.25, 2.0]),
        ints(&[5_000_000_000, -1, i64::MAX]),
        Value::List(vec![Value::Integer(1), Value::Float(2.5)]),
        Value::List(vec![
            Value::String("db".into()),
            Value::String("perf".into()),
        ]),
        Value::List(vec![]),
        Value::Integer(hours.len() as i64),
    ]]
}

fn write(db: &NativeService) {
    run(
        db,
        "CREATE (:Task {key: 'IT-7', hours: [3, 0, 8, -2], ratios: [0.5, 1.25, 2.0], \
         commits: [5000000000, -1, 9223372036854775807], mixed: [1, 2.5], \
         tags: ['db', 'perf'], empty: []})",
    );
}

fn check(dir: &Path, storage: impl Fn() -> Storage) {
    let wal = dir.join("native.wal");
    let db = NativeService::open_with_storage(&wal, storage()).unwrap();
    write(&db);
    assert_eq!(run(&db, READ), expected(&[3, 0, 8, -2]));
    // A list is a value like any other: it filters, grows and is replaced.
    assert_eq!(
        run(
            &db,
            "MATCH (t:Task) WHERE 8 IN t.hours AND 2.0 IN t.ratios RETURN t.key"
        ),
        vec![vec![Value::String("IT-7".into())]]
    );
    run(
        &db,
        "MATCH (t:Task {key: 'IT-7'}) SET t.hours = t.hours + [5]",
    );
    assert_eq!(run(&db, READ), expected(&[3, 0, 8, -2, 5]));
    drop(db);
    let db = NativeService::open_with_storage(&wal, storage()).unwrap();
    assert_eq!(run(&db, READ), expected(&[3, 0, 8, -2, 5]));
    run(
        &db,
        "MATCH (t:Task {key: 'IT-7'}) SET t.hours = 'none logged'",
    );
    assert_eq!(
        run(&db, "MATCH (t:Task {key: 'IT-7'}) RETURN t.hours"),
        vec![vec![Value::String("none logged".into())]]
    );
}

#[test]
fn lists_of_numbers_come_back_as_written_in_memory() {
    let dir = tempfile::tempdir().unwrap();
    check(dir.path(), || Storage::Memory);
}

#[test]
fn lists_of_numbers_come_back_as_written_on_disk() {
    let dir = tempfile::tempdir().unwrap();
    let cache = ValueCache::new(1 << 20);
    check(dir.path(), || Storage::Disk(cache.clone()));
}
