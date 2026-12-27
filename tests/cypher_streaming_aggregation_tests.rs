//! A `MATCH` followed by an aggregating `RETURN` or `WITH` folds each row
//! into its group as it is made (issue #944). The answers must be the ones
//! the rows give when they are all kept first: a `WITH` between the two
//! clauses keeps them, so each statement is checked against itself with
//! one.

use std::collections::HashMap;

use drevo::cypher::executor::{execute_on_engine, ExecResult, Value};
use drevo::cypher::parser::parse;
use drevo::native::NativeGraph;

fn run(g: &NativeGraph, q: &str) -> Result<ExecResult, String> {
    let query = parse(q).map_err(|e| format!("{e:?}"))?;
    execute_on_engine(&query, g, HashMap::new()).map_err(|e| e.to_string())
}

/// A small bug tracker: projects, issues with a severity that is
/// sometimes missing or of another type, and who reported them.
fn tracker() -> NativeGraph {
    let g = NativeGraph::new();
    let setup = [
        "CREATE (:Project {name: 'drevo'}), (:Project {name: 'web'}), (:Project {name: 'empty'})",
        "UNWIND range(1, 40) AS i \
         MATCH (p:Project {name: CASE WHEN i % 3 = 0 THEN 'web' ELSE 'drevo' END}) \
         CREATE (p)-[:HAS]->(:Issue {n: i, severity: CASE WHEN i % 7 = 0 THEN null ELSE i % 4 END, \
                 hours: toFloat(i) / 4, tag: CASE WHEN i % 5 = 0 THEN 'ui' ELSE 'core' END})",
        "UNWIND range(1, 12) AS i \
         MATCH (x:Issue {n: i}) CREATE (:User {name: 'u' + toString(i % 4)})-[:REPORTED]->(x)",
        "CREATE (:Issue {n: 99, severity: 'high'})",
    ];
    for q in setup {
        run(&g, q).unwrap();
    }
    g
}

/// `q` with a `WITH` that keeps every row before its aggregation: `head`
/// is the MATCH part, `vars` the variables it binds, `tail` the rest.
fn both(g: &NativeGraph, head: &str, vars: &str, tail: &str) {
    let folded = run(g, &format!("{head} {tail}"));
    let kept = run(g, &format!("{head} WITH {vars} {tail}"));
    match (&folded, &kept) {
        (Ok(f), Ok(k)) => {
            assert_eq!(f.columns, k.columns, "{head} {tail}");
            assert_eq!(f.rows, k.rows, "{head} {tail}");
        }
        (Err(f), Err(k)) => assert_eq!(f, k, "{head} {tail}"),
        _ => panic!("{head} {tail}: folded {folded:?}, kept {kept:?}"),
    }
}

#[test]
fn folded_aggregates_answer_like_kept_rows() {
    let g = tracker();
    let cases = [
        (
            "MATCH (i:Issue)",
            "i",
            "RETURN count(*), count(i), count(i.severity)",
        ),
        (
            "MATCH (i:Issue)",
            "i",
            "RETURN sum(i.n), avg(i.hours), min(i.hours), max(i.n)",
        ),
        (
            "MATCH (i:Issue)",
            "i",
            "RETURN i.tag AS tag, count(*) AS n ORDER BY tag",
        ),
        ("MATCH (i:Issue)", "i", "RETURN i.tag, count(*)"),
        (
            "MATCH (i:Issue)",
            "i",
            "RETURN count(DISTINCT i.tag), collect(DISTINCT i.tag)",
        ),
        ("MATCH (i:Issue)", "i", "RETURN i.severity, collect(i.n)"),
        (
            "MATCH (i:Issue)",
            "i",
            "RETURN stdev(i.hours), stdevp(i.hours)",
        ),
        (
            "MATCH (i:Issue)",
            "i",
            "RETURN min(i.severity), max(i.severity)",
        ),
        (
            "MATCH (p:Project)-[:HAS]->(i:Issue)",
            "p, i",
            "RETURN p.name AS project, count(i) AS issues, sum(i.hours) AS hours ORDER BY project",
        ),
        (
            "MATCH (p:Project)-[:HAS]->(i:Issue)",
            "p, i",
            "WITH p, count(i) AS n WHERE n > 15 RETURN p.name, n",
        ),
        (
            "MATCH (p:Project) OPTIONAL MATCH (p)-[:HAS]->(i:Issue)<-[:REPORTED]-(u:User)",
            "p, i, u",
            "RETURN p.name AS project, count(u) AS reports, count(*) AS rows ORDER BY project",
        ),
        (
            "MATCH (i:Issue) WHERE i.n > 1000",
            "i",
            "RETURN count(*), sum(i.n), avg(i.n), collect(i.n)",
        ),
        (
            "MATCH (i:Issue) WHERE i.n > 1000",
            "i",
            "RETURN i.tag, count(*)",
        ),
        ("MATCH (i:Issue)", "i", "RETURN count(*) LIMIT 1"),
        (
            "MATCH (u:User)-[:REPORTED]->(i)",
            "u, i",
            "RETURN u.name, count(i) AS n ORDER BY n DESC, u.name",
        ),
        // The type errors of the fold are the ones of the kept rows.
        ("MATCH (i:Issue)", "i", "RETURN sum(i.severity)"),
        ("MATCH (i:Issue)", "i", "RETURN avg(i.tag)"),
        // Aggregates inside expressions fold too.
        (
            "MATCH (i:Issue)",
            "i",
            "RETURN count(*) + 1, i.tag ORDER BY i.tag",
        ),
        (
            "MATCH (i:Issue)",
            "i",
            "RETURN i.tag AS tag, toString(count(*)) + '/' + toString(sum(i.n)) ORDER BY tag",
        ),
        (
            "MATCH (i:Issue)",
            "i",
            "RETURN CASE WHEN count(*) > 10 THEN 'many' ELSE 'few' END, \
             size(collect(DISTINCT i.tag)), collect(i.n)[0], max(i.n) - min(i.n)",
        ),
        (
            "MATCH (i:Issue)",
            "i",
            "RETURN i.severity AS s, i.severity * 100 + count(i) AS score, \
             {n: count(*), hours: round(avg(i.hours))} AS stats ORDER BY s",
        ),
        (
            "MATCH (i:Issue)",
            "i",
            "RETURN [x IN collect(i.n) WHERE x % 7 = 0 | x * 2][..3], \
             reduce(t = 0, x IN collect(i.n) | t + x) = sum(i.n)",
        ),
        (
            "MATCH (p:Project)-[:HAS]->(i:Issue)",
            "p, i",
            "WITH p.name AS project, count(i) * 2 AS twice WHERE twice > 30 RETURN project, twice ORDER BY project",
        ),
        ("MATCH (n:Nothing)", "n", "RETURN count(n) + 1, coalesce(max(n.x), -1)"),
        // A type error inside the expression is the kept rows' error.
        ("MATCH (i:Issue)", "i", "RETURN count(*) + 'x' + sum(i.tag)"),
        // An aggregate the fold does not take: answered over kept rows.
        (
            "MATCH (i:Issue)",
            "i",
            "RETURN percentileCont(i.hours, 0.5) + count(*)",
        ),
    ];
    for (head, vars, tail) in cases {
        both(&g, head, vars, tail);
    }
}

#[test]
fn a_folded_count_over_nothing_is_zero() {
    let g = NativeGraph::new();
    let r = run(&g, "MATCH (n:Nothing) RETURN count(n), sum(n.x), avg(n.x)").unwrap();
    assert_eq!(
        r.rows,
        vec![vec![Value::Integer(0), Value::Integer(0), Value::Null]]
    );
    let r = run(&g, "MATCH (n:Nothing) RETURN n.kind, count(*)").unwrap();
    assert!(r.rows.is_empty());
}
