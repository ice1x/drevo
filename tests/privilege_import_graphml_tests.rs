//! `POST /import/graphml` writes the graph as stored, like `POST /import/json`,
//! so with logins required it needs read and write access to the whole graph.
//! A reader, or a user with `PUBLIC` only, gets a 403 and the graph stays as
//! it was. (Issue: the route was missing from `route_need`.)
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

struct Server {
    app: axum::Router,
    users: Arc<AuthManager>,
}

impl Server {
    /// `admin`; `rex` (reader); `ed` (editor); `rita` (reader who may not see
    /// `:Secret` nodes); `pat` (only `PUBLIC`).
    async fn new() -> Self {
        let users = Arc::new(AuthManager::open(Arc::new(MemoryStore::new())).unwrap());
        for (name, role) in [
            ("admin", Some("admin")),
            ("rex", Some("reader")),
            ("ed", Some("editor")),
            ("rita", Some("reader")),
            ("pat", None),
        ] {
            users
                .create_user(NewUser::new(name, "long-password").change_required(false))
                .unwrap();
            if let Some(role) = role {
                users.grant_role(role, name).unwrap();
            }
        }
        users.create_role("no_secrets", false, None).unwrap();
        let deny = drevo_auth::privileges::parse("DENY TRAVERSE ON GRAPH * NODES Secret TO x")
            .unwrap()
            .privileges;
        users
            .grant(drevo_auth::privileges::Access::Deny, &deny, "no_secrets")
            .unwrap();
        users.grant_role("no_secrets", "rita").unwrap();
        let state = NativeApiState::new(Arc::new(NativeService::in_memory()))
            .with_security(Security::new(Arc::clone(&users)));
        let s = Self {
            app: build_native_router(state),
            users,
        };
        let (status, _) = s
            .call(
                "admin",
                "POST",
                "/cypher",
                Some(serde_json::json!({"query": "CREATE (:Bug {title: 'b'}), (:Bug:Secret {title: 's'})"})),
            )
            .await;
        assert_eq!(status, StatusCode::OK);
        s
    }

    async fn call(
        &self,
        user: &str,
        method: &str,
        uri: &str,
        body: Option<serde_json::Value>,
    ) -> (StatusCode, serde_json::Value) {
        let token = self.users.issue_session(user).unwrap();
        let req = Request::builder()
            .method(method)
            .uri(uri)
            .header("authorization", format!("Bearer {token}"));
        let req = match body {
            Some(b) => req
                .header("content-type", "application/json")
                .body(Body::from(b.to_string())),
            None => req.body(Body::empty()),
        }
        .unwrap();
        let resp = self.app.clone().oneshot(req).await.unwrap();
        let status = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null),
        )
    }

    async fn status(&self, user: &str, method: &str, uri: &str) -> StatusCode {
        let body = (method == "POST").then(|| serde_json::json!({}));
        self.call(user, method, uri, body).await.0
    }

    async fn forbidden(
        &self,
        user: &str,
        method: &str,
        uri: &str,
        body: Option<serde_json::Value>,
    ) {
        let (status, json) = self.call(user, method, uri, body).await;
        assert_eq!(
            status,
            StatusCode::FORBIDDEN,
            "{user} {method} {uri}: {json}"
        );
        assert_eq!(json["code"], "Neo.ClientError.Security.Forbidden", "{json}");
    }
}

/// A GraphML document with one `:Bug` node.
fn one_bug() -> serde_json::Value {
    let graphml = r#"<?xml version="1.0" encoding="UTF-8"?>
<graphml xmlns="http://graphml.graphdrawing.org/xmlns">
  <key id="kind" for="node" attr.name="kind" attr.type="string"/>
  <key id="title" for="node" attr.name="title" attr.type="string"/>
  <graph id="G" edgedefault="directed">
    <node id="n900"><data key="kind">Bug</data><data key="title">imported</data></node>
  </graph>
</graphml>"#;
    serde_json::json!({ "graphml": graphml })
}

/// How many `:Bug` nodes the graph holds, as the admin sees it.
async fn bugs(s: &Server) -> i64 {
    let (status, json) = s
        .call(
            "admin",
            "POST",
            "/cypher",
            Some(serde_json::json!({"query": "MATCH (b:Bug) RETURN count(b)"})),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{json}");
    json["rows"][0][0].as_i64().unwrap()
}

#[tokio::test]
async fn a_graphml_import_needs_to_write_the_whole_graph() {
    let s = Server::new().await;
    let before = bugs(&s).await;
    s.forbidden("rex", "POST", "/import/graphml", Some(one_bug()))
        .await;
    s.forbidden("pat", "POST", "/import/graphml", Some(one_bug()))
        .await;
    assert_eq!(bugs(&s).await, before, "a refused import writes nothing");
    let (status, json) = s
        .call("ed", "POST", "/import/graphml", Some(one_bug()))
        .await;
    assert!(status.is_success(), "{status}: {json}");
    assert_eq!(bugs(&s).await, before + 1, "the import report: {json}");
}
