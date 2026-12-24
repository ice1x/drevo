//! A statement that fails because the server could not write its own files is
//! a server error (HTTP 500), not a bad query (400): clients do not give up on
//! a query that is fine, and 5xx alerting sees the fault.
//!
//! The failing write here is the schema file of a data directory that became
//! read-only after the database opened.
#![cfg(all(feature = "http", unix))]

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use drevo::native_api::{build_native_router, NativeApiState};
use drevo::native_service::NativeService;
use tower::ServiceExt;

struct Dir(PathBuf);

impl Dir {
    fn new() -> Self {
        let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
            .join(format!("cypher_storage_status_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn set_read_only(&self, read_only: bool) {
        let mode = if read_only { 0o555 } else { 0o755 };
        std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(mode)).unwrap();
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        self.set_read_only(false);
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[tokio::test]
async fn a_storage_failure_is_a_server_error() {
    let dir = Dir::new();
    let svc = Arc::new(NativeService::open(dir.0.join("native.wal")).unwrap());
    let app = build_native_router(NativeApiState::new(svc));
    dir.set_read_only(true);
    let body = serde_json::json!({
        "query": "CREATE CONSTRAINT place_k FOR (p:Place) REQUIRE p.k IS UNIQUE"
    })
    .to_string();
    let resp = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/cypher")
                .header("content-type", "application/json")
                .body(Body::from(body))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    assert_eq!(
        status,
        StatusCode::INTERNAL_SERVER_ERROR,
        "{}",
        String::from_utf8_lossy(&bytes)
    );
}
