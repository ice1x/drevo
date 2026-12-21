//! `NativePropertyIndex::range_ids_between`: a range with a lower and an upper
//! bound in one scan answers exactly what intersecting the two one-sided
//! scans of `range_ids` answers, for integer and float values and bounds,
//! open and closed ends, and empty or inverted ranges.

use std::collections::{BTreeSet, HashMap};

use drevo_core::engine::GraphEngine;
use drevo_core::model::{NewNode, Properties};
use drevo_core::native::NativeGraph;
use drevo_core::native_property_index::{NativePropertyIndex, RangeOp};
use serde_json::{json, Value};

fn node(g: &NativeGraph, props: Value) {
    let Value::Object(map) = props else {
        panic!("props must be an object")
    };
    g.create_node(NewNode {
        kind: "N".into(),
        title: String::new(),
        body: String::new(),
        body_html: String::new(),
        properties: Properties::from(map.into_iter().collect::<HashMap<_, _>>()),
    })
    .expect("create node");
}

/// Nodes with `v` set to integers and floats around and between the bounds
/// the tests use, one at each end of `i64`, and one without `v`.
fn index() -> NativePropertyIndex {
    let g = NativeGraph::new();
    for i in -6..=6 {
        node(&g, json!({ "v": i }));
    }
    for f in [-5.5, -0.5, 0.25, 1.5, 2.0, 2.5, 3.0, 5.999] {
        node(&g, json!({ "v": f }));
    }
    node(&g, json!({ "v": i64::MIN }));
    node(&g, json!({ "v": i64::MAX }));
    node(&g, json!({ "other": 1 }));
    let mut idx = NativePropertyIndex::new();
    idx.sync(&g);
    idx
}

fn intersect(a: Option<BTreeSet<u64>>, b: Option<BTreeSet<u64>>) -> Option<BTreeSet<u64>> {
    Some(a?.intersection(&b?).copied().collect())
}

#[test]
fn one_scan_answers_what_the_two_one_sided_scans_answer() {
    let idx = index();
    let bounds = [
        json!(-7),
        json!(-5),
        json!(-0.5),
        json!(0),
        json!(1),
        json!(1.5),
        json!(2),
        json!(2.0),
        json!(2.25),
        json!(3),
        json!(6),
        json!(7),
        json!(i64::MIN),
        json!(i64::MAX),
        json!(1e300),
        json!(-1e300),
    ];
    let mut checked = 0;
    for lower_op in [RangeOp::Gt, RangeOp::Ge] {
        for upper_op in [RangeOp::Lt, RangeOp::Le] {
            for lo in &bounds {
                for hi in &bounds {
                    let expected = intersect(
                        idx.range_ids("v", lower_op, lo),
                        idx.range_ids("v", upper_op, hi),
                    );
                    let got = idx.range_ids_between("v", (lower_op, lo), (upper_op, hi));
                    assert_eq!(got, expected, "v {lower_op:?} {lo} and v {upper_op:?} {hi}");
                    checked += 1;
                }
            }
        }
    }
    assert_eq!(checked, 4 * bounds.len() * bounds.len());
}

#[test]
fn an_inverted_range_is_empty_and_no_range_panics() {
    let idx = index();
    // Inverted in both maps, the float map's widening by one included.
    assert_eq!(
        idx.range_ids_between("v", (RangeOp::Ge, &json!(5)), (RangeOp::Lt, &json!(1))),
        Some(BTreeSet::new())
    );
    // The answer is a superset the exact filter trims, like `range_ids`:
    // around an integer bound the float map is widened by one, and around a
    // float bound the integer map is widened to the enclosing integers. So
    // ranges with nothing strictly inside still answer what the two
    // one-sided scans answer, and must not panic: two excluded ends on one
    // key, and an end below the start, are what `BTreeMap::range` refuses.
    for (lower, upper) in [
        ((RangeOp::Gt, json!(2.5)), (RangeOp::Lt, json!(2.5))),
        ((RangeOp::Gt, json!(2)), (RangeOp::Lt, json!(2))),
        ((RangeOp::Ge, json!(3)), (RangeOp::Lt, json!(1))),
        ((RangeOp::Ge, json!(2)), (RangeOp::Le, json!(2))),
        ((RangeOp::Gt, json!(2.0)), (RangeOp::Le, json!(2.0))),
    ] {
        assert_eq!(
            idx.range_ids_between("v", (lower.0, &lower.1), (upper.0, &upper.1)),
            intersect(
                idx.range_ids("v", lower.0, &lower.1),
                idx.range_ids("v", upper.0, &upper.1)
            ),
            "v {:?} {} and v {:?} {}",
            lower.0,
            lower.1,
            upper.0,
            upper.1
        );
    }
}

#[test]
fn a_bound_that_is_not_a_number_or_a_key_that_is_not_numeric_is_not_served() {
    let g = NativeGraph::new();
    node(&g, json!({ "v": 1, "mixed": 1 }));
    node(&g, json!({ "v": 2, "mixed": "two" }));
    let mut idx = NativePropertyIndex::new();
    idx.sync(&g);
    assert_eq!(
        idx.range_ids_between("v", (RangeOp::Ge, &json!("a")), (RangeOp::Lt, &json!(3))),
        None
    );
    assert_eq!(
        idx.range_ids_between(
            "v",
            (RangeOp::Ge, &json!(0)),
            (RangeOp::Lt, &json!(f64::NAN.to_string()))
        ),
        None
    );
    assert_eq!(
        idx.range_ids_between("mixed", (RangeOp::Ge, &json!(0)), (RangeOp::Lt, &json!(3))),
        None,
        "a key holding a string is left to the exact filter"
    );
    assert_eq!(
        idx.range_ids_between("absent", (RangeOp::Ge, &json!(0)), (RangeOp::Lt, &json!(3))),
        Some(BTreeSet::new())
    );
}
