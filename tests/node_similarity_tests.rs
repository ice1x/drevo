//! `drevo.similarity.neighbours`, `drevo.linkprediction.score` and
//! `drevo.linkprediction.top`: how alike two nodes are by their neighbours,
//! and which missing relationship is most likely.
//!
//! The fixture is a small languages graph, the use case of the issue: words
//! that mean concepts (`MEANS`) and belong to languages (`IN`), languages
//! that descend from a proto-language (`DESCENDS_FROM`), one known cognate
//! pair (`COGNATE_OF`) and one pair a reviewer rejected (`NOT_LINKED`).
//!
//! ```text
//! mother  (en) MEANS MOTHER, PARENT
//! Mutter  (de) MEANS MOTHER, PARENT   Mutter -[:COGNATE_OF]-> moder
//! moder   (sv) MEANS MOTHER, PARENT
//! mater   (la) MEANS MOTHER           mother -[:NOT_LINKED]-> mater
//! water   (en) MEANS WATER
//! ```
//!
//! Every score below is worked out by hand from that picture.

use std::collections::HashMap;

use drevo::cypher::executor::{Access, ExecError, ExecResult, Value};
use drevo::cypher::parser::parse;
use drevo::native_service::NativeService;

fn try_run(db: &NativeService, source: &str) -> Result<ExecResult, ExecError> {
    let q = parse(source).unwrap_or_else(|e| panic!("parse `{source}`: {e}"));
    db.execute(&q, HashMap::new())
}

fn run(db: &NativeService, source: &str) -> ExecResult {
    try_run(db, source).unwrap_or_else(|e| panic!("`{source}`: {e}"))
}

/// The `InvalidProcedureCall` message `source` fails with, from `proc`.
fn invalid_call(db: &NativeService, source: &str, proc: &str) -> String {
    match try_run(db, source) {
        Err(ExecError::InvalidProcedureCall { name, message, .. }) => {
            assert_eq!(name, proc, "{message}");
            message
        }
        other => panic!("`{source}`: expected InvalidProcedureCall, got {other:?}"),
    }
}

fn languages() -> NativeService {
    let db = NativeService::in_memory();
    run(
        &db,
        "CREATE (mother:Word {name: 'mother'}), (mutter:Word {name: 'Mutter'}), \
                (moder:Word {name: 'moder'}), (mater:Word {name: 'mater'}), \
                (water:Word {name: 'water'}), \
                (m:Concept {name: 'MOTHER'}), (p:Concept {name: 'PARENT'}), \
                (w:Concept {name: 'WATER'}), \
                (en:Language {name: 'English'}), (de:Language {name: 'German'}), \
                (sv:Language {name: 'Swedish'}), (la:Language {name: 'Latin'}), \
                (pg:Language {name: 'Proto-Germanic'}), \
                (mother)-[:MEANS]->(m), (mother)-[:MEANS]->(p), (mother)-[:IN]->(en), \
                (mutter)-[:MEANS]->(m), (mutter)-[:MEANS]->(p), (mutter)-[:IN]->(de), \
                (moder)-[:MEANS]->(m), (moder)-[:MEANS]->(p), (moder)-[:IN]->(sv), \
                (mater)-[:MEANS]->(m), (mater)-[:IN]->(la), \
                (water)-[:MEANS]->(w), (water)-[:IN]->(en), \
                (en)-[:DESCENDS_FROM]->(pg), (de)-[:DESCENDS_FROM]->(pg), \
                (sv)-[:DESCENDS_FROM]->(pg), \
                (mutter)-[:COGNATE_OF]->(moder), (mother)-[:NOT_LINKED]->(mater)",
    );
    db
}

fn name(v: &Value) -> String {
    match v {
        Value::Node(n) => match n.properties.get("name") {
            Some(Value::String(s)) => s.clone(),
            other => panic!("a node without a name: {other:?}"),
        },
        other => panic!("expected a node, got {other:?}"),
    }
}

fn float(v: &Value) -> f64 {
    match v {
        Value::Float(f) => *f,
        Value::Integer(i) => *i as f64,
        other => panic!("expected a number, got {other:?}"),
    }
}

fn close(a: f64, b: f64) -> bool {
    (a - b).abs() < 1e-9
}

/// Rows of `(node1, node2, score)` as `(name, name, score)`.
fn pairs(db: &NativeService, source: &str) -> Vec<(String, String, f64)> {
    run(db, source)
        .rows
        .iter()
        .map(|r| (name(&r[0]), name(&r[1]), float(&r[2])))
        .collect()
}

fn assert_pairs(got: &[(String, String, f64)], expected: &[(&str, &str, f64)]) {
    assert_eq!(got.len(), expected.len(), "{got:?}");
    for (g, e) in got.iter().zip(expected) {
        assert_eq!((g.0.as_str(), g.1.as_str()), (e.0, e.1), "{got:?}");
        assert!(close(g.2, e.2), "{g:?} != {e:?}");
    }
}

fn similar(db: &NativeService, config: &str) -> Vec<(String, String, f64)> {
    pairs(
        db,
        &format!(
            "CALL drevo.similarity.neighbours({config}) YIELD node1, node2, similarity \
             RETURN node1, node2, similarity"
        ),
    )
}

fn score(db: &NativeService, a: &str, b: &str, config: &str) -> f64 {
    let rows = run(
        db,
        &format!(
            "MATCH (a:Word {{name: '{a}'}}), (b:Word {{name: '{b}'}}) \
             CALL drevo.linkprediction.score(a, b, {config}) YIELD score RETURN score"
        ),
    )
    .rows;
    assert_eq!(rows.len(), 1, "{rows:?}");
    float(&rows[0][0])
}

fn top(db: &NativeService, config: &str) -> Vec<(String, String, f64)> {
    pairs(
        db,
        &format!(
            "CALL drevo.linkprediction.top({config}) YIELD node1, node2, score \
             RETURN node1, node2, score"
        ),
    )
}

/// `1 / ln 4 + 1 / ln 3`: two common neighbours, MOTHER (4 words) and
/// PARENT (3 words).
fn mother_and_parent() -> f64 {
    1.0 / 4.0_f64.ln() + 1.0 / 3.0_f64.ln()
}

// ── node similarity ──────────────────────────────────────────────────

#[test]
fn words_are_alike_by_meaning_and_language() {
    let db = languages();
    // N(mother) = {MOTHER, PARENT, English}; Mutter and moder share two of
    // three (2/4), mater and water one (1/4).
    let rows = similar(
        &db,
        "{labels: ['Word'], relationshipTypes: ['MEANS', 'IN'], topK: 2}",
    );
    assert_pairs(
        &rows[..2],
        &[("mother", "Mutter", 0.5), ("mother", "moder", 0.5)],
    );
    let all = similar(
        &db,
        "{labels: ['Word'], relationshipTypes: ['MEANS', 'IN']}",
    );
    let mother: Vec<_> = all.iter().filter(|r| r.0 == "mother").cloned().collect();
    assert_pairs(
        &mother,
        &[
            ("mother", "Mutter", 0.5),
            ("mother", "moder", 0.5),
            ("mother", "mater", 0.25),
            ("mother", "water", 0.25),
        ],
    );
}

#[test]
fn the_cutoff_and_the_metric_change_the_scores() {
    let db = languages();
    let rows = similar(
        &db,
        "{labels: ['Word'], relationshipTypes: ['MEANS', 'IN'], similarityCutoff: 0.3}",
    );
    assert!(rows.iter().all(|r| r.2 > 0.3), "{rows:?}");
    assert!(!rows.iter().any(|r| r.1 == "water"), "{rows:?}");
    let overlap = similar(
        &db,
        "{metric: 'overlap', labels: ['Word'], relationshipTypes: ['MEANS', 'IN']}",
    );
    let mother: Vec<_> = overlap
        .iter()
        .filter(|r| r.0 == "mother")
        .cloned()
        .collect();
    // Shared over the smaller set: 2/3 with Mutter and moder, 1/2 with
    // mater (two neighbours) and water.
    assert_pairs(
        &mother,
        &[
            ("mother", "Mutter", 2.0 / 3.0),
            ("mother", "moder", 2.0 / 3.0),
            ("mother", "mater", 0.5),
            ("mother", "water", 0.5),
        ],
    );
    let cosine = similar(
        &db,
        "{metric: 'cosine', labels: ['Word'], relationshipTypes: ['MEANS', 'IN'], topK: 1}",
    );
    assert_pairs(&cosine[..1], &[("mother", "Mutter", 2.0 / 3.0)]);
}

#[test]
fn concepts_are_alike_by_the_words_that_mean_them() {
    let db = languages();
    // Incoming MEANS: MOTHER has four words, PARENT three of them.
    let rows = similar(
        &db,
        "{labels: ['Concept'], relationshipTypes: ['MEANS'], direction: 'incoming'}",
    );
    assert_pairs(
        &rows,
        &[("MOTHER", "PARENT", 0.75), ("PARENT", "MOTHER", 0.75)],
    );
    // Outgoing, concepts have no neighbours: nothing to compare.
    assert!(similar(&db, "{labels: ['Concept'], relationshipTypes: ['MEANS']}").is_empty());
}

#[test]
fn weights_count_when_a_property_names_them() {
    let db = NativeService::in_memory();
    run(
        &db,
        "CREATE (a:Team {name: 'a'}), (b:Team {name: 'b'}), \
                (x:Topic {name: 'x'}), (y:Topic {name: 'y'}), (z:Topic {name: 'z'}), \
                (a)-[:WORKS_ON {hours: 2.0}]->(x), (a)-[:WORKS_ON {hours: 1.0}]->(y), \
                (b)-[:WORKS_ON {hours: 1.0}]->(x), (b)-[:WORKS_ON {hours: 3.0}]->(z)",
    );
    // min 1 over max 2 + 1 + 3.
    let rows = similar(&db, "{labels: ['Team'], weightProperty: 'hours'}");
    assert_pairs(&rows, &[("a", "b", 1.0 / 6.0), ("b", "a", 1.0 / 6.0)]);
    // Without it every relationship weighs 1: 1 shared of 3.
    let rows = similar(&db, "{labels: ['Team']}");
    assert_pairs(&rows, &[("a", "b", 1.0 / 3.0), ("b", "a", 1.0 / 3.0)]);
}

// ── link prediction ──────────────────────────────────────────────────

#[test]
fn every_link_score_by_hand() {
    let db = languages();
    let means = "relationshipTypes: ['MEANS']";
    assert!(close(
        score(
            &db,
            "mother",
            "Mutter",
            &format!("{{metric: 'commonNeighbours', {means}}}")
        ),
        2.0
    ));
    assert!(close(
        score(
            &db,
            "mother",
            "Mutter",
            &format!("{{metric: 'adamicAdar', {means}}}")
        ),
        mother_and_parent()
    ));
    assert!(close(
        score(
            &db,
            "mother",
            "Mutter",
            &format!("{{metric: 'resourceAllocation', {means}}}")
        ),
        1.0 / 4.0 + 1.0 / 3.0
    ));
    assert!(close(
        score(
            &db,
            "mother",
            "Mutter",
            &format!("{{metric: 'preferentialAttachment', {means}}}")
        ),
        4.0
    ));
    assert!(close(
        score(
            &db,
            "mother",
            "Mutter",
            &format!("{{metric: 'totalNeighbours', {means}}}")
        ),
        2.0
    ));
    // adamicAdar by default; every relationship type, both ways.
    assert!(close(
        score(&db, "mother", "Mutter", &format!("{{{means}}}")),
        mother_and_parent()
    ));
    // N(mother) = {MOTHER, PARENT, English, mater}; N(water) = {WATER,
    // English}: English (two words and Proto-Germanic) is shared.
    assert!(close(
        score(&db, "mother", "water", "{}"),
        1.0 / 3.0_f64.ln()
    ));
    assert!(close(
        score(&db, "mother", "water", "{metric: 'totalNeighbours'}"),
        5.0
    ));
}

#[test]
fn a_score_takes_node_ids_too() {
    let db = languages();
    let rows = run(
        &db,
        "MATCH (a:Word {name: 'mother'}), (b:Word {name: 'Mutter'}) \
         WITH id(a) AS a, id(b) AS b \
         CALL drevo.linkprediction.score(a, b, {metric: 'commonNeighbours', \
              relationshipTypes: ['MEANS']}) YIELD score RETURN score",
    )
    .rows;
    assert!(close(float(&rows[0][0]), 2.0), "{rows:?}");
}

#[test]
fn the_top_pairs_skip_linked_and_rejected_ones() {
    let db = languages();
    // Over MEANS and COGNATE_OF: Mutter and moder are already linked, and a
    // reviewer rejected mother and mater.
    let rows = top(
        &db,
        "{labels: ['Word'], relationshipTypes: ['MEANS', 'COGNATE_OF'], \
          exclude: ['NOT_LINKED'], limit: 3}",
    );
    assert_pairs(
        &rows,
        &[
            ("mother", "Mutter", mother_and_parent()),
            ("mother", "moder", mother_and_parent()),
            ("Mutter", "mater", 1.0 / 4.0_f64.ln()),
        ],
    );
    // The linked pair comes back when asked for.
    let rows = top(
        &db,
        "{labels: ['Word'], relationshipTypes: ['MEANS', 'COGNATE_OF'], \
          exclude: ['NOT_LINKED'], includeLinked: true}",
    );
    assert!(
        rows.iter().any(|r| r.0 == "Mutter" && r.1 == "moder"),
        "{rows:?}"
    );
    assert!(
        !rows.iter().any(|r| r.0 == "mother" && r.1 == "mater"),
        "{rows:?}"
    );
    // Without exclude the rejected pair is a candidate again.
    let rows = top(&db, "{labels: ['Word'], relationshipTypes: ['MEANS']}");
    assert!(
        rows.iter().any(|r| r.0 == "mother" && r.1 == "mater"),
        "{rows:?}"
    );
}

#[test]
fn the_score_cutoff_and_the_metric_of_the_top_pairs() {
    let db = languages();
    let rows = top(
        &db,
        "{metric: 'commonNeighbours', labels: ['Word'], relationshipTypes: ['MEANS'], \
          scoreCutoff: 1.5}",
    );
    assert_pairs(
        &rows,
        &[
            ("mother", "Mutter", 2.0),
            ("mother", "moder", 2.0),
            ("Mutter", "moder", 2.0),
        ],
    );
}

// ── read-only and errors ─────────────────────────────────────────────

#[test]
fn the_procedures_run_in_a_read_session() {
    let db = languages();
    for q in [
        "CALL drevo.similarity.neighbours({labels: ['Word']}) YIELD similarity RETURN count(*)",
        "CALL drevo.linkprediction.top({labels: ['Word']}) YIELD score RETURN count(*)",
        "MATCH (a:Word {name: 'mother'}), (b:Word {name: 'water'}) \
         CALL drevo.linkprediction.score(a, b) YIELD score RETURN score",
    ] {
        let parsed = parse(q).unwrap();
        db.execute_with_access(&parsed, HashMap::new(), None, Access::Read)
            .unwrap_or_else(|e| panic!("`{q}` in a READ session: {e}"));
    }
}

#[test]
fn bad_configs_name_the_key() {
    let db = languages();
    for (source, proc, expected) in [
        (
            "CALL drevo.similarity.neighbours({metric: 'euclid'})",
            "drevo.similarity.neighbours",
            "metric must be 'jaccard', 'overlap' or 'cosine', got 'euclid'",
        ),
        (
            "CALL drevo.similarity.neighbours({topK: 0})",
            "drevo.similarity.neighbours",
            "topK must be an integer ≥ 1, got 0",
        ),
        (
            "CALL drevo.similarity.neighbours({direction: 'up'})",
            "drevo.similarity.neighbours",
            "direction must be 'outgoing', 'incoming' or 'both', got 'up'",
        ),
        (
            "CALL drevo.similarity.neighbours({colour: 'red'})",
            "drevo.similarity.neighbours",
            "unknown config key `colour`",
        ),
        (
            "CALL drevo.linkprediction.top({metric: 'jaccard'})",
            "drevo.linkprediction.top",
            "metric must be 'commonNeighbours', 'adamicAdar', 'resourceAllocation', \
             'preferentialAttachment' or 'totalNeighbours', got 'jaccard'",
        ),
        (
            "CALL drevo.linkprediction.top({relationshipTypes: 'MEANS'})",
            "drevo.linkprediction.top",
            "relationshipTypes must be a list of strings, got 'MEANS'",
        ),
        (
            "CALL drevo.linkprediction.score(1, 99999)",
            "drevo.linkprediction.score",
            "no node with id 99999",
        ),
    ] {
        let message = invalid_call(&db, source, proc);
        assert!(message.contains(expected), "{source}: {message}");
    }
}
