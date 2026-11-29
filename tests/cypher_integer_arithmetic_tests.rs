//! Integer arithmetic is exact over the whole 64-bit range.
//!
//! `+`, `-`, `*`, `/`, `%` on two integers and `sum()` over integers give the
//! exact integer result. A result that does not fit 64 bits is an error, not
//! a clamped number, and `%` by an integer zero is an error like `/` by zero.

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

fn i(n: i64) -> Value {
    Value::Integer(n)
}

fn one(source: &str) -> Value {
    let db = NativeGraph::new();
    let mut found = rows(source, &db);
    assert_eq!(found.len(), 1, "`{source}` returned {found:?}");
    found.remove(0).remove(0)
}

fn fails(source: &str) {
    let db = NativeGraph::new();
    if let Ok(result) = try_run(source, &db) {
        panic!("`{source}` must fail, it returned {:?}", result.rows);
    }
}

/// 2^53 + 1: the first integer a 64-bit float cannot hold.
const BIG: i64 = 9_007_199_254_740_993;

/// A timestamp in nanoseconds since the epoch, with a non-zero last digit.
const NANOS: i64 = 1_764_364_800_000_000_001;

#[test]
fn addition_and_subtraction_keep_every_digit() {
    assert_eq!(one(&format!("RETURN {BIG} + 1")), i(BIG + 1));
    assert_eq!(one(&format!("RETURN {BIG} - 1")), i(BIG - 1));
    assert_eq!(one(&format!("RETURN {NANOS} + 1")), i(NANOS + 1));
    assert_eq!(one(&format!("RETURN {NANOS} - 1764364800000000000")), i(1));
}

#[test]
fn multiplication_division_and_remainder_keep_every_digit() {
    assert_eq!(one(&format!("RETURN {BIG} * 1")), i(BIG));
    assert_eq!(one(&format!("RETURN {BIG} / 1")), i(BIG));
    assert_eq!(one(&format!("RETURN {NANOS} % 1000")), i(1));
    assert_eq!(
        one(&format!("RETURN {NANOS} / 1000000000")),
        i(1_764_364_800)
    );
    assert_eq!(
        one("RETURN 3037000499 * 3037000499"),
        i(3_037_000_499 * 3_037_000_499)
    );
}

#[test]
fn a_stored_integer_property_is_added_to_exactly() {
    let db = NativeGraph::new();
    run(&format!("CREATE (:Event {{at: {NANOS}}})"), &db);
    assert_eq!(
        rows("MATCH (e:Event) RETURN e.at, e.at + 1, e.at % 10", &db),
        vec![vec![i(NANOS), i(NANOS + 1), i(1)]]
    );
}

#[test]
fn sum_over_integers_is_exact() {
    assert_eq!(
        one(&format!("UNWIND [{BIG}, 2] AS x RETURN sum(x)")),
        i(BIG + 2)
    );
}

#[test]
fn a_result_out_of_range_is_an_error_not_a_clamped_number() {
    fails("RETURN 9223372036854775807 + 1");
    fails("RETURN -9223372036854775807 - 2");
    fails("RETURN 9223372036854775807 * 2");
    fails("RETURN 3037000501 * 3037000501");
    fails("UNWIND [9223372036854775807, 1] AS x RETURN sum(x)");
}

#[test]
fn remainder_by_an_integer_zero_is_an_error() {
    fails("RETURN 5 % 0");
    // Guard: passes today. Division by an integer zero already fails.
    fails("RETURN 5 / 0");
}

#[test]
fn the_smallest_integer_can_be_written() {
    assert_eq!(one("RETURN -9223372036854775808"), i(i64::MIN));
    assert_eq!(one("RETURN -9223372036854775807 - 1"), i(i64::MIN));
}

#[test]
fn the_smallest_integer_never_panics_or_wraps() {
    // The one division and the one negation that do not fit 64 bits.
    fails("RETURN (-9223372036854775807 - 1) / -1");
    fails("RETURN -(-9223372036854775807 - 1)");
    assert_eq!(one("RETURN (-9223372036854775807 - 1) % -1"), i(0));
    assert_eq!(
        one("RETURN (-9223372036854775807 - 1) / 2"),
        i(i64::MIN / 2)
    );
}

#[test]
fn two_to_the_63rd_is_a_number_only_behind_a_minus_sign() {
    // Guard: these fail today and must keep failing.
    fails("RETURN 9223372036854775808");
    fails("RETURN 5 - 9223372036854775808");
    fails("RETURN [9223372036854775808]");
    fails("MATCH (a)-[*9223372036854775808]->(b) RETURN 1");
    fails("MATCH (a)-[*1..9223372036854775808]->(b) RETURN 1");
    fails("RETURN 9223372036854775809");
    fails("RETURN -9223372036854775809");
}

#[test]
fn small_integers_and_floats_are_untouched() {
    // Guard: passes today and must keep passing.
    assert_eq!(one("RETURN 7 + 2"), i(9));
    assert_eq!(one("RETURN 7 - 9"), i(-2));
    assert_eq!(one("RETURN 7 * 6"), i(42));
    assert_eq!(one("RETURN 7 / 2"), i(3));
    assert_eq!(one("RETURN -7 / 2"), i(-3));
    assert_eq!(one("RETURN 7 % 3"), i(1));
    assert_eq!(one("RETURN 7 + 2.5"), Value::Float(9.5));
    assert_eq!(one("RETURN 7.0 / 2"), Value::Float(3.5));
    assert_eq!(one("RETURN 2 ^ 3"), Value::Float(8.0));
    assert_eq!(one("UNWIND [1, 2, 3] AS x RETURN sum(x)"), i(6));
    assert_eq!(one("UNWIND [1, 2.5] AS x RETURN sum(x)"), Value::Float(3.5));
}
