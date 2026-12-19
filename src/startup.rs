//! What the HTTP port answers while the server starts.
//!
//! The server binds its HTTP port before it opens the store, and serves
//! [`Startup::router`](crate::startup::Startup::router) on it from then on.
//! Until the server is ready the port answers `GET /health` with `200` (the
//! process is alive) and every other request, `GET /ready` included, with
//! `503` and the step the server is on:
//!
//! ```text
//! GET /health  -> 200 ok
//! GET /ready   -> 503 {"ready":false,"phase":"opening store"}
//! ```
//!
//! Once every listener is up the server hands its API to
//! [`Startup::serve`](crate::startup::Startup::serve), and from then on every
//! request reaches it; `/ready` answers `200`. After a shutdown signal,
//! [`Startup::drain`](crate::startup::Startup::drain), `/health` and `/ready`
//! answer `503` while the requests in flight finish.
//!
//! ```
//! use axum::body::Body;
//! use axum::http::{Request, StatusCode};
//! use drevo::startup::{Phase, Startup};
//! use tower::ServiceExt;
//!
//! # tokio::runtime::Runtime::new().unwrap().block_on(async {
//! let startup = Startup::new();
//! startup.enter(Phase::OpeningStore);
//! let ready = Request::get("/ready").body(Body::empty()).unwrap();
//! let answer = startup.router().oneshot(ready).await.unwrap();
//! assert_eq!(answer.status(), StatusCode::SERVICE_UNAVAILABLE);
//! # });
//! ```

use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use axum::extract::{Request, State};
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Router;
use tower::ServiceExt;

/// A step of the server's startup, as `GET /ready` names it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Phase {
    /// Opening the default database's store.
    OpeningStore,
    /// Reading the embeddings, text-to-Cypher and extraction settings and
    /// loading the configured models.
    Configuring,
    /// Opening the other databases.
    OpeningDatabases,
    /// Deleting the context traces past their retention.
    PruningTraces,
    /// Binding Bolt, gRPC and Arrow Flight and building the HTTP API.
    StartingListeners,
}

impl Phase {
    /// The phase as `GET /ready` and the log name it, e.g. `opening store`.
    pub fn name(self) -> &'static str {
        match self {
            Phase::OpeningStore => "opening store",
            Phase::Configuring => "configuring",
            Phase::OpeningDatabases => "opening databases",
            Phase::PruningTraces => "pruning context traces",
            Phase::StartingListeners => "starting listeners",
        }
    }
}

/// The server's startup state, shared by the code that starts it and the
/// HTTP port that reports it. Cloning shares it.
#[derive(Clone)]
pub struct Startup {
    inner: Arc<Inner>,
}

struct Inner {
    phase: Mutex<Phase>,
    app: OnceLock<Router>,
    draining: AtomicBool,
    http: OnceLock<SocketAddr>,
}

impl Default for Startup {
    fn default() -> Self {
        Self::new()
    }
}

impl Startup {
    /// A startup in [`Phase::OpeningStore`].
    pub fn new() -> Self {
        Startup {
            inner: Arc::new(Inner {
                phase: Mutex::new(Phase::OpeningStore),
                app: OnceLock::new(),
                draining: AtomicBool::new(false),
                http: OnceLock::new(),
            }),
        }
    }

    /// Moves to `phase` and logs it.
    pub fn enter(&self, phase: Phase) {
        *self.inner.phase.lock().unwrap_or_else(|e| e.into_inner()) = phase;
        tracing::info!(phase = phase.name(), "startup");
    }

    /// The step the server is on; `None` once it serves its API.
    pub fn phase(&self) -> Option<Phase> {
        if self.is_ready() {
            return None;
        }
        Some(*self.inner.phase.lock().unwrap_or_else(|e| e.into_inner()))
    }

    /// Hands the server's API to the HTTP port: every request reaches `app`
    /// from now on, and `GET /ready` answers `200`. Only the first call
    /// counts.
    pub fn serve(&self, app: Router) {
        let _ = self.inner.app.set(app);
    }

    /// Whether [`serve`](Self::serve) was called.
    pub fn is_ready(&self) -> bool {
        self.inner.app.get().is_some()
    }

    /// The server is shutting down: `/health` and `/ready` answer `503`,
    /// other requests are still served.
    pub fn drain(&self) {
        self.inner.draining.store(true, Ordering::Release);
    }

    /// The address the HTTP port is bound to, once it is.
    pub fn http_addr(&self) -> Option<SocketAddr> {
        self.inner.http.get().copied()
    }

    /// Records the address the HTTP port is bound to.
    pub(crate) fn bound(&self, addr: SocketAddr) {
        let _ = self.inner.http.set(addr);
    }

    /// The router served on the HTTP port from the moment it is bound.
    pub fn router(&self) -> Router {
        Router::new().fallback(front).with_state(self.clone())
    }
}

/// Every request on the HTTP port: the API once it is served, the startup
/// step before.
async fn front(State(startup): State<Startup>, request: Request) -> Response {
    let path = request.uri().path();
    let probe = matches!(path, "/health" | "/ready");
    if probe && startup.inner.draining.load(Ordering::Acquire) {
        return (StatusCode::SERVICE_UNAVAILABLE, "draining").into_response();
    }
    if let Some(app) = startup.inner.app.get() {
        return match app.clone().oneshot(request).await {
            Ok(response) => response,
            Err(never) => match never {},
        };
    }
    if path == "/health" {
        return (StatusCode::OK, "ok").into_response();
    }
    let phase = startup.phase().unwrap_or(Phase::StartingListeners);
    (
        StatusCode::SERVICE_UNAVAILABLE,
        [(header::RETRY_AFTER, "1")],
        axum::Json(serde_json::json!({"ready": false, "phase": phase.name()})),
    )
        .into_response()
}
