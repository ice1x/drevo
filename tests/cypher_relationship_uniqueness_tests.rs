//! One relationship is bound at most once in the result of one MATCH.
//!
//! Cypher does not let the same relationship be traversed twice in a given
//! MATCH result, whatever the direction; nodes may repeat. So a co-author
//! query never pairs an author with themselves, and a friend-of-friend query
//! never walks back over the edge it came by. The rule holds for every
//! relationship of the clause: fixed hops, variable-length hops and the
//! comma-separated patterns of one MATCH. Two MATCH clauses are independent.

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

/// Ann and Bob wrote P1 together; Cy wrote P2 alone.
fn papers() -> NativeGraph {
    let db = NativeGraph::new();
    run(
        "CREATE (:Person {name: 'Ann'})-[:WROTE]->(:Paper {title: 'P1'})\
         <-[:WROTE]-(:Person {name: 'Bob'}), \
         (:Person {name: 'Cy'})-[:WROTE]->(:Paper {title: 'P2'})",
        &db,
    );
    db
}

/// Ann knows Bob, Bob knows Cy: a chain of two relationships.
fn chain() -> NativeGraph {
    let db = NativeGraph::new();
    run(
        "CREATE (:Person {name: 'Ann'})-[:KNOWS]->(:Person {name: 'Bob'})\
         -[:KNOWS]->(:Person {name: 'Cy'})",
        &db,
    );
    db
}

#[test]
fn a_co_author_query_does_not_pair_an_author_with_themselves() {
    let db = papers();
    assert_eq!(
        rows(
            "MATCH (a:Person)-[:WROTE]->(p)<-[:WROTE]-(b:Person) \
             RETURN a.name, b.name ORDER BY a.name, b.name",
            &db
        ),
        vec![vec![s("Ann"), s("Bob")], vec![s("Bob"), s("Ann")]]
    );
}

#[test]
fn a_sole_author_has_no_co_author() {
    let db = papers();
    assert_eq!(
        rows(
            "MATCH (a:Person {name: 'Cy'})-[:WROTE]->(p)<-[:WROTE]-(b:Person) RETURN b.name",
            &db
        ),
        Vec::<Vec<Value>>::new()
    );
}

#[test]
fn a_friend_of_a_friend_is_not_the_person_they_started_from() {
    let db = chain();
    assert_eq!(
        rows(
            "MATCH (a:Person {name: 'Ann'})-[:KNOWS]-(b)-[:KNOWS]-(c) RETURN c.name",
            &db
        ),
        vec![vec![s("Cy")]]
    );
}

#[test]
fn two_undirected_hops_never_bind_one_relationship_twice() {
    let db = chain();
    assert_eq!(
        rows(
            "MATCH (a)-[r1:KNOWS]-(b)-[r2:KNOWS]-(c) RETURN count(*) AS paths, \
             count(CASE WHEN id(r1) = id(r2) THEN 1 END) AS same",
            &db
        ),
        vec![vec![i(2), i(0)]]
    );
}

#[test]
fn two_hops_out_of_one_node_use_two_relationships() {
    let db = papers();
    // Every paper has at most two authors, and no author wrote two papers.
    assert_eq!(
        rows(
            "MATCH (x)<-[r1:WROTE]-(a:Person)-[r2:WROTE]->(y) RETURN count(*)",
            &db
        ),
        vec![vec![i(0)]]
    );
}

#[test]
fn a_named_path_does_not_walk_back_over_its_own_relationship() {
    let db = chain();
    assert_eq!(
        rows(
            "MATCH p = (a:Person {name: 'Ann'})-[:KNOWS]-(b)-[:KNOWS]-(c) \
             RETURN [n IN nodes(p) | n.name]",
            &db
        ),
        vec![vec![Value::List(vec![s("Ann"), s("Bob"), s("Cy")])]]
    );
}

#[test]
fn a_fixed_hop_and_a_variable_length_hop_share_no_relationship() {
    let db = chain();
    assert_eq!(
        rows(
            "MATCH (a:Person {name: 'Ann'})-[:KNOWS]-(b)-[:KNOWS*1..2]-(x) \
             RETURN x.name ORDER BY x.name",
            &db
        ),
        vec![vec![s("Cy")]]
    );
}

#[test]
fn the_patterns_of_one_match_share_no_relationship() {
    let db = chain();
    // Two relationships: two ordered pairs of different ones.
    assert_eq!(
        rows(
            "MATCH (a)-[r1:KNOWS]->(b), (x)-[r2:KNOWS]->(y) RETURN count(*)",
            &db
        ),
        vec![vec![i(2)]]
    );
    assert_eq!(
        rows(
            "MATCH (a)-[r1:KNOWS]-(b), (b)-[r2:KNOWS]-(c) RETURN count(*)",
            &db
        ),
        vec![vec![i(2)]]
    );
}

#[test]
fn two_match_clauses_are_independent() {
    let db = chain();
    // Guard: passes today and must keep passing. The second MATCH may bind
    // the relationship the first one bound.
    assert_eq!(
        rows(
            "MATCH (a)-[r1:KNOWS]-(b) MATCH (b)-[r2:KNOWS]-(c) RETURN count(*)",
            &db
        ),
        vec![vec![i(6)]]
    );
}

#[test]
fn a_node_may_repeat_in_one_match() {
    let db = NativeGraph::new();
    // Guard: passes today. A triangle walked all the way round ends at its
    // start: three different relationships, one node twice.
    run(
        "CREATE (a:N {k: 1})-[:R]->(b:N {k: 2})-[:R]->(c:N {k: 3})-[:R]->(a)",
        &db,
    );
    assert_eq!(
        rows(
            "MATCH (a:N {k: 1})-[:R]->(b)-[:R]->(c)-[:R]->(d) RETURN d.k",
            &db
        ),
        vec![vec![i(1)]]
    );
}

#[test]
fn a_relationship_variable_written_twice_matches_nothing() {
    let db = chain();
    assert_eq!(
        rows("MATCH (a)-[r]-(b)-[r]-(c) RETURN count(*)", &db),
        vec![vec![i(0)]]
    );
    assert_eq!(
        rows("MATCH (a)-[r]->(b), (c)-[r]->(d) RETURN count(*)", &db),
        vec![vec![i(0)]]
    );
}

#[test]
fn an_optional_match_keeps_the_rule_and_its_null_row() {
    let db = papers();
    assert_eq!(
        rows(
            "MATCH (a:Person {name: 'Cy'}) \
             OPTIONAL MATCH (a)-[:WROTE]->(p)<-[:WROTE]-(b:Person) RETURN a.name, b.name",
            &db
        ),
        vec![vec![s("Cy"), Value::Null]]
    );
}

#[test]
fn a_pattern_inside_an_expression_is_a_match_of_its_own() {
    let db = papers();
    // Its two relationships differ from each other.
    assert_eq!(
        rows(
            "MATCH (a:Person {name: 'Ann'}) \
             RETURN [(a)-[:WROTE]->(p)<-[:WROTE]-(b) | b.name], \
             COUNT { (a)-[:WROTE]->(p)<-[:WROTE]-(b) }",
            &db
        ),
        vec![vec![Value::List(vec![s("Bob")]), i(1)]]
    );
    assert_eq!(
        rows(
            "MATCH (a:Person) WHERE EXISTS { (a)-[:WROTE]->(p)<-[:WROTE]-(b) } \
             RETURN a.name ORDER BY a.name",
            &db
        ),
        vec![vec![s("Ann")], vec![s("Bob")]]
    );
    assert_eq!(
        rows(
            "MATCH (a:Person) WHERE (a)-[:WROTE]->()<-[:WROTE]-() RETURN a.name ORDER BY a.name",
            &db
        ),
        vec![vec![s("Ann")], vec![s("Bob")]]
    );
}

#[test]
fn a_pattern_inside_an_expression_may_bind_what_the_match_bound() {
    let db = chain();
    // Guard: passes today. The predicate walks the relationship the MATCH
    // itself bound a step earlier.
    assert_eq!(
        rows(
            "MATCH (a)-[:KNOWS]->(b)-[:KNOWS]->(c) WHERE (a)-[:KNOWS]->(b) \
             RETURN a.name, size([(a)-[:KNOWS]->(x) | x]), COUNT { (b)-[:KNOWS]->(c) }",
            &db
        ),
        vec![vec![s("Ann"), i(1), i(1)]]
    );
    assert_eq!(
        rows(
            "MATCH (a)-[:KNOWS]->(b)-[:KNOWS]->(c WHERE EXISTS { (a)-[:KNOWS]->(b) }) \
             RETURN c.name",
            &db
        ),
        vec![vec![s("Cy")]]
    );
}

#[test]
fn one_relationship_pattern_behaves_as_before() {
    let db = chain();
    // Guard: passes today and must keep passing.
    assert_eq!(
        rows("MATCH (a)-[:KNOWS]-(b) RETURN count(*)", &db),
        vec![vec![i(4)]]
    );
    assert_eq!(
        rows(
            "MATCH (a:Person {name: 'Ann'})-[:KNOWS*1..3]-(x) RETURN x.name ORDER BY x.name",
            &db
        ),
        vec![vec![s("Bob")], vec![s("Cy")]]
    );
    assert_eq!(
        rows("MATCH (a), (b) RETURN count(*)", &db),
        vec![vec![i(9)]]
    );
}
