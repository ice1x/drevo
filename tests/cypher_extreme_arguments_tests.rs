//! What functions return for arguments at the ends of their ranges: a
//! result or a clear error, never a panic or an allocation the size of the
//! argument (`crash_inputs_tests.rs` checks the process survives; this file
//! checks the answers).

use std::collections::HashMap;

use drevo::cypher::executor::Value;
use drevo::cypher::parser::parse;
use drevo::native_service::NativeService;

fn run(query: &str) -> Result<Value, String> {
    let svc = NativeService::in_memory();
    svc.execute(&parse(query).unwrap(), HashMap::new())
        .map(|r| r.rows[0][0].clone())
        .map_err(|e| e.to_string())
}

#[test]
fn round_past_every_digit_gives_zero_or_the_value() {
    assert_eq!(
        run("RETURN round(1.0, -9223372036854775807)"),
        Ok(Value::Float(0.0))
    );
    assert_eq!(run("RETURN round(123.0, -401)"), Ok(Value::Float(0.0)));
    assert_eq!(
        run("RETURN round(1.5, 9223372036854775807)"),
        Ok(Value::Float(1.5))
    );
    // Ordinary precisions are unchanged.
    assert_eq!(run("RETURN round(1.255, 2)"), Ok(Value::Float(1.26)));
    assert_eq!(run("RETURN round(1250.0, -2)"), Ok(Value::Float(1300.0)));
}

#[test]
fn range_past_the_element_limit_is_an_error() {
    for q in [
        "RETURN range(0, 9223372036854775807)",
        "RETURN range(-9223372036854775807, 9223372036854775807)",
        "RETURN range(9223372036854775807, -9223372036854775807, -1)",
    ] {
        let got = run(q);
        assert!(
            matches!(&got, Err(e) if e.contains("exceeds")),
            "{q}: {got:?}"
        );
    }
    assert_eq!(
        run("RETURN size(range(9223372036854775800, 9223372036854775807))"),
        Ok(Value::Integer(8))
    );
}

#[test]
fn lists_and_maps_nest_at_most_a_hundred_levels() {
    let deep = run("RETURN reduce(acc = [], i IN range(1, 100000) | [acc]) AS x");
    assert!(
        matches!(&deep, Err(e) if e.contains("nest at most 100")),
        "{deep:?}"
    );
    let deep_map = run("RETURN reduce(acc = {}, i IN range(1, 1000) | {a: acc}) AS x");
    assert!(
        matches!(&deep_map, Err(e) if e.contains("nest at most 100")),
        "{deep_map:?}"
    );
    assert_eq!(
        run("RETURN size(reduce(acc = [], i IN range(1, 99) | [acc])) AS x"),
        Ok(Value::Integer(1))
    );
}

#[test]
fn a_duration_of_the_smallest_integer_is_out_of_range() {
    let svc = NativeService::in_memory();
    for q in [
        "RETURN duration({days: $d})",
        "RETURN duration({months: $d})",
    ] {
        let got = svc.execute(
            &parse(q).unwrap(),
            HashMap::from([("d".to_string(), Value::Integer(i64::MIN))]),
        );
        assert!(
            matches!(&got, Err(e) if e.to_string().contains("out of range")),
            "{q}: {got:?}"
        );
    }
}

#[test]
fn regex_over_a_long_text_property() {
    let svc = NativeService::in_memory();
    let body = format!(
        "{} release notes {}",
        "x".repeat(100_000),
        "y".repeat(100_000)
    );
    svc.execute(
        &parse("CREATE (:Doc {body: $b})").unwrap(),
        HashMap::from([("b".to_string(), Value::String(body))]),
    )
    .unwrap();
    let r = svc
        .execute(
            &parse("MATCH (d:Doc) WHERE d.body =~ '.*release notes.*' RETURN count(d)").unwrap(),
            HashMap::new(),
        )
        .unwrap();
    assert_eq!(r.rows[0][0], Value::Integer(1));
}
