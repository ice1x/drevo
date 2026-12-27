//! A chain of comparisons is the conjunction of its neighbouring pairs.
//!
//! `a < b <= c` means `a < b AND b <= c`; `=` and `<>` chain the same way:
//! `a < b = c <= d <> e` is `a < b AND b = c AND c <= d AND d <> e`. Nothing
//! is implied between operands that are not neighbours.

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

fn i(n: i64) -> Value {
    Value::Integer(n)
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
fn a_range_test_reads_as_two_comparisons() {
    yes("RETURN 1 < 2 < 3");
    no("RETURN 1 < 3 < 2");
    no("RETURN 3 < 2 < 5");
    yes("RETURN 3 > 2 > 1");
    yes("RETURN 1 < 2 <= 2");
    yes("RETURN 1 <= 2 > 1");
    yes("RETURN 1 < 2 < 3 < 4");
    no("RETURN 1 < 2 < 3 < 3");
}

#[test]
fn equality_chains_too() {
    yes("RETURN 1 = 1 = 1");
    yes("RETURN 2 = 2 = 2");
    no("RETURN 1 = 1 = 2");
    yes("RETURN 1 <> 2 <> 1");
    yes("RETURN 1 < 2 = 2 <= 3 <> 4");
    no("RETURN 1 < 2 = 3 <= 3 <> 4");
}

#[test]
fn a_range_filter_in_where() {
    let db = NativeGraph::new();
    assert_eq!(
        rows("UNWIND [1, 5, 9] AS x WITH x WHERE 2 < x < 8 RETURN x", &db),
        vec![vec![i(5)]]
    );
    run(
        "CREATE (:Person {name: 'Ann', age: 30}), (:Person {name: 'Bob', age: 25}), \
         (:Person {name: 'Cy', age: 41}), (:Person {name: 'Di'})",
        &db,
    );
    assert_eq!(
        rows(
            "MATCH (p:Person) WHERE 25 < p.age <= 41 RETURN p.name ORDER BY p.name",
            &db
        ),
        vec![vec![s("Ann")], vec![s("Cy")]]
    );
}

#[test]
fn a_null_in_the_chain_follows_and() {
    // `1 < null` is null, `null < 3` is null: null AND null is null.
    assert_eq!(one("RETURN 1 < null < 3"), Value::Null);
    // `2 < 1` is false: false AND null is false.
    no("RETURN 2 < 1 < null");
}

#[test]
fn brackets_and_other_operators_keep_their_meaning() {
    // Guard: passes today and must keep passing.
    yes("RETURN (1 < 2) = true");
    yes("RETURN 1 < 2 AND 2 < 3");
    yes("RETURN 1 + 1 < 3");
    yes("RETURN NOT 1 > 2");
    yes("RETURN 1 < 2 OR 5 < 3");
}

#[test]
fn a_chain_mixes_with_the_other_operators() {
    // NOT takes the whole chain, arithmetic binds tighter than a comparison,
    // AND joins two chains.
    yes("RETURN NOT 1 < 2 < 1");
    yes("RETURN 1 < 2 + 1 < 4");
    yes("RETURN 1 < 2 < 3 AND 5 > 4 > 3");
    no("RETURN 1 < 2 < 3 AND 5 > 4 > 4");
    yes("RETURN CASE WHEN 1 < 2 < 3 THEN true ELSE false END");
    yes("RETURN all(x IN [3, 4, 5] WHERE 2 < x < 6)");
}

#[test]
fn a_chain_ends_at_another_kind_of_operator() {
    // `(1 < 2) IS NULL` and `(2 > 1) IN [...]`: the comparison is the operand.
    no("RETURN 1 < 2 IS NULL");
    yes("RETURN 2 > 1 IN [true]");
    // A bracketed comparison is an operand: `(1 < 2) = (2 < 3)`, not a chain.
    yes("RETURN (1 < 2) = (2 < 3)");
    yes("RETURN (3 < 2) = (3 < 2)");
}

#[test]
fn a_range_filter_uses_an_index_and_answers_the_same() {
    let db = NativeGraph::new();
    run(
        "CREATE (:Person {name: 'Ann', age: 30}), (:Person {name: 'Bob', age: 25}), \
         (:Person {name: 'Cy', age: 41}), (:Person {name: 'Di'})",
        &db,
    );
    run("CREATE INDEX person_age FOR (p:Person) ON (p.age)", &db);
    assert_eq!(
        rows(
            "MATCH (p:Person) WHERE 25 <= p.age < 41 RETURN p.name ORDER BY p.name",
            &db
        ),
        vec![vec![s("Ann")], vec![s("Bob")]]
    );
    assert_eq!(
        rows(
            "MATCH (p:Person) WHERE 41 >= p.age > 25 RETURN p.name ORDER BY p.name",
            &db
        ),
        vec![vec![s("Ann")], vec![s("Cy")]]
    );
}

#[test]
fn a_chain_without_an_alias_is_named_by_its_text() {
    let db = NativeGraph::new();
    assert_eq!(run("RETURN 1 < 2 < 3", &db).columns, ["1 < 2 < 3"]);
}
