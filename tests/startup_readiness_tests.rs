//! Issue #988: the HTTP port answers while the server starts. `/health` is
//! `200` as soon as the port is bound, `/ready` is `503` with the startup
//! step until the store is open and every listener is up, then `200`; on
//! shutdown both go back to `503`. The image probes `/ready`.

#![cfg(all(not(target_arch = "wasm32"), feature = "http"))]

use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use drevo::native_api::{build_native_router, NativeApiState};
use drevo::native_service::NativeService;
use drevo::startup::{Phase, Startup};
use http_body_util::BodyExt;
use serde_json::{json, Value};
use tower::ServiceExt;

/// Status, `Retry-After` and body of `method uri` on `app`.
async fn call(app: &axum::Router, method: &str, uri: &str) -> (StatusCode, Option<String>, String) {
    let req = Request::builder().method(method).uri(uri);
    let req = if method == "POST" {
        req.header("content-type", "application/json")
            .body(Body::from(r#"{"query":"RETURN 1 AS one"}"#))
    } else {
        req.body(Body::empty())
    }
    .unwrap();
    let response = app.clone().oneshot(req).await.expect("router response");
    let status = response.status();
    let retry = response
        .headers()
        .get("retry-after")
        .map(|v| v.to_str().unwrap().to_string());
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (status, retry, String::from_utf8_lossy(&bytes).into_owned())
}

fn json_of(body: &str) -> Value {
    serde_json::from_str(body).unwrap_or_else(|e| panic!("not JSON ({e}): {body}"))
}

fn api() -> axum::Router {
    build_native_router(NativeApiState::new(Arc::new(NativeService::in_memory())))
}

#[test]
fn every_phase_has_a_name() {
    let names: Vec<&str> = [
        Phase::OpeningStore,
        Phase::Configuring,
        Phase::OpeningDatabases,
        Phase::PruningTraces,
        Phase::StartingListeners,
    ]
    .into_iter()
    .map(Phase::name)
    .collect();
    assert_eq!(
        names,
        [
            "opening store",
            "configuring",
            "opening databases",
            "pruning context traces",
            "starting listeners"
        ]
    );
}

#[tokio::test]
async fn while_starting_health_is_up_and_ready_names_the_step() {
    let startup = Startup::new();
    assert_eq!(startup.phase(), Some(Phase::OpeningStore));
    assert!(!startup.is_ready());
    let app = startup.router();

    let (status, _, body) = call(&app, "GET", "/health").await;
    assert_eq!((status, body.as_str()), (StatusCode::OK, "ok"));

    let (status, retry, body) = call(&app, "GET", "/ready").await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(retry.as_deref(), Some("1"));
    assert_eq!(
        json_of(&body),
        json!({"ready": false, "phase": "opening store"})
    );

    startup.enter(Phase::OpeningDatabases);
    assert_eq!(startup.phase(), Some(Phase::OpeningDatabases));
    let (_, _, body) = call(&app, "GET", "/ready").await;
    assert_eq!(
        json_of(&body),
        json!({"ready": false, "phase": "opening databases"})
    );
}

#[tokio::test]
async fn while_starting_every_other_request_is_told_to_retry() {
    let startup = Startup::new();
    let app = startup.router();
    for (method, uri) in [("GET", "/status"), ("POST", "/cypher"), ("GET", "/ui")] {
        let (status, retry, body) = call(&app, method, uri).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{method} {uri}");
        assert_eq!(retry.as_deref(), Some("1"), "{method} {uri}");
        assert_eq!(
            json_of(&body),
            json!({"ready": false, "phase": "opening store"}),
            "{method} {uri}"
        );
    }
}

#[tokio::test]
async fn once_served_every_request_reaches_the_api_and_ready_is_ok() {
    let startup = Startup::new();
    let app = startup.router();
    startup.enter(Phase::StartingListeners);
    startup.serve(api());
    assert!(startup.is_ready());
    assert_eq!(startup.phase(), None);

    let (status, _, _) = call(&app, "GET", "/ready").await;
    assert_eq!(status, StatusCode::OK);
    let (status, _, _) = call(&app, "GET", "/health").await;
    assert_eq!(status, StatusCode::OK);
    let (status, _, body) = call(&app, "POST", "/cypher").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(json_of(&body)["rows"], json!([[1]]));
}

#[tokio::test]
async fn draining_turns_health_and_ready_down_and_finishes_requests() {
    let startup = Startup::new();
    let app = startup.router();
    startup.serve(api());
    startup.drain();
    for uri in ["/health", "/ready"] {
        let (status, _, body) = call(&app, "GET", uri).await;
        assert_eq!(
            (status, body.as_str()),
            (StatusCode::SERVICE_UNAVAILABLE, "draining"),
            "{uri}"
        );
    }
    let (status, _, _) = call(&app, "POST", "/cypher").await;
    assert_eq!(status, StatusCode::OK, "a request in flight still runs");
}

#[tokio::test]
async fn draining_before_ready_turns_health_down() {
    let startup = Startup::new();
    let app = startup.router();
    startup.drain();
    let (status, _, body) = call(&app, "GET", "/health").await;
    assert_eq!(
        (status, body.as_str()),
        (StatusCode::SERVICE_UNAVAILABLE, "draining")
    );
}

/// GET `path` on `addr` over a fresh connection: the status and body, or
/// `None` when the connection is refused.
async fn http_get(addr: std::net::SocketAddr, path: &str) -> Option<(u16, String)> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut socket = tokio::net::TcpStream::connect(addr).await.ok()?;
    let request = format!("GET {path} HTTP/1.1\r\nHost: drevo\r\nConnection: close\r\n\r\n");
    socket.write_all(request.as_bytes()).await.ok()?;
    let mut raw = Vec::new();
    socket.read_to_end(&mut raw).await.ok()?;
    let text = String::from_utf8_lossy(&raw).into_owned();
    let status = text.split(' ').nth(1)?.parse().ok()?;
    let body = text.split("\r\n\r\n").nth(1).unwrap_or("").to_string();
    Some((status, body))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_http_port_answers_from_the_start_and_is_ready_when_the_server_is() {
    let dir = tempfile::tempdir().unwrap();
    // A store with something in it, so opening it takes a moment.
    {
        let service = NativeService::open(dir.path().join("native.wal")).unwrap();
        let q = drevo::cypher::parser::parse(
            "UNWIND range(1, 20000) AS i CREATE (:Note {title: 'note ' + toString(i)})",
        )
        .unwrap();
        service.execute(&q, Default::default()).unwrap();
    }
    let data_dir = dir.path().to_string_lossy().to_string();
    let mut cfg = drevo::server::Config::from_env(move |k| match k {
        "DREVO_HOST" => Some("127.0.0.1".to_string()),
        "DREVO_DATA_DIR" => Some(data_dir.clone()),
        _ => None,
    })
    .unwrap();
    cfg.port = 0;

    let startup = Startup::new();
    let server = tokio::spawn(drevo::server::run_with_startup(cfg, startup.clone()));
    let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
    let addr = loop {
        if let Some(addr) = startup.http_addr() {
            break addr;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the HTTP port was never bound"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    };

    // From the moment it is bound, the port answers: never a refused
    // connection, `/health` up, `/ready` either the step or ready.
    let mut steps = Vec::new();
    loop {
        let health = http_get(addr, "/health").await;
        assert_eq!(
            health.map(|h| h.0),
            Some(200),
            "GET /health right after the bind"
        );
        let (status, body) = http_get(addr, "/ready")
            .await
            .expect("GET /ready is answered while starting");
        if status == 200 {
            break;
        }
        assert_eq!(status, 503, "{body}");
        let phase = json_of(&body)["phase"].as_str().unwrap().to_string();
        steps.push(phase);
        assert!(
            tokio::time::Instant::now() < deadline,
            "never ready; saw {steps:?}"
        );
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    assert!(startup.is_ready());
    let status = http_get(addr, "/status").await.expect("GET /status");
    assert_eq!(status.0, 200, "the API is served once ready");
    server.abort();
}
