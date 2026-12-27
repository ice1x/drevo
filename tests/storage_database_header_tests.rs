//! The storage routes of the Web UI's Storage panel - `GET /storage/bloat`,
//! `POST /storage/shrink`, `GET /storage/keyspaces` - work on the database
//! the request names with `X-Drevo-Database` or `?db=`, like every other
//! per-database route; no name means the default database, and a name that
//! is no database is a 404.
#![cfg(all(feature = "http", not(target_arch = "wasm32")))]

use std::path::{Path, PathBuf};
use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use drevo::database_registry::DatabaseRegistry;
use drevo::native_api::{build_native_router, NativeApiState};
use drevo::native_service::NativeService;
use http_body_util::BodyExt;
use serde_json::{json, Value};
use tower::ServiceExt;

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
    let req = req
        .header("content-type", "application/json")
        .body(match body {
            Some(value) => Body::from(serde_json::to_vec(&value).unwrap()),
            None => Body::empty(),
        })
        .unwrap();
    let response = app.clone().oneshot(req).await.unwrap();
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

/// A durable server on `dir` with the named database `roads` (on disk, its
/// relationships on disk too) next to the default one. `roads` gets 20
/// nodes, 10 relationships and six rounds of updates, so its log holds
/// superseded records; the default database gets one node.
async fn server(dir: &Path) -> axum::Router {
    let main = NativeService::open(dir.join("native.wal")).unwrap();
    let registry = Arc::new(DatabaseRegistry::with_durable_dir(Arc::new(main), dir).unwrap());
    let app = build_native_router(NativeApiState::with_registry(
        registry.default_service(),
        registry,
    ));
    let (status, body) = send(
        &app,
        "POST",
        "/databases",
        None,
        Some(json!({ "name": "roads", "storage": "disk", "relationships": "disk" })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let cypher = |q: &str, db: Option<&'static str>| {
        let app = app.clone();
        let q = q.to_string();
        async move {
            let (status, body) =
                send(&app, "POST", "/cypher", db, Some(json!({ "query": q }))).await;
            assert_eq!(status, StatusCode::OK, "{q}: {body}");
        }
    };
    cypher("CREATE (:Home {name: 'default'})", None).await;
    cypher(
        "UNWIND range(0, 19) AS i CREATE (:Junction {i: i})",
        Some("roads"),
    )
    .await;
    cypher(
        "MATCH (a:Junction), (b:Junction) WHERE b.i = a.i + 1 AND a.i % 2 = 0 \
         CREATE (a)-[:ROAD {m: a.i}]->(b)",
        Some("roads"),
    )
    .await;
    for round in 0..6 {
        cypher(
            &format!("MATCH (n:Junction) SET n.round = {round}"),
            Some("roads"),
        )
        .await;
    }
    app
}

fn roads_log(dir: &Path) -> PathBuf {
    dir.join("databases").join("roads").join("native.wal")
}

fn size(path: &Path) -> u64 {
    std::fs::metadata(path).map(|m| m.len()).unwrap_or(0)
}

#[tokio::test]
async fn bloat_reports_the_database_the_header_names() {
    let dir = tempfile::tempdir().unwrap();
    let app = server(dir.path()).await;
    let (status, roads) = send(&app, "GET", "/storage/bloat", Some("roads"), None).await;
    assert_eq!(status, StatusCode::OK, "{roads}");
    assert_eq!(roads["node_count"], json!(20), "{roads}");
    assert_eq!(roads["file_bytes"], json!(size(&roads_log(dir.path()))));
    let (status, home) = send(&app, "GET", "/storage/bloat", None, None).await;
    assert_eq!(status, StatusCode::OK, "{home}");
    assert_eq!(home["node_count"], json!(1), "{home}");
    let (_, by_query) = send(&app, "GET", "/storage/bloat?db=roads", None, None).await;
    assert_eq!(by_query["node_count"], json!(20), "{by_query}");
}

#[tokio::test]
async fn shrink_compacts_the_database_the_header_names_and_leaves_the_default_alone() {
    let dir = tempfile::tempdir().unwrap();
    let app = server(dir.path()).await;
    let default_log = dir.path().join("native.wal");
    let default_before = std::fs::read(&default_log).unwrap();
    let roads_before = size(&roads_log(dir.path()));

    let (status, report) = send(
        &app,
        "POST",
        "/storage/shrink",
        Some("roads"),
        Some(json!({})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{report}");
    assert_eq!(report["bytes_before"], json!(roads_before), "{report}");
    assert!(
        report["bytes_reclaimed"].as_u64().unwrap() > 0,
        "the superseded records of roads are reclaimed: {report}"
    );
    assert!(
        size(&roads_log(dir.path())) < roads_before,
        "the log of roads is rewritten smaller"
    );
    assert_eq!(
        std::fs::read(&default_log).unwrap(),
        default_before,
        "the default database is left alone"
    );
    // The relationships of roads live on disk: compaction writes their
    // store files next to its log.
    let log = roads_log(dir.path());
    for ext in ["rels", "adj"] {
        let file = PathBuf::from(format!("{}.{ext}", log.display()));
        assert!(file.exists(), "{} is written by the shrink", file.display());
    }
    let (_, after) = send(&app, "GET", "/storage/bloat", Some("roads"), None).await;
    assert_eq!(after["node_count"], json!(20), "data intact: {after}");
}

#[tokio::test]
async fn shrink_takes_the_database_from_the_query_parameter() {
    let dir = tempfile::tempdir().unwrap();
    let app = server(dir.path()).await;
    let roads_before = size(&roads_log(dir.path()));
    let (status, report) = send(
        &app,
        "POST",
        "/storage/shrink?db=roads",
        None,
        Some(json!({})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{report}");
    assert_eq!(report["bytes_before"], json!(roads_before), "{report}");
    assert!(size(&roads_log(dir.path())) < roads_before);
}

#[tokio::test]
async fn keyspaces_follow_the_header() {
    let dir = tempfile::tempdir().unwrap();
    let app = server(dir.path()).await;
    let entries = |v: &Value| -> u64 {
        v["keyspaces"]
            .as_array()
            .unwrap_or_else(|| panic!("keyspaces: {v}"))
            .iter()
            .map(|k| k["entries"].as_u64().unwrap_or(0))
            .sum()
    };
    let (status, roads) = send(&app, "GET", "/storage/keyspaces", Some("roads"), None).await;
    assert_eq!(status, StatusCode::OK, "{roads}");
    let (_, home) = send(&app, "GET", "/storage/keyspaces", None, None).await;
    assert!(
        entries(&roads) > entries(&home),
        "roads holds 30 records, the default one: roads {roads}, default {home}"
    );
}

#[tokio::test]
async fn a_storage_route_naming_no_database_is_404() {
    let dir = tempfile::tempdir().unwrap();
    let app = server(dir.path()).await;
    for (method, uri) in [
        ("GET", "/storage/bloat"),
        ("POST", "/storage/shrink"),
        ("GET", "/storage/keyspaces"),
    ] {
        let body = (method == "POST").then(|| json!({}));
        let (status, reply) = send(&app, method, uri, Some("ghost"), body).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{method} {uri}: {reply}");
    }
}
