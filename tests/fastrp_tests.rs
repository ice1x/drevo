//! `drevo.embed.fastrp` and `drevo.embed.fastrp.write`: structural node
//! embeddings (FastRP) streamed as rows or written to a node property that
//! `drevo.vector.query` and a named vector index search.
//!
//! The fixture is an IT task manager with three teams. Each team has a
//! project, two engineers and ten tickets; a ticket is part of its project, is
//! assigned to one of the team's engineers and depends on two tickets of the
//! same team. One ticket of team A also depends on one of team B.
//!
//! ```text
//! (A3:Ticket)-[:PART_OF]->(A:Project)
//! (A3)-[:ASSIGNED_TO]->(devA2:Person)
//! (A3)-[:DEPENDS_ON]->(A4), (A3)-[:DEPENDS_ON]->(A6)
//! (A0)-[:DEPENDS_ON]->(B0)
//! ```
//!
//! A ticket's two-hop neighbourhood is almost all its own team, so its nearest
//! ticket by embedding should be a ticket of the same team.

use std::collections::{BTreeMap, HashMap};

use drevo::cypher::executor::{ExecError, ExecResult, Value};
use drevo::cypher::parser::parse;
use drevo::native_service::NativeService;

const TEAMS: [&str; 3] = ["A", "B", "C"];
const TICKETS: usize = 10;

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

fn tracker() -> NativeService {
    let db = NativeService::in_memory();
    let mut parts = Vec::new();
    for team in TEAMS {
        parts.push(format!("({team}:Project {{name: '{team}'}})"));
        for dev in 1..=2 {
            parts.push(format!(
                "(dev{team}{dev}:Person {{name: 'dev{team}{dev}'}})"
            ));
        }
        for i in 0..TICKETS {
            parts.push(format!(
                "({team}{i}:Ticket {{name: '{team}{i}', points: {}}})",
                i % 4
            ));
        }
    }
    for team in TEAMS {
        for i in 0..TICKETS {
            let t = format!("{team}{i}");
            parts.push(format!("({t})-[:PART_OF]->({team})"));
            parts.push(format!("({t})-[:ASSIGNED_TO]->(dev{team}{})", i % 2 + 1));
            parts.push(format!(
                "({t})-[:DEPENDS_ON]->({team}{})",
                (i + 1) % TICKETS
            ));
            parts.push(format!(
                "({t})-[:DEPENDS_ON]->({team}{})",
                (i + 3) % TICKETS
            ));
        }
    }
    parts.push("(A0)-[:DEPENDS_ON]->(B0)".to_string());
    run(&db, &format!("CREATE {}", parts.join(", ")));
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

fn vector(v: &Value) -> Vec<f64> {
    match v {
        Value::List(items) => items
            .iter()
            .map(|x| match x {
                Value::Float(f) => *f,
                other => panic!("expected a float, got {other:?}"),
            })
            .collect(),
        other => panic!("expected a list, got {other:?}"),
    }
}

/// `drevo.embed.fastrp(config)` as name → embedding.
fn embed(db: &NativeService, config: &str) -> BTreeMap<String, Vec<f64>> {
    let result = run(
        db,
        &format!("CALL drevo.embed.fastrp({config}) YIELD node, embedding RETURN node, embedding"),
    );
    result
        .rows
        .iter()
        .map(|r| (name(&r[0]), vector(&r[1])))
        .collect()
}

fn cosine(a: &[f64], b: &[f64]) -> f64 {
    let dot: f64 = a.iter().zip(b).map(|(x, y)| x * y).sum();
    let na: f64 = a.iter().map(|x| x * x).sum::<f64>().sqrt();
    let nb: f64 = b.iter().map(|x| x * x).sum::<f64>().sqrt();
    dot / (na * nb)
}

fn team(ticket: &str) -> &str {
    &ticket[..1]
}

fn tickets(vectors: &BTreeMap<String, Vec<f64>>) -> Vec<&String> {
    vectors.keys().filter(|n| n.len() == 2).collect()
}

#[test]
fn stream_yields_one_vector_of_the_dimension_per_node() {
    let db = tracker();
    let vectors = embed(&db, "{dimension: 32}");
    // 3 projects, 6 engineers, 30 tickets.
    assert_eq!(vectors.len(), 39);
    assert!(vectors.values().all(|v| v.len() == 32));
    let default = embed(&db, "{}");
    assert!(default.values().all(|v| v.len() == 128));
    let no_config = run(&db, "CALL drevo.embed.fastrp() YIELD node RETURN count(*)");
    assert_eq!(no_config.rows[0][0], Value::Integer(39));
}

#[test]
fn the_same_seed_gives_the_same_vectors_in_another_database() {
    let config = "{dimension: 64, randomSeed: 907}";
    let a = embed(&tracker(), config);
    let b = embed(&tracker(), config);
    assert_eq!(a, b);
    assert_ne!(a, embed(&tracker(), "{dimension: 64, randomSeed: 908}"));
}

#[test]
fn a_ticket_is_nearest_to_a_ticket_of_its_own_team() {
    let db = tracker();
    let vectors = embed(&db, "{dimension: 128, randomSeed: 1}");
    for t in tickets(&vectors) {
        let nearest = tickets(&vectors)
            .into_iter()
            .filter(|o| *o != t)
            .max_by(|a, b| {
                cosine(&vectors[t], &vectors[*a]).total_cmp(&cosine(&vectors[t], &vectors[*b]))
            })
            .unwrap();
        assert_eq!(team(nearest), team(t), "{t} is nearest to {nearest}");
    }
}

#[test]
fn labels_and_relationship_types_choose_the_graph() {
    let db = tracker();
    let only_tickets = embed(&db, "{dimension: 16, labels: ['Ticket']}");
    assert_eq!(only_tickets.len(), 30);
    // Over DEPENDS_ON alone the tickets still embed (they depend on each
    // other) but projects and engineers have no neighbours: zero vectors.
    let deps = embed(&db, "{dimension: 16, relationshipTypes: ['DEPENDS_ON']}");
    assert!(deps["A"].iter().all(|x| *x == 0.0));
    assert!(deps["devA1"].iter().all(|x| *x == 0.0));
    assert!(deps["A3"].iter().any(|x| *x != 0.0));
    // An outgoing projection: a project has no outgoing relationships.
    let out = embed(&db, "{dimension: 16, direction: 'outgoing'}");
    assert!(out["A"].iter().all(|x| *x == 0.0));
    assert!(out["A3"].iter().any(|x| *x != 0.0));
}

#[test]
fn feature_properties_mix_numbers_in() {
    let db = tracker();
    let plain = embed(&db, "{dimension: 32, labels: ['Ticket']}");
    let with = embed(
        &db,
        "{dimension: 32, labels: ['Ticket'], featureProperties: ['points']}",
    );
    assert_ne!(plain, with);
    // A property no node has changes nothing.
    let missing = embed(
        &db,
        "{dimension: 32, labels: ['Ticket'], featureProperties: ['nope']}",
    );
    assert_eq!(plain, missing);
}

#[test]
fn self_influence_gives_an_unlinked_node_a_vector() {
    let db = tracker();
    run(&db, "CREATE (:Ticket {name: 'Z9'})");
    assert!(embed(&db, "{dimension: 16}")["Z9"]
        .iter()
        .all(|x| *x == 0.0));
    let own = embed(&db, "{dimension: 16, nodeSelfInfluence: 1.0}");
    assert!(own["Z9"].iter().any(|x| *x != 0.0));
}

#[test]
fn stream_writes_nothing() {
    let db = tracker();
    embed(&db, "{dimension: 8}");
    let r = run(&db, "MATCH (n) WHERE n.fastrp IS NOT NULL RETURN count(n)");
    assert_eq!(r.rows[0][0], Value::Integer(0));
}

#[test]
fn write_stores_the_vectors_that_the_stream_yields() {
    let db = tracker();
    let config = "{dimension: 48, randomSeed: 3, labels: ['Ticket']}";
    let streamed = embed(&db, config);
    let r = run(
        &db,
        "CALL drevo.embed.fastrp.write({dimension: 48, randomSeed: 3, labels: ['Ticket'], \
         writeProperty: 'fastrp'}) YIELD nodesWritten, dimension, writeProperty \
         RETURN nodesWritten, dimension, writeProperty",
    );
    assert_eq!(
        r.rows,
        vec![vec![
            Value::Integer(30),
            Value::Integer(48),
            Value::String("fastrp".into()),
        ]]
    );
    let stored = run(&db, "MATCH (t:Ticket) RETURN t, t.fastrp");
    assert_eq!(stored.rows.len(), 30);
    for row in &stored.rows {
        assert_eq!(vector(&row[1]), streamed[&name(&row[0])]);
    }
    let others = run(
        &db,
        "MATCH (n) WHERE NOT n:Ticket AND n.fastrp IS NOT NULL RETURN count(n)",
    );
    assert_eq!(others.rows[0][0], Value::Integer(0));
}

#[test]
fn written_vectors_are_searchable_by_vector_query_and_a_named_index() {
    let db = tracker();
    run(
        &db,
        "CALL drevo.embed.fastrp.write({dimension: 128, randomSeed: 1, writeProperty: 'fastrp'}) \
         YIELD nodesWritten RETURN nodesWritten",
    );
    let names = |source: &str| -> Vec<String> {
        run(&db, source).rows.iter().map(|r| name(&r[0])).collect()
    };
    let near = names(
        "MATCH (q:Ticket {name: 'C4'}) \
         CALL drevo.vector.query('Ticket', 'fastrp', q.fastrp, 4) YIELD node, score \
         RETURN node ORDER BY score DESC",
    );
    assert_eq!(near[0], "C4");
    assert!(near.iter().all(|n| team(n) == "C"), "{near:?}");
    run(
        &db,
        "CREATE VECTOR INDEX ticketStructure FOR (t:Ticket) ON (t.fastrp)",
    );
    let named = names(
        "MATCH (q:Ticket {name: 'C4'}) \
         CALL db.index.vector.queryNodes('ticketStructure', 4, q.fastrp) YIELD node, score \
         RETURN node ORDER BY score DESC",
    );
    assert_eq!(named, near);
}

#[test]
fn a_second_write_replaces_the_vectors() {
    let db = tracker();
    let write = |seed: u64| {
        run(
            &db,
            &format!(
                "CALL drevo.embed.fastrp.write({{dimension: 8, randomSeed: {seed}, \
                 writeProperty: 'v'}}) YIELD nodesWritten RETURN nodesWritten"
            ),
        );
        let r = run(&db, "MATCH (t:Ticket {name: 'A1'}) RETURN t.v");
        vector(&r.rows[0][0])
    };
    let first = write(1);
    let second = write(2);
    assert_ne!(first, second);
    assert_eq!(second, embed(&db, "{dimension: 8, randomSeed: 2}")["A1"]);
}

#[test]
fn a_bad_config_names_the_key() {
    let db = tracker();
    let stream = "drevo.embed.fastrp";
    let write = "drevo.embed.fastrp.write";
    let call = |config: &str| format!("CALL drevo.embed.fastrp({config}) YIELD node RETURN node");
    for (config, needle) in [
        ("'x'", "the config must be a map"),
        ("{dimension: 0}", "dimension must be an integer"),
        ("{dimension: 'big'}", "dimension must be an integer"),
        (
            "{iterationWeights: []}",
            "iterationWeights must be a non-empty list of numbers",
        ),
        (
            "{iterationWeights: ['a']}",
            "iterationWeights must be a non-empty list of numbers",
        ),
        (
            "{normalizationStrength: 'x'}",
            "normalizationStrength must be a number",
        ),
        (
            "{nodeSelfInfluence: 'x'}",
            "nodeSelfInfluence must be a number",
        ),
        ("{randomSeed: 1.5}", "randomSeed must be an integer"),
        ("{direction: 'up'}", "direction must be"),
        ("{labels: 'Ticket'}", "labels must be a list of strings"),
        (
            "{featureProperties: 'points'}",
            "featureProperties must be a list of strings",
        ),
        ("{writeProperty: 'v'}", "unknown config key `writeProperty`"),
        ("{colour: 1}", "unknown config key `colour`"),
    ] {
        let message = invalid_call(&db, &call(config), stream);
        assert!(message.contains(needle), "{config}: {message}");
    }
    let message = invalid_call(
        &db,
        "CALL drevo.embed.fastrp.write({dimension: 8}) YIELD nodesWritten RETURN nodesWritten",
        write,
    );
    assert!(message.contains("writeProperty"), "{message}");
    let message = invalid_call(
        &db,
        "CALL drevo.embed.fastrp.write({writeProperty: ''}) YIELD nodesWritten RETURN nodesWritten",
        write,
    );
    assert!(message.contains("writeProperty"), "{message}");
}

#[test]
fn a_feature_property_that_is_not_a_number_is_refused() {
    let db = tracker();
    let message = invalid_call(
        &db,
        "CALL drevo.embed.fastrp({labels: ['Ticket'], featureProperties: ['name']}) \
         YIELD node RETURN node",
        "drevo.embed.fastrp",
    );
    assert!(message.contains("featureProperties"), "{message}");
    assert!(message.contains("name"), "{message}");
}
