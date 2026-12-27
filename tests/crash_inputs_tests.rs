//! Inputs a client controls never take the process down: a query, its
//! parameters, a Bolt message or an imported file either works or fails with
//! an error. None of them overflows the stack, asks the allocator for an
//! impossible amount of memory, or panics.
//!
//! Each case runs in a child process (this test binary, re-run with the case
//! selected), on a thread with the 2 MiB stack a server worker has, so a case
//! that aborts the process fails its own test instead of the whole run.

use std::collections::HashMap;

use drevo::cypher::executor::Value;
use drevo::cypher::parser::parse;
use drevo::native_service::NativeService;

const CASE: &str = "DREVO_CRASH_CASE";

/// Run `case` in a child process and require it to exit normally.
fn survives(name: &str, case: impl FnOnce() + Send + 'static) {
    if std::env::var(CASE).as_deref() == Ok(name) {
        std::thread::Builder::new()
            .stack_size(2 << 20)
            .spawn(case)
            .unwrap()
            .join()
            .unwrap();
        return;
    }
    let out = std::process::Command::new(std::env::current_exe().unwrap())
        .args([name, "--exact", "--nocapture", "--test-threads=1"])
        .env(CASE, name)
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    let tail: String = stderr
        .lines()
        .rev()
        .take(6)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        out.status.success(),
        "{name} took the process down ({}):\n{tail}",
        out.status
    );
}

/// The statement runs to a result or an error; which one is not the point.
fn query(q: &'static str, params: Vec<(&'static str, Value)>) -> impl FnOnce() + Send {
    move || {
        let svc = NativeService::in_memory();
        let params: HashMap<String, Value> = params
            .into_iter()
            .map(|(k, v)| (k.to_string(), v))
            .collect();
        let _ = svc.execute(&parse(q).unwrap(), params);
    }
}

#[test]
fn regex_over_a_long_string() {
    survives(
        "regex_over_a_long_string",
        query(
            "WITH reduce(s = '', i IN range(1, 50000) | s + 'a') AS s RETURN s =~ '.*' AS m",
            vec![],
        ),
    );
}

#[test]
fn regex_with_deeply_nested_groups() {
    let pattern = format!("{}{}", "(".repeat(100_000), ")".repeat(100_000));
    survives(
        "regex_with_deeply_nested_groups",
        query("RETURN 'a' =~ $p AS m", vec![("p", Value::String(pattern))]),
    );
}

#[test]
fn reduce_into_a_deeply_nested_list() {
    survives(
        "reduce_into_a_deeply_nested_list",
        query(
            "RETURN reduce(acc = [], i IN range(1, 100000) | [acc]) AS x",
            vec![],
        ),
    );
}

#[test]
fn round_to_a_huge_negative_precision() {
    survives(
        "round_to_a_huge_negative_precision",
        query("RETURN round(1.0, -9223372036854775807) AS r", vec![]),
    );
}

#[test]
fn round_to_a_huge_positive_precision() {
    survives(
        "round_to_a_huge_positive_precision",
        query("RETURN round(1.5, 9223372036854775807) AS r", vec![]),
    );
}

#[test]
fn range_with_more_elements_than_an_integer_holds() {
    survives(
        "range_with_more_elements_than_an_integer_holds",
        query("RETURN range(0, 9223372036854775807) AS r", vec![]),
    );
}

#[test]
fn range_across_the_whole_integer_span() {
    survives(
        "range_across_the_whole_integer_span",
        query(
            "RETURN range(-9223372036854775807, 9223372036854775807) AS r",
            vec![],
        ),
    );
}

#[test]
fn bolt_value_nested_sixty_thousand_deep() {
    survives("bolt_value_nested_sixty_thousand_deep", || {
        // A list holding a list holding a list ...
        let mut bytes = vec![0x91u8; 60_000];
        bytes.push(0x90);
        let _ = drevo::bolt::packstream::decode(&bytes);
    });
}

#[test]
fn bolt_list_claiming_four_billion_items() {
    survives("bolt_list_claiming_four_billion_items", || {
        // LIST_32 with a length of u32::MAX and no items after it.
        let _ = drevo::bolt::packstream::decode(&[0xD6, 0xFF, 0xFF, 0xFF, 0xFF]);
    });
}

#[test]
fn graphml_nested_a_million_deep() {
    survives("graphml_nested_a_million_deep", || {
        let xml = format!("{}{}", "<a>".repeat(1_000_000), "</a>".repeat(1_000_000));
        let svc = NativeService::in_memory();
        let _ = svc.import_graphml(&xml);
    });
}

#[test]
fn vector_search_for_a_trillion_neighbours() {
    survives("vector_search_for_a_trillion_neighbours", || {
        let svc = NativeService::in_memory();
        let r = svc
            .execute(
                &parse("CREATE (m:Movie {title: 'Heat'}) RETURN id(m) AS id").unwrap(),
                HashMap::new(),
            )
            .unwrap();
        let Value::Integer(id) = r.rows[0][0] else {
            panic!("no id")
        };
        svc.set_embedding(id as u64, vec![0.1, 0.2, 0.3]).unwrap();
        let _ = svc.vector_search(&[0.1, 0.2, 0.3], 1_000_000_000_000);
    });
}

#[test]
fn vector_query_nodes_for_a_trillion_neighbours() {
    survives("vector_query_nodes_for_a_trillion_neighbours", move || {
        let svc = NativeService::in_memory();
        for q in [
                "CREATE (:Movie {title: 'Heat', plot: [0.1, 0.2, 0.3]})",
                "CREATE VECTOR INDEX plots FOR (m:Movie) ON (m.plot)",
                "CALL db.index.vector.queryNodes('plots', 1000000000000, [0.1, 0.2, 0.3]) YIELD node RETURN count(node)",
            ] {
                let _ = svc.execute(&parse(q).unwrap(), HashMap::new());
            }
    });
}

#[test]
fn duration_of_the_most_negative_integer() {
    survives(
        "duration_of_the_most_negative_integer",
        query(
            "RETURN duration({days: $d}) AS a, duration({months: $d}) AS b",
            vec![("d", Value::Integer(i64::MIN))],
        ),
    );
}

#[test]
fn graphml_node_after_the_largest_id() {
    survives("graphml_node_after_the_largest_id", || {
        let xml = r#"<?xml version="1.0"?><graphml><graph edgedefault="directed"><node id="n18446744073709551615"/><node id="extra"/></graph></graphml>"#;
        let svc = NativeService::in_memory();
        let _ = svc.import_graphml(xml);
    });
}
