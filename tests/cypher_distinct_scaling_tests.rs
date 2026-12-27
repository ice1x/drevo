//! DISTINCT and grouping over many distinct keys.
//!
//! Removing duplicates and grouping rows take time in proportion to the
//! rows, not to their square: 60 000 distinct keys are a second's work, not
//! a minute's.
//!
//! The scenario is an ERP report: one line for each of 60 000 order
//! numbers, and the number of different customers among them.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use drevo::cypher::executor::{execute_on_engine as execute, Value};
use drevo::cypher::parser::parse;
use drevo::native::NativeGraph;

const KEYS: i64 = 60_000;
/// Far above what a pass over the rows needs in a debug build, far below
/// what comparing every row with every other takes.
const LIMIT: Duration = Duration::from_secs(10);

fn timed(source: &str) -> (Vec<Vec<Value>>, Duration) {
    let db = NativeGraph::new();
    let query = parse(source).expect("parse");
    let started = Instant::now();
    let rows = execute(&query, &db, HashMap::new()).expect("execute").rows;
    (rows, started.elapsed())
}

fn within_the_limit(source: &str, expected_rows: usize, first: Value) {
    let (rows, took) = timed(source);
    assert_eq!(rows.len(), expected_rows, "{source}");
    assert_eq!(rows[0][0], first, "{source}");
    assert!(took < LIMIT, "`{source}` took {took:?}");
}

#[test]
fn count_distinct_over_many_values() {
    within_the_limit(
        &format!("UNWIND range(1, {KEYS}) AS x RETURN count(DISTINCT x) AS c"),
        1,
        Value::Integer(KEYS),
    );
}

#[test]
fn with_distinct_over_many_rows() {
    within_the_limit(
        &format!("UNWIND range(1, {KEYS}) AS x WITH DISTINCT x RETURN count(*) AS c"),
        1,
        Value::Integer(KEYS),
    );
}

#[test]
fn return_distinct_over_many_rows() {
    within_the_limit(
        &format!("UNWIND range(1, {KEYS}) AS x RETURN DISTINCT x ORDER BY x"),
        KEYS as usize,
        Value::Integer(1),
    );
}

#[test]
fn grouping_into_many_groups() {
    within_the_limit(
        &format!("UNWIND range(1, {KEYS}) AS x RETURN x, count(*) AS c ORDER BY x"),
        KEYS as usize,
        Value::Integer(1),
    );
}

#[test]
fn collect_distinct_and_union_over_many_values() {
    within_the_limit(
        &format!("UNWIND range(1, {KEYS}) AS x RETURN size(collect(DISTINCT x)) AS c"),
        1,
        Value::Integer(KEYS),
    );
    within_the_limit(
        &format!(
            "UNWIND range(1, {KEYS}) AS x RETURN x UNION UNWIND range(1, {KEYS}) AS x RETURN x"
        ),
        KEYS as usize,
        Value::Integer(1),
    );
}

#[test]
fn equal_values_of_different_kinds_are_still_one() {
    // 1 and 1.0 are equal in Cypher, whatever the way duplicates are found.
    let (rows, _) =
        timed("UNWIND [1, 1.0, 2, '2', null, null, [1], [1.0]] AS x RETURN count(DISTINCT x) AS c");
    assert_eq!(rows, vec![vec![Value::Integer(4)]]);
    let (rows, _) = timed("UNWIND [1, 1.0, 2, '2', [1], [1.0]] AS x RETURN x, count(*) AS c");
    assert_eq!(rows.len(), 4);
}

#[test]
fn distinct_dates_over_many_values() {
    // A date for every key: values that are neither numbers nor texts.
    within_the_limit(
        &format!(
            "UNWIND range(1, {KEYS}) AS x \
             WITH date('2000-01-01') + duration('P' + toString(x) + 'D') AS d \
             RETURN count(DISTINCT d) AS c"
        ),
        1,
        Value::Integer(KEYS),
    );
}

#[test]
fn grouping_by_two_columns_over_many_groups() {
    // A text and a number in the key, half of the numbers missing.
    within_the_limit(
        &format!(
            "UNWIND range(1, {KEYS}) AS x \
             WITH 'order-' + toString(x) AS name, CASE WHEN x % 2 = 0 THEN x END AS even \
             RETURN name, even, count(*) AS c ORDER BY c DESC LIMIT 1"
        ),
        1,
        Value::String("order-1".into()),
    );
}

/// The values of the first column, in the order the rows came out.
fn first_column(source: &str) -> Vec<Value> {
    let (rows, _) = timed(source);
    rows.into_iter().map(|mut row| row.remove(0)).collect()
}

#[test]
fn a_date_and_the_text_it_is_stored_as_are_one() {
    // A stored date is its ISO text, so the two are equal whichever comes
    // first; a date and a datetime are two values.
    let (rows, _) = timed(
        "UNWIND [date('2026-11-27'), '2026-11-27', datetime('2026-11-27T00:00:00Z'), \
         '2026-11-27T00:00:00Z', 'x'] AS v RETURN count(DISTINCT v) AS c",
    );
    assert_eq!(rows, vec![vec![Value::Integer(3)]]);
    // The text first: it reads as the date and as the datetime of its midnight.
    let (rows, _) = timed(
        "UNWIND ['2026-11-27', date('2026-11-27'), datetime('2026-11-27T00:00:00Z')] AS v \
         RETURN count(DISTINCT v) AS c",
    );
    assert_eq!(rows, vec![vec![Value::Integer(1)]]);
    let (rows, _) = timed(
        "UNWIND [duration('P1D'), 'P1D', 'PT24H', duration('PT24H')] AS v \
         RETURN v, count(*) AS c",
    );
    assert_eq!(rows.len(), 2);
}

#[test]
fn rows_and_groups_keep_the_order_of_first_appearance() {
    assert_eq!(
        first_column("UNWIND [3, 1, 3, 2, 1.0, 2, 'a', 3.0] AS x RETURN DISTINCT x"),
        vec![
            Value::Integer(3),
            Value::Integer(1),
            Value::Integer(2),
            Value::String("a".into())
        ]
    );
    assert_eq!(
        first_column("UNWIND ['b', 'a', 'b', 'c', 'a'] AS x RETURN x, count(*) AS c"),
        vec![
            Value::String("b".into()),
            Value::String("a".into()),
            Value::String("c".into())
        ]
    );
    let (rows, _) = timed("UNWIND ['b', 'a', 'b', 'c', 'a'] AS x RETURN collect(DISTINCT x) AS l");
    assert_eq!(
        rows[0][0],
        Value::List(vec![
            Value::String("b".into()),
            Value::String("a".into()),
            Value::String("c".into())
        ])
    );
}

#[test]
fn numbers_lists_and_maps_are_compared_as_before() {
    // 0.0 and -0.0 are equal; so are a list of integers and the same list
    // of floats, and two maps with equal values.
    let (rows, _) = timed(
        "UNWIND [0.0, -0.0, 0, [1, 2], [1.0, 2.0], [2, 1], {a: 1}, {a: 1.0}, {a: 2}, \
         true, false, true, null, null] AS x RETURN x, count(*) AS c",
    );
    // 0 | [1, 2] | [2, 1] | {a: 1} | {a: 2} | true | false | null
    assert_eq!(rows.len(), 8);
    // An integer too large for a float to hold exactly still equals itself only.
    let (rows, _) = timed(
        "UNWIND [9007199254740993, 9007199254740992, 9007199254740993] AS x \
         RETURN count(DISTINCT x) AS c",
    );
    assert_eq!(rows, vec![vec![Value::Integer(2)]]);
}
