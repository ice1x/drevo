//! Counting per group after `OPTIONAL MATCH`, and what an aggregate says
//! where it may not stand (issue #898).
//!
//! `RETURN l.name, count(w)` groups by `l.name`. An aggregate anywhere else
//! than `RETURN`, `WITH` and the `ORDER BY` after them is an error that says
//! so, not "function call `count` is not supported".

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

fn text(s: &str) -> Value {
    Value::String(s.to_string())
}

/// Three languages; English has two words, Russian one, Latin none.
fn languages() -> NativeGraph {
    let db = NativeGraph::new();
    run(
        "CREATE (en:Language {name: 'English'}), (ru:Language {name: 'Russian'}), \
         (:Language {name: 'Latin'}), \
         (:Word {text: 'tree'})-[:IN_LANGUAGE]->(en), \
         (:Word {text: 'leaf'})-[:IN_LANGUAGE]->(en), \
         (:Word {text: 'drevo'})-[:IN_LANGUAGE]->(ru)",
        &db,
    );
    db
}

/// The statement of the issue, as written there.
const PER_LANGUAGE: &str = "MATCH (l:Language)\n\
     OPTIONAL MATCH (w:Word)-[:IN_LANGUAGE]->(l)\n\
     RETURN l.name, count(w)";

fn per_language() -> Vec<Vec<Value>> {
    vec![
        vec![text("English"), Value::Integer(2)],
        vec![text("Latin"), Value::Integer(0)],
        vec![text("Russian"), Value::Integer(1)],
    ]
}

fn sorted(mut rows: Vec<Vec<Value>>) -> Vec<Vec<Value>> {
    rows.sort_by_key(|row| format!("{row:?}"));
    rows
}

#[test]
fn count_per_group_after_optional_match() {
    let db = languages();
    let result = run(PER_LANGUAGE, &db);
    assert_eq!(result.columns, ["l.name", "count(w)"]);
    assert_eq!(sorted(result.rows), per_language());
}

#[test]
fn a_group_without_matches_counts_zero_and_collects_nothing() {
    let db = languages();
    let result = run(
        "MATCH (l:Language) OPTIONAL MATCH (w:Word)-[:IN_LANGUAGE]->(l) \
         RETURN l.name AS name, count(w) AS words, collect(w.text) AS texts ORDER BY name",
        &db,
    );
    assert_eq!(
        result.rows[1],
        [text("Latin"), Value::Integer(0), Value::List(Vec::new())]
    );
}

#[test]
fn count_per_group_sorts_by_the_count_and_by_the_group() {
    let db = languages();
    for (order, first) in [
        ("ORDER BY count(w) DESC", "English"),
        ("ORDER BY count(w), l.name", "Latin"),
        ("ORDER BY l.name DESC", "Russian"),
    ] {
        let source = format!("{PER_LANGUAGE} {order}");
        let result = run(&source, &db);
        assert_eq!(result.rows[0][0], text(first), "{order}");
        assert_eq!(sorted(result.rows), per_language(), "{order}");
    }
}

#[test]
fn count_per_group_through_with_filters_the_groups() {
    let db = languages();
    let result = run(
        "MATCH (l:Language) OPTIONAL MATCH (w:Word)-[:IN_LANGUAGE]->(l) \
         WITH l, count(w) AS words WHERE words > 0 RETURN l.name ORDER BY l.name",
        &db,
    );
    assert_eq!(result.rows, [vec![text("English")], vec![text("Russian")]]);
}

/// The error of a statement that must fail.
fn error(source: &str, db: &NativeGraph) -> String {
    match try_run(source, db) {
        Ok(result) => panic!("`{source}` should fail, returned {:?}", result.rows),
        Err(e) => e,
    }
}

#[test]
fn an_aggregate_in_where_says_where_aggregates_may_stand() {
    let db = languages();
    for source in [
        "MATCH (l:Language) WHERE count(l) > 0 RETURN l.name",
        "MATCH (l:Language) OPTIONAL MATCH (w:Word)-[:IN_LANGUAGE]->(l) WHERE count(w) > 1 RETURN l.name",
        "MATCH (l:Language) WHERE size(collect(l.name)) > 1 RETURN l.name",
        "MATCH (l:Language) WHERE sum(1) > 0 RETURN l.name",
    ] {
        let message = error(source, &db);
        assert!(
            !message.contains("is not supported"),
            "`{source}`: the function exists, the place is wrong: {message}"
        );
        assert!(
            message.contains("aggregate") && message.contains("WITH"),
            "`{source}`: the error names the rule and the way out: {message}"
        );
    }
}

#[test]
fn an_aggregate_in_set_and_in_unwind_says_the_same() {
    let db = languages();
    for source in [
        "MATCH (l:Language) SET l.total = count(l)",
        "UNWIND [1, 2] AS x UNWIND [count(x)] AS y RETURN y",
        "MATCH (l:Language) WITH l ORDER BY l.name RETURN [x IN [1, 2] | count(x)] AS c",
    ] {
        let message = error(source, &db);
        assert!(
            !message.contains("is not supported") && message.contains("aggregate"),
            "`{source}`: {message}"
        );
    }
}

#[test]
fn an_unknown_function_is_still_not_supported() {
    let db = languages();
    let message = error("MATCH (l:Language) WHERE nosuchfunction(l) RETURN l", &db);
    assert!(
        message.contains("nosuchfunction") && message.contains("is not supported"),
        "{message}"
    );
}

#[cfg(feature = "http")]
mod over_http {
    use std::sync::Arc;

    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use drevo::native_api::{build_native_router, NativeApiState};
    use drevo::native_service::NativeService;
    use http_body_util::BodyExt;
    use serde_json::{json, Value};
    use tower::ServiceExt;

    async fn post(app: &axum::Router, uri: &str, body: Value) -> (StatusCode, Value) {
        let req = Request::builder()
            .method("POST")
            .uri(uri)
            .header("content-type", "application/json")
            .body(Body::from(serde_json::to_vec(&body).expect("serialize")))
            .expect("request");
        let response = app.clone().oneshot(req).await.expect("response");
        let status = response.status();
        let bytes = response
            .into_body()
            .collect()
            .await
            .expect("body")
            .to_bytes();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    /// The request of the issue: `USE languages` on its own line, then the
    /// statement.
    #[tokio::test]
    async fn the_request_of_the_issue_returns_a_row_per_language() {
        let app = build_native_router(NativeApiState::new(Arc::new(NativeService::in_memory())));
        let (status, body) = post(&app, "/databases", json!({ "name": "languages" })).await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        let seed = "USE languages CREATE (en:Language {name: 'English'}), \
                    (:Language {name: 'Latin'}), (:Word {text: 'tree'})-[:IN_LANGUAGE]->(en)";
        let (status, body) = post(&app, "/cypher", json!({ "query": seed })).await;
        assert_eq!(status, StatusCode::OK, "{body}");

        let query = format!("USE languages\n{} ORDER BY l.name", super::PER_LANGUAGE);
        let (status, body) = post(&app, "/cypher", json!({ "query": query })).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["columns"], json!(["l.name", "count(w)"]));
        assert_eq!(body["rows"], json!([["English", 1], ["Latin", 0]]));
    }
}
