//! `null IN list` is `null`, unless the list is empty.
//!
//! A missing value is not known to be absent from a list, so the answer is
//! `null`, and `NOT (null IN list)` is `null` too: a row whose property is
//! missing passes neither `WHERE p.x IN [...]` nor `WHERE NOT p.x IN [...]`.
//! Only the empty list gives `false`, as nothing is in it.

use std::collections::HashMap;

use drevo::cypher::executor::{execute_on_engine as execute, ExecResult, Value};
use drevo::cypher::parser::parse;
use drevo::native::NativeGraph;

fn try_run(source: &str, db: &NativeGraph) -> Result<ExecResult, String> {
    let query = parse(source).map_err(|e| e.to_string())?;
    execute(&query, db, HashMap::new()).map_err(|e| e.to_string())
}

fn run(source: &str, db: &NativeGraph) -> ExecResult {
    try_run(source, db).unwrap_or_else(|e| panic!("`{source}` failed: {e}"))
}

fn rows(source: &str, db: &NativeGraph) -> Vec<Vec<Value>> {
    run(source, db).rows
}

fn s(text: &str) -> Value {
    Value::String(text.into())
}

fn one(source: &str) -> Value {
    let db = NativeGraph::new();
    let mut found = rows(source, &db);
    assert_eq!(found.len(), 1, "`{source}` returned {found:?}");
    found.remove(0).remove(0)
}

/// Ann is 30, Bob is 25, Cy has no age.
fn people() -> NativeGraph {
    let db = NativeGraph::new();
    run(
        "CREATE (:Person {name: 'Ann', age: 30}), (:Person {name: 'Bob', age: 25}), \
         (:Person {name: 'Cy'})",
        &db,
    );
    db
}

#[test]
fn null_in_a_list_with_items_is_null() {
    assert_eq!(one("RETURN null IN [1, 2, 3]"), Value::Null);
    assert_eq!(one("RETURN null IN [1]"), Value::Null);
    assert_eq!(one("RETURN null IN ['a', 'b']"), Value::Null);
    assert_eq!(one("RETURN NOT (null IN [1, 2, 3])"), Value::Null);
}

#[test]
fn a_missing_property_passes_neither_in_nor_not_in() {
    let db = people();
    assert_eq!(
        rows(
            "MATCH (p:Person) WHERE NOT p.age IN [30] RETURN p.name ORDER BY p.name",
            &db
        ),
        vec![vec![s("Bob")]]
    );
    assert_eq!(
        rows(
            "MATCH (p:Person) WHERE NOT (p.age IN [30, 25]) RETURN p.name",
            &db
        ),
        Vec::<Vec<Value>>::new()
    );
}

#[test]
fn a_missing_property_in_a_list_is_null() {
    let db = people();
    assert_eq!(
        rows(
            "MATCH (p:Person {name: 'Cy'}) RETURN p.age IN [25, 30], p.age IN [25, null]",
            &db
        ),
        vec![vec![Value::Null, Value::Null]]
    );
}

#[test]
fn the_cases_that_are_right_today_stay_right() {
    // Guard: passes today and must keep passing.
    assert_eq!(one("RETURN null IN []"), Value::Bool(false));
    assert_eq!(one("RETURN null IN [1, null, 3]"), Value::Null);
    assert_eq!(one("RETURN 2 IN [1, null, 3]"), Value::Null);
    assert_eq!(one("RETURN 2 IN [1, 2, null]"), Value::Bool(true));
    assert_eq!(one("RETURN 2 IN [1, 3]"), Value::Bool(false));
    assert_eq!(one("RETURN 1 IN null"), Value::Null);
    let db = people();
    assert_eq!(
        rows("MATCH (p:Person) WHERE p.age IN [30] RETURN p.name", &db),
        vec![vec![s("Ann")]]
    );
}

#[test]
fn an_index_on_the_property_changes_nothing() {
    let db = people();
    run("CREATE INDEX person_age FOR (p:Person) ON (p.age)", &db);
    assert_eq!(
        rows(
            "MATCH (p:Person) WHERE p.age IN [30, 25] RETURN p.name ORDER BY p.name",
            &db
        ),
        vec![vec![s("Ann")], vec![s("Bob")]]
    );
    assert_eq!(
        rows(
            "MATCH (p:Person) WHERE NOT p.age IN [30] RETURN p.name ORDER BY p.name",
            &db
        ),
        vec![vec![s("Bob")]]
    );
}

#[test]
fn the_rule_holds_inside_an_aggregating_projection() {
    let db = people();
    // `count(*)` makes the projection aggregate, which evaluates IN on its
    // own path.
    assert_eq!(
        rows(
            "MATCH (p:Person) RETURN p.name, p.age IN [30] AS thirty, count(*) ORDER BY p.name",
            &db
        ),
        vec![
            vec![s("Ann"), Value::Bool(true), Value::Integer(1)],
            vec![s("Bob"), Value::Bool(false), Value::Integer(1)],
            vec![s("Cy"), Value::Null, Value::Integer(1)],
        ]
    );
}

#[test]
fn a_list_that_is_not_a_list_is_still_an_error() {
    // Guard: passes today and must keep passing.
    let db = NativeGraph::new();
    assert!(try_run("RETURN null IN 5", &db).is_err());
    assert!(try_run("RETURN 1 IN 'abc'", &db).is_err());
}
