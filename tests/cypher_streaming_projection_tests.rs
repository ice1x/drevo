//! A `MATCH` followed by a `RETURN` that does not aggregate and has no
//! `LIMIT` projects each row as it is made, with its sort key, and keeps
//! that instead of the row (issue #944). The answers must be the ones the
//! rows give when they are all kept first: a `WITH` between the two clauses
//! keeps them, so each statement is checked against itself with one.

use std::collections::HashMap;

use drevo::cypher::executor::{execute_on_engine, ExecResult};
use drevo::cypher::parser::parse;
use drevo::native::NativeGraph;

fn run(g: &NativeGraph, q: &str) -> Result<ExecResult, String> {
    let query = parse(q).map_err(|e| format!("{e:?}"))?;
    execute_on_engine(&query, g, HashMap::new()).map_err(|e| e.to_string())
}

/// A small story editor: chapters with scenes, some of them missing a
/// word count or holding one of another type, and characters in them.
fn editor() -> NativeGraph {
    let g = NativeGraph::new();
    let setup = [
        "UNWIND range(1, 4) AS c CREATE (:Chapter {n: c, title: 'Chapter ' + toString(c)})",
        "UNWIND range(1, 30) AS i \
         MATCH (c:Chapter {n: i % 4 + 1}) \
         CREATE (c)-[:HAS]->(:Scene {n: i, words: CASE WHEN i % 9 = 0 THEN null ELSE (i * 37) % 500 END, \
                 pov: CASE WHEN i % 2 = 0 THEN 'Ana' ELSE 'Bo' END, tags: [i % 3, i % 5]})",
        "UNWIND range(1, 10) AS i MATCH (s:Scene {n: i}) \
         CREATE (:Character {name: 'c' + toString(i % 3)})-[:IN]->(s)",
        "CREATE (:Scene {n: 99, words: 'draft'})",
    ];
    for q in setup {
        run(&g, q).unwrap();
    }
    g
}

fn both(g: &NativeGraph, head: &str, vars: &str, tail: &str) {
    let streamed = run(g, &format!("{head} {tail}"));
    let kept = run(g, &format!("{head} WITH {vars} {tail}"));
    match (&streamed, &kept) {
        (Ok(s), Ok(k)) => {
            assert_eq!(s.columns, k.columns, "{head} {tail}");
            assert_eq!(s.rows, k.rows, "{head} {tail}");
        }
        (Err(s), Err(k)) => assert_eq!(s, k, "{head} {tail}"),
        _ => panic!("{head} {tail}: streamed {streamed:?}, kept {kept:?}"),
    }
}

#[test]
fn projected_rows_answer_like_kept_rows() {
    let g = editor();
    let cases = [
        ("MATCH (s:Scene)", "s", "RETURN s.n, s.words"),
        ("MATCH (s:Scene)", "s", "RETURN s.n ORDER BY s.n DESC"),
        // Sorted by something it does not return, then by a column alias.
        (
            "MATCH (s:Scene)",
            "s",
            "RETURN s.n AS n ORDER BY s.words DESC, n",
        ),
        // Ties keep the order the rows came in.
        ("MATCH (s:Scene)", "s", "RETURN s.n ORDER BY s.pov"),
        (
            "MATCH (s:Scene)",
            "s",
            "RETURN s.pov AS pov, s.n AS n ORDER BY pov, n SKIP 3",
        ),
        (
            "MATCH (s:Scene)",
            "s",
            "RETURN DISTINCT s.pov ORDER BY s.pov",
        ),
        (
            "MATCH (s:Scene)",
            "s",
            "RETURN DISTINCT s.n % 4 AS k ORDER BY k",
        ),
        ("MATCH (s:Scene)", "s", "RETURN s ORDER BY s.n"),
        ("MATCH (s:Scene)", "s", "RETURN *"),
        (
            "MATCH (s:Scene) WHERE s.n > 20",
            "s",
            "RETURN s.n, s.tags[0] ORDER BY s.tags[1], s.n",
        ),
        (
            "MATCH (c:Chapter)-[h:HAS]->(s:Scene)",
            "c, h, s",
            "RETURN c.title, type(h), s.n ORDER BY c.n DESC, s.n",
        ),
        (
            "MATCH (c:Chapter), (x:Character)",
            "c, x",
            "RETURN c.n, x.name ORDER BY x.name, c.n",
        ),
        (
            "MATCH (c:Chapter) OPTIONAL MATCH (c)-[:HAS]->(s:Scene)<-[:IN]-(x:Character)",
            "c, s, x",
            "RETURN c.n, s.n, x.name ORDER BY c.n, s.n, x.name",
        ),
        ("MATCH (n:Nothing)", "n", "RETURN n.x ORDER BY n.x"),
        // The errors of the projection and of the sort are the kept rows'.
        ("MATCH (s:Scene)", "s", "RETURN s.words + 1 ORDER BY s.n"),
        ("MATCH (s:Scene)", "s", "RETURN s.n ORDER BY s.words + 1"),
        ("MATCH (s:Scene)", "s", "RETURN s.n ORDER BY nope"),
    ];
    for (head, vars, tail) in cases {
        both(&g, head, vars, tail);
    }
}
