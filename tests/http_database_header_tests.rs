//! The `X-Drevo-Database` header: the Web UI sends it with every API call
//! to say which database its picker has selected. The server runs the call
//! on that database: `POST /cypher`, the exports, the imports and the REST
//! graph routes. `?db=<name>` says the same where a header cannot be set (a
//! download link). No header means the default database; a name that is no
//! database is a 404.

#![cfg(feature = "http")]

use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use drevo::native_api::{build_native_router, NativeApiState};
use drevo::native_service::NativeService;
use http_body_util::BodyExt;
use serde_json::{json, Value};
use tower::ServiceExt;

/// Send a request, with the database header when `database` names one.
async fn send(
    app: &axum::Router,
    method: &str,
    uri: &str,
    database: Option<&str>,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let mut req = Request::builder().method(method).uri(uri);
    if let Some(name) = database {
        req = req.header("X-Drevo-Database", name);
    }
    let req = match body {
        Some(value) => req
            .header("content-type", "application/json")
            .body(Body::from(serde_json::to_vec(&value).expect("serialize"))),
        None => req.body(Body::empty()),
    }
    .expect("build request");
    let response = app.clone().oneshot(req).await.expect("router response");
    let status = response.status();
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("collect body")
        .to_bytes();
    let value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, value)
}

/// An app with the database `languages` next to the default.
async fn app() -> axum::Router {
    let app = build_native_router(NativeApiState::new(Arc::new(NativeService::in_memory())));
    let (status, body) = send(
        &app,
        "POST",
        "/databases",
        None,
        Some(json!({ "name": "languages" })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    app
}

/// How many nodes the database holds, asked with `USE` so the answer does
/// not depend on the header.
async fn count(app: &axum::Router, database: &str) -> Value {
    let query = format!("USE {database} MATCH (n) RETURN count(n) AS c");
    let (status, body) = send(
        app,
        "POST",
        "/cypher",
        None,
        Some(json!({ "query": query })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body["rows"][0][0].clone()
}

#[tokio::test]
async fn cypher_runs_on_the_database_the_header_names() {
    let app = app().await;
    let (status, body) = send(
        &app,
        "POST",
        "/cypher",
        Some("languages"),
        Some(json!({ "query": "CREATE (:Marker {id: 'probe'})" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        count(&app, "languages").await,
        json!(1),
        "the selected database"
    );
    assert_eq!(count(&app, "drevo").await, json!(0), "the default database");
}

#[tokio::test]
async fn the_graph_export_reads_the_database_the_header_names() {
    let app = app().await;
    let (status, body) = send(
        &app,
        "POST",
        "/cypher",
        None,
        Some(json!({ "query": "USE languages CREATE (:Language {name: 'Latin'})" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let (status, body) = send(&app, "GET", "/export/json", Some("languages"), None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let nodes = body["nodes"].as_array().map_or(0, Vec::len);
    assert_eq!(nodes, 1, "the export of the selected database: {body}");
}

#[tokio::test]
async fn a_header_naming_no_database_is_404() {
    let app = app().await;
    let (status, body) = send(
        &app,
        "POST",
        "/cypher",
        Some("ghost"),
        Some(json!({ "query": "CREATE (:Marker)" })),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(count(&app, "drevo").await, json!(0));
}

/// The number of `:Language` nodes the database holds.
async fn languages(app: &axum::Router, database: &str) -> Value {
    let query = format!("USE {database} MATCH (n:Language) RETURN count(n) AS c");
    let (status, body) = send(
        app,
        "POST",
        "/cypher",
        None,
        Some(json!({ "query": query })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body["rows"][0][0].clone()
}

/// `languages` with one `:Language` node, the default database with none.
async fn app_with_latin() -> axum::Router {
    let app = app().await;
    let (status, body) = send(
        &app,
        "POST",
        "/cypher",
        None,
        Some(json!({ "query": "USE languages CREATE (:Language {name: 'Latin'})" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    app
}

/// Send a request and return the status and the body as text.
async fn send_text(app: &axum::Router, uri: &str, database: Option<&str>) -> (StatusCode, String) {
    let mut req = Request::builder().method("GET").uri(uri);
    if let Some(name) = database {
        req = req.header("X-Drevo-Database", name);
    }
    let response = app
        .clone()
        .oneshot(req.body(Body::empty()).expect("build request"))
        .await
        .expect("router response");
    let status = response.status();
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("collect body")
        .to_bytes();
    (status, String::from_utf8_lossy(&bytes).into_owned())
}

#[tokio::test]
async fn without_a_header_the_default_database_is_used() {
    let app = app_with_latin().await;
    let (status, body) = send(&app, "GET", "/export/json", None, None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["nodes"].as_array().map_or(0, Vec::len), 0, "{body}");
    let (status, body) = send(
        &app,
        "POST",
        "/cypher",
        None,
        Some(json!({ "query": "CREATE (:Marker)" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(count(&app, "drevo").await, json!(1));
    assert_eq!(count(&app, "languages").await, json!(1));
}

#[tokio::test]
async fn the_overview_reads_the_database_the_header_names() {
    let app = app_with_latin().await;
    let (status, body) = send(&app, "GET", "/export/overview", Some("languages"), None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body.to_string().contains("Latin"), "{body}");
    let (_, body) = send(&app, "GET", "/export/overview", None, None).await;
    assert!(!body.to_string().contains("Latin"), "{body}");
}

#[tokio::test]
async fn the_graphml_download_exports_the_database_it_names() {
    let app = app_with_latin().await;
    let (status, xml) = send_text(&app, "/export/graphml?db=languages", None).await;
    assert_eq!(status, StatusCode::OK, "{xml}");
    assert!(xml.contains("Latin"), "{xml}");
    let (status, xml) = send_text(&app, "/export/graphml", Some("languages")).await;
    assert_eq!(status, StatusCode::OK, "{xml}");
    assert!(xml.contains("Latin"), "{xml}");
    let (_, xml) = send_text(&app, "/export/graphml", None).await;
    assert!(!xml.contains("Latin"), "{xml}");
    let (status, _) = send_text(&app, "/export/graphml?db=ghost", None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn the_rest_graph_routes_follow_the_header() {
    let app = app().await;
    let node = json!({
        "kind": "Language",
        "title": "Old Norse",
        "body": "the language of the sagas",
        "body_html": "<p>the language of the sagas</p>",
        "properties": {}
    });
    let (status, created) = send(&app, "POST", "/nodes", Some("languages"), Some(node)).await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let id = created["id"].as_u64().expect("the new node's id");
    assert_eq!(count(&app, "languages").await, json!(1));
    assert_eq!(count(&app, "drevo").await, json!(0));
    let (status, body) = send(
        &app,
        "GET",
        &format!("/nodes/{id}"),
        Some("languages"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["title"], json!("Old Norse"), "{body}");
    let (status, body) = send(&app, "GET", "/nodes?kind=Language", Some("languages"), None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["nodes"].as_array().map_or(0, Vec::len), 1, "{body}");
    let (_, body) = send(&app, "GET", "/nodes?kind=Language", None, None).await;
    assert_eq!(body["nodes"].as_array().map_or(0, Vec::len), 0, "{body}");
}

#[tokio::test]
async fn a_json_import_goes_to_the_database_the_header_names() {
    let source = app_with_latin().await;
    let (status, dump) = send(&source, "GET", "/export/json", Some("languages"), None).await;
    assert_eq!(status, StatusCode::OK, "{dump}");
    let target = app().await;
    let (status, body) = send(
        &target,
        "POST",
        "/import/json",
        Some("languages"),
        Some(json!({ "dump": dump.to_string() })),
    )
    .await;
    assert!(status.is_success(), "{status}: {body}");
    assert_eq!(languages(&target, "languages").await, json!(1));
    assert_eq!(languages(&target, "drevo").await, json!(0));
}

#[tokio::test]
async fn the_header_and_the_body_must_agree() {
    let app = app().await;
    let (status, body) = send(
        &app,
        "POST",
        "/cypher",
        Some("languages"),
        Some(json!({ "query": "CREATE (:Marker)", "database": "drevo" })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(
        body["error"],
        json!("the header X-Drevo-Database names database 'languages' but the body names 'drevo'"),
        "{body}"
    );
    let (status, body) = send(
        &app,
        "POST",
        "/cypher",
        Some("languages"),
        Some(json!({ "query": "CREATE (:Marker)", "database": "languages" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        (count(&app, "languages").await, count(&app, "drevo").await),
        (json!(1), json!(0))
    );
}

#[tokio::test]
async fn the_header_and_use_must_agree() {
    let app = app().await;
    let (status, body) = send(
        &app,
        "POST",
        "/cypher",
        Some("languages"),
        Some(json!({ "query": "USE drevo CREATE (:Marker)" })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(
        body["error"],
        json!("the request names database 'languages' but its statement says USE drevo"),
        "{body}"
    );
    assert_eq!(
        (count(&app, "languages").await, count(&app, "drevo").await),
        (json!(0), json!(0))
    );
    let (status, body) = send(
        &app,
        "POST",
        "/cypher",
        Some("languages"),
        Some(json!({ "query": "USE languages CREATE (:Marker)" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(count(&app, "languages").await, json!(1));
}

#[tokio::test]
async fn the_header_and_the_query_parameter_must_agree() {
    let app = app_with_latin().await;
    let (status, body) = send(
        &app,
        "GET",
        "/export/json?db=drevo",
        Some("languages"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(
        body["error"],
        json!("the header X-Drevo-Database names database 'languages' but ?db= names 'drevo'"),
        "{body}"
    );
    let (status, _) = send(
        &app,
        "GET",
        "/export/json?db=languages",
        Some("languages"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
}

#[tokio::test]
async fn routes_of_the_server_ignore_the_header() {
    // A picker still naming a database that was dropped must not lock the
    // Web UI out of the server's own routes.
    let app = app().await;
    for uri in ["/status", "/databases", "/health"] {
        let (status, body) = send(&app, "GET", uri, Some("ghost"), None).await;
        assert_eq!(status, StatusCode::OK, "{uri}: {body}");
    }
    let (status, body) = send(&app, "GET", "/export/json", Some("ghost"), None).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(body["error"], json!("database 'ghost' not found"), "{body}");
}

#[cfg(feature = "auth")]
mod with_logins {
    use std::sync::Arc;

    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use drevo::native_api::{build_native_router, NativeApiState};
    use drevo::native_service::NativeService;
    use drevo::security::Security;
    use drevo_auth::catalog::MemoryStore;
    use drevo_auth::users::{AuthManager, NewUser};
    use tower::ServiceExt;

    async fn call(
        app: &axum::Router,
        users: &AuthManager,
        user: &str,
        method: &str,
        uri: &str,
        database: Option<&str>,
        body: Option<serde_json::Value>,
    ) -> StatusCode {
        let token = users.issue_session(user).unwrap();
        let mut req = Request::builder()
            .method(method)
            .uri(uri)
            .header("authorization", format!("Bearer {token}"));
        if let Some(name) = database {
            req = req.header("X-Drevo-Database", name);
        }
        let req = match body {
            Some(b) => req
                .header("content-type", "application/json")
                .body(Body::from(b.to_string())),
            None => req.body(Body::empty()),
        }
        .unwrap();
        app.clone().oneshot(req).await.unwrap().status()
    }

    #[tokio::test]
    async fn the_route_privileges_are_checked_on_the_database_the_header_names() {
        let users = Arc::new(AuthManager::open(Arc::new(MemoryStore::new())).unwrap());
        for (name, role) in [("admin", "admin"), ("rita", "reader")] {
            users
                .create_user(NewUser::new(name, "long-password").change_required(false))
                .unwrap();
            users.grant_role(role, name).unwrap();
        }
        let app = build_native_router(
            NativeApiState::new(Arc::new(NativeService::in_memory()))
                .with_security(Security::new(Arc::clone(&users))),
        );
        let admin = |q: &'static str| {
            let (app, users) = (app.clone(), Arc::clone(&users));
            async move {
                let status = call(
                    &app,
                    &users,
                    "admin",
                    "POST",
                    "/cypher",
                    None,
                    Some(serde_json::json!({ "query": q })),
                )
                .await;
                assert_eq!(status, StatusCode::OK, "{q}");
            }
        };
        admin("CREATE DATABASE erp").await;
        // A reader reads every database, the default and erp.
        for database in [None, Some("erp")] {
            let status = call(&app, &users, "rita", "GET", "/export/json", database, None).await;
            assert_eq!(status, StatusCode::OK, "{database:?}");
        }
        admin("DENY ACCESS ON DATABASE erp TO reader").await;
        let status = call(
            &app,
            &users,
            "rita",
            "GET",
            "/export/json",
            Some("erp"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "erp after DENY ACCESS");
        let status = call(&app, &users, "rita", "GET", "/export/json", None, None).await;
        assert_eq!(status, StatusCode::OK, "the default database");
    }
}
