//! drevo - an embedded graph database for cross-platform knowledge
//! management.
//!
//! drevo is a lightweight, embeddable graph database written in Rust. It is
//! the storage engine for a cross-platform graph notebook and runs natively
//! on desktop (via FFI / Tauri), on mobile (iOS / Android via C bindings),
//! and in the browser (via WebAssembly). It also ships as a standalone HTTP
//! server for containerised deployments.
//!
//! The crate is organised into a small number of layered modules, each with
//! its own audit report under `audit/AUDIT-<domain>.md`:
//!
//! - [`error`] - the crate-wide [`error::DrevoError`] hierarchy. Audited in
//!   `audit/AUDIT-error.md` (task `00104`).
//! - [`model`] - public data types ([`model::Node`], [`model::Edge`], …)
//!   plus their `New*` / `*Patch` companions and the shared
//!   [`model::Properties`] map. Audited in `audit/AUDIT-model.md` (task
//!   `00105`).
//! - `Drevo` - the `Drevo` handle: node / edge CRUD, kind index, FTS
//!   index maintenance, transactional list operations. Audited in
//!   `audit/AUDIT-db.md` (task `00106`).
//! - [`traversal`] - BFS / DFS / shortest-path / weighted-shortest-path /
//!   subgraph extraction, with kind filters. Audited in
//!   `audit/AUDIT-traversal.md` (task `00107`).
//! - [`fts`] - trigram tokenizer + inverted index for full-text search.
//!   Audited in `audit/AUDIT-fts.md` (task `00108`).
//! - `api` (cfg `http`) - axum router translating REST requests into
//!   `Drevo` calls. Audited in `audit/AUDIT-http-api.md` (task
//!   `00109`).
//! - `ffi` (non-WASM) - `extern "C"` surface for desktop / mobile
//!   embedders. Every entry is wrapped in [`std::panic::catch_unwind`].
//!   Audited in `audit/AUDIT-ffi.md` (task `00110`).
//! - `wasm` (cfg `wasm`) - `wasm-bindgen` exports for the browser /
//!   Tauri-WASM build. Audited in `audit/AUDIT-wasm.md` (task `00111`).
//! - `server` (cfg `http`) - extracted env-var parser, validator, and
//!   bind/serve loop for the `drevo-server` binary. Audited in
//!   `audit/AUDIT-server.md` (task `00112`).
//!
//! Cross-cutting compliance (MSRV, doc coverage, dead-code, `make audit`,
//! coverage) is audited in `audit/AUDIT-crosscut.md` (task `00113`).
//!
//! See [`README.md`](https://github.com/ice1x/drevo#readme) for the user
//! guide, the data model, the storage layout, and the long-term roadmap
//! toward Cypher (Phase 10), Bolt wire protocol (Phase 11), and native
//! vector search (Phase 12).
#![warn(missing_docs)]
// Module docs (`//!`) name items by their full path, e.g.
// [`Gate`](crate::limits::Gate): rustdoc before 1.101 resolved a module's
// inner docs in the parent's scope, so the short form did not resolve there.
// From 1.101 they resolve in the module's own scope, where the full path is
// redundant but still correct; allowing the lint keeps one form that builds
// on both.
#![allow(rustdoc::redundant_explicit_links)]

/// The version string the running server reports - from `GET /`, `GET /status`,
/// the Bolt `server` agent, and the metrics `version` label.
///
/// Injected at build time by `build.rs` as the `DREVO_VERSION` env var, which
/// resolves (in order) the `DREVO_VERSION` build-arg the release image passes,
/// `git describe --tags` on a dev checkout, then `CARGO_PKG_VERSION`. It is
/// **not** `env!("CARGO_PKG_VERSION")`: the release flow keeps the git tag as
/// the source of truth and leaves `Cargo.toml` at `0.0.0`, so reporting the
/// crate version would show `0.0.0` on every deployed build.
pub const VERSION: &str = env!("DREVO_VERSION");

/// Short git commit the binary was built from, or `None` when unavailable
/// (e.g. a release image whose Docker context excludes `.git` and whose build
/// did not pass a `DREVO_GIT_SHA` build-arg). Surfaced by `CALL drevo.info()`
/// (issue #303). Injected by `build.rs` as the optional `DREVO_GIT_SHA` env.
pub const GIT_SHA: Option<&str> = option_env!("DREVO_GIT_SHA");

/// ISO-8601 build timestamp, or `None` when the build did not supply one.
/// Surfaced by `CALL drevo.info()` (issue #303). Injected by `build.rs` as the
/// optional `DREVO_BUILD_DATE` env.
pub const BUILD_DATE: Option<&str> = option_env!("DREVO_BUILD_DATE");

/// Coarse capability/protocol level clients can gate on without parsing semver
/// (issue #303). Bumped when the Bolt/Cypher surface gains a
/// backwards-incompatible-to-assume capability. Surfaced by `CALL drevo.info()`.
pub const INFO_PROTOCOL: i64 = 1;

/// Built-in global graph algorithms - Phase 15 task `00098`. Adds the two
/// whole-graph analytics algorithms that complement the local traversals in
/// [`traversal`]: [`algorithms::pagerank`] (weighted PageRank centrality via
/// power iteration) and [`algorithms::louvain`] (Louvain community detection by
/// multi-level modularity optimisation). Both run over an in-memory
/// [`algorithms::AdjacencyList`] snapshot and are exposed on the database facade
/// as `Drevo::pagerank` / `Drevo::louvain_communities` (mirroring
/// the existing `Drevo::shortest_path` Dijkstra wiring). Dependency-free,
/// always compiled, and WASM-safe; keeps its own [`algorithms::AlgorithmError`]
/// channel for config validation rather than widening `DrevoError`.
pub mod algorithms;
/// HTTP API surface - axum router translating JSON requests into
/// `Drevo` calls. Compiled only with the `http` feature.
#[cfg(feature = "http")]
pub mod api;
/// Physical backups of a whole server and restoring them (`POST /admin/backup`,
/// `drevo-server backup` / `restore`).
#[cfg(all(feature = "http", not(target_arch = "wasm32")))]
pub mod backup;
/// `drevo-server encrypt`, `decrypt` and `rotate-key`.
#[cfg(all(feature = "http", feature = "encryption", not(target_arch = "wasm32")))]
pub mod encryption_cmd;
/// Privileges from the `drevo-auth` crate: Neo4j's privilege model, the
/// built-in roles and the per-session [`privileges::SecurityContext`] the
/// server checks every statement against.
pub use drevo_auth::privileges;
/// Bolt wire protocol - Phase 11. Task `00070` ships the bytes-on-the-
/// wire layer (PackStream codec, chunked framing, handshake + async
/// TCP listener). The session layer (HELLO / RUN / PULL / DISCARD /
/// RESET / GOODBYE on top of `Drevo`) lands in task `00071`.
/// Not built on `wasm32-unknown-unknown`.
#[cfg(not(target_arch = "wasm32"))]
pub mod bolt;
/// Community summaries: the graph cut into communities written back as
/// `:Community` nodes with summaries (`drevo.community.*`).
pub(crate) mod community;
/// Cypher query language - Phase 10. Today only the lexer (task `00061`)
/// is implemented; the parser, executor, and downstream clause handlers
/// will land in tasks `00062` onwards.
pub mod cypher;
/// In-process registry of named native databases - the multi-database catalog
/// (issue #523). Holds several isolated [`native_service::NativeService`]
/// instances behind an always-present default, with a create / list / drop
/// lifecycle served over `/databases`. Gated on `http`: its only consumer is
/// the durable-native HTTP surface ([`native_api`]), and it shares that
/// module's `DEFAULT_DB`.
#[cfg(feature = "http")]
pub mod database_registry;
/// JSON import / export - Phase 9 task `00055`. Defines the schema-versioned
/// `drevo-json-v1` wire format plus the `Drevo::export_json` / `import_json`
/// methods. Filesystem-bound `*_to_path` / `*_from_path` variants are gated
/// off WASM.
pub mod dump;
/// OpenAI-compatible text-embedding endpoint (`/v1/embeddings`, Phase 19,
/// issue #217). Gated on `http`: its only consumer is the HTTP server. The
/// `reqwest`-backed proxy backend is further gated on `embeddings-proxy`.
#[cfg(feature = "http")]
pub mod embeddings;
/// The `GraphEngine` seam (RFC `docs/rfc-native-core.md`, issue #307) - the
/// graph-level abstraction (nodes / edges / adjacency) the query layers will
/// depend on instead of a concrete store's KV-encoded internals. Introduced
/// additively: `Drevo` implements it by delegating to its inherent
/// methods, so a future native `drevo-core` engine can be a drop-in
/// alternative.
pub mod engine;
pub mod error;
/// Named application events, delivered on commit (`drevo.events.post`).
pub mod event_bus;
/// `GET /events`: committed changes as a Server-Sent Events stream.
#[cfg(feature = "http")]
pub mod events;
/// Entity and fact extraction with a language model: `drevo.extract.*`
/// cuts a text into passages, asks a chat endpoint for the entities and
/// facts each states, and keeps only what it can locate in the text.
pub mod extract;
/// `extern "C"` FFI surface for desktop / mobile embedders. Not built on
/// `wasm32-unknown-unknown` because the platform has no C ABI.
#[cfg(not(target_arch = "wasm32"))]
pub mod ffi;
pub mod fts;
/// Durable ingest jobs: `drevo.ingest.*` stores a job of passages in the
/// graph and a scheduler per database extracts them in the background, with
/// retries, resuming after a restart.
pub mod ingest;
/// How many Bolt connections and HTTP requests a server serves at once.
pub mod limits;
/// A client for OpenAI-compatible `chat/completions` endpoints, shared by
/// `drevo.cypher.fromText` and `drevo.extract.*`.
pub mod llm;
/// Cross-engine data migration (RFC `docs/rfc-native-core.md`, #307). Moves a
/// live graph between any two [`engine::GraphEngine`] implementations
/// (KV-backed `Drevo` ⇄ native [`native::NativeGraph`]) over the shared
/// `drevo-json-v1` dump interchange, preserving every node/edge id.
pub mod migrate;
/// An identity provider's signing keys over HTTPS, for bearer-token logins.
#[cfg(feature = "oidc")]
pub mod oidc;
/// Graph-RAG retrieval: `drevo.rag.retrieve` / `drevo.rag.context` - seeds,
/// expansion, ranking and a token-budgeted serialiser for LLM prompts.
pub mod rag;
/// Engine-independent storage & semantic report DTOs (`CompactReport`,
/// `BloatReport`, `KeyspaceStat`, `SemanticReindexReport`,
/// `SemanticTargetStatus`) - relocated out of `db` so they outlive the KV
/// engine's retirement (epic #444).
pub mod report;
/// Rerank of hybrid-search candidates by a cross-encoder (`rerank: true` in
/// the config of `drevo.search.hybrid` and the graph-RAG procedures).
pub mod rerank;
/// The server's users: the Cypher user-management commands (`CREATE USER`,
/// `SHOW USERS`, …) run against the `drevo-auth` security catalog.
#[cfg(not(target_arch = "wasm32"))]
pub mod security;
/// Text-to-Cypher LLM proxy (`drevo.cypher.fromText`, issue #429). Gated on
/// `http` like [`embeddings`]; the `reqwest`-backed proxy is further gated on
/// `embeddings-proxy`.
#[cfg(feature = "http")]
pub mod text2cypher;
/// The running statements and open transactions, for `SHOW TRANSACTIONS` and
/// `TERMINATE TRANSACTIONS`.
#[cfg(not(target_arch = "wasm32"))]
pub mod transactions;
/// Compressed-Sparse-Row adjacency snapshot ([`csr::CsrAdjacency`]) - the
/// cache-friendly, lock-free substrate for whole-graph parallel scans and
/// algorithms (issue #382, Phase 8). Re-exported from [`drevo-core`](drevo_core).
pub use drevo_core::csr;
/// Version-vector delta exchange ([`delta::VersionVector`] / [`delta::Delta`]) -
/// minimal-diff state transfer between replicas (issue #389, primitive #4).
/// Re-exported from [`drevo-core`](drevo_core).
pub use drevo_core::delta;
/// Hybrid Logical Clock ([`hlc::Hlc`] / [`hlc::HlcClock`]) - the causal
/// versioning primitive for multi-writer / P2P convergence (issue #389,
/// primitive #1). Re-exported from [`drevo-core`](drevo_core).
pub use drevo_core::hlc;
/// Last-Writer-Wins register + map CRDTs ([`lww::LwwRegister`] /
/// [`lww::LwwMap`]) - the convergence primitive built on the HLC (issue #389,
/// primitive #2). Re-exported from [`drevo-core`](drevo_core).
pub use drevo_core::lww;
/// Core domain types ([`model::Node`], [`model::Edge`], …) - re-exported from
/// the extracted [`drevo-core`](drevo_core) crate so `drevo::model::…` and
/// in-crate `crate::model::…` paths keep resolving unchanged.
pub use drevo_core::model;
/// WAL-shipping read replica ([`replica::NativeReplica`]) - an in-memory mirror
/// of a source native engine kept converged by tailing its change-feed
/// (issue #383, Phase 9). Re-exported from [`drevo-core`](drevo_core).
pub use drevo_core::replica;
/// Multi-version concurrency control - Phase 13 task `00081`. The
/// transaction-id allocator + commit log ([`mvcc::TransactionManager`]),
/// snapshot capture ([`mvcc::Snapshot`]), `xmin`/`xmax` tuple versioning
/// ([`mvcc::Version`]), and the snapshot-isolated [`mvcc::VersionedStore`]
/// the rest of Phase 13 (GC `00082`, OCC `00083`, isolation levels
/// `00084`) builds on. Dependency-free and always compiled.
pub mod mvcc;
/// Levenshtein edit distance (issue #593), re-exported from `drevo-core`.
pub use drevo_core::levenshtein;
/// The native in-memory graph engine (RFC `docs/rfc-native-core.md`, #307,
/// Phase 2) - an implementation of [`engine::GraphEngine`] that holds nodes and
/// edges directly with maintained adjacency, instead of encoding them as
/// byte-keyed rows over a pluggable storage backend. The sole engine since the
/// KV store was removed (epic #444).
/// Extracted to the [`drevo-core`](drevo_core) crate (Phase 7 slice 6) and
/// re-exported so `crate::native::…` / `drevo::native::…` paths keep resolving.
pub use drevo_core::native;
/// In-memory full-text index that tails a [`native::NativeGraph`]'s change-feed
/// (RFC `docs/rfc-native-core.md`, #307, Phase 6.3) - the first secondary index
/// kept current off the graph seam, matching the KV store's trigram BM25
/// full-text semantics so `fts.search` can be served on the native engine.
/// Extracted to `drevo-core` (Phase 7 slice 7) and re-exported.
pub use drevo_core::native_fts;
/// In-memory secondary-label index that tails a [`native::NativeGraph`]'s
/// change-feed (RFC `docs/rfc-native-core.md`, #307, Phase 6.6) - indexes the
/// `_labels` Cypher labels the primary-kind index does not cover, so a native
/// `MATCH (n:Label)` gathers candidates from an index union instead of a full
/// node scan. Extracted to `drevo-core` (Phase 7 slice 6) and re-exported.
pub use drevo_core::native_label_index;
/// Opt-in indexes on nested property paths (issue #578), re-exported from
/// `drevo-core`.
pub use drevo_core::native_path_index;
/// Opt-in point indexes: nearest nodes to a latitude/longitude, re-exported
/// from `drevo-core`.
pub use drevo_core::native_point_index;
/// Opt-in trigram text indexes for `CONTAINS` / `STARTS WITH` / `ENDS WITH`
/// (issue #589), re-exported from `drevo-core`.
pub use drevo_core::native_text_index;
/// Named sequences: unique, increasing numbers handed out outside
/// transactions (`drevo.sequence.*`).
pub use drevo_core::sequence;
/// Write-ahead-log encodings (issue #582), re-exported from `drevo-core`.
pub use drevo_core::wal_format;
/// Arrow Flight endpoint (issue #584): Cypher results as Arrow record
/// batches. Compiled with the `arrow-flight` feature.
pub mod flight;
/// gRPC API (issue #583): Cypher over HTTP/2 + protobuf with streamed rows.
/// Compiled with the `grpc` feature; schema in `proto/drevo.proto`.
pub mod grpc;
/// HTTPS for the HTTP API: a listener that completes the TLS handshake
/// first. Compiled with the `bolt-tls` feature.
pub mod https;
/// HTTP surface for the durable-native server mode
/// (`DREVO_ENGINE=native-durable`, RFC `docs/rfc-native-core.md`, #307,
/// Phase 4/7) - a minimal router over [`native_service::NativeService`]:
/// liveness, identity, and Cypher. Compiled with the `http` feature.
pub mod native_api;
/// Native read mirror - the engine-flip execution router (RFC
/// `docs/rfc-native-core.md`, #307, Phase 6 slice A). Serves fresh read-only
/// Cypher from a [`native::NativeGraph`] snapshot with the native indexes and
/// value cache synced; routes every write (and any stale or non-mirrorable
/// read) to the durable KV engine, detecting staleness via
/// `Drevo::mutation_epoch`.
/// Durable-native serving layer (RFC `docs/rfc-native-core.md`, #307,
/// Phase 4/7) - a WAL-backed [`native::NativeGraph`] as the store of
/// record, serving Cypher with the full native index stack (label,
/// property, value cache, full-text) tailed off the change-feed. The
/// step past the read mirror on the track toward retiring redb.
pub mod native_service;
/// What the Web UI's graph overview draws: nodes and relationships with
/// their small property values (`GET /export/overview`).
pub mod overview;
/// Logging in to the gRPC API and the Arrow Flight endpoint with
/// `authorization` metadata.
#[cfg(any(feature = "grpc", feature = "arrow-flight"))]
pub(crate) mod rpc_login;
/// The gRPC status of a failed statement, shared by the gRPC API and the
/// Arrow Flight endpoint.
#[cfg(any(feature = "grpc", feature = "arrow-flight"))]
pub(crate) mod rpc_status;
/// TLS for the gRPC API and Arrow Flight. Compiled with `bolt-tls` and
/// `grpc` or `arrow-flight`.
pub mod rpc_tls;
/// Optional CBOR / MessagePack bodies for the HTTP API, next to JSON
/// (issue #581). Compiled with the `http` feature; the formats themselves
/// behind `format-cbor` / `format-msgpack`.
pub mod wire_format;
/// In-memory property-value index that tails a [`native::NativeGraph`]'s
/// change-feed (RFC `docs/rfc-native-core.md`, #307, Phase 6.7) - the native
/// counterpart of the KV `property_index`, so a `MATCH (n {key: value})`
/// equality pattern resolves through an index instead of a full node scan.
/// Extracted to `drevo-core` (Phase 7 slice 6) and re-exported.
pub use drevo_core::native_property_index;
/// Named UNIQUE constraint definitions (issue #604).
pub mod constraint_registry;
/// Change-feed-maintained memo of the executor's `NodeValue` projection
/// ([`native_value_cache::NativeValueCache`]) - a hit is validated against the
/// live record with `Arc::ptr_eq`, so a stale cache costs speed, never answers
/// (RFC `docs/rfc-native-core.md`, #307).
pub mod native_value_cache;
/// Observability - Phase 15 task `00130`. A dependency-free, lock-free
/// metrics registry ([`observability::Registry`] with
/// [`observability::Counter`] / [`observability::Gauge`] /
/// [`observability::Histogram`]) that renders the Prometheus text exposition
/// format, plus a structured query log ([`observability::QueryObservation`] /
/// [`observability::DrevoMetrics::record_query`]) that updates the standard
/// [`observability::DrevoMetrics`] and emits an OpenTelemetry-semantic
/// `tracing` event. Always compiled and WASM-safe; the `/metrics` HTTP route
/// and per-request instrumentation live in [`api`] behind the `http` feature.
pub mod observability;
/// Named nested-path index definitions (issue #578) - what `CREATE INDEX …
/// ON (n.a.b)` registers and `DROP INDEX` removes. Persisted in the
/// `semantic.json` sidecar beside the WAL (see [`native_service`]).
pub mod path_index_registry;
/// Extracted env-var parser, validator, and bind/serve loop for the
/// `drevo-server` binary. Compiled only with the `http` feature.
/// Phase 14 task `00085` - cost-based query planner foundation: graph
/// statistics ([`planner::GraphStatistics`]) + cardinality estimation
/// ([`planner::CardinalityEstimator`]) + the annotated plan tree
/// ([`planner::PlanNode`], with [`planner::PlanNode::explain`]) + a bounded
/// plan cache ([`planner::PlanCache`]). Task `00089` adds the memory budget &
/// backpressure submodule ([`planner::MemoryBudget`],
/// [`planner::estimate_peak_memory`], [`planner::Backpressure`]) - the OOM
/// guard for memory-limited query execution. Dependency-free, always compiled,
/// WASM-safe; not yet wired into the executor.
pub mod planner;
/// Recent server WARN/ERROR events for the Web UI's notifications and
/// problem reports (#552). Compiled with the `http` feature.
#[cfg(feature = "http")]
pub mod problems;
/// Semantic-index state machine (Phase 21) - the pure, dependency-free control
/// plane that governs whether and how a `(label, property)` is auto-embedded
/// for semantic search. Off by default; serialisable for redb persistence and
/// the `drevo.embeddings.*` Cypher procedures. Performs no embedding itself.
pub mod semantic_index;
#[cfg(feature = "http")]
pub mod server;
/// What the HTTP port answers while the server starts: `/health` is up
/// at once, `/ready` names the startup step until the server is ready.
/// Compiled with the `http` feature.
#[cfg(feature = "http")]
pub mod startup;
/// Phase 15 task `00096` - streaming ingestion. A transport-agnostic engine
/// that turns a broker firehose of change events into graph mutations: an
/// [`streaming::IngestConsumer`] polls a [`streaming::StreamSource`] (Kafka /
/// NATS / CDC - drevo ships the in-memory [`streaming::MemorySource`]), decodes
/// each message into a tagged-JSON [`streaming::IngestEvent`], and applies it to
/// an [`streaming::IngestSink`] (the reference [`streaming::MemoryGraphSink`])
/// under an [`streaming::ErrorPolicy`], tracking [`streaming::Offset`]s for
/// at-least-once, idempotent ingestion with a [`streaming::DeadLetter`] queue.
/// Dependency-free, always compiled, WASM-safe; keeps its own
/// [`streaming::StreamError`] channel and is not yet wired into the executor /
/// HTTP / Bolt request path.
pub mod streaming;
pub mod traversal;
/// Triggers: Cypher statements a database runs when a transaction commits,
/// installed with `apoc.trigger.*`.
pub mod trigger;
/// Phase 12 task `00075` - vector value type + similarity / distance
/// functions (cosine, euclidean, dot product) over `f32` embeddings.
/// Dependency-free and always compiled; the building block the HNSW
/// index (`00076`) and joint graph+vector Cypher queries (`00077`) sit
/// on top of.
pub mod vector;
/// Issue #532 - named vector-index registry. Binds a Neo4j-style index name
/// (`CREATE VECTOR INDEX <name>` / `db.index.vector.queryNodes(<name>, …)`) to
/// the `(label, property)` whose embeddings it targets, so the Neo4j GenAI stack
/// round-trips against drevo unmodified. Persisted in the `semantic.json` sidecar
/// beside the WAL (see [`native_service`]).
pub mod vector_index_registry;
/// `wasm-bindgen` exports for the browser / Tauri-WASM build. Compiled
/// only with the `wasm` feature.
#[cfg(feature = "wasm")]
pub mod wasm;
/// Phase 15 task `00092` - embedded Web UI handlers (HTML / JS / CSS
/// shipped via `include_str!`). Cytoscape.js graph explorer served by
/// the same `axum` router as the HTTP API. Compiled only with the
/// `http` feature.
#[cfg(feature = "http")]
pub mod web_ui;
/// Lowest-cost paths over weighted relationships for routing: A* with a
/// straight-line bound, or a bidirectional Dijkstra, over a chosen cost
/// property, relationship kinds and direction.
pub mod weighted_path;

/// Nearest nodes to a latitude/longitude, from a point index or a scan.
pub mod spatial;
/// Public-transport routing: the earliest arrival over a timetable of trips
/// stored on the relationships between stops.
pub mod timetable;
