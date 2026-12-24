//! `EXECUTE FUNCTION` and `NAME MANAGEMENT` are enforced like the other
//! privileges: a denied user-defined function (`apoc.*`; built-ins such as
//! `toUpper` are not governed, as in Neo4j) fails the statement with
//! `Neo.ClientError.Security.Forbidden`, and a user without `NAME
//! MANAGEMENT` (an `editor`) cannot create a label, relationship type or
//! property name the database has never seen, while a `publisher` can.
//!
//! The scenario is the bug tracker of `privilege_enforcement_tests.rs`.
#![cfg(all(feature = "http", feature = "auth"))]

use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use drevo::native_api::{build_native_router, NativeApiState};
use drevo::native_service::NativeService;
use drevo::security::Security;
use drevo_auth::catalog::MemoryStore;
use drevo_auth::users::{AuthManager, NewUser};
use tower::ServiceExt;

const FORBIDDEN: &str = "Neo.ClientError.Security.Forbidden";

struct Tracker {
    app: axum::Router,
    users: Arc<AuthManager>,
}

impl Tracker {
    fn new() -> Self {
        let users = Arc::new(AuthManager::open(Arc::new(MemoryStore::new())).unwrap());
        for (name, role) in [
            ("admin", Some("admin")),
            ("rita", Some("reader")),
            ("ed", Some("editor")),
            ("archie", Some("architect")),
            ("polly", Some("publisher")),
            ("tina", None),
            ("pat", None),
        ] {
            users
                .create_user(NewUser::new(name, "long-password").change_required(false))
                .unwrap();
            if let Some(role) = role {
                users.grant_role(role, name).unwrap();
            }
        }
        let state = NativeApiState::new(Arc::new(NativeService::in_memory()))
            .with_security(Security::new(Arc::clone(&users)));
        Self {
            app: build_native_router(state),
            users,
        }
    }

    /// POST /cypher as `user`; (status, body).
    async fn run(&self, user: &str, query: &str) -> (StatusCode, serde_json::Value) {
        let token = self.users.issue_session(user).unwrap();
        let body = serde_json::json!({ "query": query }).to_string();
        let req = Request::builder()
            .method("POST")
            .uri("/cypher")
            .header("authorization", format!("Bearer {token}"))
            .header("content-type", "application/json")
            .body(Body::from(body))
            .unwrap();
        let resp = self.app.clone().oneshot(req).await.unwrap();
        let status = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let json = serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null);
        (status, json)
    }

    async fn ok(&self, user: &str, query: &str) -> serde_json::Value {
        let (status, json) = self.run(user, query).await;
        assert_eq!(status, StatusCode::OK, "{user}: {query}: {json}");
        json
    }

    async fn forbidden(&self, user: &str, query: &str) {
        let (status, json) = self.run(user, query).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{user}: {query}: {json}");
        assert_eq!(json["code"], FORBIDDEN, "{user}: {query}: {json}");
    }

    async fn count(&self, query: &str) -> i64 {
        let json = self.ok("admin", query).await;
        json["rows"][0][0].as_i64().unwrap()
    }

    /// Seed two bugs and a triage role for `tina`.
    async fn seeded() -> Self {
        let t = Self::new();
        for q in [
            "CREATE (:Bug {title: 'crash on save', reporter: 'zoe'})",
            "CREATE (:Bug {title: 'slow search', reporter: 'max'})",
            "CREATE ROLE triage AS COPY OF editor",
            "DENY CREATE ON GRAPH * NODES Secret TO triage",
            "DENY SET PROPERTY {reporter} ON GRAPH * NODES Bug TO triage",
            "DENY DELETE ON GRAPH * NODES Bug TO triage",
            "DENY SET LABEL Closed ON GRAPH * TO triage",
            "GRANT ROLE triage TO tina",
        ] {
            t.ok("admin", q).await;
        }
        t
    }
}

// ── Functions ────────────────────────────────────────────────────────

#[tokio::test]
async fn functions_need_execute() {
    let t = Tracker::seeded().await;
    let distance = "RETURN apoc.text.levenshteinDistance('crash', 'cash') AS d";
    // PUBLIC may run every function.
    t.ok("rita", distance).await;
    t.ok(
        "admin",
        "DENY EXECUTE FUNCTION apoc.text.* ON DBMS TO reader",
    )
    .await;
    t.forbidden("rita", distance).await;
    // Function names are case-insensitive, and so is the deny.
    t.forbidden(
        "rita",
        "RETURN APOC.TEXT.LEVENSHTEINDISTANCE('a', 'b') AS d",
    )
    .await;
    t.forbidden(
        "rita",
        "MATCH (b:Bug) RETURN apoc.text.levenshteinSimilarity(b.title, 'crash') AS s",
    )
    .await;
    // Built-in functions are not governed by EXECUTE FUNCTION, as in Neo4j.
    t.ok("rita", "RETURN toUpper('crash') AS t").await;
    t.ok("ed", distance).await;
}

// ── Names ────────────────────────────────────────────────────────────

#[tokio::test]
async fn new_names_need_name_management() {
    let t = Tracker::seeded().await;
    // Names the database already has need no more than WRITE.
    t.ok("ed", "CREATE (:Bug {title: 'typo', reporter: 'ann'})")
        .await;
    for q in [
        "CREATE (:Feature {title: 'dark mode'})",
        "MATCH (b:Bug {title: 'typo'}) SET b.severity = 2",
        "MATCH (a:Bug {title: 'typo'}), (b:Bug {title: 'slow search'}) CREATE (a)-[:DUPLICATES]->(b)",
    ] {
        t.forbidden("ed", q).await;
    }
    assert_eq!(t.count("MATCH (f:Feature) RETURN count(f)").await, 0);
    t.ok("polly", "CREATE (:Feature {title: 'dark mode'})")
        .await;
    t.ok("polly", "MATCH (b:Bug {title: 'typo'}) SET b.severity = 2")
        .await;
}
