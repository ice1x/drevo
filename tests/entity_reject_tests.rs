//! Rejected entity pairs: a reviewer says "these two are not the same thing"
//! once, and the pair stops coming back.
//!
//! - `CALL drevo.entity.reject(a, b) YIELD a, b, created` records the
//!   decision as one `NOT_SAME_AS` relationship between the two nodes.
//! - `CALL drevo.entity.candidates(label, config)` leaves a rejected pair
//!   out.
//! - `CALL drevo.entity.merge(keepId, dropIds, config)` refuses to fold two
//!   nodes of a rejected pair together unless `force` is set.
//!
//! The fixture is a literature knowledge base with two writers called
//! Tolstoy: «Л. Н. Толстой» and «Лев Толстой» are one man, «А. К. Толстой»
//! is another.

use std::collections::HashMap;

use drevo::cypher::executor::{Access, ExecError, ExecResult, Value};
use drevo::cypher::parser::parse;
use drevo::native_service::NativeService;

const LEV: &str = "Л. Н. Толстой";
const LEV_FULL: &str = "Лев Толстой";
const ALEKSEY: &str = "А. К. Толстой";

/// Every pair of the label, whatever its score.
const ALL_PAIRS: &str = "{blocking: 'none', threshold: 0.0}";

fn run(svc: &NativeService, q: &str) -> Result<ExecResult, ExecError> {
    svc.execute(&parse(q).expect("parse"), HashMap::new())
}

fn run_ok(svc: &NativeService, q: &str) -> ExecResult {
    run(svc, q).unwrap_or_else(|e| panic!("execute `{q}`: {e:?}"))
}

/// The `InvalidProcedureCall` message `q` fails with.
fn invalid_call(svc: &NativeService, q: &str) -> String {
    match run(svc, q) {
        Err(ExecError::InvalidProcedureCall { message, .. }) => message,
        other => panic!("`{q}`: expected InvalidProcedureCall, got {other:?}"),
    }
}

fn int(svc: &NativeService, q: &str) -> i64 {
    match run_ok(svc, q).rows.first().and_then(|r| r.first()) {
        Some(Value::Integer(n)) => *n,
        other => panic!("`{q}`: expected an integer, got {other:?}"),
    }
}

fn string(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        other => panic!("expected a string, got {other:?}"),
    }
}

/// Three entities of type PERSON, created in the order of the constants.
fn tolstoys() -> NativeService {
    let svc = NativeService::in_memory();
    for (name, description) in [
        (LEV, "author of War and Peace"),
        (LEV_FULL, "novelist"),
        (ALEKSEY, "poet and playwright"),
    ] {
        run_ok(
            &svc,
            &format!(
                "CALL drevo.memory.rememberEntity(null, '{name}', 'PERSON', '{description}') \
                 YIELD node RETURN node"
            ),
        );
    }
    svc
}

fn id(svc: &NativeService, name: &str) -> i64 {
    int(
        svc,
        &format!("MATCH (e:Entity {{name: '{name}'}}) RETURN id(e)"),
    )
}

/// The candidate pairs of the entities as `(a.name, b.name)`, sorted.
fn pairs(svc: &NativeService) -> Vec<(String, String)> {
    let mut found: Vec<(String, String)> = run_ok(
        svc,
        &format!(
            "CALL drevo.entity.candidates('Entity', {ALL_PAIRS}) YIELD a, b \
             RETURN a.name, b.name"
        ),
    )
    .rows
    .iter()
    .map(|r| (string(&r[0]), string(&r[1])))
    .collect();
    found.sort();
    found
}

fn pair(a: &str, b: &str) -> (String, String) {
    (a.to_string(), b.to_string())
}

/// Reject the pair by name; whether the call recorded a new decision.
fn reject(svc: &NativeService, a: &str, b: &str) -> bool {
    let res = run_ok(
        svc,
        &format!(
            "MATCH (x:Entity {{name: '{a}'}}), (y:Entity {{name: '{b}'}}) \
             CALL drevo.entity.reject(x, y) YIELD created RETURN created"
        ),
    );
    match res.rows.as_slice() {
        [row] => match row[0] {
            Value::Bool(created) => created,
            ref other => panic!("created must be a boolean, got {other:?}"),
        },
        rows => panic!("one row expected, got {rows:?}"),
    }
}

/// How many `NOT_SAME_AS` relationships the graph holds.
fn rejections(svc: &NativeService) -> i64 {
    int(svc, "MATCH ()-[r:NOT_SAME_AS]->() RETURN count(r)")
}

/// How many `NOT_SAME_AS` relationships join the two names, either way.
fn rejections_between(svc: &NativeService, a: &str, b: &str) -> i64 {
    int(
        svc,
        &format!(
            "MATCH (:Entity {{name: '{a}'}})-[r:NOT_SAME_AS]-(:Entity {{name: '{b}'}}) \
             RETURN count(r)"
        ),
    )
}

// ----- reject ----------------------------------------------------------------------

#[test]
fn reject_records_one_relationship_and_yields_the_pair() {
    let svc = tolstoys();
    let (lev, aleksey) = (id(&svc, LEV), id(&svc, ALEKSEY));
    let res = run_ok(
        &svc,
        &format!(
            "CALL drevo.entity.reject({lev}, {aleksey}) YIELD a, b, created \
             RETURN a.name, b.name, created"
        ),
    );
    assert_eq!(
        res.rows,
        vec![vec![
            Value::String(LEV.to_string()),
            Value::String(ALEKSEY.to_string()),
            Value::Bool(true),
        ]]
    );
    assert_eq!(rejections(&svc), 1);
    assert_eq!(rejections_between(&svc, LEV, ALEKSEY), 1);
    assert_eq!(res.stats.relationships_created, 1);
}

#[test]
fn rejecting_again_in_either_order_adds_nothing() {
    let svc = tolstoys();
    assert!(reject(&svc, LEV, ALEKSEY));
    assert!(!reject(&svc, LEV, ALEKSEY));
    assert!(!reject(&svc, ALEKSEY, LEV));
    assert_eq!(rejections(&svc), 1);
}

#[test]
fn the_pair_is_yielded_in_the_order_it_was_given() {
    let svc = tolstoys();
    let (lev, aleksey) = (id(&svc, LEV), id(&svc, ALEKSEY));
    let res = run_ok(
        &svc,
        &format!("CALL drevo.entity.reject({aleksey}, {lev}) YIELD a, b RETURN a.name, b.name"),
    );
    assert_eq!(
        res.rows,
        vec![vec![
            Value::String(ALEKSEY.to_string()),
            Value::String(LEV.to_string()),
        ]]
    );
}

#[test]
fn reject_takes_nodes_from_the_row() {
    let svc = tolstoys();
    // Both namesakes of Lev against the other writer, one call per row.
    let res = run_ok(
        &svc,
        &format!(
            "MATCH (other:Entity {{name: '{ALEKSEY}'}}) \
             MATCH (lev:Entity) WHERE lev.name IN ['{LEV}', '{LEV_FULL}'] \
             CALL drevo.entity.reject(lev, other) YIELD created \
             RETURN count(created)"
        ),
    );
    assert_eq!(res.rows[0][0], Value::Integer(2));
    assert_eq!(rejections(&svc), 2);
    assert_eq!(pairs(&svc), vec![pair(LEV, LEV_FULL)]);
}

#[test]
fn reject_refuses_what_is_not_a_pair_of_nodes() {
    let svc = tolstoys();
    let lev = id(&svc, LEV);
    assert_eq!(
        invalid_call(&svc, &format!("CALL drevo.entity.reject({lev}, {lev})")),
        format!("a and b are the same node {lev}; a rejection needs two nodes")
    );
    assert_eq!(
        invalid_call(&svc, &format!("CALL drevo.entity.reject({lev}, 987654)")),
        "no node with id 987654"
    );
    assert_eq!(
        invalid_call(&svc, &format!("CALL drevo.entity.reject(987654, {lev})")),
        "no node with id 987654"
    );
    assert_eq!(
        invalid_call(&svc, &format!("CALL drevo.entity.reject('{LEV}', {lev})")),
        "a must be a node or a node id, got String"
    );
    assert_eq!(
        invalid_call(&svc, &format!("CALL drevo.entity.reject({lev}, null)")),
        "b must be a node or a node id, got Null"
    );
    assert_eq!(
        invalid_call(&svc, &format!("CALL drevo.entity.reject({lev}, -1)")),
        "b: -1 is not a node id"
    );
    assert_eq!(rejections(&svc), 0);
}

#[test]
fn a_statement_that_fails_after_a_rejection_leaves_none() {
    let svc = tolstoys();
    let (lev, aleksey) = (id(&svc, LEV), id(&svc, ALEKSEY));
    // The first row is recorded, the second names a node that does not exist.
    let failed = run(
        &svc,
        &format!(
            "UNWIND [{aleksey}, 987654] AS other \
             CALL drevo.entity.reject({lev}, other) YIELD created RETURN created"
        ),
    );
    assert!(failed.is_err(), "{failed:?}");
    assert_eq!(rejections(&svc), 0);
}

#[test]
fn reject_is_refused_in_a_read_session() {
    let svc = tolstoys();
    let (lev, aleksey) = (id(&svc, LEV), id(&svc, ALEKSEY));
    let q = format!("CALL drevo.entity.reject({lev}, {aleksey})");
    match svc.execute_with_access(&parse(&q).unwrap(), HashMap::new(), None, Access::Read) {
        Err(ExecError::AccessMode { message }) => {
            assert!(message.contains("drevo.entity.reject"), "{message}");
        }
        other => panic!("expected an AccessMode refusal, got {other:?}"),
    }
    assert_eq!(rejections(&svc), 0);
}

// ----- candidates ------------------------------------------------------------------

#[test]
fn a_rejected_pair_is_not_a_candidate_again() {
    let svc = tolstoys();
    assert_eq!(
        pairs(&svc),
        vec![
            pair(LEV, ALEKSEY),
            pair(LEV, LEV_FULL),
            pair(LEV_FULL, ALEKSEY)
        ]
    );
    assert!(reject(&svc, LEV, ALEKSEY));
    assert_eq!(
        pairs(&svc),
        vec![pair(LEV, LEV_FULL), pair(LEV_FULL, ALEKSEY)]
    );
}

#[test]
fn a_relationship_written_by_hand_counts_in_either_direction() {
    let svc = tolstoys();
    // From the younger node to the older one: the other way round from what
    // `reject` writes.
    run_ok(
        &svc,
        &format!(
            "MATCH (a:Entity {{name: '{ALEKSEY}'}}), (b:Entity {{name: '{LEV}'}}) \
             CREATE (a)-[:NOT_SAME_AS {{by: 'editor'}}]->(b)"
        ),
    );
    assert!(!pairs(&svc).contains(&pair(LEV, ALEKSEY)));
    // The decision is known, so `reject` adds no second relationship.
    assert!(!reject(&svc, LEV, ALEKSEY));
    assert_eq!(rejections(&svc), 1);
}

#[test]
fn deleting_the_relationship_brings_the_pair_back() {
    let svc = tolstoys();
    assert!(reject(&svc, LEV, ALEKSEY));
    assert!(!pairs(&svc).contains(&pair(LEV, ALEKSEY)));
    run_ok(&svc, "MATCH ()-[r:NOT_SAME_AS]->() DELETE r");
    assert!(pairs(&svc).contains(&pair(LEV, ALEKSEY)));
}

// ----- merge -----------------------------------------------------------------------

#[test]
fn merge_refuses_a_rejected_pair_without_force() {
    let svc = tolstoys();
    let (lev, aleksey) = (id(&svc, LEV), id(&svc, ALEKSEY));
    assert!(reject(&svc, LEV, ALEKSEY));
    for (keep, drop) in [(lev, aleksey), (aleksey, lev)] {
        assert_eq!(
            invalid_call(&svc, &format!("CALL drevo.entity.merge({keep}, [{drop}])")),
            format!(
                "cannot merge node {lev} with node {aleksey}: the pair was rejected \
                 (NOT_SAME_AS); pass {{force: true}} to merge anyway"
            )
        );
    }
    assert_eq!(int(&svc, "MATCH (e:Entity) RETURN count(e)"), 3);
    assert_eq!(rejections(&svc), 1);
}

#[test]
fn merge_refuses_two_dropped_nodes_that_were_rejected() {
    let svc = tolstoys();
    let (lev, full, aleksey) = (id(&svc, LEV), id(&svc, LEV_FULL), id(&svc, ALEKSEY));
    // Folding both into «Л. Н. Толстой» would say they are one thing.
    assert!(reject(&svc, LEV_FULL, ALEKSEY));
    assert_eq!(
        invalid_call(
            &svc,
            &format!("CALL drevo.entity.merge({lev}, [{full}, {aleksey}])")
        ),
        format!(
            "cannot merge node {full} with node {aleksey}: the pair was rejected \
             (NOT_SAME_AS); pass {{force: true}} to merge anyway"
        )
    );
    assert_eq!(int(&svc, "MATCH (e:Entity) RETURN count(e)"), 3);
}

#[test]
fn merge_with_force_folds_a_rejected_pair_and_keeps_no_rejection() {
    let svc = tolstoys();
    let (lev, aleksey) = (id(&svc, LEV), id(&svc, ALEKSEY));
    assert!(reject(&svc, LEV, ALEKSEY));
    let res = run_ok(
        &svc,
        &format!(
            "CALL drevo.entity.merge({lev}, [{aleksey}], {{force: true}}) \
             YIELD merged RETURN merged"
        ),
    );
    assert_eq!(res.rows[0][0], Value::Integer(1));
    assert_eq!(int(&svc, "MATCH (e:Entity) RETURN count(e)"), 2);
    // No rejection of the kept node against itself.
    assert_eq!(rejections(&svc), 0);
}

#[test]
fn a_rejection_follows_the_kept_node_through_a_merge() {
    let svc = tolstoys();
    let (lev, full) = (id(&svc, LEV), id(&svc, LEV_FULL));
    // The reviewer compared the full spelling with the other writer, then
    // folded it into the spelling with initials.
    assert!(reject(&svc, LEV_FULL, ALEKSEY));
    run_ok(
        &svc,
        &format!("CALL drevo.entity.merge({lev}, [{full}]) YIELD merged RETURN merged"),
    );
    assert_eq!(rejections(&svc), 1);
    assert_eq!(rejections_between(&svc, LEV, ALEKSEY), 1);
    assert_eq!(pairs(&svc), Vec::<(String, String)>::new());
}

#[test]
fn two_rejections_meeting_in_a_merge_become_one() {
    let svc = tolstoys();
    let (lev, full) = (id(&svc, LEV), id(&svc, LEV_FULL));
    assert!(reject(&svc, LEV, ALEKSEY));
    // Written by hand the other way round, with a property of its own.
    run_ok(
        &svc,
        &format!(
            "MATCH (a:Entity {{name: '{ALEKSEY}'}}), (b:Entity {{name: '{LEV_FULL}'}}) \
             CREATE (a)-[:NOT_SAME_AS {{by: 'editor'}}]->(b)"
        ),
    );
    assert_eq!(rejections(&svc), 2);
    run_ok(
        &svc,
        &format!("CALL drevo.entity.merge({lev}, [{full}]) YIELD merged RETURN merged"),
    );
    assert_eq!(rejections(&svc), 1);
    assert_eq!(rejections_between(&svc, LEV, ALEKSEY), 1);
    // The kept node can be rejected against the other writer no second time.
    assert!(!reject(&svc, LEV, ALEKSEY));
}
