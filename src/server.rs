//! Server-binary configuration and runtime helpers.
//!
//! Introduced by Phase 8.5 audit task `00112` to lift the previously
//! inlined env-var parsing out of `src/bin/server.rs` so each rule
//! (port bounds, host validity, data-dir non-emptiness) lives behind a
//! unit test. The binary itself is now a thin shim around
//! [`crate::server::Config::from_env`] + [`crate::server::run`].
//!
//! ## Rules this module implements
//!
//! - `drevo-rust` §"Error Handling" - _"Never `unwrap()` / `expect()`
//!   in library code"._ Every fallible code path returns a typed
//!   [`crate::server::ConfigError`]; the binary's `main` is the single
//!   boundary that logs the error and exits with a non-zero status.
//! - `drevo-rust` §"Async / Tokio" - the public API is sync where
//!   nothing awaits; only [`crate::server::run`] is `async`.
//! - `drevo-database` §"HTTP API" - the container convention
//!   (`0.0.0.0:8080`, `/data/drevo.redb`) is encoded as the
//!   [`crate::server::Config`] defaults so test code and the binary agree.
//!
//! ## Environment variables
//!
//! | Variable          | Default     | Description                       |
//! |-------------------|-------------|-----------------------------------|
//! | `DREVO_HOST`      | `0.0.0.0`   | Bind address (IPv4, IPv6, or DNS) |
//! | `DREVO_PORT`      | `8080`      | TCP port (1..=65535)              |
//! | `DREVO_DATA_DIR`  | `/data`     | Directory holding `native.wal`    |
//! | `DREVO_BACKUP_DIR` | `<data_dir>/backups` | Where `POST /admin/backup` writes physical backups |
//! | `DREVO_READ_ONLY` | `false`     | Serve every database read-only: reads, search and export work, writes and schema changes fail with `Neo.ClientError.General.ForbiddenOnReadOnlyDatabase`, and nothing in the data directory is written |
//! | `DREVO_AUTH`      | (unset)     | First user when there are none (`auth` feature), as Neo4j's `NEO4J_AUTH`: `user/password`, `none`, or unset for `neo4j` with a generated password that is logged once and must be changed. Users live in `<data_dir>/security.json`. |
//! | `DREVO_BOLT_PORT` | (unset)     | Serve Bolt on this port, same host as HTTP |
//! | `DREVO_SLOW_QUERY_MS` | unset (off) | Log every statement that runs longer, at WARN with its duration, text, parameter names (not values), protocol, user and database; it shows in the Web UI's problem feed and `drevo_slow_statements_total`. Changeable at runtime with `POST /config/slow-query`. `0` = off |
//! | `DREVO_MAX_TX_WRITES` | `1000000` | How many writes one explicit transaction may buffer before it commits; the statement that goes over fails with `Neo.ClientError.General.TransactionOutOfMemoryError` and the transaction is rolled back. `0` = no limit |
//! | `DREVO_EXPAND_MAX_HOPS` | `6` | The most `hops` one `drevo.graph.expand` call may ask for; more fails with an error naming the limit |
//! | `DREVO_RAG_TRACE_RETENTION_DAYS` | `0` (keep) | Delete `:ContextTrace` nodes (recorded by `drevo.rag.context` with a `session`) older than this many days, in every database, at startup and every 24 hours |
//! | `DREVO_INGEST_WORKERS` | `2` | Ingest-job items (`drevo.ingest.submit`) extracted at once, across every database; a job's `concurrency` is capped by it |
//! | `DREVO_INGEST_MAX_ATTEMPTS` | `5` | Attempts an ingest item gets when its job names no `maxAttempts` (1-100); after the last failed one the item is `dead` |
//! | `DREVO_COMMUNITY_MAX_LLM_SYNC` | `20` | The most communities one synchronous `drevo.community.summarize({mode: 'llm'})` may ask the chat model to summarise; more fails with an error pointing at `async: true` (a background job has no limit), and `mode: 'auto'` writes extractive summaries instead |
//! | `DREVO_INGEST_RETRY_BASE_MS` | `2000` | A failed ingest item waits `base × 2^attempts` (at most 5 minutes, less a random part of up to half) before it is tried again |
//! | `DREVO_EXPAND_MAX_NODES` | `5000` | The largest `maxNodes` one `drevo.graph.expand` call may ask for; more fails with an error naming the limit |
//! | `DREVO_TX_ISOLATION` | `snapshot` | When an explicit transaction may commit after others committed: `snapshot` (unless they touched the same records) or `serializable` (only if nothing committed) |
//! | `DREVO_TX_CONFLICT_HISTORY` | `10000` | Recent commits remembered to decide whether a transaction overlapped with them |
//! | `DREVO_MAX_CONNECTIONS` | `512` | Bolt connections served at once; one more is refused at `HELLO` with `Neo.TransientError.Request.NoThreadsAvailable`; `0` = no limit |
//! | `DREVO_HTTP_MAX_IN_FLIGHT` | `256` | HTTP requests served at once; one more gets `503` + `Retry-After`; health and metrics are exempt; `0` = no limit |
//! | `DREVO_IDLE_SESSION_TIMEOUT_MS` | `0` (off) | Close a Bolt connection that holds an open transaction and sends nothing for this long, rolling the transaction back |
//! | `DREVO_TLS_CERT`  | (unset)     | PEM certificate chain; with `DREVO_TLS_KEY`, HTTP is served as HTTPS, Bolt as `bolt+s://`, and gRPC and Arrow Flight over TLS (`bolt-tls` feature) |
//! | `DREVO_TLS_KEY`   | (unset)     | PEM private key (PKCS#8, PKCS#1 or SEC1) for `DREVO_TLS_CERT` |
//! | `DREVO_ENCRYPTION_KEY_FILE` | (unset) | File holding a 256-bit key as 64 hex digits; every database's log and sidecars are encrypted with it (`encryption` feature) |
//! | `DREVO_ENCRYPTION_KEY` | (unset) | The 64 hex digits themselves, instead of `DREVO_ENCRYPTION_KEY_FILE` |
//! | `DREVO_AUDIT_LOG` | `off`       | Security audit log (`auth` feature): `off`, `stdout`, or a file path (JSON lines, rotated at 10 MiB, 5 old files kept) |
//! | `DREVO_AUDIT_QUERY_TEXT` | `false` | Put a refused statement's text in its audit event |
//! | `DREVO_OIDC_ISSUER` | (unset) | Accept bearer tokens from this OpenID Connect provider (`oidc` feature): its exact `iss`, `https://` (or `http://` on this machine). Logins are then required |
//! | `DREVO_OIDC_AUDIENCE` | (required with an issuer) | A value the token's `aud` must hold, usually the client id |
//! | `DREVO_OIDC_USERNAME_CLAIM` | `sub` | The claim naming the user (`preferred_username`, `email`, …) |
//! | `DREVO_OIDC_ROLES_CLAIM` | `groups` | The claim listing the user's groups |
//! | `DREVO_OIDC_ROLE_MAP` | (none) | Groups to roles, `group=role` pairs: `admins=admin,devs=editor`. Unlisted groups give no role |
//! | `DREVO_ENGINE`    | `native-durable` | Serving engine. `native-durable` (default) - the WAL-backed native engine IS the store of record (`<data_dir>/native.wal`), no KV. `kv` still parses but its serving mode was removed (epic #444): a `kv` process warns and is served by the native engine. |
//!
//! With the `embeddings-proxy` feature (Phase 19 task `00217`), three more
//! variables opt the server into hosting `POST /v1/embeddings` by proxying a
//! configured upstream. They are read only when the feature is compiled in;
//! the upstream is taken solely from configuration, never from a request (the
//! SSRF boundary - OWASP A10):
//!
//! | Variable                    | Default | Description                         |
//! |-----------------------------|---------|-------------------------------------|
//! | `DREVO_EMBEDDINGS_UPSTREAM` | (unset) | Upstream embeddings URL (http/https); unset ⇒ `/v1/embeddings` answers 503 |
//! | `DREVO_EMBEDDINGS_API_KEY`  | (unset) | Bearer token forwarded to the upstream |
//! | `DREVO_EMBEDDINGS_MODEL`    | (unset) | Default model when a request omits `model` |
//!
//! ## Signal handling
//!
//! Graceful shutdown is driven by [`crate::server::shutdown_signal`]. On Unix it
//! races `SIGINT` (Ctrl+C) and `SIGTERM`; on non-Unix targets only
//! `Ctrl+C` is observed - Windows console `Ctrl+Break` and Windows
//! service-stop notifications are **not** wired today and the process
//! relies on `Ctrl+C` or `axum::serve`'s implicit drop. Tracked as a
//! Phase 8.5 follow-up under task `00113`'s cross-cutting items.

#![cfg(feature = "http")]

use std::net::SocketAddr;
use std::path::PathBuf;

/// Default bind address - every interface (container convention).
const DEFAULT_HOST: &str = "0.0.0.0";
/// Default HTTP port - 8080 is the de-facto unprivileged HTTP port
/// for containers.
const DEFAULT_PORT: u16 = 8080;
/// Default data directory - matches the volume mount in `Dockerfile`.
const DEFAULT_DATA_DIR: &str = "/data";

/// First non-privileged TCP port on most POSIX systems. Ports below
/// this value require `CAP_NET_BIND_SERVICE` (or root). Operators can
/// still set them - [`Config::is_privileged_port`] flags it so the
/// binary can emit an explicit warning.
const PRIVILEGED_PORT_CEILING: u16 = 1024;

/// Where databases keep the values of their records (`DREVO_STORAGE`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum StorageConfig {
    /// Every record whole in memory (`DREVO_STORAGE=memory`, the default).
    #[default]
    Memory,
    /// Values in the write-ahead log, read back through one cache shared by
    /// every database (`DREVO_STORAGE=disk`).
    Disk {
        /// The cache budget in megabytes (`DREVO_VALUE_CACHE_MB`); `None`
        /// sizes it to the data (see [`StorageConfig::value_cache`]).
        cache_mb: Option<u64>,
    },
}

/// Where databases on disk keep their relationships (`DREVO_RELATIONSHIPS`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RelationshipsConfig {
    /// Every relationship in memory (`DREVO_RELATIONSHIPS=memory`).
    Memory,
    /// Relationships and neighbour lists in store files next to each
    /// database's log (`DREVO_RELATIONSHIPS=disk`, the default).
    #[default]
    Disk,
}

impl RelationshipsConfig {
    /// The layout drevo-core opens a store with.
    #[must_use]
    pub fn layout(self) -> drevo_core::native::Relationships {
        match self {
            Self::Memory => drevo_core::native::Relationships::Memory,
            Self::Disk => drevo_core::native::Relationships::Disk,
        }
    }
}

impl StorageConfig {
    /// The least a cache sized to the data holds, in megabytes.
    pub const CACHE_FLOOR_MB: u64 = crate::native_service::CACHE_FLOOR_MB;
    /// The share of the values of the databases open on disk a cache sized
    /// to the data holds, in percent. Disk storage is there to keep memory
    /// down: a cache that held every value would take what memory storage
    /// takes, and reads of values it does not hold go to disk.
    pub const CACHE_DATA_PERCENT: u8 = crate::native_service::CACHE_DATA_PERCENT;

    /// The value cache for `DREVO_VALUE_CACHE_MB`: `cache_mb` megabytes
    /// when set; otherwise [`Self::CACHE_DATA_PERCENT`] of the values of the
    /// databases open on disk, counted as each opens, never below
    /// [`Self::CACHE_FLOOR_MB`].
    ///
    /// ```
    /// use drevo::server::StorageConfig;
    ///
    /// assert_eq!(StorageConfig::value_cache(Some(128)).stats().capacity, 128 << 20);
    /// // Nothing open yet: a cache sized to the data starts at its floor.
    /// assert_eq!(StorageConfig::value_cache(None).stats().capacity, 64 << 20);
    /// ```
    #[cfg(not(target_arch = "wasm32"))]
    #[must_use]
    pub fn value_cache(cache_mb: Option<u64>) -> drevo_core::native::ValueCache {
        match cache_mb {
            Some(mb) => drevo_core::native::ValueCache::new(
                usize::try_from(mb.saturating_mul(1 << 20)).unwrap_or(usize::MAX),
            ),
            None => crate::native_service::value_cache_sized_to_data(),
        }
    }
}

/// Server-binary configuration parsed from environment variables.
///
/// Construct with [`Config::from_env`]; consume via [`run`].
#[derive(Debug, Clone)]
pub struct Config {
    /// Bind host. Accepts IPv4/IPv6 literals (`0.0.0.0`, `::1`) and
    /// DNS names (validated lazily inside [`Config::socket_addr`]).
    pub host: String,
    /// TCP port to listen on.
    pub port: u16,
    /// Directory that holds the durable native store (`<data_dir>/native.wal`)
    /// and the persisted embeddings config.
    pub data_dir: PathBuf,
    /// Where `POST /admin/backup` writes backups (`DREVO_BACKUP_DIR`);
    /// `<data_dir>/backups` when unset.
    pub backup_dir: Option<PathBuf>,
    /// Which engine serves Cypher queries (engine flip, RFC #307 Phase 6).
    pub engine: EngineMode,
    /// Per-statement wall-clock limit from `DREVO_QUERY_TIMEOUT_MS` (#547);
    /// `None` (unset or `0`) means no limit.
    pub query_timeout: Option<std::time::Duration>,
    /// Log statements that run longer than this, from `DREVO_SLOW_QUERY_MS`;
    /// `None` (unset or `0`) means off.
    pub slow_query: Option<std::time::Duration>,
    /// How long a Bolt connection holding an open transaction may send
    /// nothing before it is closed and the transaction rolled back, from
    /// `DREVO_IDLE_SESSION_TIMEOUT_MS`; `None` (unset or `0`) means no limit.
    pub idle_session_timeout: Option<std::time::Duration>,
    /// Bolt connections served at once, from `DREVO_MAX_CONNECTIONS` (default
    /// [`crate::limits::DEFAULT_MAX_CONNECTIONS`]; `0` = no limit). One more is
    /// refused at `HELLO` with `Neo.TransientError.Request.NoThreadsAvailable`.
    pub max_connections: usize,
    /// HTTP requests served at once, from `DREVO_HTTP_MAX_IN_FLIGHT` (default
    /// [`crate::limits::DEFAULT_HTTP_MAX_IN_FLIGHT`]; `0` = no limit). One more
    /// gets `503` with `Retry-After`; `/health`, `/ready` and `/metrics` are
    /// always served.
    pub http_max_in_flight: usize,
    /// The directory of the cross-encoder that reranks hybrid-search
    /// candidates (#900), from `DREVO_RERANK_MODEL_DIR`; `None` (unset or
    /// blank) leaves rerank off. Read only by a server built with the
    /// `rerank-local` feature.
    pub rerank_model_dir: Option<PathBuf>,
    /// `DREVO_NER_MODEL_DIR` - the directory of the GLiNER model that
    /// `engine: 'local'` of `drevo.extract.*` finds entity mentions with
    /// (#902, feature `ner-local`); `None` (unset or blank) leaves the
    /// local engine off.
    pub ner_model_dir: Option<PathBuf>,
    /// `DREVO_EMBEDDINGS_LOCAL_DIR` - the directory of the sentence-embedding
    /// model the built-in embedder loads at startup (#901, feature
    /// `embeddings-local`); `None` (the default) keeps it off.
    pub embeddings_local_dir: Option<PathBuf>,
    /// `DREVO_EMBEDDINGS_LOCAL_PREFIX` - text put before every input of the
    /// built-in embedder (`"query: "` for e5 models); kept as given, spaces
    /// included. `None` when unset or empty.
    pub embeddings_local_prefix: Option<String>,
    /// `DREVO_EMBEDDINGS_BACKEND` - which embedder serves when both an
    /// upstream and a local model are configured (`upstream` or `local`).
    pub embeddings_backend: Option<crate::embeddings::BackendChoice>,
    /// How many recent commits each database remembers to classify a rejected
    /// explicit-transaction commit, from `DREVO_TX_CONFLICT_HISTORY` (issue
    /// #749; default [`drevo_core::conflict::DEFAULT_HISTORY`]).
    pub tx_conflict_history: usize,
    /// The isolation of explicit transactions that do not ask for one, from
    /// `DREVO_TX_ISOLATION` (`snapshot`, the default, or `serializable`).
    pub tx_isolation: crate::native::Isolation,
    /// How many writes one explicit transaction may buffer before it commits,
    /// from `DREVO_MAX_TX_WRITES` (default
    /// [`crate::limits::DEFAULT_MAX_TX_WRITES`]; `0` = no limit, `None`).
    pub max_tx_writes: Option<usize>,
    /// The most `hops` one `drevo.graph.expand` call may ask for, from
    /// `DREVO_EXPAND_MAX_HOPS` (default 6).
    pub expand_max_hops: usize,
    /// The largest `maxNodes` one `drevo.graph.expand` call may ask for, from
    /// `DREVO_EXPAND_MAX_NODES` (default 5000).
    pub expand_max_nodes: usize,
    /// Prune `:ContextTrace` nodes older than this many days at startup and
    /// every 24 hours, from `DREVO_RAG_TRACE_RETENTION_DAYS` (default `0`:
    /// keep them forever).
    pub rag_trace_retention_days: u64,
    /// The most communities one synchronous `drevo.community.summarize` with
    /// `mode: 'llm'` may summarise, from `DREVO_COMMUNITY_MAX_LLM_SYNC`
    /// (default 20).
    pub community_max_llm_sync: usize,
    /// The ingest-job limits, from `DREVO_INGEST_WORKERS`,
    /// `DREVO_INGEST_MAX_ATTEMPTS` and `DREVO_INGEST_RETRY_BASE_MS`.
    pub ingest: crate::ingest::IngestSettings,
    /// Report a prepared two-phase-commit transaction (#556) at ERROR once it
    /// is older than this, from `DREVO_PREPARED_TX_WARN_SECS` (default 60;
    /// `0` disables the alert).
    pub prepared_tx_warn: Option<std::time::Duration>,
    /// Opt-in heuristic rollback of prepared transactions older than this,
    /// from `DREVO_PREPARED_TX_TIMEOUT_SECS` (#556; unset or `0` = never -
    /// the default, as resolving behind the coordinator's back can break
    /// atomicity across stores).
    pub prepared_tx_timeout: Option<std::time::Duration>,
    /// Body formats the HTTP API offers next to JSON, from
    /// `DREVO_HTTP_FORMATS` (issue #581; default `json`).
    pub http_formats: crate::wire_format::WireFormats,
    /// Write-ahead-log encoding from `DREVO_WAL_FORMAT` (issue #582; default
    /// `json`). Applied to every store at open, by compaction.
    pub wal_format: crate::wal_format::WalFormat,
    /// Where databases keep the values of their records, from
    /// `DREVO_STORAGE` and `DREVO_VALUE_CACHE_MB` (default: in memory).
    pub storage: StorageConfig,
    /// Where databases on disk keep their relationships, from
    /// `DREVO_RELATIONSHIPS` (default: on disk).
    pub relationships: RelationshipsConfig,
    /// The size in megabytes of the one cache databases on disk read their
    /// values through, from `DREVO_VALUE_CACHE_MB`: every database with
    /// `DREVO_STORAGE=disk`, and those created with `OPTIONS {storage:
    /// 'disk'}` on a server in memory. `None` (unset) sizes it to the data
    /// ([`StorageConfig::value_cache`]).
    pub value_cache_mb: Option<u64>,
    /// Port of the gRPC API from `DREVO_GRPC_PORT` (issue #583); `None`
    /// (unset) serves no gRPC. Needs a build with the `grpc` feature.
    pub grpc_port: Option<u16>,
    /// Port of the Arrow Flight endpoint from `DREVO_FLIGHT_PORT` (issue
    /// #584); `None` serves none. Needs the `arrow-flight` feature.
    pub flight_port: Option<u16>,
    /// Port of the Bolt listener from `DREVO_BOLT_PORT`; `None` (unset or not
    /// a port) serves no Bolt.
    pub bolt_port: Option<u16>,
    /// The certificate and key from `DREVO_TLS_CERT` / `DREVO_TLS_KEY`; when
    /// set, HTTP is served as HTTPS and Bolt as `bolt+s://`. Needs the
    /// `bolt-tls` feature.
    pub tls: Option<TlsFiles>,
    /// Where the security audit log goes, from `DREVO_AUDIT_LOG` (#637).
    pub audit_log: AuditLog,
    /// Whether a refused statement's text goes into its audit event, from
    /// `DREVO_AUDIT_QUERY_TEXT`.
    pub audit_query_text: bool,
    /// Serve every database read-only, from `DREVO_READ_ONLY`.
    pub read_only: bool,
    /// The key every store is encrypted with, from
    /// `DREVO_ENCRYPTION_KEY_FILE` or `DREVO_ENCRYPTION_KEY`;
    /// `None` keeps the data in the clear. Its `Debug` output hides it.
    #[cfg(feature = "encryption")]
    pub encryption_key: Option<drevo_core::encryption::Key>,
    /// The identity provider whose bearer tokens sign users in, from
    /// `DREVO_OIDC_*`; `None` without `DREVO_OIDC_ISSUER`.
    pub oidc: Option<OidcSettings>,
    /// How to create the first user, from `DREVO_AUTH` (Neo4j's `NEO4J_AUTH`
    /// format): `user/password`, `none`, or unset for `neo4j` with a generated
    /// password. Its `Debug` output hides the password.
    #[cfg(feature = "auth")]
    pub auth: drevo_auth::users::Bootstrap,
}

/// Where security audit events go (#637).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum AuditLog {
    /// Nowhere (failed logins and refusals still reach the server log and
    /// the Web UI's problem feed).
    #[default]
    Off,
    /// JSON lines on standard output.
    Stdout,
    /// JSON lines appended to this file, rotated by size.
    File(PathBuf),
}

/// An OpenID Connect provider, from `DREVO_OIDC_*`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OidcSettings {
    /// The tokens' exact `iss`; the discovery document is under it.
    pub issuer: String,
    /// A value the tokens' `aud` must hold.
    pub audience: String,
    /// The claim naming the user.
    pub username_claim: String,
    /// The claim listing the user's groups.
    pub roles_claim: Option<String>,
    /// Group → roles.
    pub role_map: std::collections::BTreeMap<String, Vec<String>>,
}

/// The PEM files a TLS-serving server reads at startup.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TlsFiles {
    /// The certificate chain, leaf first.
    pub cert: PathBuf,
    /// The private key.
    pub key: PathBuf,
}

/// Cypher execution engine selection, parsed from `DREVO_ENGINE`: the legacy
/// KV store, or the durable native engine (the store of record).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum EngineMode {
    /// The durable native engine IS the store of record - no KV store at
    /// all - and the **only** serving mode (epic #444). Serves the full
    /// native HTTP surface ([`crate::native_api::build_native_router`]) and,
    /// when `DREVO_BOLT_PORT` is set, Bolt.
    #[default]
    NativeDurable,
    /// Legacy KV storage engine. Its *serving* path has been removed - the
    /// value still parses (the KV code still compiles for the test corpus),
    /// but [`run`] no longer serves it: a `DREVO_ENGINE=kv` process warns and
    /// serves with the durable native engine instead.
    Kv,
}

/// Errors produced while parsing or validating a [`Config`].
#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    /// The encryption key could not be read or is malformed, both key
    /// variables are set, or the build has no encryption.
    #[error("invalid encryption key: {reason}")]
    InvalidEncryptionKey {
        /// What is wrong.
        reason: String,
    },
    /// `DREVO_PORT` could not be parsed as a `u16` in `1..=65535`, or
    /// was explicitly zero (which `bind(2)` interprets as "kernel
    /// chooses a port" and is invariably an operator mistake here).
    #[error("invalid DREVO_PORT value `{value}`: {reason}")]
    InvalidPort {
        /// The raw env-var value.
        value: String,
        /// Human-readable parse failure.
        reason: String,
    },
    /// `DREVO_HOST` could not be resolved to a `SocketAddr` together
    /// with the configured port.
    #[error("invalid DREVO_HOST value `{value}`: {reason}")]
    InvalidHost {
        /// The raw env-var value.
        value: String,
        /// Human-readable parse failure.
        reason: String,
    },
    /// `DREVO_DATA_DIR` was set to an empty string. (Non-empty values -
    /// absolute or relative - are accepted; existence is verified
    /// later when the durable native store opens the data directory.)
    #[error("invalid DREVO_DATA_DIR: {reason}")]
    InvalidDataDir {
        /// Human-readable parse failure.
        reason: String,
    },
    /// `DREVO_ENGINE` was set to an unknown engine name.
    #[error("invalid DREVO_ENGINE value `{value}`: expected `kv`, `native`, or `native-durable`")]
    InvalidEngine {
        /// The raw env-var value.
        value: String,
    },
    /// `DREVO_PREPARED_TX_TIMEOUT_SECS` was not a non-negative integer.
    #[error(
        "invalid DREVO_PREPARED_TX_TIMEOUT_SECS value `{value}`: expected seconds (0 = never)"
    )]
    InvalidPreparedTxTimeout {
        /// The raw env-var value.
        value: String,
    },
    /// `DREVO_PREPARED_TX_WARN_SECS` was not a non-negative integer.
    #[error("invalid DREVO_PREPARED_TX_WARN_SECS value `{value}`: expected seconds (0 = off)")]
    InvalidPreparedTxWarn {
        /// The raw env-var value.
        value: String,
    },
    /// `DREVO_QUERY_TIMEOUT_MS` was not a non-negative integer.
    #[error(
        "invalid DREVO_QUERY_TIMEOUT_MS value `{value}`: expected milliseconds (0 = no limit)"
    )]
    InvalidQueryTimeout {
        /// The raw env-var value.
        value: String,
    },
    /// `DREVO_EMBEDDINGS_BACKEND` names no known backend (#901).
    #[error("invalid DREVO_EMBEDDINGS_BACKEND value `{value}`: expected `upstream` or `local`")]
    InvalidEmbeddingsBackend {
        /// The raw env-var value.
        value: String,
    },
    /// `DREVO_SLOW_QUERY_MS` was not a non-negative integer.
    #[error("invalid DREVO_SLOW_QUERY_MS value `{value}`: expected milliseconds (0 = off)")]
    InvalidSlowQuery {
        /// The raw env-var value.
        value: String,
    },
    /// `DREVO_IDLE_SESSION_TIMEOUT_MS` was not a non-negative integer.
    #[error(
        "invalid DREVO_IDLE_SESSION_TIMEOUT_MS value `{value}`: expected milliseconds (0 = no limit)"
    )]
    InvalidIdleSessionTimeout {
        /// The raw env-var value.
        value: String,
    },
    /// `DREVO_MAX_CONNECTIONS` was not a non-negative integer.
    #[error("invalid DREVO_MAX_CONNECTIONS value `{value}`: expected a number of connections (0 = no limit)")]
    InvalidMaxConnections {
        /// The raw env-var value.
        value: String,
    },
    /// `DREVO_HTTP_MAX_IN_FLIGHT` was not a non-negative integer.
    #[error("invalid DREVO_HTTP_MAX_IN_FLIGHT value `{value}`: expected a number of requests (0 = no limit)")]
    InvalidHttpMaxInFlight {
        /// The raw env-var value.
        value: String,
    },
    /// `DREVO_TX_CONFLICT_HISTORY` was not a positive integer.
    #[error(
        "invalid DREVO_TX_CONFLICT_HISTORY value `{value}`: expected the number of commits to remember (at least 1)"
    )]
    InvalidTxConflictHistory {
        /// The raw env-var value.
        value: String,
    },
    /// `DREVO_TX_ISOLATION` was neither `snapshot` nor `serializable`.
    #[error("invalid DREVO_TX_ISOLATION value `{value}`: expected `snapshot` or `serializable`")]
    InvalidTxIsolation {
        /// The raw env-var value.
        value: String,
    },
    /// `DREVO_MAX_TX_WRITES` was not a whole number.
    #[error("invalid DREVO_MAX_TX_WRITES value `{value}`: expected a whole number of writes (0 = no limit)")]
    InvalidMaxTxWrites {
        /// The raw env-var value.
        value: String,
    },
    /// `DREVO_EXPAND_MAX_HOPS` was not a positive integer.
    #[error(
        "invalid DREVO_EXPAND_MAX_HOPS value `{value}`: expected a whole number of hops, at least 1"
    )]
    InvalidExpandMaxHops {
        /// The raw env-var value.
        value: String,
    },
    /// `DREVO_RAG_TRACE_RETENTION_DAYS` was not a whole number.
    #[error(
        "invalid DREVO_RAG_TRACE_RETENTION_DAYS value `{value}`: expected a whole number of days (0 = keep traces forever)"
    )]
    InvalidRagTraceRetention {
        /// The raw env-var value.
        value: String,
    },
    /// `DREVO_COMMUNITY_MAX_LLM_SYNC` was not a positive integer.
    #[error(
        "invalid DREVO_COMMUNITY_MAX_LLM_SYNC value `{value}`: expected a whole number of communities, at least 1"
    )]
    InvalidCommunityMaxLlmSync {
        /// The raw env-var value.
        value: String,
    },
    /// `DREVO_INGEST_WORKERS` was not a positive integer.
    #[error(
        "invalid DREVO_INGEST_WORKERS value `{value}`: expected a whole number of items in flight, at least 1"
    )]
    InvalidIngestWorkers {
        /// The raw env-var value.
        value: String,
    },
    /// `DREVO_INGEST_MAX_ATTEMPTS` was not a whole number from 1 to 100.
    #[error(
        "invalid DREVO_INGEST_MAX_ATTEMPTS value `{value}`: expected a whole number of attempts from 1 to 100"
    )]
    InvalidIngestMaxAttempts {
        /// The raw env-var value.
        value: String,
    },
    /// `DREVO_INGEST_RETRY_BASE_MS` was not a positive integer.
    #[error(
        "invalid DREVO_INGEST_RETRY_BASE_MS value `{value}`: expected a whole number of milliseconds, at least 1"
    )]
    InvalidIngestRetryBase {
        /// The raw env-var value.
        value: String,
    },
    /// `DREVO_EXPAND_MAX_NODES` was not a positive integer.
    #[error(
        "invalid DREVO_EXPAND_MAX_NODES value `{value}`: expected a whole number of nodes, at least 1"
    )]
    InvalidExpandMaxNodes {
        /// The raw env-var value.
        value: String,
    },
    /// `DREVO_HTTP_FORMATS` named an unknown format or one not compiled in.
    #[error("invalid DREVO_HTTP_FORMATS: {0}")]
    InvalidHttpFormats(#[from] crate::wire_format::FormatsError),
    /// `DREVO_GRPC_PORT` was not a port, or the build has no gRPC API.
    #[error("invalid DREVO_GRPC_PORT `{value}`: {reason}")]
    InvalidGrpcPort {
        /// The raw env-var value.
        value: String,
        /// Why it was rejected.
        reason: String,
    },
    /// `DREVO_FLIGHT_PORT` was not a port, or the build has no Flight endpoint.
    #[error("invalid DREVO_FLIGHT_PORT `{value}`: {reason}")]
    InvalidFlightPort {
        /// The raw env-var value.
        value: String,
        /// Why it was rejected.
        reason: String,
    },
    /// `DREVO_WAL_FORMAT` named an unknown format or one not compiled in.
    #[error(
        "invalid DREVO_WAL_FORMAT: {0}; rebuild with the matching `format-*` feature if needed"
    )]
    InvalidWalFormat(#[from] crate::wal_format::WalFormatError),
    /// `DREVO_STORAGE` is neither `memory` nor `disk`.
    #[error("invalid DREVO_STORAGE `{value}`: expected memory or disk")]
    InvalidStorage {
        /// The value as given.
        value: String,
    },
    /// `DREVO_RELATIONSHIPS` is neither `memory` nor `disk`.
    #[error("invalid DREVO_RELATIONSHIPS `{value}`: expected memory or disk")]
    InvalidRelationships {
        /// The value as given.
        value: String,
    },
    /// `DREVO_VALUE_CACHE_MB` is not a positive number of megabytes.
    #[error("invalid DREVO_VALUE_CACHE_MB `{value}`: expected a positive number of megabytes")]
    InvalidValueCache {
        /// The value as given.
        value: String,
    },
    /// Only one of `DREVO_TLS_CERT` / `DREVO_TLS_KEY` was set, or the build
    /// has no TLS.
    #[error("invalid audit settings: {reason}")]
    InvalidAudit {
        /// Why they were rejected.
        reason: String,
    },
    /// `DREVO_READ_ONLY` is not a boolean.
    #[error("invalid DREVO_READ_ONLY value `{value}`: expected true or false")]
    InvalidReadOnly {
        /// The value as given.
        value: String,
    },
    /// A `DREVO_OIDC_*` setting is missing or malformed, or the build has
    /// no `oidc` feature.
    #[error("invalid identity provider settings: {reason}")]
    InvalidOidc {
        /// Why they were rejected.
        reason: String,
    },
    /// Only one of `DREVO_TLS_CERT` / `DREVO_TLS_KEY` was set, or the build
    /// has no TLS.
    #[error("invalid TLS settings: {reason}")]
    InvalidTls {
        /// Why they were rejected.
        reason: String,
    },
    /// `DREVO_AUTH` was malformed, or the build has no user management. The
    /// message never contains the password.
    #[error("invalid DREVO_AUTH: {reason}")]
    InvalidAuth {
        /// Why it was rejected.
        reason: String,
    },
}

impl Config {
    /// Parse a [`Config`] from a getter that mimics [`std::env::var`].
    ///
    /// Splitting the getter from `std::env` lets the tests exercise
    /// each validation rule deterministically without mutating the
    /// process-global environment.
    ///
    /// # Errors
    ///
    /// Returns [`ConfigError`] when any of the three known variables
    /// is present but malformed. Missing variables fall back to the
    /// documented defaults (no error).
    pub fn from_env<F>(getter: F) -> Result<Self, ConfigError>
    where
        F: Fn(&str) -> Option<String>,
    {
        let host = getter("DREVO_HOST").unwrap_or_else(|| DEFAULT_HOST.to_string());
        if host.is_empty() {
            return Err(ConfigError::InvalidHost {
                value: host,
                reason: "host must not be empty".to_string(),
            });
        }

        let port = match getter("DREVO_PORT") {
            None => DEFAULT_PORT,
            Some(raw) => parse_port(&raw)?,
        };

        let data_dir_raw = getter("DREVO_DATA_DIR").unwrap_or_else(|| DEFAULT_DATA_DIR.to_string());
        if data_dir_raw.is_empty() {
            return Err(ConfigError::InvalidDataDir {
                reason: "DREVO_DATA_DIR must not be empty".to_string(),
            });
        }

        let engine = match getter("DREVO_ENGINE") {
            None => EngineMode::default(),
            Some(raw) => match raw.trim().to_ascii_lowercase().as_str() {
                "kv" => EngineMode::Kv,
                "native-durable" => EngineMode::NativeDurable,
                _ => return Err(ConfigError::InvalidEngine { value: raw }),
            },
        };

        let embeddings_local_dir = getter("DREVO_EMBEDDINGS_LOCAL_DIR")
            .map(|raw| raw.trim().to_string())
            .filter(|dir| !dir.is_empty())
            .map(PathBuf::from);
        // Kept as given: an e5 prefix ends with a space.
        let embeddings_local_prefix =
            getter("DREVO_EMBEDDINGS_LOCAL_PREFIX").filter(|prefix| !prefix.is_empty());
        let embeddings_backend = match getter("DREVO_EMBEDDINGS_BACKEND") {
            Some(raw) if !raw.trim().is_empty() => {
                match crate::embeddings::BackendChoice::parse(&raw) {
                    Some(choice) => Some(choice),
                    None => return Err(ConfigError::InvalidEmbeddingsBackend { value: raw }),
                }
            }
            _ => None,
        };

        let rerank_model_dir = getter("DREVO_RERANK_MODEL_DIR")
            .map(|raw| raw.trim().to_string())
            .filter(|dir| !dir.is_empty())
            .map(PathBuf::from);
        let ner_model_dir = getter("DREVO_NER_MODEL_DIR")
            .map(|raw| raw.trim().to_string())
            .filter(|dir| !dir.is_empty())
            .map(PathBuf::from);

        let query_timeout = match getter("DREVO_QUERY_TIMEOUT_MS") {
            None => None,
            Some(raw) => match raw.trim().parse::<u64>() {
                Ok(0) => None,
                Ok(ms) => Some(std::time::Duration::from_millis(ms)),
                Err(_) => return Err(ConfigError::InvalidQueryTimeout { value: raw }),
            },
        };
        let slow_query = match getter("DREVO_SLOW_QUERY_MS") {
            None => None,
            Some(raw) => match raw.trim().parse::<u64>() {
                Ok(0) => None,
                Ok(ms) => Some(std::time::Duration::from_millis(ms)),
                Err(_) => return Err(ConfigError::InvalidSlowQuery { value: raw }),
            },
        };

        let idle_session_timeout = match getter("DREVO_IDLE_SESSION_TIMEOUT_MS") {
            None => None,
            Some(raw) => match raw.trim().parse::<u64>() {
                Ok(0) => None,
                Ok(ms) => Some(std::time::Duration::from_millis(ms)),
                Err(_) => return Err(ConfigError::InvalidIdleSessionTimeout { value: raw }),
            },
        };

        let max_connections = match getter("DREVO_MAX_CONNECTIONS") {
            None => crate::limits::DEFAULT_MAX_CONNECTIONS,
            Some(raw) => raw
                .trim()
                .parse::<usize>()
                .map_err(|_| ConfigError::InvalidMaxConnections { value: raw })?,
        };
        let http_max_in_flight = match getter("DREVO_HTTP_MAX_IN_FLIGHT") {
            None => crate::limits::DEFAULT_HTTP_MAX_IN_FLIGHT,
            Some(raw) => raw
                .trim()
                .parse::<usize>()
                .map_err(|_| ConfigError::InvalidHttpMaxInFlight { value: raw })?,
        };

        let tx_conflict_history = match getter("DREVO_TX_CONFLICT_HISTORY") {
            None => drevo_core::conflict::DEFAULT_HISTORY,
            Some(raw) => match raw.trim().parse::<usize>() {
                Ok(n) if n >= 1 => n,
                _ => return Err(ConfigError::InvalidTxConflictHistory { value: raw }),
            },
        };
        let tx_isolation = match getter("DREVO_TX_ISOLATION") {
            None => crate::native::Isolation::Snapshot,
            Some(raw) => match raw.trim().to_ascii_lowercase().as_str() {
                "snapshot" => crate::native::Isolation::Snapshot,
                "serializable" => crate::native::Isolation::Serializable,
                _ => return Err(ConfigError::InvalidTxIsolation { value: raw }),
            },
        };
        let max_tx_writes = match getter("DREVO_MAX_TX_WRITES") {
            None => Some(crate::limits::DEFAULT_MAX_TX_WRITES),
            Some(raw) => match raw.trim().parse::<usize>() {
                Ok(0) => None,
                Ok(n) => Some(n),
                Err(_) => return Err(ConfigError::InvalidMaxTxWrites { value: raw }),
            },
        };

        let expand_max_hops = match getter("DREVO_EXPAND_MAX_HOPS") {
            None => crate::cypher::expand::DEFAULT_EXPAND_MAX_HOPS,
            Some(raw) => match raw.trim().parse::<usize>() {
                Ok(n) if n >= 1 => n,
                _ => return Err(ConfigError::InvalidExpandMaxHops { value: raw }),
            },
        };
        let expand_max_nodes = match getter("DREVO_EXPAND_MAX_NODES") {
            None => crate::cypher::expand::DEFAULT_EXPAND_MAX_NODES,
            Some(raw) => match raw.trim().parse::<usize>() {
                Ok(n) if n >= 1 => n,
                _ => return Err(ConfigError::InvalidExpandMaxNodes { value: raw }),
            },
        };

        let rag_trace_retention_days = match getter("DREVO_RAG_TRACE_RETENTION_DAYS") {
            None => 0,
            Some(raw) => match raw.trim().parse::<u64>() {
                Ok(days) => days,
                Err(_) => return Err(ConfigError::InvalidRagTraceRetention { value: raw }),
            },
        };

        let community_max_llm_sync = match getter("DREVO_COMMUNITY_MAX_LLM_SYNC") {
            None => crate::community::llm::DEFAULT_MAX_LLM_SYNC,
            Some(raw) => match raw.trim().parse::<usize>() {
                Ok(n) if n >= 1 => n,
                _ => return Err(ConfigError::InvalidCommunityMaxLlmSync { value: raw }),
            },
        };

        let ingest = crate::ingest::IngestSettings {
            workers: match getter("DREVO_INGEST_WORKERS") {
                None => crate::ingest::DEFAULT_WORKERS,
                Some(raw) => match raw.trim().parse::<usize>() {
                    Ok(n) if n >= 1 => n,
                    _ => return Err(ConfigError::InvalidIngestWorkers { value: raw }),
                },
            },
            max_attempts: match getter("DREVO_INGEST_MAX_ATTEMPTS") {
                None => crate::ingest::DEFAULT_MAX_ATTEMPTS,
                Some(raw) => match raw.trim().parse::<u32>() {
                    Ok(n) if (1..=100).contains(&n) => n,
                    _ => return Err(ConfigError::InvalidIngestMaxAttempts { value: raw }),
                },
            },
            retry_base: match getter("DREVO_INGEST_RETRY_BASE_MS") {
                None => crate::ingest::DEFAULT_RETRY_BASE,
                Some(raw) => match raw.trim().parse::<u64>() {
                    Ok(ms) if ms >= 1 => std::time::Duration::from_millis(ms),
                    _ => return Err(ConfigError::InvalidIngestRetryBase { value: raw }),
                },
            },
            jitter_seed: None,
        };

        let prepared_tx_warn = match getter("DREVO_PREPARED_TX_WARN_SECS") {
            None => Some(std::time::Duration::from_secs(60)),
            Some(raw) => match raw.trim().parse::<u64>() {
                Ok(0) => None,
                Ok(secs) => Some(std::time::Duration::from_secs(secs)),
                Err(_) => return Err(ConfigError::InvalidPreparedTxWarn { value: raw }),
            },
        };

        let prepared_tx_timeout = match getter("DREVO_PREPARED_TX_TIMEOUT_SECS") {
            None => None,
            Some(raw) => match raw.trim().parse::<u64>() {
                Ok(0) => None,
                Ok(secs) => Some(std::time::Duration::from_secs(secs)),
                Err(_) => return Err(ConfigError::InvalidPreparedTxTimeout { value: raw }),
            },
        };

        let http_formats = match getter("DREVO_HTTP_FORMATS") {
            None => crate::wire_format::WireFormats::default(),
            Some(raw) => raw.parse()?,
        };

        let wal_format = match getter("DREVO_WAL_FORMAT") {
            None => crate::wal_format::WalFormat::default(),
            Some(raw) => raw.parse()?,
        };

        let value_cache_mb = match getter("DREVO_VALUE_CACHE_MB") {
            None => None,
            Some(raw) => match raw.trim().parse::<u64>() {
                Ok(mb) if mb > 0 => Some(mb),
                _ => return Err(ConfigError::InvalidValueCache { value: raw }),
            },
        };
        let storage = match getter("DREVO_STORAGE") {
            None => StorageConfig::Memory,
            Some(raw) => match raw.trim().to_ascii_lowercase().as_str() {
                "memory" => StorageConfig::Memory,
                "disk" => StorageConfig::Disk {
                    cache_mb: value_cache_mb,
                },
                _ => return Err(ConfigError::InvalidStorage { value: raw }),
            },
        };

        let relationships = match getter("DREVO_RELATIONSHIPS") {
            None => RelationshipsConfig::Disk,
            Some(raw) => match raw.trim().to_ascii_lowercase().as_str() {
                "memory" => RelationshipsConfig::Memory,
                "disk" => RelationshipsConfig::Disk,
                _ => return Err(ConfigError::InvalidRelationships { value: raw }),
            },
        };

        let grpc_port = match getter("DREVO_GRPC_PORT") {
            None => None,
            Some(raw) => {
                let port = parse_port(raw.trim()).map_err(|_| ConfigError::InvalidGrpcPort {
                    value: raw.clone(),
                    reason: "expected a port number 1-65535".to_string(),
                })?;
                if !cfg!(feature = "grpc") {
                    return Err(ConfigError::InvalidGrpcPort {
                        value: raw,
                        reason: "this build has no gRPC API; rebuild with the `grpc` feature"
                            .to_string(),
                    });
                }
                Some(port)
            }
        };

        let flight_port = match getter("DREVO_FLIGHT_PORT") {
            None => None,
            Some(raw) => {
                let port = parse_port(raw.trim()).map_err(|_| ConfigError::InvalidFlightPort {
                    value: raw.clone(),
                    reason: "expected a port number 1-65535".to_string(),
                })?;
                if !cfg!(feature = "arrow-flight") {
                    return Err(ConfigError::InvalidFlightPort {
                        value: raw,
                        reason: "this build has no Arrow Flight endpoint; rebuild with the \
                                 `arrow-flight` feature"
                            .to_string(),
                    });
                }
                Some(port)
            }
        };

        let bolt_port = getter("DREVO_BOLT_PORT").and_then(|raw| raw.trim().parse::<u16>().ok());

        let tls = match (getter("DREVO_TLS_CERT"), getter("DREVO_TLS_KEY")) {
            (None, None) => None,
            (Some(cert), Some(key)) if !cert.is_empty() && !key.is_empty() => {
                if !cfg!(feature = "bolt-tls") {
                    return Err(ConfigError::InvalidTls {
                        reason: "this build has no TLS; rebuild with the `bolt-tls` feature"
                            .to_string(),
                    });
                }
                Some(TlsFiles {
                    cert: PathBuf::from(cert),
                    key: PathBuf::from(key),
                })
            }
            _ => {
                return Err(ConfigError::InvalidTls {
                    reason: "set both DREVO_TLS_CERT and DREVO_TLS_KEY, or neither".to_string(),
                })
            }
        };

        let audit_log = match getter("DREVO_AUDIT_LOG").as_deref().map(str::trim) {
            None | Some("") => AuditLog::Off,
            Some(v) if v.eq_ignore_ascii_case("off") => AuditLog::Off,
            Some(v) if !cfg!(feature = "auth") => {
                return Err(ConfigError::InvalidAudit {
                    reason: format!(
                        "DREVO_AUDIT_LOG={v}: this build has no user management; rebuild with the `auth` feature"
                    ),
                })
            }
            Some(v) if v.eq_ignore_ascii_case("stdout") => AuditLog::Stdout,
            Some(path) => AuditLog::File(PathBuf::from(path)),
        };
        let audit_query_text = match getter("DREVO_AUDIT_QUERY_TEXT").as_deref().map(str::trim) {
            None | Some("") => false,
            Some(v) => match v.to_ascii_lowercase().as_str() {
                "1" | "true" | "yes" | "on" => true,
                "0" | "false" | "no" | "off" => false,
                _ => {
                    return Err(ConfigError::InvalidAudit {
                        reason: format!("DREVO_AUDIT_QUERY_TEXT={v}: expected true or false"),
                    })
                }
            },
        };

        let read_only = match getter("DREVO_READ_ONLY").as_deref().map(str::trim) {
            None | Some("") => false,
            Some(v) => match v.to_ascii_lowercase().as_str() {
                "1" | "true" | "yes" | "on" => true,
                "0" | "false" | "no" | "off" => false,
                _ => {
                    return Err(ConfigError::InvalidReadOnly {
                        value: v.to_string(),
                    })
                }
            },
        };

        let oidc = oidc_settings(&getter)?;
        #[cfg(feature = "encryption")]
        let encryption_key = encryption_key(&getter)?;
        #[cfg(not(feature = "encryption"))]
        if getter("DREVO_ENCRYPTION_KEY_FILE").is_some() || getter("DREVO_ENCRYPTION_KEY").is_some()
        {
            return Err(ConfigError::InvalidEncryptionKey {
                reason: "this build has no encryption; rebuild with the `encryption` feature"
                    .to_string(),
            });
        }

        let auth_raw = getter("DREVO_AUTH");
        #[cfg(feature = "auth")]
        let auth = drevo_auth::users::Bootstrap::parse(auth_raw.as_deref()).map_err(|e| {
            ConfigError::InvalidAuth {
                reason: format!("{e}; expected user/password or none"),
            }
        })?;
        #[cfg(not(feature = "auth"))]
        if auth_raw.is_some_and(|raw| !raw.eq_ignore_ascii_case("none")) {
            return Err(ConfigError::InvalidAuth {
                reason: "this build has no user management; rebuild with the `auth` feature"
                    .to_string(),
            });
        }

        Ok(Self {
            #[cfg(feature = "auth")]
            auth,
            host,
            port,
            data_dir: PathBuf::from(data_dir_raw),
            backup_dir: getter("DREVO_BACKUP_DIR")
                .filter(|d| !d.trim().is_empty())
                .map(PathBuf::from),
            engine,
            query_timeout,
            slow_query,
            idle_session_timeout,
            max_connections,
            http_max_in_flight,
            rerank_model_dir,
            ner_model_dir,
            embeddings_local_dir,
            embeddings_local_prefix,
            embeddings_backend,
            tx_conflict_history,
            tx_isolation,
            max_tx_writes,
            expand_max_hops,
            expand_max_nodes,
            rag_trace_retention_days,
            community_max_llm_sync,
            ingest,
            prepared_tx_warn,
            prepared_tx_timeout,
            http_formats,
            wal_format,
            storage,
            relationships,
            value_cache_mb,
            grpc_port,
            flight_port,
            bolt_port,
            tls,
            audit_log,
            audit_query_text,
            read_only,
            #[cfg(feature = "encryption")]
            encryption_key,
            oidc,
        })
    }

    /// Resolve the bind address.
    ///
    /// # Errors
    ///
    /// Returns [`ConfigError::InvalidHost`] when `host:port` cannot be
    /// parsed as a [`SocketAddr`].
    pub fn socket_addr(&self) -> Result<SocketAddr, ConfigError> {
        // IPv6 literals contain colons and must be bracketed before
        // appending `:port` so the SocketAddr parser can disambiguate
        // the port separator from the address colons. The colon test
        // also accepts bracketed IPv6 input that the operator might
        // have provided directly (`[::1]`).
        let host_for_addr = if self.host.contains(':') && !self.host.starts_with('[') {
            format!("[{}]", self.host)
        } else {
            self.host.clone()
        };
        let raw = format!("{}:{}", host_for_addr, self.port);
        raw.parse::<SocketAddr>()
            .map_err(|err| ConfigError::InvalidHost {
                value: self.host.clone(),
                reason: err.to_string(),
            })
    }

    /// True when the configured port is below `1024` and therefore
    /// requires elevated privileges on most POSIX systems. The binary
    /// uses this to emit a one-shot warning at startup; it never
    /// rejects the value.
    #[must_use]
    pub const fn is_privileged_port(&self) -> bool {
        // Port 0 asks the system for a free port, which is never privileged.
        self.port != 0 && self.port < PRIVILEGED_PORT_CEILING
    }
}

fn parse_port(raw: &str) -> Result<u16, ConfigError> {
    let port: u16 =
        raw.parse()
            .map_err(|err: std::num::ParseIntError| ConfigError::InvalidPort {
                value: raw.to_string(),
                reason: err.to_string(),
            })?;
    if port == 0 {
        return Err(ConfigError::InvalidPort {
            value: raw.to_string(),
            reason: "port must be in 1..=65535 (0 means 'kernel-chosen' which is not supported by the server)"
                .to_string(),
        });
    }
    Ok(port)
}

// ---------------------------------------------------------------------
// Runtime
// ---------------------------------------------------------------------

/// Top-level runtime errors surfaced by [`run`]. Distinct from
/// [`ConfigError`] so the binary can choose different exit codes per
/// failure mode if it grows that need.
#[derive(Debug, thiserror::Error)]
pub enum RunError {
    /// Failed to bind the TCP listener.
    #[error("failed to bind TCP listener on {addr}: {source}")]
    Bind {
        /// Address that could not be bound.
        addr: SocketAddr,
        /// Underlying I/O error.
        #[source]
        source: std::io::Error,
    },
    /// Axum returned an error while serving requests.
    #[error("server error: {0}")]
    Serve(#[source] std::io::Error),
    /// Configuration was invalid.
    #[error(transparent)]
    Config(#[from] ConfigError),
    /// The durable native store could not be opened (WAL recovery,
    /// compaction, or index build failed) in `DREVO_ENGINE=native-durable`
    /// mode.
    #[error("failed to open the durable native store: {0}")]
    NativeOpen(#[source] crate::error::DrevoError),
    /// The embeddings proxy was requested via `DREVO_EMBEDDINGS_UPSTREAM` but
    /// its configuration is invalid (bad URL, unbuildable client). Fail fast
    /// so a misconfigured RAG backend is loud, not silently degraded.
    #[cfg(feature = "embeddings-proxy")]
    #[error("invalid embeddings configuration: {0}")]
    Embeddings(String),
    /// The text-to-Cypher provider (`DREVO_TEXT2CYPHER_*` or the stored
    /// setting) is invalid, or its generator could not be built.
    #[error("invalid text-to-Cypher configuration: {0}")]
    Text2Cypher(String),
    /// The extraction endpoint (`DREVO_EXTRACT_*` or the stored setting) is
    /// invalid, or its client could not be built.
    #[error("invalid extraction configuration: {0}")]
    Extract(String),
    /// The users could not be loaded from `<data_dir>/security.json`, or the
    /// first user could not be created. A damaged file stops the server
    /// rather than starting it with no users.
    #[cfg(feature = "auth")]
    #[error("cannot open the server's users: {0}")]
    Security(String),
    /// The TLS certificate or key could not be read or used.
    #[error("cannot set up TLS: {0}")]
    Tls(String),
    /// The reranker model in `DREVO_RERANK_MODEL_DIR` could not be loaded.
    /// Fail fast, so a misconfigured rerank is loud rather than off.
    #[error("cannot load the reranker from DREVO_RERANK_MODEL_DIR: {0}")]
    Rerank(String),
    /// The entity model in `DREVO_NER_MODEL_DIR` could not be loaded (#902).
    /// Fail fast, so a misconfigured local engine is loud rather than off.
    #[error("cannot load the entity model from DREVO_NER_MODEL_DIR: {0}")]
    Ner(String),
    /// The embeddings backends are configured in a way that names no single
    /// one (#901): both an upstream and a local model with no
    /// `DREVO_EMBEDDINGS_BACKEND`, or a choice whose backend is missing.
    #[error("embeddings backend: {0}")]
    EmbeddingsBackend(String),
    /// `DREVO_EMBEDDINGS_LOCAL_DIR` is set but the model cannot be loaded
    /// (#901). Fail fast, so a misconfigured embedder is loud rather than
    /// off.
    #[error("cannot load the local embedder from DREVO_EMBEDDINGS_LOCAL_DIR: {0}")]
    LocalEmbedder(String),
}

/// Open the server's users from `<data_dir>/security.json` and create the
/// first one from `DREVO_AUTH` when there are none, logging what happened.
#[cfg(feature = "auth")]
fn configure_security(cfg: &Config) -> Result<crate::security::Security, RunError> {
    use drevo_auth::users::BootstrapOutcome;
    let (security, outcome) = crate::security::open_server_security(Some(&cfg.data_dir), &cfg.auth)
        .map_err(|e| RunError::Security(e.to_string()))?;
    match outcome {
        BootstrapOutcome::Disabled => tracing::info!("DREVO_AUTH=none: no first user created"),
        BootstrapOutcome::AlreadyInitialised => {}
        BootstrapOutcome::Created => tracing::info!("created the first user from DREVO_AUTH"),
        BootstrapOutcome::Generated { user, password } => tracing::warn!(
            user = %user,
            password = %password,
            "created the first user with a generated password; it must be changed at the first \
             login. Set DREVO_AUTH=user/password to choose it instead"
        ),
    }
    // The security audit log (#637).
    let security = match &cfg.audit_log {
        AuditLog::Off => security,
        AuditLog::Stdout => security.with_audit(
            std::sync::Arc::new(drevo_auth::audit::Stdout),
            cfg.audit_query_text,
        ),
        AuditLog::File(path) => {
            let sink =
                drevo_auth::audit::JsonLinesFile::open(path, AUDIT_FILE_BYTES, AUDIT_FILES_KEPT)
                    .map_err(|e| {
                        RunError::Security(format!(
                            "cannot open the audit log {}: {e}",
                            path.display()
                        ))
                    })?;
            tracing::info!(path = %path.display(), "security audit log");
            security.with_audit(std::sync::Arc::new(sink), cfg.audit_query_text)
        }
    };
    #[cfg(feature = "oidc")]
    let security = with_identity_provider(security, cfg.oidc.as_ref())?;
    Ok(security)
}

/// The encryption key from `DREVO_ENCRYPTION_KEY_FILE` (a file of 64
/// hexadecimal digits, kept outside the data directory) or
/// `DREVO_ENCRYPTION_KEY` (the digits themselves); `None` when neither is
/// set.
///
/// # Errors
/// [`ConfigError::InvalidEncryptionKey`] when both are set, the file cannot
/// be read, or the key is malformed.
#[cfg(feature = "encryption")]
pub fn encryption_key<F>(getter: &F) -> Result<Option<drevo_core::encryption::Key>, ConfigError>
where
    F: Fn(&str) -> Option<String>,
{
    let invalid = |reason: String| ConfigError::InvalidEncryptionKey { reason };
    let file = getter("DREVO_ENCRYPTION_KEY_FILE").filter(|v| !v.trim().is_empty());
    let inline = getter("DREVO_ENCRYPTION_KEY").filter(|v| !v.trim().is_empty());
    let text = match (file, inline) {
        (Some(_), Some(_)) => {
            return Err(invalid(
                "set DREVO_ENCRYPTION_KEY_FILE or DREVO_ENCRYPTION_KEY, not both".to_string(),
            ))
        }
        (Some(path), None) => std::fs::read_to_string(path.trim()).map_err(|e| {
            invalid(format!(
                "cannot read DREVO_ENCRYPTION_KEY_FILE `{}`: {e}",
                path.trim()
            ))
        })?,
        (None, Some(text)) => text,
        (None, None) => return Ok(None),
    };
    drevo_core::encryption::Key::from_hex(&text)
        .map(Some)
        .map_err(|e| invalid(e.to_string()))
}

/// The identity provider from `DREVO_OIDC_*`, or `None` without an issuer.
fn oidc_settings<F>(getter: &F) -> Result<Option<OidcSettings>, ConfigError>
where
    F: Fn(&str) -> Option<String>,
{
    let invalid = |reason: String| ConfigError::InvalidOidc { reason };
    let value = |name: &str| getter(name).map(|v| v.trim().to_string());
    let Some(issuer) = value("DREVO_OIDC_ISSUER").filter(|v| !v.is_empty()) else {
        return Ok(None);
    };
    if !cfg!(feature = "oidc") {
        return Err(invalid(
            "DREVO_OIDC_ISSUER is set, but this build has no identity provider logins; rebuild \
             with the `oidc` feature"
                .to_string(),
        ));
    }
    #[cfg(feature = "oidc")]
    crate::oidc::HttpJwks::new(&issuer).map_err(|e| invalid(format!("DREVO_OIDC_ISSUER: {e}")))?;
    let audience = value("DREVO_OIDC_AUDIENCE")
        .filter(|v| !v.is_empty())
        .ok_or_else(|| invalid("DREVO_OIDC_AUDIENCE is required with DREVO_OIDC_ISSUER".into()))?;
    let username_claim = match value("DREVO_OIDC_USERNAME_CLAIM") {
        None => "sub".to_string(),
        Some(v) if v.is_empty() => {
            return Err(invalid("DREVO_OIDC_USERNAME_CLAIM is empty".to_string()))
        }
        Some(v) => v,
    };
    let roles_claim = Some(
        value("DREVO_OIDC_ROLES_CLAIM")
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| "groups".to_string()),
    );
    #[cfg(feature = "oidc")]
    let role_map =
        drevo_auth::oidc::parse_role_map(&value("DREVO_OIDC_ROLE_MAP").unwrap_or_default())
            .map_err(|e| invalid(format!("DREVO_OIDC_ROLE_MAP: {e}")))?;
    #[cfg(not(feature = "oidc"))]
    let role_map = std::collections::BTreeMap::new();
    Ok(Some(OidcSettings {
        issuer,
        audience,
        username_claim,
        roles_claim,
        role_map,
    }))
}

/// Accept the identity provider's bearer tokens (`DREVO_OIDC_*`).
#[cfg(feature = "oidc")]
fn with_identity_provider(
    security: crate::security::Security,
    oidc: Option<&OidcSettings>,
) -> Result<crate::security::Security, RunError> {
    use drevo_auth::oidc::{ClaimMapping, TokenValidator, ValidatorConfig};
    let Some(oidc) = oidc else {
        return Ok(security);
    };
    let source = crate::oidc::HttpJwks::new(&oidc.issuer).map_err(RunError::Security)?;
    let validator = TokenValidator::new(
        ValidatorConfig::new(&oidc.issuer, &oidc.audience),
        ClaimMapping {
            username_claim: oidc.username_claim.clone(),
            roles_claim: oidc.roles_claim.clone(),
            role_map: oidc.role_map.clone(),
        },
        std::sync::Arc::new(source),
    );
    tracing::info!(issuer = %oidc.issuer, audience = %oidc.audience, "identity provider logins");
    Ok(security.with_oidc(std::sync::Arc::new(validator)))
}

/// An audit log file rotates past this size…
#[cfg(feature = "auth")]
const AUDIT_FILE_BYTES: u64 = 10 * 1024 * 1024;
/// …and this many old files are kept.
#[cfg(feature = "auth")]
const AUDIT_FILES_KEPT: usize = 5;

/// Without the `auth` feature there is no user management.
#[cfg(not(feature = "auth"))]
fn configure_security(_cfg: &Config) -> Result<crate::security::Security, RunError> {
    Ok(crate::security::Security::default())
}

/// Build the shared, persisted embeddings config store from `cfg`: the
/// `<data_dir>/embeddings_config.json` file (a value the operator set through
/// the Web UI on a previous run) wins, falling back to the classic
/// `DREVO_EMBEDDINGS_*` env vars. This single store backs the `/v1/embeddings`
/// proxy, the semantic-query embedder, and the `/config/embeddings` endpoint,
/// so a Web-UI change takes effect live and survives a restart.
#[cfg(feature = "embeddings-proxy")]
fn build_embeddings_store(
    cfg: &Config,
) -> Result<std::sync::Arc<crate::embeddings::EmbeddingsConfigStore>, RunError> {
    use crate::embeddings::{EmbeddingsConfig, EmbeddingsConfigStore};
    let env_cfg = EmbeddingsConfig::from_env(|key| std::env::var(key).ok())
        .map_err(|e| RunError::Embeddings(e.to_string()))?;
    Ok(EmbeddingsConfigStore::load(
        cfg.data_dir.join("embeddings_config.json"),
        env_cfg,
    ))
}

/// Without the proxy feature the store still backs the config endpoint; a
/// malformed env is swallowed rather than failing the boot (nothing proxies).
#[cfg(not(feature = "embeddings-proxy"))]
fn build_embeddings_store(
    cfg: &Config,
) -> Result<std::sync::Arc<crate::embeddings::EmbeddingsConfigStore>, RunError> {
    use crate::embeddings::{EmbeddingsConfig, EmbeddingsConfigStore};
    let env_cfg = EmbeddingsConfig::from_env(|key| std::env::var(key).ok()).unwrap_or(None);
    Ok(EmbeddingsConfigStore::load(
        cfg.data_dir.join("embeddings_config.json"),
        env_cfg,
    ))
}

/// The text-to-Cypher provider store (`drevo.cypher.fromText`): the
/// `<data_dir>/text2cypher_config.json` file an operator set through the Web
/// UI wins, falling back to `DREVO_TEXT2CYPHER_*`. The generator for the
/// effective provider is installed as the process global here, once, for
/// both serving paths; a later `POST /config/text2cypher` replaces it.
fn configure_text2cypher(
    cfg: &Config,
) -> Result<std::sync::Arc<crate::text2cypher::Text2CypherConfigStore>, RunError> {
    use crate::text2cypher::{Text2CypherConfig, Text2CypherConfigStore, TEXT2CYPHER_CONFIG_FILE};
    let env_cfg = Text2CypherConfig::from_env(|key| std::env::var(key).ok())
        .map_err(|e| RunError::Text2Cypher(e.to_string()))?;
    let store = Text2CypherConfigStore::load(cfg.data_dir.join(TEXT2CYPHER_CONFIG_FILE), env_cfg);
    if let Some(config) = store.snapshot() {
        crate::text2cypher::install_generator(&config)
            .map_err(|e| RunError::Text2Cypher(e.to_string()))?;
        tracing::info!(model = %config.model, "drevo.cypher.fromText generator installed");
    }
    Ok(store)
}

/// The extraction endpoint store (`drevo.extract.*`): the
/// `<data_dir>/extract_config.json` file set through `POST /config/extract`
/// wins, falling back to `DREVO_EXTRACT_*` (each defaulting to its
/// `DREVO_TEXT2CYPHER_*` twin). The endpoint is installed as the process
/// global here, once.
fn configure_extract(
    cfg: &Config,
) -> Result<std::sync::Arc<crate::extract::settings::ExtractConfigStore>, RunError> {
    use crate::extract::settings::{ExtractConfig, ExtractConfigStore, EXTRACT_CONFIG_FILE};
    let env_cfg = ExtractConfig::from_env(|key| std::env::var(key).ok())
        .map_err(|e| RunError::Extract(e.to_string()))?;
    let store = ExtractConfigStore::load(cfg.data_dir.join(EXTRACT_CONFIG_FILE), env_cfg);
    if let Some(config) = store.snapshot() {
        crate::extract::settings::install_config(&config)
            .map_err(|e| RunError::Extract(e.to_string()))?;
        tracing::info!(model = %config.model, "drevo.extract endpoint installed");
    }
    Ok(store)
}

/// Install the server-side query embedder on the durable native service
/// (`DREVO_ENGINE=native-durable`), when the `embeddings-proxy` feature is
/// built and `DREVO_EMBEDDINGS_UPSTREAM` is set - so `drevo.semantic.embed`
/// and `drevo.semantic.query` work on the zero-redb server too. A no-op
/// otherwise (they report "not configured" / the capability error).
#[cfg(feature = "embeddings-proxy")]
fn configure_native_query_embedder(
    service: &crate::native_service::NativeService,
    store: std::sync::Arc<crate::embeddings::EmbeddingsConfigStore>,
) -> Result<(), RunError> {
    use crate::embeddings::SyncEmbedder;
    let embedder =
        SyncEmbedder::from_store(store).map_err(|e| RunError::Embeddings(e.to_string()))?;
    if service.set_embedder(std::sync::Arc::new(embedder)) {
        tracing::info!("semantic query embedder installed on the durable native store");
    }
    Ok(())
}

/// Attach the store-backed embeddings proxy to the durable-native HTTP state -
/// the native counterpart of `configure_embeddings`. Installed unconditionally
/// (when the feature is built) so a later Web-UI configuration enables
/// `/v1/embeddings` with no restart.
#[cfg(feature = "embeddings-proxy")]
fn configure_native_embeddings(
    state: crate::native_api::NativeApiState,
    store: std::sync::Arc<crate::embeddings::EmbeddingsConfigStore>,
) -> Result<crate::native_api::NativeApiState, RunError> {
    use crate::embeddings::{EmbeddingBackend, ProxyBackend};
    if let Some(snap) = store.snapshot() {
        tracing::info!(upstream = %snap.upstream, "embeddings proxy enabled");
    }
    let backend = ProxyBackend::new(store).map_err(|e| RunError::Embeddings(e.to_string()))?;
    Ok(state.with_embeddings_backend(EmbeddingBackend::Proxy(backend)))
}

/// No-op when the proxy backend is not compiled in - `/v1/embeddings` then
/// always answers `503`.
#[cfg(not(feature = "embeddings-proxy"))]
fn configure_native_embeddings(
    state: crate::native_api::NativeApiState,
    _store: std::sync::Arc<crate::embeddings::EmbeddingsConfigStore>,
) -> Result<crate::native_api::NativeApiState, RunError> {
    Ok(state)
}

/// No-op when the proxy backend is not compiled in.
#[cfg(not(feature = "embeddings-proxy"))]
fn configure_native_query_embedder(
    _service: &crate::native_service::NativeService,
    _store: std::sync::Arc<crate::embeddings::EmbeddingsConfigStore>,
) -> Result<(), RunError> {
    Ok(())
}

/// The local embedding model the server loaded (#901); nothing without the
/// `embeddings-local` feature.
#[cfg(feature = "embeddings-local")]
type LocalModel = std::sync::Arc<crate::embeddings::local::LocalEmbedder>;
/// Without the `embeddings-local` feature there is never a local model.
#[cfg(not(feature = "embeddings-local"))]
type LocalModel = std::convert::Infallible;

/// Decide which embedder serves (#901) and, when it is the local model,
/// load it from `DREVO_EMBEDDINGS_LOCAL_DIR` and install it as the query
/// embedder. `upstream` says whether an upstream is configured (env or the
/// stored Web-UI setting). `None` leaves the upstream path as it was.
#[cfg(feature = "embeddings-local")]
fn configure_local_embedder(
    service: &crate::native_service::NativeService,
    cfg: &Config,
    upstream: bool,
) -> Result<Option<LocalModel>, RunError> {
    use crate::embeddings::{resolve_backend, BackendChoice, TextEmbedder};
    let choice = resolve_backend(
        cfg.embeddings_backend,
        cfg.embeddings_local_dir.is_some(),
        upstream,
    )
    .map_err(RunError::EmbeddingsBackend)?;
    let (Some(BackendChoice::Local), Some(dir)) = (choice, &cfg.embeddings_local_dir) else {
        return Ok(None);
    };
    let started = std::time::Instant::now();
    let model =
        crate::embeddings::local::LocalEmbedder::load(dir, cfg.embeddings_local_prefix.as_deref())
            .map_err(|e| RunError::LocalEmbedder(e.to_string()))?;
    let model = std::sync::Arc::new(model);
    if service.set_embedder(model.clone()) {
        tracing::info!(
            model = %model.model().unwrap_or_default(),
            dimension = model.dimension().unwrap_or(0),
            load_ms = started.elapsed().as_millis() as u64,
            "local embedder installed; it serves drevo.semantic.* and /v1/embeddings"
        );
    }
    Ok(Some(model))
}

/// Without the `embeddings-local` feature only the upstream can serve: a
/// set `DREVO_EMBEDDINGS_LOCAL_DIR` is reported and ignored, and
/// `DREVO_EMBEDDINGS_BACKEND=local` is refused.
#[cfg(not(feature = "embeddings-local"))]
fn configure_local_embedder(
    _service: &crate::native_service::NativeService,
    cfg: &Config,
    upstream: bool,
) -> Result<Option<LocalModel>, RunError> {
    use crate::embeddings::{resolve_backend, BackendChoice};
    if cfg.embeddings_backend == Some(BackendChoice::Local) {
        return Err(RunError::EmbeddingsBackend(
            "DREVO_EMBEDDINGS_BACKEND is `local`, but this server was built without the \
             `embeddings-local` feature"
                .to_string(),
        ));
    }
    if let Some(dir) = &cfg.embeddings_local_dir {
        tracing::warn!(
            dir = %dir.display(),
            "DREVO_EMBEDDINGS_LOCAL_DIR is set, but this server was built without the \
             `embeddings-local` feature; the local embedder stays off"
        );
    }
    resolve_backend(cfg.embeddings_backend, false, upstream)
        .map_err(RunError::EmbeddingsBackend)?;
    Ok(None)
}

/// Serve `/v1/embeddings` from the local model when one was chosen (#901),
/// else from the store-backed upstream proxy.
#[cfg(feature = "embeddings-local")]
fn serve_embeddings(
    state: crate::native_api::NativeApiState,
    local_model: Option<LocalModel>,
    store: std::sync::Arc<crate::embeddings::EmbeddingsConfigStore>,
) -> Result<crate::native_api::NativeApiState, RunError> {
    match local_model {
        Some(model) => {
            Ok(state.with_embeddings_backend(crate::embeddings::EmbeddingBackend::Local(model)))
        }
        None => configure_native_embeddings(state, store),
    }
}

/// Without the `embeddings-local` feature only the upstream proxy serves.
#[cfg(not(feature = "embeddings-local"))]
fn serve_embeddings(
    state: crate::native_api::NativeApiState,
    _local_model: Option<LocalModel>,
    store: std::sync::Arc<crate::embeddings::EmbeddingsConfigStore>,
) -> Result<crate::native_api::NativeApiState, RunError> {
    configure_native_embeddings(state, store)
}

/// Install the reranker of hybrid-search candidates (#900) from
/// `DREVO_RERANK_MODEL_DIR`, when it is set and the `rerank-local` feature is
/// built. With the variable unset, rerank stays off.
#[cfg(feature = "rerank-local")]
fn configure_reranker(
    service: &crate::native_service::NativeService,
    cfg: &Config,
) -> Result<(), RunError> {
    let Some(dir) = &cfg.rerank_model_dir else {
        return Ok(());
    };
    let started = std::time::Instant::now();
    let encoder = crate::rerank::local::CrossEncoder::load(dir)
        .map_err(|e| RunError::Rerank(e.to_string()))?;
    let model = crate::rerank::Reranker::model(&encoder).unwrap_or_default();
    if service.set_reranker(std::sync::Arc::new(encoder)) {
        tracing::info!(
            model = %model,
            load_ms = started.elapsed().as_millis() as u64,
            "hybrid-search reranker installed"
        );
    }
    Ok(())
}

/// Without the `rerank-local` feature there is no reranker to load: a set
/// `DREVO_RERANK_MODEL_DIR` is reported and ignored.
#[cfg(not(feature = "rerank-local"))]
fn configure_reranker(
    _service: &crate::native_service::NativeService,
    cfg: &Config,
) -> Result<(), RunError> {
    if let Some(dir) = &cfg.rerank_model_dir {
        tracing::warn!(
            dir = %dir.display(),
            "DREVO_RERANK_MODEL_DIR is set, but this server was built without the \
             `rerank-local` feature; rerank stays off"
        );
    }
    Ok(())
}

/// Install the entity model of `engine: 'local'` (#902) from
/// `DREVO_NER_MODEL_DIR`, when it is set and the `ner-local` feature is
/// built. With the variable unset, the local engine stays off.
#[cfg(feature = "ner-local")]
fn configure_ner(cfg: &Config) -> Result<(), RunError> {
    let Some(dir) = &cfg.ner_model_dir else {
        return Ok(());
    };
    let started = std::time::Instant::now();
    let tagger = crate::extract::gliner::GlinerTagger::load(dir).map_err(RunError::Ner)?;
    let model = crate::extract::tagger::EntityTagger::model(&tagger).unwrap_or_default();
    crate::extract::tagger::install(std::sync::Arc::new(tagger));
    tracing::info!(
        model = %model,
        load_ms = started.elapsed().as_millis() as u64,
        "local entity model installed for engine 'local'"
    );
    Ok(())
}

/// Without the `ner-local` feature there is no entity model to load: a set
/// `DREVO_NER_MODEL_DIR` is reported and ignored.
#[cfg(not(feature = "ner-local"))]
fn configure_ner(cfg: &Config) -> Result<(), RunError> {
    if let Some(dir) = &cfg.ner_model_dir {
        tracing::warn!(
            dir = %dir.display(),
            "DREVO_NER_MODEL_DIR is set, but this server was built without the \
             `ner-local` feature; engine 'local' stays off"
        );
    }
    Ok(())
}

/// Open the database, bind the TCP listener, and serve until a
/// shutdown signal is observed.
///
/// All log lines go through `tracing` - initialise the subscriber in
/// `main` before calling. The function is async because it awaits the
/// server future.
///
/// # Errors
///
/// Returns [`RunError`] on database-open, bind, or serve failure. The
/// caller (`main`) is expected to log the error and exit with a
/// non-zero status.
pub async fn run(cfg: Config) -> Result<(), RunError> {
    serve(cfg, None, crate::startup::Startup::new()).await
}

/// The addresses a started server listens on. With port `0` in the
/// [`Config`] the system picks a free port, and these are the ones it picked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Listening {
    /// The HTTP API (HTTPS with a certificate).
    pub http: SocketAddr,
    /// The Bolt port, when one is served.
    pub bolt: Option<SocketAddr>,
    /// The gRPC API, when it is served.
    pub grpc: Option<SocketAddr>,
    /// The Arrow Flight endpoint, when it is served.
    pub flight: Option<SocketAddr>,
}

/// [`run`], sending the addresses the server listens on to `announce` once
/// every listener is bound - for a caller that starts the server on port
/// `0` and then connects to it:
///
/// ```no_run
/// # async fn demo(dir: &std::path::Path) -> Result<(), Box<dyn std::error::Error>> {
/// let data = dir.to_string_lossy().to_string();
/// let mut cfg = drevo::server::Config::from_env(|k| match k {
///     "DREVO_HOST" => Some("127.0.0.1".to_string()),
///     "DREVO_DATA_DIR" => Some(data.clone()),
///     _ => None,
/// })?;
/// cfg.port = 0;
/// let (tx, rx) = tokio::sync::oneshot::channel();
/// tokio::spawn(drevo::server::run_announcing(cfg, tx));
/// let listening = rx.await?;
/// println!("serving on {}", listening.http);
/// # Ok(()) }
/// ```
///
/// # Errors
///
/// As [`run`]. A server that fails before binding everything drops
/// `announce` without sending.
pub async fn run_announcing(
    cfg: Config,
    announce: tokio::sync::oneshot::Sender<Listening>,
) -> Result<(), RunError> {
    serve(cfg, Some(announce), crate::startup::Startup::new()).await
}

/// [`run`], reporting its startup to `startup`: the HTTP address once it is
/// bound, the step it is on, and when it is ready.
///
/// ```no_run
/// # async fn demo(cfg: drevo::server::Config) -> Result<(), Box<dyn std::error::Error>> {
/// let startup = drevo::startup::Startup::new();
/// tokio::spawn(drevo::server::run_with_startup(cfg, startup.clone()));
/// while !startup.is_ready() {
///     println!("starting: {:?}", startup.phase());
///     tokio::time::sleep(std::time::Duration::from_millis(100)).await;
/// }
/// # Ok(()) }
/// ```
///
/// # Errors
///
/// As [`run`].
pub async fn run_with_startup(
    cfg: Config,
    startup: crate::startup::Startup,
) -> Result<(), RunError> {
    serve(cfg, None, startup).await
}

async fn serve(
    cfg: Config,
    announce: Option<tokio::sync::oneshot::Sender<Listening>>,
    startup: crate::startup::Startup,
) -> Result<(), RunError> {
    // Announce the running build up front so every log stream records which
    // drevo binary is serving - parity with the version reported by `/`,
    // `/status`, and the Bolt handshake. This is the first thing `run` does, so
    // the `tests/server_binary_tests.rs` wiring test can observe it immediately.
    tracing::info!(version = crate::VERSION, "starting drevo");
    let addr = cfg.socket_addr()?;

    if cfg.is_privileged_port() {
        tracing::warn!(
            port = cfg.port,
            "DREVO_PORT is below 1024 - most systems require CAP_NET_BIND_SERVICE \
             (or root) to bind privileged ports"
        );
    }

    // The durable native engine is the only store of record and the only
    // serving path (epic #444 - the KV serving mode has been removed). A
    // `DREVO_ENGINE=kv` process still parses its config (the KV code compiles
    // for the test corpus) but is served by the native engine, with a warning
    // so the operator notices the stale setting.
    if cfg.engine == EngineMode::Kv {
        tracing::warn!(
            "DREVO_ENGINE=kv: the KV serving mode has been removed; serving with the durable \
             native engine instead. Drop DREVO_ENGINE or set it to `native-durable`."
        );
    }
    // Every store opened from here on (default database, registry, …) uses
    // the configured log format; compaction on open converts older logs.
    crate::native_service::NativeService::set_default_wal_format(cfg.wal_format);
    tracing::info!(wal_format = cfg.wal_format.name(), "write-ahead log format");
    // Every store opened from here on keeps its values where configured;
    // on disk, all of them share one cache.
    match cfg.storage {
        StorageConfig::Memory => {
            tracing::info!(storage = "memory", "record values");
            // The cache of the databases created with `OPTIONS {storage:
            // 'disk'}`.
            crate::native_service::NativeService::set_disk_cache(StorageConfig::value_cache(
                cfg.value_cache_mb,
            ));
        }
        StorageConfig::Disk { cache_mb } => {
            match cache_mb {
                Some(mb) => tracing::info!(storage = "disk", value_cache_mb = mb, "record values"),
                None => tracing::info!(
                    storage = "disk",
                    value_cache_floor_mb = StorageConfig::CACHE_FLOOR_MB,
                    value_cache_data_percent = StorageConfig::CACHE_DATA_PERCENT,
                    "record values; the value cache is sized to the data"
                ),
            }
            crate::native_service::NativeService::set_default_storage(
                drevo_core::native::Storage::Disk(StorageConfig::value_cache(cache_mb)),
            );
        }
    }
    // Databases on disk keep their relationships in store files next to
    // their logs unless DREVO_RELATIONSHIPS=memory; a database created with
    // `OPTIONS {relationships: …}` keeps what it chose.
    tracing::info!(
        relationships = match cfg.relationships {
            RelationshipsConfig::Memory => "memory",
            RelationshipsConfig::Disk => "disk",
        },
        "relationships of databases on disk"
    );
    crate::native_service::NativeService::set_default_relationships(cfg.relationships.layout());
    // Every store opened from here on is encrypted with the configured key.
    #[cfg(feature = "encryption")]
    {
        tracing::info!(
            encrypted = cfg.encryption_key.is_some(),
            "encryption at rest"
        );
        crate::native_service::NativeService::set_encryption_key(cfg.encryption_key.clone());
    }
    run_native_durable(cfg, addr, announce, startup).await
}

/// How often context traces past `DREVO_RAG_TRACE_RETENTION_DAYS` are
/// pruned.
const RAG_TRACE_PRUNE_EVERY: std::time::Duration = std::time::Duration::from_secs(24 * 60 * 60);

/// Delete the context traces older than `days` days in every database of
/// `registry`, as `drevo.rag.pruneTraces` does; a database that fails is
/// logged and skipped.
fn prune_rag_traces(registry: &crate::database_registry::DatabaseRegistry, days: u64) {
    let cutoff = crate::rag::trace::retention_cutoff(crate::model::now_ms(), days);
    let query = match crate::cypher::parser::parse(
        "CALL drevo.rag.pruneTraces($olderThan) YIELD deleted RETURN deleted",
    ) {
        Ok(query) => query,
        Err(e) => {
            tracing::warn!(error = %e, "context trace pruning did not parse");
            return;
        }
    };
    for name in registry.list() {
        let Some(service) = registry.get(&name) else {
            continue;
        };
        let params = std::collections::HashMap::from([(
            "olderThan".to_string(),
            crate::cypher::executor::Value::String(cutoff.clone()),
        )]);
        match service.execute(&query, params) {
            Ok(result) => {
                let deleted = result.rows.first().and_then(|r| r.first()).cloned();
                tracing::info!(database = %name, ?deleted, %cutoff, "pruned context traces");
            }
            Err(e) => tracing::warn!(database = %name, error = %e, "pruning context traces failed"),
        }
    }
}

/// Serve `DREVO_ENGINE=native-durable`: the WAL-backed native engine as the
/// store of record - no KV store, no catalog. Opens (or creates)
/// `<data_dir>/native.wal`, compacts and indexes it, and serves the minimal
/// native HTTP surface plus (when `DREVO_BOLT_PORT` is set) a Bolt listener
/// whose sessions execute on the durable service - autocommit statements
/// only; `BEGIN` is refused until the executor can drive native
/// transactions.
async fn run_native_durable(
    cfg: Config,
    addr: SocketAddr,
    announce: Option<tokio::sync::oneshot::Sender<Listening>>,
    startup: crate::startup::Startup,
) -> Result<(), RunError> {
    let mut listening = Listening {
        http: addr,
        bolt: None,
        grpc: None,
        flight: None,
    };
    // Read the certificate first, so a bad one stops the server before it
    // opens anything.
    let tls = load_tls(&cfg)?;
    // The HTTP port answers from here on (issue #988): `/health` at once,
    // `/ready` with the startup step until the API is served below.
    let listener = tokio::net::TcpListener::bind(addr)
        .await
        .map_err(|source| RunError::Bind { addr, source })?;
    let addr = listener.local_addr().unwrap_or(addr);
    listening.http = addr;
    startup.bound(addr);
    tracing::info!(%addr, https = tls.is_some(), "http port bound; /ready answers 503 until the server is ready");
    let http = spawn_http(listener, tls.as_ref(), startup.clone());

    startup.enter(crate::startup::Phase::OpeningStore);
    let wal = cfg.data_dir.join("native.wal");
    tracing::info!(wal = %wal.display(), read_only = cfg.read_only, "engine=native-durable - opening the durable native store");
    let read_only = cfg.read_only;
    let opened = blocking(move || {
        if read_only {
            crate::native_service::NativeService::open_read_only(&wal)
        } else {
            crate::native_service::NativeService::open(&wal)
        }
    })
    .await;
    let service = std::sync::Arc::new(opened.map_err(RunError::NativeOpen)?);
    tracing::info!("durable native store ready");
    startup.enter(crate::startup::Phase::Configuring);
    // Shared, persisted embeddings config store (Web-UI-settable), same as the
    // KV path: file wins over `DREVO_EMBEDDINGS_*`.
    let embeddings_store = build_embeddings_store(&cfg)?;
    // The text-to-Cypher provider (`drevo.cypher.fromText`): the stored
    // setting wins over `DREVO_TEXT2CYPHER_*`; its generator is installed as
    // the process global here, and the Web UI can replace it later.
    let text2cypher_store = configure_text2cypher(&cfg)?;
    // The extraction endpoint (`drevo.extract.*`), likewise.
    let extract_store = configure_extract(&cfg)?;
    // Opt-in server-side query embedder - the durable-engine counterpart of
    // `configure_query_embedder`; no-op unless the `embeddings-proxy` feature
    // is built.
    // Which embedder serves (#901): a local model chosen here replaces the
    // upstream for queries, auto-embed and `/v1/embeddings`.
    let local_model =
        configure_local_embedder(&service, &cfg, embeddings_store.snapshot().is_some())?;
    if local_model.is_none() {
        configure_native_query_embedder(&service, embeddings_store.clone())?;
    }
    // Opt-in reranker of hybrid-search candidates (#900).
    configure_reranker(&service, &cfg)?;
    // Opt-in entity model of `engine: 'local'` (#902).
    configure_ner(&cfg)?;

    // Shared multi-database catalog (issue #523): built once and handed to both
    // the HTTP state and the Bolt listener so `CREATE DATABASE` / `USE` and a
    // Bolt `session(database="…")` see the same named databases regardless of
    // which protocol created them. Durable: non-default databases persist in
    // `<data_dir>/databases/<name>/`, and every one from a previous run is
    // re-opened here on startup.
    startup.enter(crate::startup::Phase::OpeningDatabases);
    let default = std::sync::Arc::clone(&service);
    let data_dir = cfg.data_dir.clone();
    let opened = blocking(move || {
        if read_only {
            crate::database_registry::DatabaseRegistry::with_durable_dir_read_only(
                default, data_dir,
            )
        } else {
            crate::database_registry::DatabaseRegistry::with_durable_dir(default, data_dir)
        }
        .map_err(|e| crate::error::DrevoError::Io(std::io::Error::other(e.to_string())))
    })
    .await;
    let registry = std::sync::Arc::new(opened.map_err(RunError::NativeOpen)?);
    tracing::info!(databases = registry.list().len(), "databases open");
    // The server merges with no peers (its replicas ship the log), so what is
    // deleted leaves no tombstone.
    registry.set_tombstone_retention(Some(std::time::Duration::ZERO));
    // Opt-in statement timeout (#547): every database, including ones created
    // later through the catalog, stops a statement past this limit.
    registry.set_statement_timeout(cfg.query_timeout);
    // Statements slower than this are logged at WARN (issue #752).
    crate::problems::set_slow_query_threshold(cfg.slow_query);
    // Bolt connections that hold a transaction open and go silent.
    registry.set_idle_session_timeout(cfg.idle_session_timeout);
    // How many Bolt connections and HTTP requests are served at once.
    registry.limits().bolt.set_max(cfg.max_connections);
    registry.limits().http.set_max(cfg.http_max_in_flight);
    // How many recent commits a database remembers to say why an explicit
    // transaction's commit was rejected (issue #749).
    registry.set_conflict_history(cfg.tx_conflict_history);
    // When an explicit transaction may commit after others committed.
    registry.set_isolation(cfg.tx_isolation);
    // How many writes one explicit transaction may buffer (issue #751).
    registry.set_max_tx_writes(cfg.max_tx_writes);
    // How far and how wide one `drevo.graph.expand` call may walk.
    crate::cypher::expand::set_ceilings(crate::cypher::expand::ExpandCeilings {
        max_hops: cfg.expand_max_hops,
        max_nodes: cfg.expand_max_nodes,
    });
    // How many communities one synchronous LLM summarize may ask about.
    crate::community::llm::set_max_llm_sync(cfg.community_max_llm_sync);
    // How many ingest items run at once, how often each is tried, and how
    // long a retry waits.
    crate::ingest::configure(cfg.ingest);
    // Context traces past their retention are pruned now and every 24 h.
    if cfg.rag_trace_retention_days > 0 && !cfg.read_only {
        startup.enter(crate::startup::Phase::PruningTraces);
        let days = cfg.rag_trace_retention_days;
        prune_rag_traces(&registry, days);
        let pruned = std::sync::Arc::clone(&registry);
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(RAG_TRACE_PRUNE_EVERY);
            // The first tick is immediate, and startup already pruned.
            tick.tick().await;
            loop {
                tick.tick().await;
                let registry = std::sync::Arc::clone(&pruned);
                let _ =
                    tokio::task::spawn_blocking(move || prune_rag_traces(&registry, days)).await;
            }
        });
    }
    // A shutdown signal while starting: the HTTP port has stopped, start
    // nothing more.
    if http.is_finished() {
        tracing::info!("shutdown signal received while starting");
        return finish_http(http).await;
    }
    startup.enter(crate::startup::Phase::StartingListeners);
    // The server's users, shared by HTTP, Bolt, gRPC and Flight (issue #633).
    let security = configure_security(&cfg)?;
    // The Web UI's signed-in sessions are listed by `SHOW CONNECTIONS`.
    #[cfg(feature = "auth")]
    registry
        .default_service()
        .transactions()
        .set_http_sessions(std::sync::Arc::new(security.clone()));
    // Two-phase commit (#556): a prepared transaction blocks every write, so
    // one left waiting too long is reported at ERROR (and thus in the Web UI's
    // problem feed). Checked every 10 s across every database.
    if cfg.prepared_tx_warn.is_some() || cfg.prepared_tx_timeout.is_some() {
        let warn_after = cfg.prepared_tx_warn;
        let timeout = cfg.prepared_tx_timeout;
        let watched = std::sync::Arc::clone(&registry);
        tokio::spawn(async move {
            let mut reported: std::collections::HashMap<String, std::collections::HashSet<String>> =
                std::collections::HashMap::new();
            let mut tick = tokio::time::interval(std::time::Duration::from_secs(10));
            loop {
                tick.tick().await;
                let now = crate::model::now_ms();
                for name in watched.list() {
                    if let Some(service) = watched.get(&name) {
                        if let Some(timeout) = timeout {
                            crate::problems::heuristic_rollback_expired(
                                &name, &service, now, timeout,
                            );
                        }
                        if let Some(warn_after) = warn_after {
                            let prepared = service.list_prepared();
                            let seen = reported.entry(name.clone()).or_default();
                            crate::problems::report_stale_prepared(
                                &name, &prepared, now, warn_after, seen,
                            );
                        }
                    }
                }
            }
        });
    }
    if let Some(limit) = cfg.query_timeout {
        tracing::info!(
            timeout_ms = limit.as_millis() as u64,
            "statement timeout enabled"
        );
    }

    // Optional Bolt listener - same opt-in as the KV path, served by the
    // durable-native session; statements route to the database named by their
    // `db` selector via the shared catalog (issue #523).
    if let Some(bolt_port) = cfg.bolt_port {
        let bolt_addr = SocketAddr::new(addr.ip(), bolt_port);
        let bolt_listener = tokio::net::TcpListener::bind(bolt_addr)
            .await
            .map_err(|source| RunError::Bind {
                addr: bolt_addr,
                source,
            })?;
        let bolt_addr = bolt_listener.local_addr().unwrap_or(bolt_addr);
        listening.bolt = Some(bolt_addr);
        let bolt_tls = tls.as_ref().map(TlsSetup::acceptor);
        tracing::info!(%bolt_addr, tls = bolt_tls.is_some(), "bolt listening (native-durable)");
        let bolt_registry = std::sync::Arc::clone(&registry);
        let bolt_security = security.clone();
        tokio::spawn(async move {
            loop {
                match bolt_listener.accept().await {
                    Ok((socket, peer)) => {
                        let conn_registry = std::sync::Arc::clone(&bolt_registry);
                        let conn_security = bolt_security.clone();
                        let conn_tls = bolt_tls.clone();
                        let gate = &conn_registry.limits().bolt;
                        let Some(pass) = gate.try_enter() else {
                            // Over DREVO_MAX_CONNECTIONS: finish the handshake
                            // so the driver can read why, refuse at HELLO,
                            // close. Bounded, so slow clients cannot pile up.
                            let max = gate.max();
                            if gate.should_warn() {
                                tracing::warn!(
                                    %peer,
                                    max_connections = max,
                                    refused = gate.rejected(),
                                    "bolt connection refused: DREVO_MAX_CONNECTIONS reached"
                                );
                            }
                            tokio::spawn(async move {
                                let refuse = refuse_bolt_connection(socket, conn_tls, max);
                                let _ =
                                    tokio::time::timeout(std::time::Duration::from_secs(5), refuse)
                                        .await;
                            });
                            continue;
                        };
                        tokio::spawn(async move {
                            let _pass = pass;
                            if let Err(err) = serve_bolt_connection(
                                socket,
                                conn_tls,
                                &conn_registry,
                                conn_security,
                            )
                            .await
                            {
                                if err.is_client_disconnect() {
                                    tracing::debug!(error = %err, "bolt client disconnected");
                                } else {
                                    tracing::warn!(error = %err, "bolt session ended with error");
                                }
                            }
                        });
                    }
                    Err(err) => tracing::warn!(error = %err, "bolt accept failed"),
                }
            }
        });
    }

    // Optional gRPC API (issue #583), on the same host.
    #[cfg(feature = "grpc")]
    if let Some(grpc_port) = cfg.grpc_port {
        let grpc_addr = SocketAddr::new(addr.ip(), grpc_port);
        let grpc_listener = tokio::net::TcpListener::bind(grpc_addr)
            .await
            .map_err(|source| RunError::Bind {
                addr: grpc_addr,
                source,
            })?;
        let grpc_addr = grpc_listener.local_addr().unwrap_or(grpc_addr);
        listening.grpc = Some(grpc_addr);
        // Over TLS with the HTTPS certificate when there is one.
        let grpc_tls = tls.as_ref().map(TlsSetup::rpc);
        tracing::info!(%grpc_addr, tls = grpc_tls.is_some(), "grpc listening");
        let grpc_registry = std::sync::Arc::clone(&registry);
        let grpc_security = security.clone();
        tokio::spawn(async move {
            let served = match grpc_tls {
                #[cfg(feature = "bolt-tls")]
                Some(tls) => {
                    crate::grpc::serve_tls_with_security(
                        grpc_registry,
                        grpc_security,
                        grpc_listener,
                        &tls,
                        shutdown_signal(),
                    )
                    .await
                }
                #[cfg(not(feature = "bolt-tls"))]
                Some(never) => match never {},
                None => {
                    crate::grpc::serve_with_security(
                        grpc_registry,
                        grpc_security,
                        grpc_listener,
                        shutdown_signal(),
                    )
                    .await
                }
            };
            if let Err(err) = served {
                tracing::error!(error = %err, "grpc server stopped");
            }
        });
    }

    // Optional Arrow Flight endpoint (issue #584), on the same host.
    #[cfg(feature = "arrow-flight")]
    if let Some(flight_port) = cfg.flight_port {
        let flight_addr = SocketAddr::new(addr.ip(), flight_port);
        let flight_listener =
            tokio::net::TcpListener::bind(flight_addr)
                .await
                .map_err(|source| RunError::Bind {
                    addr: flight_addr,
                    source,
                })?;
        let flight_addr = flight_listener.local_addr().unwrap_or(flight_addr);
        listening.flight = Some(flight_addr);
        // Over TLS with the HTTPS certificate when there is one.
        let flight_tls = tls.as_ref().map(TlsSetup::rpc);
        tracing::info!(%flight_addr, tls = flight_tls.is_some(), "arrow flight listening");
        let flight_registry = std::sync::Arc::clone(&registry);
        let flight_security = security.clone();
        tokio::spawn(async move {
            let served = match flight_tls {
                #[cfg(feature = "bolt-tls")]
                Some(tls) => {
                    crate::flight::serve_tls_with_security(
                        flight_registry,
                        flight_security,
                        flight_listener,
                        &tls,
                        shutdown_signal(),
                    )
                    .await
                }
                #[cfg(not(feature = "bolt-tls"))]
                Some(never) => match never {},
                None => {
                    crate::flight::serve_with_security(
                        flight_registry,
                        flight_security,
                        flight_listener,
                        shutdown_signal(),
                    )
                    .await
                }
            };
            if let Err(err) = served {
                tracing::error!(error = %err, "arrow flight server stopped");
            }
        });
    }

    let state = crate::native_api::NativeApiState::with_registry(service, registry)
        .with_wire_formats(cfg.http_formats.clone())
        .with_security(security)
        .with_secure_cookies(tls.is_some());
    let state = match &cfg.backup_dir {
        Some(dir) => state.with_backup_dir(dir.clone()),
        None => state,
    };
    // Opt-in embeddings proxy, exactly like the KV path - the restart
    // tooling probes POST /v1/embeddings after boot. Store-backed so the key is
    // Web-UI-settable.
    let state = state.with_embeddings_config_store(embeddings_store.clone());
    let state = state.with_text2cypher_config_store(text2cypher_store.clone());
    let state = state.with_extract_config_store(extract_store.clone());
    let state = serve_embeddings(state, local_model, embeddings_store)?;
    startup.serve(crate::native_api::build_native_router(state));
    tracing::info!(%addr, https = tls.is_some(), "listening (native-durable)");
    if let Some(announce) = announce {
        // The caller may have stopped waiting; the server serves regardless.
        let _ = announce.send(listening);
    }
    tracing::info!(
        formats = ?cfg.http_formats.enabled().iter().map(|f| f.name()).collect::<Vec<_>>(),
        "http body formats"
    );

    finish_http(http).await
}

/// Runs `open` off the async runtime, so the HTTP port keeps answering
/// while a store opens.
async fn blocking<T: Send + 'static>(
    open: impl FnOnce() -> Result<T, crate::error::DrevoError> + Send + 'static,
) -> Result<T, crate::error::DrevoError> {
    tokio::task::spawn_blocking(open).await.unwrap_or_else(|e| {
        Err(crate::error::DrevoError::Io(std::io::Error::other(
            e.to_string(),
        )))
    })
}

/// Serves `startup`'s router on `listener` (over TLS with a certificate)
/// until a shutdown signal, after which `/health` and `/ready` answer `503`
/// while the requests in flight finish.
fn spawn_http(
    listener: tokio::net::TcpListener,
    tls: Option<&TlsSetup>,
    startup: crate::startup::Startup,
) -> tokio::task::JoinHandle<std::io::Result<()>> {
    let router = startup.router();
    let drain = async move {
        shutdown_signal().await;
        startup.drain();
        tracing::info!("shutdown signal received, draining");
    };
    let service = router.into_make_service_with_connect_info::<crate::native_api::ClientAddr>();
    match tls {
        #[cfg(feature = "bolt-tls")]
        Some(tls) => {
            let listener = crate::https::TlsListener::new(listener, &tls.0);
            tokio::spawn(async move {
                axum::serve(listener, service)
                    .with_graceful_shutdown(drain)
                    .await
            })
        }
        _ => tokio::spawn(async move {
            axum::serve(listener, service)
                .with_graceful_shutdown(drain)
                .await
        }),
    }
}

/// Waits for the HTTP port to stop.
async fn finish_http(http: tokio::task::JoinHandle<std::io::Result<()>>) -> Result<(), RunError> {
    http.await
        .unwrap_or_else(|e| Err(std::io::Error::other(e.to_string())))
        .map_err(RunError::Serve)?;
    tracing::info!("shut down cleanly");
    Ok(())
}

/// The server's certificate, read from `DREVO_TLS_CERT` / `DREVO_TLS_KEY`.
#[cfg(feature = "bolt-tls")]
struct TlsSetup(crate::bolt::tls::TlsConfig);

/// Without the `bolt-tls` feature there is never a certificate.
#[cfg(not(feature = "bolt-tls"))]
enum TlsSetup {}

impl TlsSetup {
    #[cfg(feature = "bolt-tls")]
    fn acceptor(&self) -> BoltTls {
        self.0.acceptor()
    }

    #[cfg(not(feature = "bolt-tls"))]
    fn acceptor(&self) -> BoltTls {
        match *self {}
    }

    /// The certificate for the gRPC API and Arrow Flight.
    #[cfg(all(feature = "bolt-tls", any(feature = "grpc", feature = "arrow-flight")))]
    fn rpc(&self) -> RpcTls {
        self.0.clone()
    }

    #[cfg(all(
        not(feature = "bolt-tls"),
        any(feature = "grpc", feature = "arrow-flight")
    ))]
    fn rpc(&self) -> RpcTls {
        match *self {}
    }
}

#[cfg(all(feature = "bolt-tls", any(feature = "grpc", feature = "arrow-flight")))]
type RpcTls = crate::bolt::tls::TlsConfig;
/// Without the `bolt-tls` feature gRPC and Flight are never served over TLS.
#[cfg(all(
    not(feature = "bolt-tls"),
    any(feature = "grpc", feature = "arrow-flight")
))]
enum RpcTls {}

#[cfg(feature = "bolt-tls")]
type BoltTls = tokio_rustls::TlsAcceptor;
/// Without the `bolt-tls` feature Bolt is never served over TLS.
#[cfg(not(feature = "bolt-tls"))]
#[derive(Clone)]
enum BoltTls {}

/// Read the certificate and key named by the config, if any.
#[cfg(feature = "bolt-tls")]
fn load_tls(cfg: &Config) -> Result<Option<TlsSetup>, RunError> {
    let Some(files) = &cfg.tls else {
        return Ok(None);
    };
    // rustls needs a process-wide crypto provider; another part of the
    // process may have installed it already.
    let _ = rustls::crypto::ring::default_provider().install_default();
    let tls =
        crate::bolt::tls::TlsConfig::from_pem_files(&files.cert, &files.key).map_err(|e| {
            RunError::Tls(format!(
                "certificate {} / key {}: {e}",
                files.cert.display(),
                files.key.display()
            ))
        })?;
    Ok(Some(TlsSetup(tls)))
}

#[cfg(not(feature = "bolt-tls"))]
fn load_tls(_cfg: &Config) -> Result<Option<TlsSetup>, RunError> {
    Ok(None)
}

/// One Bolt connection: over TLS (`bolt+s://`) when the server has a
/// certificate, else plain.
async fn serve_bolt_connection(
    socket: tokio::net::TcpStream,
    tls: Option<BoltTls>,
    registry: &std::sync::Arc<crate::database_registry::DatabaseRegistry>,
    security: crate::security::Security,
) -> crate::bolt::error::BoltResult<()> {
    match tls {
        #[cfg(feature = "bolt-tls")]
        Some(acceptor) => {
            crate::bolt::tls::accept_and_run_session_tls_with_security(
                socket, &acceptor, registry, security,
            )
            .await
        }
        #[cfg(not(feature = "bolt-tls"))]
        Some(never) => match never {},
        None => {
            crate::bolt::listener::accept_and_run_session_durable_with_security(
                socket, registry, security,
            )
            .await
        }
    }
}

/// Refuse a Bolt connection over the limit: complete the handshake, answer
/// the first message with `Neo.TransientError.Request.NoThreadsAvailable`
/// naming the limit, and close.
async fn refuse_bolt_connection(
    socket: tokio::net::TcpStream,
    tls: Option<BoltTls>,
    max: usize,
) -> crate::bolt::error::BoltResult<()> {
    let message = crate::limits::bolt_refused_message(max);
    match tls {
        #[cfg(feature = "bolt-tls")]
        Some(acceptor) => {
            crate::bolt::tls::accept_and_refuse_tls(socket, &acceptor, &message).await
        }
        #[cfg(not(feature = "bolt-tls"))]
        Some(never) => match never {},
        None => crate::bolt::listener::accept_and_refuse(socket, &message).await,
    }
}

/// Future that resolves on the first observed shutdown signal.
///
/// Unix: races `SIGINT` (Ctrl+C) and `SIGTERM` (Kubernetes pod
/// termination). Non-Unix: only `Ctrl+C` is observed; `SIGTERM`
/// is unavailable on Windows. Windows console `Ctrl+Break` and
/// Windows service-control-manager stop notifications are tracked
/// as a follow-up under task `00113`.
///
/// Exposed publicly only for the unit-test in `tests/` that
/// asserts the future is `Send`.
pub async fn shutdown_signal() {
    let ctrl_c = async {
        if let Err(err) = tokio::signal::ctrl_c().await {
            // Installing Ctrl+C handler twice on the same runtime
            // can fail; the operator can still kill the process.
            tracing::error!(error = %err, "failed to install Ctrl+C handler");
        }
    };

    #[cfg(unix)]
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut sig) => {
                sig.recv().await;
            }
            Err(err) => {
                tracing::error!(error = %err, "failed to install SIGTERM handler");
                std::future::pending::<()>().await;
            }
        }
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        () = ctrl_c => {},
        () = terminate => {},
    }
}
