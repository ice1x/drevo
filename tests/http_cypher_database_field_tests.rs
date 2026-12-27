//! `POST /cypher` and the database a request names in its body (issue #896).
//!
//! A body may say which database the statement runs on with `database` (or
//! its short form `db`, as `POST /rag/context` spells it). A field the
//! endpoint does not know is refused, so a misspelt or unsupported field can
//! never send a statement to another database than the client meant.

#![cfg(feature = "http")]

use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use drevo::native_api::{build_native_router, NativeApiState};
use drevo::native_service::NativeService;
use http_body_util::BodyExt;
use serde_json::{json, Value};
use tower::ServiceExt;

fn make_app() -> axum::Router {
    let db = Arc::new(NativeService::in_memory());
    build_native_router(NativeApiState::new(db))
}

/// Send `body` as JSON and return the status with the response text.
async fn send(app: &axum::Router, method: &str, uri: &str, body: Value) -> (StatusCode, String) {
    let req = Request::builder()
        .method(method)
        .uri(uri)
        .header("content-type", "application/json")
        .body(Body::from(serde_json::to_vec(&body).expect("serialize")))
        .expect("build request");
    let response = app.clone().oneshot(req).await.expect("router response");
    let status = response.status();
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("collect body")
        .to_bytes();
    (status, String::from_utf8_lossy(&bytes).into_owned())
}

/// `POST /cypher` with `body`; the status and the response text.
async fn cypher(app: &axum::Router, body: Value) -> (StatusCode, String) {
    send(app, "POST", "/cypher", body).await
}

/// The rows of a successful `POST /cypher`.
async fn rows(app: &axum::Router, body: Value) -> Value {
    let (status, text) = cypher(app, body).await;
    assert_eq!(status, StatusCode::OK, "body: {text}");
    let value: Value = serde_json::from_str(&text).expect("json body");
    value["rows"].clone()
}

/// An app with the databases `languages` and `other` next to the default.
async fn app_with_databases() -> axum::Router {
    let app = make_app();
    for name in ["languages", "other"] {
        let (status, text) = send(&app, "POST", "/databases", json!({ "name": name })).await;
        assert_eq!(status, StatusCode::CREATED, "body: {text}");
    }
    app
}

const COUNT: &str = "MATCH (n) RETURN count(n) AS c";

#[tokio::test]
async fn the_database_field_sends_a_write_to_that_database() {
    let app = app_with_databases().await;
    let (status, text) = cypher(
        &app,
        json!({ "database": "languages", "query": "CREATE (m:Marker {id: 'probe'})" }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "body: {text}");

    // The default database and the third one are untouched.
    assert_eq!(rows(&app, json!({ "query": COUNT })).await, json!([[0]]));
    assert_eq!(
        rows(&app, json!({ "query": format!("USE other {COUNT}") })).await,
        json!([[0]])
    );
    // The named one has the node, read back both ways.
    assert_eq!(
        rows(&app, json!({ "query": format!("USE languages {COUNT}") })).await,
        json!([[1]])
    );
    assert_eq!(
        rows(&app, json!({ "database": "languages", "query": COUNT })).await,
        json!([[1]])
    );
}

#[tokio::test]
async fn db_is_a_short_form_of_database() {
    let app = app_with_databases().await;
    let (status, text) = cypher(
        &app,
        json!({ "db": "languages", "query": "CREATE (:Marker)" }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "body: {text}");
    assert_eq!(rows(&app, json!({ "query": COUNT })).await, json!([[0]]));
    assert_eq!(
        rows(&app, json!({ "db": "languages", "query": COUNT })).await,
        json!([[1]])
    );
}

#[tokio::test]
async fn naming_the_default_database_is_the_same_as_naming_none() {
    let app = app_with_databases().await;
    let (status, text) = cypher(
        &app,
        json!({ "database": "drevo", "query": "CREATE (:Marker)" }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "body: {text}");
    assert_eq!(rows(&app, json!({ "query": COUNT })).await, json!([[1]]));
    // An absent value is no choice either.
    assert_eq!(
        rows(&app, json!({ "database": null, "query": COUNT })).await,
        json!([[1]])
    );
}

#[tokio::test]
async fn an_unknown_database_is_404_and_nothing_is_written() {
    let app = app_with_databases().await;
    let (status, text) = cypher(
        &app,
        json!({ "database": "ghost", "query": "CREATE (:Marker)" }),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "body: {text}");
    assert!(
        text.contains("ghost"),
        "the error names the database: {text}"
    );
    assert_eq!(rows(&app, json!({ "query": COUNT })).await, json!([[0]]));
}

#[tokio::test]
async fn a_database_that_is_not_a_string_is_400() {
    let app = app_with_databases().await;
    let (status, text) = cypher(&app, json!({ "database": 7, "query": "CREATE (:Marker)" })).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "body: {text}");
    assert_eq!(rows(&app, json!({ "query": COUNT })).await, json!([[0]]));
}

#[tokio::test]
async fn database_and_db_together_are_400() {
    let app = app_with_databases().await;
    let (status, text) = cypher(
        &app,
        json!({ "database": "languages", "db": "other", "query": "CREATE (:Marker)" }),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "body: {text}");
    for name in ["languages", "other"] {
        assert_eq!(
            rows(&app, json!({ "query": format!("USE {name} {COUNT}") })).await,
            json!([[0]])
        );
    }
}

#[tokio::test]
async fn a_use_clause_for_another_database_is_400() {
    let app = app_with_databases().await;
    let (status, text) = cypher(
        &app,
        json!({ "database": "languages", "query": "USE other CREATE (:Marker)" }),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "body: {text}");
    assert!(
        text.contains("languages") && text.contains("other"),
        "the error names both databases: {text}"
    );
    for name in ["languages", "other"] {
        assert_eq!(
            rows(&app, json!({ "query": format!("USE {name} {COUNT}") })).await,
            json!([[0]])
        );
    }
}

#[tokio::test]
async fn a_use_clause_for_the_same_database_runs() {
    let app = app_with_databases().await;
    let (status, text) = cypher(
        &app,
        json!({ "database": "languages", "query": "USE languages CREATE (:Marker)" }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "body: {text}");
    assert_eq!(
        rows(&app, json!({ "database": "languages", "query": COUNT })).await,
        json!([[1]])
    );
}

#[tokio::test]
async fn show_databases_runs_whatever_database_is_named() {
    let app = app_with_databases().await;
    let listed = rows(
        &app,
        json!({ "database": "languages", "query": "SHOW DATABASES" }),
    )
    .await;
    assert_eq!(
        listed,
        json!([
            ["drevo", "read-write"],
            ["languages", "read-write"],
            ["other", "read-write"]
        ])
    );
    // But a database that does not exist is still an error.
    let (status, text) = cypher(
        &app,
        json!({ "database": "ghost", "query": "SHOW DATABASES" }),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "body: {text}");
}

#[tokio::test]
async fn read_access_holds_on_a_named_database() {
    let app = app_with_databases().await;
    let (status, text) = cypher(
        &app,
        json!({ "database": "languages", "access": "read", "query": "CREATE (:Marker)" }),
    )
    .await;
    assert_ne!(status, StatusCode::OK, "body: {text}");
    assert_eq!(
        rows(&app, json!({ "database": "languages", "query": COUNT })).await,
        json!([[0]])
    );
}

#[tokio::test]
async fn params_and_timeout_reach_a_named_database() {
    let app = app_with_databases().await;
    let created = rows(
        &app,
        json!({
            "database": "languages",
            "query": "CREATE (m:Marker {id: $id}) RETURN m.id",
            "params": { "id": "probe" },
            "timeout_ms": 5000
        }),
    )
    .await;
    assert_eq!(created, json!([["probe"]]));
}

#[tokio::test]
async fn an_unknown_field_is_400_and_nothing_runs() {
    let app = app_with_databases().await;
    for field in ["databse", "parameters", "graph"] {
        let mut body = json!({ "query": "CREATE (:Marker)" });
        body[field] = json!("languages");
        let (status, text) = cypher(&app, body).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{field}: {text}");
        assert!(
            text.contains(field),
            "the error names the unknown field {field}: {text}"
        );
        assert!(
            text.contains("database"),
            "the error lists the accepted fields: {text}"
        );
    }
    for name in ["drevo", "languages", "other"] {
        assert_eq!(
            rows(&app, json!({ "query": format!("USE {name} {COUNT}") })).await,
            json!([[0]])
        );
    }
}

#[tokio::test]
async fn the_known_fields_still_work_without_a_database() {
    let app = make_app();
    let returned = rows(
        &app,
        json!({ "query": "RETURN $x AS x", "params": { "x": 1 }, "timeout_ms": 0, "access": "read" }),
    )
    .await;
    assert_eq!(returned, json!([[1]]));
}
