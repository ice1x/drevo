//! `<`, `<=`, `>`, `>=` on two lists and on NaN.
//!
//! Lists are compared in lexicographic order, the way `ORDER BY` already
//! sorts them. Every ordering test with NaN is `false`, not an error.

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

fn one(source: &str) -> Value {
    let db = NativeGraph::new();
    let mut found = rows(source, &db);
    assert_eq!(found.len(), 1, "`{source}` returned {found:?}");
    found.remove(0).remove(0)
}

fn yes(source: &str) {
    assert_eq!(one(source), Value::Bool(true), "`{source}`");
}

fn no(source: &str) {
    assert_eq!(one(source), Value::Bool(false), "`{source}`");
}

#[test]
fn lists_are_compared_item_by_item() {
    yes("RETURN [1, 2] < [1, 3]");
    no("RETURN [1, 3] < [1, 2]");
    yes("RETURN [2] > [1, 5]");
    yes("RETURN [1, 2] <= [1, 2]");
    yes("RETURN [1, 2] >= [1, 2]");
    yes("RETURN ['a', 'b'] < ['a', 'c']");
}

#[test]
fn a_shorter_list_comes_before_the_list_it_starts() {
    yes("RETURN [1] < [1, 2]");
    no("RETURN [1, 2] < [1]");
    yes("RETURN [] < [0]");
}

#[test]
fn the_operator_agrees_with_order_by() {
    let db = NativeGraph::new();
    // Guard for the first statement: ORDER BY sorts lists today.
    assert_eq!(
        rows("UNWIND [[2], [1, 5], [1]] AS x RETURN x ORDER BY x", &db),
        vec![
            vec![Value::List(vec![Value::Integer(1)])],
            vec![Value::List(vec![Value::Integer(1), Value::Integer(5)])],
            vec![Value::List(vec![Value::Integer(2)])],
        ]
    );
    assert_eq!(
        rows(
            "UNWIND [[2], [1, 5], [1]] AS x WITH x WHERE x < [2] RETURN x ORDER BY x",
            &db
        ),
        vec![
            vec![Value::List(vec![Value::Integer(1)])],
            vec![Value::List(vec![Value::Integer(1), Value::Integer(5)])],
        ]
    );
}

#[test]
fn every_ordering_test_with_nan_is_false() {
    no("RETURN 0.0 / 0.0 < 1");
    no("RETURN 0.0 / 0.0 > 1");
    no("RETURN 1 < 0.0 / 0.0");
    no("RETURN 1.5 >= 0.0 / 0.0");
    no("RETURN 0.0 / 0.0 <= 0.0 / 0.0");
}

#[test]
fn a_filter_over_a_column_with_nan_does_not_fail() {
    let db = NativeGraph::new();
    assert_eq!(
        rows(
            "UNWIND [1.0, 0.0 / 0.0, 3.0] AS x WITH x WHERE x > 2 RETURN x",
            &db
        ),
        vec![vec![Value::Float(3.0)]]
    );
}

#[test]
fn numbers_and_strings_compare_as_today() {
    // Guard: passes today and must keep passing.
    yes("RETURN 1 < 2");
    yes("RETURN 1 < 1.5");
    yes("RETURN 'a' < 'b'");
    assert_eq!(one("RETURN 1 < null"), Value::Null);
    assert_eq!(one("RETURN [1] < null"), Value::Null);
}

#[test]
fn a_null_inside_a_list_makes_the_test_null_unless_decided_before() {
    // The first pair decides: 1 < 2, the null is never reached.
    yes("RETURN [1, null] < [2, 0]");
    // The first pair is equal, the second has a null: not known.
    assert_eq!(one("RETURN [1, null] < [1, 2]"), Value::Null);
    assert_eq!(one("RETURN [1, 2] >= [1, null]"), Value::Null);
}

#[test]
fn a_nan_inside_a_list_makes_every_test_false() {
    no("RETURN [1, 0.0 / 0.0] < [1, 2]");
    no("RETURN [1, 0.0 / 0.0] >= [1, 2]");
    yes("RETURN [0, 0.0 / 0.0] < [1, 2]");
}

#[test]
fn nested_lists_compare_the_same_way() {
    yes("RETURN [[1, 2], [3]] < [[1, 2], [4]]");
    yes("RETURN [[1], [2]] > [[1]]");
}

#[test]
fn two_kinds_of_value_are_still_an_error() {
    // Guard: passes today and must keep passing.
    let db = NativeGraph::new();
    assert!(try_run("RETURN 1 < 'a'", &db).is_err());
    assert!(try_run("RETURN true < 1", &db).is_err());
    assert!(try_run("RETURN {a: 1} < {a: 2}", &db).is_err());
    assert!(try_run("RETURN [1] < 1", &db).is_err());
}

#[test]
fn two_kinds_inside_a_list_are_an_error_unless_decided_before() {
    let db = NativeGraph::new();
    assert!(try_run("RETURN [1, 'a'] < [1, 2]", &db).is_err());
    yes("RETURN [1, 'a'] < [2, 2]");
}

#[test]
fn equality_of_lists_and_nan_is_untouched() {
    // Guard: passes today and must keep passing.
    yes("RETURN [1, 2] = [1, 2]");
    yes("RETURN [1, 2] <> [1, 3]");
    no("RETURN 0.0 / 0.0 = 0.0 / 0.0");
}
