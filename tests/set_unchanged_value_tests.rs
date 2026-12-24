//! A `SET` that gives a property the value it already has changes nothing in
//! the graph, so it writes nothing: no new version of the node or
//! relationship reaches the change feed, the log or the indexes. A statement
//! that re-syncs unchanged rows (`UNWIND $rows AS r MERGE (n {id: r.id}) SET
//! n.a = r.a, ...`) then costs the reads, not a rewrite of every node.
//!
//! The statement still counts every item it set, like Neo4j does, and a value
//! that differs, even only in its type (`1` and `1.0`), is written.

use std::collections::HashMap;

use drevo::cypher::executor::{ExecStats, Value};
use drevo::cypher::parser::parse;
use drevo::native_service::NativeService;

fn run(svc: &NativeService, query: &str) -> ExecStats {
    svc.execute(&parse(query).unwrap(), HashMap::new())
        .unwrap_or_else(|e| panic!("{query}: {e}"))
        .stats
}

fn one(svc: &NativeService, query: &str) -> Value {
    let result = svc
        .execute(&parse(query).unwrap(), HashMap::new())
        .unwrap_or_else(|e| panic!("{query}: {e}"));
    assert_eq!(result.rows.len(), 1, "{query}");
    result.rows[0][0].clone()
}

/// A place and a road out of it, both with a few properties.
fn place() -> NativeService {
    let svc = NativeService::in_memory();
    run(
        &svc,
        "CREATE (a:Place {k: 1, name: 'Lviv', pop: 717000, tags: ['old', 'west']})\
         -[:ROAD {km: 540, paved: true}]->(:Place {k: 2, name: 'Kyiv'})",
    );
    svc
}

/// The change feed moves by `writes` while `query` runs, which sets `set`
/// properties.
fn assert_writes(svc: &NativeService, query: &str, set: usize, writes: u64) {
    let head = svc.change_head();
    let stats = run(svc, query);
    assert_eq!(stats.properties_set, set, "{query}");
    assert_eq!(svc.change_head() - head, writes, "{query}");
}

#[test]
fn setting_node_properties_to_their_values_writes_nothing() {
    let svc = place();
    assert_writes(
        &svc,
        "MATCH (n:Place {k: 1}) SET n.name = 'Lviv', n.pop = 717000, n.tags = ['old', 'west']",
        3,
        0,
    );
    assert_writes(&svc, "MATCH (n:Place {k: 1}) SET n.name = n.name", 1, 0);
    assert_writes(
        &svc,
        "MATCH (n:Place {k: 1}) SET n += {name: 'Lviv', pop: 717000}",
        2,
        0,
    );
    assert_writes(
        &svc,
        "MATCH (n:Place {k: 1}) SET n = {k: 1, name: 'Lviv', pop: 717000, tags: ['old', 'west']}",
        4,
        0,
    );
}

#[test]
fn setting_relationship_properties_to_their_values_writes_nothing() {
    let svc = place();
    assert_writes(
        &svc,
        "MATCH ()-[r:ROAD]->() SET r.km = 540, r.paved = true",
        2,
        0,
    );
    assert_writes(&svc, "MATCH ()-[r:ROAD]->() SET r += {km: 540}", 1, 0);
    assert_writes(
        &svc,
        "MATCH ()-[r:ROAD]->() SET r = {km: 540, paved: true}",
        2,
        0,
    );
}

#[test]
fn a_changed_value_is_written() {
    let svc = place();
    assert_writes(&svc, "MATCH (n:Place {k: 1}) SET n.pop = 721000", 1, 1);
    assert_eq!(
        one(&svc, "MATCH (n:Place {k: 1}) RETURN n.pop"),
        Value::Integer(721000)
    );
    // Same number, another type.
    assert_writes(&svc, "MATCH ()-[r:ROAD]->() SET r.km = 540.0", 1, 1);
    assert_eq!(
        one(&svc, "MATCH ()-[r:ROAD]->() RETURN r.km"),
        Value::Float(540.0)
    );
    // One item of several changes: the node is written once.
    assert_writes(
        &svc,
        "MATCH (n:Place {k: 1}) SET n.name = 'Lviv', n.region = 'west'",
        2,
        1,
    );
    assert_eq!(
        one(&svc, "MATCH (n:Place {k: 1}) RETURN n.region"),
        Value::String("west".into())
    );
    // `SET n = {...}` without a key it had removes that key.
    assert_writes(
        &svc,
        "MATCH (n:Place {k: 1}) SET n = {k: 1, name: 'Lviv', pop: 721000, tags: ['old', 'west']}",
        4,
        1,
    );
    assert_eq!(
        one(&svc, "MATCH (n:Place {k: 1}) RETURN n.region"),
        Value::Null
    );
}

#[test]
fn a_resync_of_unchanged_rows_writes_nothing() {
    let svc = NativeService::in_memory();
    let rows = || {
        Value::List(
            (0..50)
                .map(|i| {
                    Value::Map(
                        [
                            ("k".to_string(), Value::Integer(i)),
                            ("name".to_string(), Value::String(format!("place {i}"))),
                            ("lat".to_string(), Value::Float(i as f64 / 7.0)),
                        ]
                        .into_iter()
                        .collect(),
                    )
                })
                .collect(),
        )
    };
    let sync =
        parse("UNWIND $rows AS r MERGE (n:Place {k: r.k}) SET n.name = r.name, n.lat = r.lat")
            .unwrap();
    let first = svc
        .execute(&sync, HashMap::from([("rows".to_string(), rows())]))
        .unwrap();
    assert_eq!(first.stats.nodes_created, 50);
    let head = svc.change_head();
    let again = svc
        .execute(&sync, HashMap::from([("rows".to_string(), rows())]))
        .unwrap();
    assert_eq!(again.stats.nodes_created, 0);
    assert_eq!(again.stats.properties_set, 100);
    assert_eq!(svc.change_head(), head);
}
