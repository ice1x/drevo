//! Bolt session layer - Phase 11 tasks `00071` and `00072`.
//!
//! Sits on top of the wire codec (`00070`) and drives the per-connection
//! state machine that official Neo4j drivers (`cypher-shell`,
//! `neo4j-python-driver`, `neo4j-javascript-driver`) expect after the
//! handshake completes:
//!
//! ```text
//!                                    autocommit RUN
//!                  HELLO            +----------+
//!     Connected -----------> Ready  | RUN      v
//!                   ^          ^----+      Streaming
//!                   |          ^               |
//!                   |          | PULL/DISCARD  |
//!                   | RESET    |  (drained)    |
//!                   |          +---------------+
//!                   |
//!                   |             BEGIN          RUN
//!                   |          Ready -----> TxReady -----> TxStreaming
//!                   |                       ^   ^             |
//!                   |                       |   | PULL/DISCARD|
//!                   |        COMMIT/ROLLBACK|   +-------------+
//!                   |                       |     (drained)
//!                   |                       v
//!                   |                     Ready
//!                   |
//!                   |  any failure → Failed → (RESET) → Ready
//!                   |                          (open tx → rolled back)
//!                  GOODBYE
//!                   v
//!                Defunct
//! ```
//!
//! ## Scope
//!
//! Twelve client message families decode through this layer and drive the
//! state machine end-to-end:
//!
//! - `HELLO` (`0x01`) - connection setup; replies with `SUCCESS` carrying
//!   `server` + `connection_id` metadata. Up to Bolt 5.0 it carries the
//!   credentials; from 5.1 the session then waits in
//!   [`State::Authentication`](crate::bolt::session::State::Authentication)
//!   for them.
//! - `LOGON` (`0x6A`, Bolt 5.1+) - logs in with `scheme` / `principal` /
//!   `credentials`; `LOGOFF` (`0x6B`) logs out again, outside a transaction.
//! - `TELEMETRY` (`0x54`, Bolt 5.4+) - acknowledged with `SUCCESS`.
//! - From Bolt 5.0 nodes and relationships in records carry `element_id`
//!   strings (the ids as text).
//! - `RUN` (`0x10`) - parses + executes a Cypher query through the graph
//!   engine (`NativeService` on the durable path, or the KV store via
//!   [`crate::cypher::executor::execute_on_engine`]), materialises the result, and
//!   replies with `SUCCESS { fields: [..] }`. Allowed both in autocommit
//!   mode (`Ready` → `Streaming`) and inside an explicit transaction
//!   (`TxReady` → `TxStreaming`).
//! - `PULL` (`0x3F`) - streams up to `n` `RECORD` messages followed by
//!   `SUCCESS { has_more: bool }`. Returns to `Ready` or `TxReady`
//!   depending on which branch the stream came from.
//! - `DISCARD` (`0x2F`) - drops up to `n` rows without emitting
//!   `RECORD`s, then replies `SUCCESS`. Same `Ready` / `TxReady`
//!   routing as `PULL`.
//! - `BEGIN` (`0x11`) - opens an explicit transaction (Phase 11 task
//!   `00072`). `Ready` → `TxReady`. Each connection opens its own
//!   [`NativeTx`](crate::native::NativeTx) on the durable engine; a commit
//!   that conflicts with a concurrent one gets
//!   `Neo.TransientError.Transaction.Outdated`.
//! - `COMMIT` (`0x12`) - commits the in-flight transaction. `TxReady` →
//!   `Ready`; the journal is discarded.
//! - `ROLLBACK` (`0x13`) - rolls back the in-flight transaction.
//!   `TxReady` → `Ready`; the journal is replayed in reverse.
//! - `RESET` (`0x0F`) - clears any pending stream / failure and returns
//!   to `Ready`. If a transaction was open it is rolled back as part of
//!   the reset.
//! - `GOODBYE` (`0x02`) - closes the session; no reply. Any open
//!   transaction is rolled back on the way out so the next session
//!   isn't left holding the journal slot.
//!
//! ## Timeouts
//!
//! A `tx_timeout` (milliseconds) on `BEGIN` limits the whole transaction, on
//! an autocommit `RUN` that statement; the server's statement timeout caps
//! it. Past it the statement stops, the transaction is rolled back and the
//! client gets `Neo.ClientError.Transaction.TransactionTimedOutClientConfiguration`.
//! While the client is silent the connection loop wakes at
//! [`Session::wake_in`](crate::bolt::session::Session::wake_in) and calls [`Session::on_quiet`](crate::bolt::session::Session::on_quiet), which rolls back a
//! transaction past its `tx_timeout` and closes a connection that held one
//! open past the idle timeout ([`Session::with_idle_timeout`](crate::bolt::session::Session::with_idle_timeout)).
//!
//! ## Authentication (task `00074`)
//!
//! [`Session::new_durable`](crate::bolt::session::Session::new_durable) accepts
//! any `HELLO` extras (loopback / embedded use).
//! [`Session::with_auth_durable`](crate::bolt::session::Session::with_auth_durable)
//! binds a [`crate::bolt::auth::Authenticator`] that validates the `scheme` /
//! `principal` / `credentials` tuple before reaching `Ready`; a denial
//! replies `Neo.ClientError.Security.Unauthorized` and marks the
//! session `Defunct`.
//!
//! ## Not in scope
//!
//! - TLS - task `00073`.
//! - Multi-statement transaction isolation across concurrent sessions is
//!   provided by the durable engine's per-session transactions with
//!   optimistic-concurrency commit.
//!
//! ## Why a materialised result
//!
//! [`crate::cypher::executor::ExecResult`] is already a fully-buffered
//! row set (the executor is fail-fast, not streaming). Bolt's
//! `RUN`/`PULL`/`DISCARD` then becomes a thin queue around an
//! [`std::vec::IntoIter`] over those rows. This will revisit once a
//! genuine streaming executor lands; in the meantime no row leaves the
//! server until the client explicitly `PULL`s it.

use std::collections::{BTreeMap, HashMap};
use std::io::{Read, Write};

use crate::bolt::auth::{string_field, AuthOutcome, Authenticator};
use crate::bolt::chunked::{read_message, write_message};
use crate::bolt::error::{BoltError, BoltResult};
use crate::bolt::handshake::BoltVersion;
use crate::bolt::packstream::{decode, encode, Value};
use crate::cypher::executor::deadline::{with_deadline, Deadline};
use crate::cypher::executor::{ExecError, Value as CypherValue};
use crate::cypher::parser::{self, ParseError};

// -------------------------------------------------------------------------
// Message tag bytes - pinned to the Bolt v4.4 spec.
// -------------------------------------------------------------------------

/// `HELLO` request: connection setup.
pub const HELLO: u8 = 0x01;
/// `GOODBYE` request: close the session.
pub const GOODBYE: u8 = 0x02;
/// `RESET` request: clear failed state / drop pending stream.
pub const RESET: u8 = 0x0F;
/// `RUN` request: parse + execute a Cypher query.
pub const RUN: u8 = 0x10;
/// `BEGIN` request: open an explicit transaction (Phase 11 task `00072`).
pub const BEGIN: u8 = 0x11;
/// `COMMIT` request: commit the open explicit transaction (Phase 11 task `00072`).
pub const COMMIT: u8 = 0x12;
/// `ROLLBACK` request: roll back the open explicit transaction (Phase 11 task `00072`).
pub const ROLLBACK: u8 = 0x13;
/// `DISCARD` request: drop pending rows without emitting them.
pub const DISCARD: u8 = 0x2F;
/// `PULL` request: stream pending rows as `RECORD` messages.
pub const PULL: u8 = 0x3F;
/// `LOGON` request (Bolt 5.1+): authenticate the connection.
pub const LOGON: u8 = 0x6A;
/// `LOGOFF` request (Bolt 5.1+): drop the connection's login.
pub const LOGOFF: u8 = 0x6B;
/// `TELEMETRY` request (Bolt 5.4+): which driver API the client uses.
pub const TELEMETRY: u8 = 0x54;
/// `SUCCESS` response.
pub const SUCCESS: u8 = 0x70;
/// `RECORD` response: a single row from a streaming result set.
pub const RECORD: u8 = 0x71;
/// `IGNORED` response: returned for messages received while in `Failed`.
pub const IGNORED: u8 = 0x7E;
/// `FAILURE` response.
pub const FAILURE: u8 = 0x7F;

// Bolt v4 PackStream graph-type tag bytes.
const NODE_TAG: u8 = 0x4E;
const RELATIONSHIP_TAG: u8 = 0x52;
const UNBOUND_RELATIONSHIP_TAG: u8 = 0x72;
const PATH_TAG: u8 = 0x50;

// -------------------------------------------------------------------------
// Client + server message enums.
// -------------------------------------------------------------------------

/// Client → server messages handled by this layer.
#[derive(Debug, Clone, PartialEq)]
pub enum ClientMessage {
    /// `HELLO` - single dictionary field carrying `user_agent` / auth.
    Hello {
        /// Free-form metadata sent by the driver (user agent, auth scheme, …).
        extra: BTreeMap<String, Value>,
    },
    /// `GOODBYE` - no fields.
    Goodbye,
    /// `RESET` - no fields.
    Reset,
    /// `RUN` - Cypher source + parameters + execution metadata.
    Run {
        /// Cypher source text.
        query: String,
        /// `$name` → value parameter map.
        parameters: BTreeMap<String, Value>,
        /// Per-call metadata (`mode`, `db`, `tx_timeout`, …).
        extra: BTreeMap<String, Value>,
    },
    /// `BEGIN` - open an explicit transaction (Phase 11 task `00072`).
    Begin {
        /// Per-transaction metadata (`tx_timeout`, `mode`, `bookmarks`, …).
        extra: BTreeMap<String, Value>,
    },
    /// `COMMIT` - commit the in-flight explicit transaction.
    Commit,
    /// `ROLLBACK` - roll back the in-flight explicit transaction.
    Rollback,
    /// `DISCARD` - drop pending rows.
    Discard {
        /// Spec field carries `n` (`-1` = all, `N` = at most N).
        extra: BTreeMap<String, Value>,
    },
    /// `PULL` - stream pending rows.
    Pull {
        /// Spec field carries `n` (`-1` = all, `N` = at most N).
        extra: BTreeMap<String, Value>,
    },
    /// `LOGON` (Bolt 5.1+) - `scheme` / `principal` / `credentials`.
    Logon {
        /// The authentication token.
        auth: BTreeMap<String, Value>,
    },
    /// `LOGOFF` (Bolt 5.1+) - no fields.
    Logoff,
    /// `TELEMETRY` (Bolt 5.4+) - the driver API in use, as an integer.
    Telemetry {
        /// `0` managed transaction, `1` explicit, `2` auto-commit, `3`
        /// driver-level `execute_query`.
        api: Value,
    },
}

/// Server → client messages produced by this layer.
#[derive(Debug, Clone, PartialEq)]
pub enum ServerMessage {
    /// `SUCCESS` carrying a single dictionary of metadata.
    Success {
        /// `server`, `connection_id`, `fields`, `has_more`, ….
        metadata: BTreeMap<String, Value>,
    },
    /// `FAILURE` carrying `code` + `message`.
    Failure {
        /// `code` (e.g. `Neo.ClientError.Statement.SyntaxError`) + `message`.
        metadata: BTreeMap<String, Value>,
    },
    /// `RECORD` carrying a single row's field values.
    Record {
        /// Row values, one per column projected by the trailing `RETURN`.
        fields: Vec<Value>,
    },
    /// `IGNORED` - sent in response to any non-`RESET` message while in
    /// the `Failed` state.
    Ignored,
}

// -------------------------------------------------------------------------
// Connection-state machine.
// -------------------------------------------------------------------------

/// Per-connection state. Bolt sessions move through these states in
/// response to client messages; the dispatcher in [`Session::handle`]
/// owns the only transitions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    /// Handshake complete, no `HELLO` yet.
    Connected,
    /// Bolt 5.1+: `HELLO` accepted, waiting for `LOGON`.
    Authentication,
    /// `HELLO` accepted; ready to receive `RUN` (autocommit) or `BEGIN`.
    Ready,
    /// Autocommit `RUN` succeeded; `PULL` / `DISCARD` drain the pending
    /// result set. Returning to `Ready` releases no transactional state
    /// because the executor has already committed.
    Streaming,
    /// `BEGIN` accepted (Phase 11 task `00072`); inside an explicit
    /// transaction, ready to receive `RUN` / `COMMIT` / `ROLLBACK`.
    TxReady,
    /// `RUN` inside an explicit transaction; `PULL` / `DISCARD` drain
    /// the pending result set and return to [`State::TxReady`]. The
    /// open transaction remains in flight until `COMMIT` / `ROLLBACK`.
    TxStreaming,
    /// Any client-visible error transitioned the session here; only
    /// `RESET` will clear it (every other message → `IGNORED`). If a
    /// transaction was open at the moment of the failure, `RESET` will
    /// roll it back as part of the cleanup.
    Failed,
    /// `GOODBYE` was received; subsequent messages are not processed.
    Defunct,
}

// -------------------------------------------------------------------------
// Decode / encode of PackStream Structure ↔ message enum.
// -------------------------------------------------------------------------

/// Decode a [`ClientMessage`] from a PackStream [`Value`].
///
/// # Errors
///
/// * [`BoltError::UnknownMarker`] - the structure carries a tag byte
///   that does not correspond to any client message family.
/// * [`BoltError::Io`] - a structure field had the wrong shape (e.g.
///   `RUN` arrived with two fields instead of three).
pub fn decode_client(value: &Value) -> BoltResult<ClientMessage> {
    let (tag, fields) = match value {
        Value::Structure { tag, fields } => (*tag, fields),
        other => {
            return Err(BoltError::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("expected PackStream Structure for Bolt message, got {other:?}"),
            )));
        }
    };
    match tag {
        HELLO => Ok(ClientMessage::Hello {
            extra: take_dict_field(fields, 0, "HELLO.extra")?,
        }),
        GOODBYE => {
            require_arity(fields, 0, "GOODBYE")?;
            Ok(ClientMessage::Goodbye)
        }
        RESET => {
            require_arity(fields, 0, "RESET")?;
            Ok(ClientMessage::Reset)
        }
        RUN => {
            require_arity(fields, 3, "RUN")?;
            let query = take_string_field(fields, 0, "RUN.query")?;
            let parameters = take_dict_field(fields, 1, "RUN.parameters")?;
            let extra = take_dict_field(fields, 2, "RUN.extra")?;
            Ok(ClientMessage::Run {
                query,
                parameters,
                extra,
            })
        }
        BEGIN => Ok(ClientMessage::Begin {
            extra: take_dict_field(fields, 0, "BEGIN.extra")?,
        }),
        COMMIT => {
            require_arity(fields, 0, "COMMIT")?;
            Ok(ClientMessage::Commit)
        }
        ROLLBACK => {
            require_arity(fields, 0, "ROLLBACK")?;
            Ok(ClientMessage::Rollback)
        }
        DISCARD => Ok(ClientMessage::Discard {
            extra: take_dict_field(fields, 0, "DISCARD.extra")?,
        }),
        PULL => Ok(ClientMessage::Pull {
            extra: take_dict_field(fields, 0, "PULL.extra")?,
        }),
        LOGON => {
            require_arity(fields, 1, "LOGON")?;
            Ok(ClientMessage::Logon {
                auth: take_dict_field(fields, 0, "LOGON.auth")?,
            })
        }
        LOGOFF => {
            require_arity(fields, 0, "LOGOFF")?;
            Ok(ClientMessage::Logoff)
        }
        TELEMETRY => {
            require_arity(fields, 1, "TELEMETRY")?;
            Ok(ClientMessage::Telemetry {
                api: fields[0].clone(),
            })
        }
        other => Err(BoltError::UnknownMarker(other)),
    }
}

/// Encode a [`ServerMessage`] as a PackStream [`Value`].
pub fn encode_server(msg: &ServerMessage) -> Value {
    match msg {
        ServerMessage::Success { metadata } => Value::Structure {
            tag: SUCCESS,
            fields: vec![Value::Dictionary(metadata.clone())],
        },
        ServerMessage::Failure { metadata } => Value::Structure {
            tag: FAILURE,
            fields: vec![Value::Dictionary(metadata.clone())],
        },
        ServerMessage::Record { fields } => Value::Structure {
            tag: RECORD,
            fields: vec![Value::List(fields.clone())],
        },
        ServerMessage::Ignored => Value::Structure {
            tag: IGNORED,
            fields: vec![],
        },
    }
}

fn require_arity(fields: &[Value], expected: usize, msg_name: &str) -> BoltResult<()> {
    if fields.len() != expected {
        return Err(BoltError::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!(
                "{msg_name}: expected {expected} field(s), got {}",
                fields.len()
            ),
        )));
    }
    Ok(())
}

fn take_dict_field(
    fields: &[Value],
    idx: usize,
    label: &str,
) -> BoltResult<BTreeMap<String, Value>> {
    match fields.get(idx) {
        Some(Value::Dictionary(m)) => Ok(m.clone()),
        Some(other) => Err(BoltError::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("{label}: expected Dictionary, got {other:?}"),
        ))),
        None => Err(BoltError::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("{label}: missing field at index {idx}"),
        ))),
    }
}

fn take_string_field(fields: &[Value], idx: usize, label: &str) -> BoltResult<String> {
    match fields.get(idx) {
        Some(Value::String(s)) => Ok(s.clone()),
        Some(other) => Err(BoltError::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("{label}: expected String, got {other:?}"),
        ))),
        None => Err(BoltError::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("{label}: missing field at index {idx}"),
        ))),
    }
}

// -------------------------------------------------------------------------
// Failure-code constants (Neo4j status code namespace).
// -------------------------------------------------------------------------

mod codes {
    pub const REQUEST_INVALID: &str = "Neo.ClientError.Request.Invalid";
    pub const PROTOCOL_VIOLATION: &str = "Neo.ClientError.Request.InvalidFormat";
    pub const SYNTAX_ERROR: &str = "Neo.ClientError.Statement.SyntaxError";
    pub const SEMANTIC_ERROR: &str = "Neo.ClientError.Statement.SemanticError";
    pub const PARAMETER_MISSING: &str = "Neo.ClientError.Statement.ParameterMissing";
    /// The query uses a form the server does not support: the client's
    /// error, which drivers do not retry.
    pub const UNSUPPORTED: &str = "Neo.ClientError.Statement.UnsupportedOperationError";
    pub const STORAGE: &str = "Neo.DatabaseError.Statement.ExecutionFailed";
    /// A statement ran past the configured statement timeout (#547) - the
    /// code Neo4j drivers already recognise for a timed-out transaction.
    pub const TIMED_OUT: &str = "Neo.ClientError.Transaction.TransactionTimedOut";
    /// A statement or transaction ran past the `tx_timeout` the client set.
    pub const TIMED_OUT_CLIENT: &str =
        "Neo.ClientError.Transaction.TransactionTimedOutClientConfiguration";
    /// The statement or its transaction was stopped by `TERMINATE
    /// TRANSACTIONS`. A client error, so drivers do not retry it.
    pub const TERMINATED: &str = "Neo.ClientError.Transaction.Terminated";
    /// Returned when a `HELLO` carries missing / wrong / unsupported
    /// authentication credentials and the session is bound to an
    /// [`Authenticator`](crate::bolt::auth::Authenticator). Phase 11
    /// task `00074`.
    pub const UNAUTHORIZED: &str = "Neo.ClientError.Security.Unauthorized";
    /// A commit lost the first-committer-wins race on the durable native
    /// engine - transient by contract, so official drivers retry the whole
    /// transaction function automatically.
    pub const TRANSIENT_OUTDATED: &str = "Neo.TransientError.Transaction.Outdated";
    /// Writes are paused while a two-phase-commit transaction is prepared
    /// (#556). A transient class, so drivers back off and retry. Not
    /// `…Transaction.LockClientStopped` / `…Terminated`: official drivers
    /// reclassify those two as non-retryable client errors.
    pub const TRANSIENT_PREPARED_PENDING: &str =
        "Neo.TransientError.Transaction.LockAcquisitionTimeout";
    /// The statement does not fit the transaction it runs in: a command that
    /// acts outside the caller's transaction (resolving a prepared
    /// transaction, a schema change) inside an explicit one, or a full-text
    /// search after the transaction wrote. A client error, so drivers do not
    /// retry it.
    pub const FORBIDDEN_DUE_TO_TRANSACTION_TYPE: &str =
        "Neo.ClientError.Transaction.ForbiddenDueToTransactionType";
    /// The signed-in user lacks the privilege for the statement.
    pub const FORBIDDEN: &str = "Neo.ClientError.Security.Forbidden";
    /// A write, schema change or procedure with outside effects in a READ
    /// session or transaction (#825).
    pub const ACCESS_MODE: &str = "Neo.ClientError.Statement.AccessMode";
    /// A write to a read-only database; not retried by drivers.
    pub const FORBIDDEN_ON_READ_ONLY_DATABASE: &str =
        "Neo.ClientError.General.ForbiddenOnReadOnlyDatabase";
    /// A statement took its explicit transaction over the write limit
    /// (`DREVO_MAX_TX_WRITES`); the transaction was rolled back. A client
    /// error, so drivers do not retry the same work.
    pub const TRANSACTION_OUT_OF_MEMORY: &str =
        "Neo.ClientError.General.TransactionOutOfMemoryError";
    /// A trigger that runs before the commit failed, so the transaction was
    /// rolled back.
    pub const TRANSACTION_HOOK_FAILED: &str = "Neo.ClientError.Transaction.TransactionHookFailed";
    /// A commit violated a declared schema constraint.
    pub const CONSTRAINT_FAILED: &str = "Neo.ClientError.Schema.ConstraintValidationFailed";
    /// A `RUN` / `BEGIN` selected a `db` that the catalog does not hold. Matches
    /// the code the official Neo4j drivers raise for an unknown database so a
    /// `session(database="…")` against a missing name fails the same way here.
    pub const DATABASE_NOT_FOUND: &str = "Neo.ClientError.Database.DatabaseNotFound";
    /// `CREATE DATABASE` for a name already taken.
    #[cfg(feature = "http")]
    pub const DATABASE_EXISTS: &str = "Neo.ClientError.Database.ExistingDatabaseFound";
    /// A statement that names something it cannot: a database name that is
    /// not one, or `USE` for another database than the request runs on.
    pub const ARGUMENT_ERROR: &str = "Neo.ClientError.Statement.ArgumentError";
}

// -------------------------------------------------------------------------
// Session.
// -------------------------------------------------------------------------

/// Per-connection Bolt session over the durable native store of record.
///
/// The session holds an [`Arc`](std::sync::Arc) of the shared
/// [`NativeService`](crate::native_service::NativeService); multiple concurrent
/// sessions just clone the handle. The session itself is not `Sync`; callers
/// that want to multiplex requests across threads should wrap it in an
/// [`std::sync::Mutex`].
pub struct Session<'a> {
    service: std::sync::Arc<crate::native_service::NativeService>,
    state: State,
    server_agent: String,
    connection_id: String,
    /// Materialised result set for the active `RUN` (set in
    /// `Ready`→`Streaming`, drained by `PULL`/`DISCARD`).
    pending: Option<PendingResult>,
    /// Optional credential check applied to `HELLO`. `None` accepts any
    /// connection (loopback / embedded use); `Some` enforces the
    /// `scheme`/`principal`/`credentials` tuple before reaching
    /// [`State::Ready`]. Phase 11 task `00074`.
    authenticator: Option<&'a dyn Authenticator>,
    /// The open registered transaction on the durable engine, if any - set on
    /// `BEGIN`, cleared on `COMMIT` / `ROLLBACK` and the teardown paths
    /// (`RESET` / `GOODBYE` / drop).
    ///
    /// Each connection's `BEGIN` allocates its own id, so concurrent pooled
    /// connections never collide (issue #298), and the lifecycle teardown hooks
    /// roll back only *this* session's transaction - a pooled driver's `RESET`
    /// on one connection can never disturb a managed transaction in flight on
    /// another (issue #236).
    ///
    /// The transaction is bound to the [`NativeService`] it was opened on: an
    /// explicit transaction fixes its target database at `BEGIN` (issue #523),
    /// so the handle is carried here and every in-transaction `RUN` / `COMMIT` /
    /// `ROLLBACK` runs on *that* service, never on the session default.
    native_tx: Option<ActiveTx>,
    /// Two-phase commit (#556): the gid this session's explicit transaction
    /// was prepared under by `CALL drevo.tx.prepare($gid)`. The transaction
    /// is closed at that point, so the driver's closing `COMMIT` / `ROLLBACK`
    /// is acknowledged as a no-op; resolution is `drevo.tx.commitPrepared` /
    /// `rollbackPrepared`, from any session.
    prepared_gid: Option<String>,
    /// The server's users, for the Cypher user-management commands
    /// (`CREATE USER`, `SHOW USERS`, …).
    security: crate::security::Security,
    /// The user this connection logged in as, when the server requires a
    /// login.
    signed_in: Option<crate::security::SignedIn>,
    /// The client's address, for the audit log.
    client: Option<String>,
    /// How a `db` selector on `RUN` / `BEGIN` maps to a concrete service - a
    /// single-database session ignores it (embedded / sync entry points), a
    /// catalog-backed one resolves it against the shared registry (issue #523).
    resolver: DbResolver,
    /// The deadline of an explicit transaction that ran past its
    /// `tx_timeout` while the client sent nothing: the transaction is rolled
    /// back, and the next `RUN` or `COMMIT` in it fails with the timeout.
    timed_out: Option<Deadline>,
    /// How long a connection holding an open transaction may stay silent
    /// before it is closed and the transaction rolled back
    /// (`DREVO_IDLE_SESSION_TIMEOUT_MS`).
    idle_timeout: Option<std::time::Duration>,
    /// When the session last answered the client: idleness is measured from
    /// there, so the time a statement runs is not idle time.
    idle_since: std::time::Instant,
    /// The Bolt version negotiated in the handshake.
    version: BoltVersion,
    /// This connection in the server's list, for `SHOW CONNECTIONS`.
    listed: crate::transactions::ListedConnection,
}

/// An explicit transaction and the [`NativeService`] it was opened on. Bundled
/// so the whole `COMMIT` / `ROLLBACK` / in-transaction `RUN` lifecycle targets
/// the database selected at `BEGIN`, not whatever the session default is.
struct ActiveTx {
    service: std::sync::Arc<crate::native_service::NativeService>,
    id: crate::native::NativeTxId,
    /// The database the transaction was opened on, for privilege checks.
    database: String,
    /// When the transaction has to finish: the client's `tx_timeout` from
    /// `BEGIN`, capped by the server's statement timeout.
    deadline: Option<Deadline>,
    /// The access the driver asked for with `mode` on `BEGIN` (#825).
    access: crate::cypher::executor::Access,
}

/// Maps the optional `db` selector carried on `RUN` / `BEGIN` to the concrete
/// [`NativeService`](crate::native_service::NativeService) a statement runs on.
enum DbResolver {
    /// No catalog wired: every statement runs on the one service the session was
    /// built with and any `db` selector is ignored. This is the embedded / sync
    /// path (and every build without the `http` feature), where named databases
    /// do not exist - behaviour is byte-for-byte what it was before issue #523.
    Single,
    /// Catalog-backed routing (feature `http`): a `db` selector is resolved
    /// against the shared [`DatabaseRegistry`](crate::database_registry::DatabaseRegistry),
    /// so the Bolt surface honours the same named databases as `USE` over HTTP
    /// and a `CREATE DATABASE` on either protocol is visible to the other.
    #[cfg(feature = "http")]
    Registry(std::sync::Arc<crate::database_registry::DatabaseRegistry>),
}

struct PendingResult {
    rows: std::vec::IntoIter<Vec<CypherValue>>,
}

/// The catalog's answer to a database command.
enum CatalogAnswer {
    /// `SHOW DATABASES`: each database with its access.
    Databases(Vec<(String, &'static str)>),
    /// `CREATE DATABASE` / `ALTER DATABASE`: done.
    #[cfg(feature = "http")]
    Done,
    /// `USE <name>`: the database, and the statement that followed the name.
    Use {
        name: String,
        service: std::sync::Arc<crate::native_service::NativeService>,
        statement: Option<String>,
    },
}

/// What a `RUN` does with a database command.
enum CatalogStep {
    /// Answer with these messages.
    Reply(Vec<ServerMessage>),
    /// Go on and run `statement` on `database`.
    Statement { database: String, statement: String },
}

impl<'a> Session<'a> {
    /// Create a session over the durable native store of record. Starts in
    /// [`State::Connected`]; the caller must send `HELLO` next.
    ///
    /// No authentication is enforced - every `HELLO` is accepted. Use
    /// [`Session::with_auth_durable`](crate::bolt::session::Session::with_auth_durable)
    /// to require credentials.
    pub fn new_durable(service: std::sync::Arc<crate::native_service::NativeService>) -> Self {
        Self::build(service, None, DbResolver::Single)
    }

    /// Create a catalog-backed session over the shared multi-database registry.
    ///
    /// Statements with no `db` selector (or `db` = the default) run on the
    /// registry's default service; a `RUN` / `BEGIN` naming another database
    /// routes to it, and an unknown name fails with
    /// `Neo.ClientError.Database.DatabaseNotFound`. This is the constructor the
    /// async Bolt listener uses so a `session(database="…")` from an official
    /// driver hits the same named databases as `USE` over HTTP (issue #523).
    #[cfg(feature = "http")]
    pub fn new_durable_with_registry(
        registry: std::sync::Arc<crate::database_registry::DatabaseRegistry>,
    ) -> Self {
        let service = registry.default_service();
        Self::build(service, None, DbResolver::Registry(registry))
    }

    /// Authenticating counterpart of [`Session::new_durable_with_registry`] -
    /// catalog-backed routing plus credential enforcement on every `HELLO`
    /// (issue #523, Phase 11 task `00074`).
    #[cfg(feature = "http")]
    pub fn with_auth_durable_with_registry(
        registry: std::sync::Arc<crate::database_registry::DatabaseRegistry>,
        authenticator: &'a dyn Authenticator,
    ) -> Self {
        let service = registry.default_service();
        Self::build(service, Some(authenticator), DbResolver::Registry(registry))
    }

    /// Create an authenticating session over the durable native store of record -
    /// the [`Session::new_durable`] counterpart with credential enforcement.
    /// Every `HELLO` is checked against `authenticator` before the connection
    /// reaches [`State::Ready`]; a `HELLO` with missing / wrong / unsupported
    /// credentials is answered with a `Neo.ClientError.Security.Unauthorized`
    /// failure and the connection is marked [`State::Defunct`]. Phase 11 task
    /// `00074`.
    pub fn with_auth_durable(
        service: std::sync::Arc<crate::native_service::NativeService>,
        authenticator: &'a dyn Authenticator,
    ) -> Self {
        Self::build(service, Some(authenticator), DbResolver::Single)
    }

    fn build(
        service: std::sync::Arc<crate::native_service::NativeService>,
        authenticator: Option<&'a dyn Authenticator>,
        resolver: DbResolver,
    ) -> Self {
        // The connection is listed until the session is dropped.
        let listed = service.transactions().open_connection("bolt");
        let connection_id = listed.connection().id();
        Self {
            service,
            state: State::Connected,
            // The `server` agent MUST start with `Neo4j/` - the official Neo4j
            // drivers reject any other product with `UnsupportedServerProduct`.
            // drevo's Bolt surface is a deliberate Neo4j-compatible drop-in, so
            // we report a Neo4j-version-prefixed agent (drevo's own version is
            // kept as a suffix and remains available via the HTTP `/status`).
            server_agent: format!("Neo4j/5.26.0-drevo-{}", crate::VERSION),
            connection_id,
            pending: None,
            authenticator,
            native_tx: None,
            prepared_gid: None,
            resolver,
            security: crate::security::Security::default(),
            signed_in: None,
            client: None,
            timed_out: None,
            idle_timeout: None,
            idle_since: std::time::Instant::now(),
            version: BoltVersion { major: 4, minor: 4 },
            listed,
        }
    }

    /// This connection in the server's list (`SHOW CONNECTIONS`), which
    /// `TERMINATE CONNECTIONS` closes.
    #[cfg(feature = "http")]
    pub(crate) fn listed_connection(&self) -> &std::sync::Arc<crate::transactions::Connection> {
        self.listed.connection()
    }

    /// Speak Bolt `version`, as negotiated in the handshake (the default is
    /// 4.4). From 5.0 nodes and relationships carry `element_id`; from 5.1
    /// `HELLO` carries no credentials and `LOGON` / `LOGOFF` log in and out.
    #[must_use]
    pub fn with_version(mut self, version: BoltVersion) -> Self {
        self.version = version;
        self
    }

    /// The Bolt version this session speaks.
    #[must_use]
    pub fn version(&self) -> BoltVersion {
        self.version
    }

    /// Whether the client logs in with `LOGON` rather than in `HELLO`.
    fn logs_in_with_logon(&self) -> bool {
        self.version >= BoltVersion { major: 5, minor: 1 }
    }

    /// Close the connection, rolling its transaction back, once it has held
    /// an open transaction for `limit` without sending anything (`None`: never).
    #[must_use]
    pub fn with_idle_timeout(mut self, limit: Option<std::time::Duration>) -> Self {
        self.idle_timeout = limit;
        self
    }

    /// How long the connection loop may wait for the next message before
    /// calling [`on_quiet`](Self::on_quiet): until the open transaction's
    /// `tx_timeout` or the idle timeout, whichever comes first. `None` when
    /// no transaction is open or neither limit is set.
    #[must_use]
    pub fn wake_in(&self) -> Option<std::time::Duration> {
        let tx = self.native_tx.as_ref()?;
        let idle = self
            .idle_timeout
            .map(|limit| limit.saturating_sub(self.idle_since.elapsed()));
        let deadline = tx.deadline.map(|d| d.remaining());
        match (idle, deadline) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    }

    /// The client sent nothing for [`wake_in`](Self::wake_in). An open
    /// transaction past its `tx_timeout` is rolled back (the next `RUN` or
    /// `COMMIT` reports the timeout); a connection idle past the idle timeout
    /// with a transaction open is closed and the transaction rolled back.
    /// Returns whether the connection stays open.
    pub fn on_quiet(&mut self) -> bool {
        let Some(tx) = &self.native_tx else {
            return true;
        };
        if let Some(deadline) = tx.deadline.filter(Deadline::expired) {
            self.roll_back_own_tx();
            self.timed_out = Some(deadline);
            return true;
        }
        let idle = self
            .idle_timeout
            .is_some_and(|limit| self.idle_since.elapsed() >= limit);
        if idle {
            #[cfg(feature = "http")]
            tracing::info!(
                target: "drevo::bolt",
                connection = %self.connection_id,
                "closing a connection that held a transaction open without sending anything"
            );
            self.roll_back_own_tx();
            self.pending = None;
            self.state = State::Defunct;
            return false;
        }
        true
    }

    /// Run the Cypher user-management commands against `security`.
    #[must_use]
    pub fn with_security(mut self, security: crate::security::Security) -> Self {
        self.security = security;
        self
    }

    /// Record `client` (the peer's `host:port`) as the connection's address in
    /// audit events (#637).
    #[must_use]
    pub fn with_client(mut self, client: Option<impl ToString>) -> Self {
        self.client = client.map(|c| c.to_string());
        self.listed.connection().set_client(self.client.clone());
        self
    }

    /// Where this connection's requests come from, for the audit log.
    fn origin(&self) -> crate::security::Origin {
        crate::security::Origin::new("bolt").from_client(self.client.as_ref())
    }

    /// Who runs this session's statements, for `SHOW TRANSACTIONS` (#639).
    fn caller(&self) -> crate::transactions::Caller {
        crate::transactions::Caller {
            surface: "bolt",
            client: self.client.as_ref().map(ToString::to_string),
            user: self.signed_in.as_ref().map(|u| u.name.clone()),
            connection: Some(self.connection_id.clone()),
        }
    }

    /// Resolve a `db` selector to the concrete service a statement runs on.
    ///
    /// `None` / empty / the default name all map to the session default; any
    /// other name is looked up in the catalog. Returns the unknown-database
    /// error message (paired with [`codes::DATABASE_NOT_FOUND`] by the caller)
    /// when a catalog-backed session names a database that does not exist. A
    /// single-database session ignores the selector entirely.
    /// The name of the database a `db` selector picks, as [`resolve_service`]
    /// resolves it: the default database when the selector is absent or
    /// empty, or when there is no catalog.
    ///
    /// [`resolve_service`]: Self::resolve_service
    fn database_name(&self, db: Option<&str>) -> String {
        // Without `http` there is no catalog, so the selector is ignored.
        #[cfg(not(feature = "http"))]
        let _ = db;
        match &self.resolver {
            DbResolver::Single => self.home_database().to_string(),
            #[cfg(feature = "http")]
            DbResolver::Registry(registry) => match db {
                Some(name) if !name.is_empty() => name.to_string(),
                _ => registry.default_name().to_string(),
            },
        }
    }

    /// The default database, which is every user's home database.
    fn home_database(&self) -> &'static str {
        match &self.resolver {
            #[cfg(feature = "http")]
            DbResolver::Registry(registry) => registry.default_name(),
            _ => "drevo",
        }
    }

    /// The signed-in user's privileges (#636); `None` checks nothing.
    fn security_context(&self) -> Option<drevo_auth::privileges::SecurityContext> {
        self.security
            .context_for(self.signed_in.as_ref(), self.home_database())
    }

    fn resolve_service(
        &self,
        db: Option<&str>,
    ) -> Result<std::sync::Arc<crate::native_service::NativeService>, String> {
        // Without `http` there is no catalog, so only the single-database
        // resolver exists and the selector is ignored.
        #[cfg(not(feature = "http"))]
        let _ = db;
        match &self.resolver {
            DbResolver::Single => Ok(std::sync::Arc::clone(&self.service)),
            #[cfg(feature = "http")]
            DbResolver::Registry(registry) => match db {
                None => Ok(registry.default_service()),
                Some(name) if name.is_empty() || name == registry.default_name() => {
                    Ok(registry.default_service())
                }
                Some(name) => registry
                    .get(name)
                    .ok_or_else(|| format!("database `{name}` does not exist")),
            },
        }
    }

    /// Current connection state.
    pub fn state(&self) -> State {
        self.state
    }

    /// `server`-metadata string returned in the HELLO acknowledgement.
    pub fn server_agent(&self) -> &str {
        &self.server_agent
    }

    /// Unique identifier emitted in the HELLO acknowledgement.
    pub fn connection_id(&self) -> &str {
        &self.connection_id
    }

    /// Drive the state machine forward by one client message. Returns
    /// the response(s) that should be written back to the wire, in
    /// order. An empty `Vec` means "no reply" (only `GOODBYE` produces
    /// this).
    pub fn handle(&mut self, msg: ClientMessage) -> Vec<ServerMessage> {
        let replies = self.dispatch(msg);
        self.idle_since = std::time::Instant::now();
        replies
    }

    /// [`handle`](Self::handle) without the idle bookkeeping.
    fn dispatch(&mut self, msg: ClientMessage) -> Vec<ServerMessage> {
        if self.state == State::Defunct {
            return vec![ServerMessage::Ignored];
        }
        // Bolt 5.1+: nothing but LOGON (or GOODBYE) before logging in.
        if self.state == State::Authentication {
            return match msg {
                ClientMessage::Logon { auth } => self.handle_logon(auth),
                ClientMessage::Goodbye => self.handle_goodbye(),
                _ => {
                    self.state = State::Defunct;
                    vec![ServerMessage::Failure {
                        metadata: failure_metadata(
                            codes::REQUEST_INVALID,
                            "log in with LOGON before sending anything else",
                        ),
                    }]
                }
            };
        }
        // Failed → IGNORE everything except RESET / GOODBYE.
        if self.state == State::Failed {
            return match msg {
                ClientMessage::Reset => self.handle_reset(),
                ClientMessage::Goodbye => self.handle_goodbye(),
                _ => vec![ServerMessage::Ignored],
            };
        }
        match msg {
            ClientMessage::Hello { extra } => self.handle_hello(extra),
            ClientMessage::Goodbye => self.handle_goodbye(),
            ClientMessage::Reset => self.handle_reset(),
            ClientMessage::Run {
                query,
                parameters,
                extra,
            } => self.handle_run(query, parameters, extra),
            ClientMessage::Pull { extra } => self.handle_pull(extra),
            ClientMessage::Discard { extra } => self.handle_discard(extra),
            ClientMessage::Begin { extra } => self.handle_begin(extra),
            ClientMessage::Commit => self.handle_commit(),
            ClientMessage::Rollback => self.handle_rollback(),
            ClientMessage::Logon { .. } => self.request_invalid(if self.logs_in_with_logon() {
                "LOGON is only accepted right after HELLO or LOGOFF"
            } else {
                "LOGON needs Bolt 5.1 or later"
            }),
            ClientMessage::Logoff => self.handle_logoff(),
            ClientMessage::Telemetry { .. } => self.handle_telemetry(),
        }
    }

    /// Fail the session with `Neo.ClientError.Request.Invalid`.
    fn request_invalid(&mut self, message: &str) -> Vec<ServerMessage> {
        self.state = State::Failed;
        vec![ServerMessage::Failure {
            metadata: failure_metadata(codes::REQUEST_INVALID, message),
        }]
    }

    /// Check `auth` (`scheme` / `principal` / `credentials`) against the
    /// bound authenticator or the server's users, and remember who logged
    /// in. A denial is the `FAILURE` to send; the connection is then closed.
    fn log_in(&mut self, auth: &BTreeMap<String, Value>) -> Result<(), Vec<ServerMessage>> {
        if let Some(authenticator) = self.authenticator {
            if let AuthOutcome::Denied(reason) = authenticator.authenticate(auth) {
                self.state = State::Defunct;
                return Err(vec![ServerMessage::Failure {
                    metadata: failure_metadata(codes::UNAUTHORIZED, &reason),
                }]);
            }
        } else if self.security.requires_login() {
            // The server's users (issue #634): log in with a password or a
            // session token, and remember who for the current-user commands.
            match self.security.login(
                &self.origin(),
                string_field(auth, "scheme"),
                string_field(auth, "principal"),
                string_field(auth, "credentials"),
            ) {
                Ok(user) => {
                    self.listed.connection().set_user(Some(user.name.clone()));
                    self.signed_in = Some(user);
                }
                Err(e) => {
                    self.state = State::Defunct;
                    return Err(vec![ServerMessage::Failure {
                        metadata: failure_metadata(e.kind.code(), &e.message),
                    }]);
                }
            }
        }
        Ok(())
    }

    /// `LOGON` (Bolt 5.1+), in the authentication state.
    fn handle_logon(&mut self, auth: BTreeMap<String, Value>) -> Vec<ServerMessage> {
        if let Err(failure) = self.log_in(&auth) {
            return failure;
        }
        self.state = State::Ready;
        vec![ServerMessage::Success {
            metadata: BTreeMap::new(),
        }]
    }

    /// `LOGOFF` (Bolt 5.1+): forget the login; the next message must be
    /// `LOGON`. Only outside a transaction and a result stream.
    fn handle_logoff(&mut self) -> Vec<ServerMessage> {
        if !self.logs_in_with_logon() {
            return self.request_invalid("LOGOFF needs Bolt 5.1 or later");
        }
        if self.state != State::Ready {
            return self.request_invalid("LOGOFF is only accepted outside a transaction");
        }
        self.signed_in = None;
        self.listed.connection().set_user(None);
        self.state = State::Authentication;
        vec![ServerMessage::Success {
            metadata: BTreeMap::new(),
        }]
    }

    /// `TELEMETRY` (Bolt 5.4+): acknowledged; drevo keeps no usage data.
    fn handle_telemetry(&mut self) -> Vec<ServerMessage> {
        if self.version < (BoltVersion { major: 5, minor: 4 }) {
            return self.request_invalid("TELEMETRY needs Bolt 5.4 or later");
        }
        vec![ServerMessage::Success {
            metadata: BTreeMap::new(),
        }]
    }

    fn handle_hello(&mut self, extra: BTreeMap<String, Value>) -> Vec<ServerMessage> {
        if self.state != State::Connected {
            self.state = State::Failed;
            return vec![ServerMessage::Failure {
                metadata: failure_metadata(
                    codes::REQUEST_INVALID,
                    "HELLO received outside CONNECTED state",
                ),
            }];
        }
        // Up to Bolt 5.0 `HELLO` carries the `scheme` / `principal` /
        // `credentials` tuple; from 5.1 a `LOGON` follows instead. A denial
        // marks the connection Defunct after the FAILURE is written - the
        // Bolt contract is to close the socket on a failed auth, and the
        // session loops return once they observe `Defunct`.
        self.listed
            .connection()
            .set_user_agent(string_field(&extra, "user_agent").map(str::to_string));
        if self.logs_in_with_logon() {
            self.state = State::Authentication;
        } else {
            if let Err(failure) = self.log_in(&extra) {
                return failure;
            }
            self.state = State::Ready;
        }
        let mut md: BTreeMap<String, Value> = BTreeMap::new();
        md.insert(
            "server".to_string(),
            Value::String(self.server_agent.clone()),
        );
        md.insert(
            "connection_id".to_string(),
            Value::String(self.connection_id.clone()),
        );
        vec![ServerMessage::Success { metadata: md }]
    }

    /// Roll back the explicit transaction *this* session owns, if any,
    /// swallowing any rollback error. Idempotent: clears `owns_tx` so a
    /// later drop / GOODBYE does not double-roll-back. Used by the
    /// no-reply teardown paths (`GOODBYE`, connection drop) where there is
    /// no client left to receive a `FAILURE`.
    fn roll_back_own_tx(&mut self) {
        if let Some(ActiveTx { service, id, .. }) = self.native_tx.take() {
            let _ = service.rollback_tx(id);
        }
    }

    fn handle_goodbye(&mut self) -> Vec<ServerMessage> {
        // An explicit transaction *this* session left open at GOODBYE is
        // rolled back so the next session through the shared service handle
        // isn't blocked by a stale journal slot. We gate on `owns_tx`, not
        // the global `is_tx_active()`: another connection may legitimately
        // hold the slot, and its transaction is none of our business
        // (issue #236). Errors during rollback are silently swallowed -
        // the client is already walking away and no reply is delivered.
        self.roll_back_own_tx();
        self.state = State::Defunct;
        self.pending = None;
        Vec::new()
    }

    fn handle_reset(&mut self) -> Vec<ServerMessage> {
        self.pending = None;
        // RESET inside *our own* explicit transaction rolls it back, matching
        // the Neo4j driver contract: the transaction is gone when the session
        // returns to READY. Each session owns its own `NativeTx`, so this only
        // ever touches this connection's transaction - a pooled driver's RESET
        // on one connection never disturbs one in flight on another (issue
        // #236).
        self.roll_back_own_tx();
        self.timed_out = None;
        self.state = State::Ready;
        vec![ServerMessage::Success {
            metadata: BTreeMap::new(),
        }]
    }

    fn handle_begin(&mut self, extra: BTreeMap<String, Value>) -> Vec<ServerMessage> {
        if self.must_change_password() {
            return self.credentials_expired();
        }
        if self.state != State::Ready {
            self.state = State::Failed;
            return vec![ServerMessage::Failure {
                metadata: failure_metadata(
                    codes::REQUEST_INVALID,
                    "BEGIN outside READY state - explicit transactions cannot nest",
                ),
            }];
        }
        // An explicit transaction fixes its database at BEGIN (issue #523): the
        // `db` selector chooses the service the whole transaction runs on, and
        // that handle is carried in `ActiveTx` so COMMIT / ROLLBACK and every
        // in-transaction RUN target it rather than the session default.
        let service = match self.resolve_service(extract_db(&extra)) {
            Ok(service) => service,
            Err(msg) => {
                self.state = State::Failed;
                return vec![ServerMessage::Failure {
                    metadata: failure_metadata(codes::DATABASE_NOT_FOUND, &msg),
                }];
            }
        };
        let deadline = match extract_tx_timeout(&extra) {
            Ok(limit) => limit.map(|limit| Deadline::client(limit, service.statement_timeout())),
            Err(msg) => {
                self.state = State::Failed;
                return vec![ServerMessage::Failure {
                    metadata: failure_metadata(codes::REQUEST_INVALID, &msg),
                }];
            }
        };
        // Per-connection transactions (issue #298): `begin_tx` allocates a
        // fresh id and never collides with another connection's in-flight
        // transaction, so a pooled driver's concurrent `execute_write` calls
        // each open their own instead of one getting `transaction already
        // active`. Nesting on a *single* connection is still rejected above by
        // the `state != Ready` guard.
        let isolation = match extract_isolation(&extra) {
            Ok(isolation) => isolation,
            Err(msg) => {
                self.state = State::Failed;
                return vec![ServerMessage::Failure {
                    metadata: failure_metadata(codes::REQUEST_INVALID, &msg),
                }];
            }
        };
        let access = match extract_access(&extra) {
            Ok(access) => access,
            Err(msg) => {
                self.state = State::Failed;
                return vec![ServerMessage::Failure {
                    metadata: failure_metadata(codes::REQUEST_INVALID, &msg),
                }];
            }
        };
        let id = crate::transactions::scope(self.caller(), "", || service.begin_tx_with(isolation));
        let database = self.database_name(extract_db(&extra));
        self.native_tx = Some(ActiveTx {
            service,
            id,
            database,
            deadline,
            access,
        });
        self.timed_out = None;
        self.state = State::TxReady;
        vec![ServerMessage::Success {
            metadata: BTreeMap::new(),
        }]
    }

    fn handle_commit(&mut self) -> Vec<ServerMessage> {
        if self.state != State::TxReady {
            self.state = State::Failed;
            return vec![ServerMessage::Failure {
                metadata: failure_metadata(
                    codes::REQUEST_INVALID,
                    "COMMIT without an active transaction",
                ),
            }];
        }
        // A transaction already prepared for two-phase commit (#556) is no
        // longer ours to commit: acknowledge the driver's closing COMMIT.
        if self.prepared_gid.take().is_some() {
            self.state = State::Ready;
            return vec![ServerMessage::Success {
                metadata: BTreeMap::new(),
            }];
        }
        // Past its `tx_timeout`: rolled back instead.
        if let Some(failure) = self.check_tx_deadline() {
            return failure;
        }
        // The TxReady state guarantees an id is present; treat its absence
        // defensively rather than panicking. Commit the registered
        // transaction, mapping the conflict outcome to the transient class
        // official drivers retry.
        let Some(ActiveTx { service, id, .. }) = self.native_tx.take() else {
            self.state = State::Failed;
            return vec![ServerMessage::Failure {
                metadata: failure_metadata(codes::STORAGE, "COMMIT without an active transaction"),
            }];
        };
        // Terminated by `TERMINATE TRANSACTIONS` (#639): rolled back instead.
        if service.tx_terminated(id) {
            service.rollback_tx(id);
            self.state = State::Failed;
            return vec![ServerMessage::Failure {
                metadata: failure_metadata(
                    codes::TERMINATED,
                    "the transaction has been terminated",
                ),
            }];
        }
        match service.commit_tx(id) {
            Ok(()) => {
                self.state = State::Ready;
                vec![ServerMessage::Success {
                    metadata: BTreeMap::new(),
                }]
            }
            Err(e) => {
                let code = match &e {
                    crate::native::CommitError::Conflict => codes::TRANSIENT_OUTDATED,
                    crate::native::CommitError::Constraint(_) => codes::CONSTRAINT_FAILED,
                    crate::native::CommitError::Io(_) => codes::STORAGE,
                    crate::native::CommitError::ReadOnly => codes::FORBIDDEN_ON_READ_ONLY_DATABASE,
                    crate::native::CommitError::Rejected(_) => codes::TRANSACTION_HOOK_FAILED,
                    crate::native::CommitError::PreparedPending(_) => {
                        codes::TRANSIENT_PREPARED_PENDING
                    }
                };
                self.state = State::Failed;
                vec![ServerMessage::Failure {
                    metadata: failure_metadata(code, &format!("{e}")),
                }]
            }
        }
    }

    fn handle_rollback(&mut self) -> Vec<ServerMessage> {
        if self.state != State::TxReady {
            self.state = State::Failed;
            return vec![ServerMessage::Failure {
                metadata: failure_metadata(
                    codes::REQUEST_INVALID,
                    "ROLLBACK without an active transaction",
                ),
            }];
        }
        // A prepared transaction (#556) stays prepared: only
        // `drevo.tx.rollbackPrepared` may discard it, so the driver's closing
        // ROLLBACK is acknowledged without touching it.
        if self.prepared_gid.take().is_some() {
            self.state = State::Ready;
            return vec![ServerMessage::Success {
                metadata: BTreeMap::new(),
            }];
        }
        // Already rolled back when it ran past its `tx_timeout`.
        if self.timed_out.take().is_some() {
            self.state = State::Ready;
            return vec![ServerMessage::Success {
                metadata: BTreeMap::new(),
            }];
        }
        // Whatever the outcome, the slot is no longer ours to clean up.
        let Some(ActiveTx { service, id, .. }) = self.native_tx.take() else {
            self.state = State::Failed;
            return vec![ServerMessage::Failure {
                metadata: failure_metadata(
                    codes::STORAGE,
                    "ROLLBACK without an active transaction",
                ),
            }];
        };
        service.rollback_tx(id);
        self.state = State::Ready;
        vec![ServerMessage::Success {
            metadata: BTreeMap::new(),
        }]
    }

    /// Prepare this session's explicit transaction under the gid that
    /// `gid_expr` evaluates to (#556). Streams one row, `gid`, on success;
    /// the transaction is closed either way.
    fn handle_prepare(
        &mut self,
        gid_expr: &crate::cypher::ast::Expression,
        params: &HashMap<String, CypherValue>,
        in_tx: bool,
    ) -> Vec<ServerMessage> {
        use crate::cypher::ast::Expression;
        let gid = match gid_expr {
            Expression::String(s, _) => Some(s.clone()),
            Expression::Parameter(name, _) => match params.get(name) {
                Some(CypherValue::String(s)) => Some(s.clone()),
                _ => None,
            },
            _ => None,
        };
        let Some(gid) = gid else {
            self.state = State::Failed;
            return vec![ServerMessage::Failure {
                metadata: failure_metadata(
                    codes::SEMANTIC_ERROR,
                    "drevo.tx.prepare takes the global transaction id as a string literal or $parameter",
                ),
            }];
        };
        // A prepared transaction pauses every write on the database until it
        // is resolved: an administration procedure, like the resolvers (#636).
        if let Some(context) = self.security_context() {
            if !(context.can_execute_procedure("drevo.tx.prepare")
                && context.has_dbms(drevo_auth::privileges::Action::ExecuteAdminProcedures))
            {
                let reason = "`drevo.tx.prepare` is an administration procedure and needs EXECUTE ADMIN PROCEDURES";
                self.security.record_forbidden(
                    &self.origin(),
                    self.signed_in.as_ref().map(|u| u.name.as_str()),
                    reason,
                    None,
                );
                self.state = State::Failed;
                return vec![ServerMessage::Failure {
                    metadata: failure_metadata(codes::FORBIDDEN, reason),
                }];
            }
        }
        if let Some(failure) = self.check_tx_deadline() {
            return failure;
        }
        let Some(ActiveTx { service, id, .. }) = self.native_tx.take() else {
            self.state = State::Failed;
            return vec![ServerMessage::Failure {
                metadata: failure_metadata(codes::STORAGE, "no open transaction to prepare"),
            }];
        };
        // A terminated transaction (#639) is rolled back, never prepared.
        if service.tx_terminated(id) {
            service.rollback_tx(id);
            self.state = State::Failed;
            return vec![ServerMessage::Failure {
                metadata: failure_metadata(
                    codes::TERMINATED,
                    "the transaction has been terminated",
                ),
            }];
        }
        match service.prepare_tx(id, &gid) {
            Ok(()) => {
                self.prepared_gid = Some(gid.clone());
                self.pending = Some(PendingResult {
                    rows: vec![vec![CypherValue::String(gid)]].into_iter(),
                });
                self.state = if in_tx {
                    State::TxStreaming
                } else {
                    State::Streaming
                };
                let mut md: BTreeMap<String, Value> = BTreeMap::new();
                md.insert(
                    "fields".to_string(),
                    Value::List(vec![Value::String("gid".to_string())]),
                );
                vec![ServerMessage::Success { metadata: md }]
            }
            Err(e) => {
                use crate::native::PrepareError as P;
                let code = match &e {
                    P::Conflict => codes::TRANSIENT_OUTDATED,
                    P::PreparedPending(_) => codes::TRANSIENT_PREPARED_PENDING,
                    P::Constraint(_) => codes::CONSTRAINT_FAILED,
                    P::DuplicateGid(_) | P::UnknownTransaction => codes::SEMANTIC_ERROR,
                    P::Io(_) => codes::STORAGE,
                    P::ReadOnly => codes::FORBIDDEN_ON_READ_ONLY_DATABASE,
                    P::Rejected(_) => codes::TRANSACTION_HOOK_FAILED,
                };
                self.state = State::Failed;
                vec![ServerMessage::Failure {
                    metadata: failure_metadata(code, &format!("{e}")),
                }]
            }
        }
    }

    fn handle_run(
        &mut self,
        query: String,
        parameters: BTreeMap<String, Value>,
        extra: BTreeMap<String, Value>,
    ) -> Vec<ServerMessage> {
        // RUN is legal both in autocommit mode (`Ready`) and inside an
        // explicit transaction (`TxReady`); the resulting stream lands
        // in `Streaming` or `TxStreaming` respectively so PULL knows
        // which state to return to once the rows are drained.
        let in_tx = match self.state {
            State::Ready => false,
            State::TxReady => true,
            _ => {
                self.state = State::Failed;
                return vec![ServerMessage::Failure {
                    metadata: failure_metadata(
                        codes::REQUEST_INVALID,
                        "RUN outside READY / TX_READY state",
                    ),
                }];
            }
        };
        // A user who must change the password may run only that change.
        if self.must_change_password()
            && !matches!(
                crate::cypher::security_admin::parse(&query),
                Some(Ok(
                    crate::cypher::security_admin::SecurityCommand::AlterCurrentUserPassword { .. }
                ))
            )
        {
            return self.credentials_expired();
        }
        // An explicit transaction past its `tx_timeout` runs nothing more; an
        // autocommit RUN carries its own.
        let autocommit_deadline = if in_tx {
            if let Some(failure) = self.check_tx_deadline() {
                return failure;
            }
            None
        } else {
            match extract_tx_timeout(&extra) {
                Ok(limit) => limit,
                Err(msg) => {
                    self.state = State::Failed;
                    return vec![ServerMessage::Failure {
                        metadata: failure_metadata(codes::REQUEST_INVALID, &msg),
                    }];
                }
            }
        };
        // Convert PackStream parameters into Cypher executor values.
        let cypher_params = match params_to_cypher(parameters) {
            Ok(p) => p,
            Err(msg) => {
                self.state = State::Failed;
                return vec![ServerMessage::Failure {
                    metadata: failure_metadata(codes::PROTOCOL_VIOLATION, &msg),
                }];
            }
        };
        // READ access (#825): from the transaction's `BEGIN`, or this RUN's
        // own `mode` in auto-commit.
        let access = if in_tx {
            self.native_tx
                .as_ref()
                .map_or(crate::cypher::executor::Access::Write, |tx| tx.access)
        } else {
            match extract_access(&extra) {
                Ok(access) => access,
                Err(msg) => {
                    self.state = State::Failed;
                    return vec![ServerMessage::Failure {
                        metadata: failure_metadata(codes::REQUEST_INVALID, &msg),
                    }];
                }
            }
        };
        // User-management commands (`CREATE USER`, `SHOW USERS`, …) are not
        // graph queries: they change the server's users at once and cannot be
        // rolled back, so they run in auto-commit mode only.
        if let Some(parsed) = crate::cypher::security_admin::parse(&query) {
            if access == crate::cypher::executor::Access::Read
                && !parsed.as_ref().is_ok_and(|c| c.only_reads())
            {
                self.state = State::Failed;
                return vec![ServerMessage::Failure {
                    metadata: failure_metadata(
                        codes::ACCESS_MODE,
                        "a READ session or transaction may not change users, roles or \
                         privileges; open it for writing to do so",
                    ),
                }];
            }
            return self.handle_security_command(parsed, &cypher_params, in_tx);
        }
        // The database commands (`SHOW DATABASES`, `CREATE DATABASE`, `ALTER
        // DATABASE`, `USE`) are answered from the catalog, as over HTTP
        // (#897); `USE <name> <statement>` goes on as that statement on that
        // database.
        let mut query = query;
        let mut run_db = extract_db(&extra).map(str::to_string);
        if let Some(command) = crate::cypher::admin::parse(&query) {
            match self.catalog_command(command, in_tx, access, run_db.as_deref()) {
                CatalogStep::Reply(messages) => return messages,
                CatalogStep::Statement {
                    database,
                    statement,
                } => {
                    run_db = Some(database);
                    query = statement;
                }
            }
        }
        let run_db = run_db.as_deref();
        // Parse.
        let ast = match parser::parse(&query) {
            Ok(q) => q,
            Err(e) => {
                self.state = State::Failed;
                return vec![ServerMessage::Failure {
                    metadata: parse_error_metadata(&e),
                }];
            }
        };
        // Two-phase commit (#556): `CALL drevo.tx.prepare($gid)` inside an
        // explicit transaction prepares *this* transaction - the executor has
        // no handle on the session's transaction, so it is handled here.
        if in_tx {
            if let Some(gid_expr) = prepare_call(&ast) {
                return self.handle_prepare(gid_expr, &cypher_params, in_tx);
            }
        }
        // Execute (already returns a fully-materialised ExecResult). Inside an
        // explicit transaction the statement runs on this connection's
        // registered transaction working copy, on the service the transaction
        // was opened on (issues #298 / #523) - the transaction's database was
        // fixed at BEGIN, so a `db` on this RUN is ignored. An autocommit RUN
        // routes to the database named by its own `db` selector (issue #523),
        // falling back to the session default.
        let context = self.security_context();
        let caller = self.caller();
        let exec =
            if in_tx {
                match &self.native_tx {
                    Some(ActiveTx {
                        service,
                        id,
                        database,
                        deadline,
                        access,
                    }) => crate::transactions::scope(caller, &query, || {
                        with_deadline(*deadline, || {
                            service.execute_in_tx_with_access(
                                *id,
                                &ast,
                                cypher_params,
                                context.as_ref().map(|context| {
                                    crate::cypher::executor::Restriction { context, database }
                                }),
                                *access,
                            )
                        })
                    }),
                    None => {
                        self.state = State::Failed;
                        return vec![ServerMessage::Failure {
                            metadata: failure_metadata(
                                codes::STORAGE,
                                "RUN in transaction state without an open transaction",
                            ),
                        }];
                    }
                }
            } else {
                let service = match self.resolve_service(run_db) {
                    Ok(service) => service,
                    Err(msg) => {
                        self.state = State::Failed;
                        return vec![ServerMessage::Failure {
                            metadata: failure_metadata(codes::DATABASE_NOT_FOUND, &msg),
                        }];
                    }
                };
                let database = self.database_name(run_db);
                let deadline = autocommit_deadline
                    .map(|limit| Deadline::client(limit, service.statement_timeout()));
                crate::transactions::scope(caller, &query, || {
                    with_deadline(deadline, || {
                        service.execute_with_access(
                            &ast,
                            cypher_params,
                            context
                                .as_ref()
                                .map(|context| crate::cypher::executor::Restriction {
                                    context,
                                    database: &database,
                                }),
                            access,
                        )
                    })
                })
            };
        let result = match exec {
            Ok(r) => r,
            Err(e) => {
                // A timeout or storage failure is the server's problem: log it
                // for the Web UI's problem feed (#552).
                #[cfg(feature = "http")]
                crate::problems::note_exec_error("bolt", run_db.unwrap_or("default"), &query, &e);
                // A transaction stopped by its own `tx_timeout` is rolled back.
                if self
                    .native_tx
                    .as_ref()
                    .and_then(|tx| tx.deadline)
                    .is_some_and(|d| d.expired())
                {
                    self.roll_back_own_tx();
                }
                if let ExecError::Forbidden { message } = &e {
                    self.security.record_forbidden(
                        &self.origin(),
                        self.signed_in.as_ref().map(|u| u.name.as_str()),
                        message,
                        Some(&query),
                    );
                }
                self.state = State::Failed;
                return vec![ServerMessage::Failure {
                    metadata: exec_error_metadata(&e),
                }];
            }
        };
        // Build the SUCCESS{fields: [...]} reply and stash the rows.
        self.stream(result.columns, result.rows, in_tx)
    }

    /// The `SUCCESS {fields}` that opens a result of `columns` and `rows`;
    /// the rows wait for `PULL`.
    fn stream(
        &mut self,
        columns: Vec<String>,
        rows: Vec<Vec<CypherValue>>,
        in_tx: bool,
    ) -> Vec<ServerMessage> {
        self.pending = Some(PendingResult {
            rows: rows.into_iter(),
        });
        self.state = if in_tx {
            State::TxStreaming
        } else {
            State::Streaming
        };
        let mut md: BTreeMap<String, Value> = BTreeMap::new();
        md.insert(
            "fields".to_string(),
            Value::List(columns.into_iter().map(Value::String).collect()),
        );
        vec![ServerMessage::Success { metadata: md }]
    }

    /// A `FAILURE` with `code` and `message`; the session fails until `RESET`.
    fn fail(&mut self, code: &str, message: &str) -> Vec<ServerMessage> {
        self.state = State::Failed;
        vec![ServerMessage::Failure {
            metadata: failure_metadata(code, message),
        }]
    }

    /// What a database command comes to (#897): a reply, or - for `USE
    /// <name> <statement>` - the statement to run and its database.
    ///
    /// `run_db` is the database the `RUN` names in its `db`. A command that
    /// changes the catalog takes effect at once, so it runs in auto-commit
    /// mode only; `USE` has to agree with the database the transaction was
    /// opened on, or with `run_db`.
    fn catalog_command(
        &mut self,
        command: crate::cypher::admin::AdminCommand,
        in_tx: bool,
        access: crate::cypher::executor::Access,
        run_db: Option<&str>,
    ) -> CatalogStep {
        use crate::cypher::admin::AdminCommand;
        if in_tx
            && matches!(
                command,
                AdminCommand::CreateDatabase { .. } | AdminCommand::AlterDatabaseAccess { .. }
            )
        {
            return CatalogStep::Reply(self.fail(
                codes::FORBIDDEN_DUE_TO_TRANSACTION_TYPE,
                "CREATE DATABASE and ALTER DATABASE take effect at once and cannot run inside \
                 an explicit transaction; run them in auto-commit mode",
            ));
        }
        let (name, service, statement) = match self.answer_catalog(command, access) {
            Err((code, message)) => return CatalogStep::Reply(self.fail(code, &message)),
            Ok(CatalogAnswer::Databases(listed)) => {
                let rows = listed
                    .into_iter()
                    .map(|(name, access)| {
                        vec![
                            CypherValue::String(name),
                            CypherValue::String(access.to_string()),
                        ]
                    })
                    .collect();
                let columns = vec!["name".to_string(), "access".to_string()];
                return CatalogStep::Reply(self.stream(columns, rows, in_tx));
            }
            #[cfg(feature = "http")]
            Ok(CatalogAnswer::Done) => {
                return CatalogStep::Reply(self.stream(Vec::new(), Vec::new(), in_tx));
            }
            Ok(CatalogAnswer::Use {
                name,
                service,
                statement,
            }) => (name, service, statement),
        };
        // Where the statement runs is already settled by `BEGIN`, or by the
        // `db` of this `RUN`: `USE` may only say the same.
        let settled = if in_tx {
            self.native_tx.as_ref().map(|tx| {
                (
                    "transaction",
                    tx.database.clone(),
                    std::sync::Arc::clone(&tx.service),
                )
            })
        } else {
            match run_db {
                None => None,
                Some(db) => match self.resolve_service(Some(db)) {
                    Ok(service) => Some(("request", db.to_string(), service)),
                    Err(message) => {
                        return CatalogStep::Reply(self.fail(codes::DATABASE_NOT_FOUND, &message));
                    }
                },
            }
        };
        if let Some((what, settled_name, settled_service)) = settled {
            if !std::sync::Arc::ptr_eq(&settled_service, &service) {
                let message = format!(
                    "the {what} runs on database `{settled_name}` but its statement says USE {name}"
                );
                return CatalogStep::Reply(self.fail(codes::ARGUMENT_ERROR, &message));
            }
        }
        match statement {
            Some(statement) => CatalogStep::Statement {
                database: name,
                statement,
            },
            // A bare `USE` only checks that the database exists: each `RUN`
            // names its own.
            None => CatalogStep::Reply(self.stream(Vec::new(), Vec::new(), in_tx)),
        }
    }

    /// The catalog's answer to a database command, or the code and message
    /// it is refused with. A session over one database answers for that one.
    fn answer_catalog(
        &self,
        command: crate::cypher::admin::AdminCommand,
        access: crate::cypher::executor::Access,
    ) -> Result<CatalogAnswer, (&'static str, String)> {
        use crate::cypher::admin::AdminCommand;
        match &self.resolver {
            DbResolver::Single => {
                let _ = access;
                let home = self.home_database();
                match command {
                    AdminCommand::ShowDatabases => {
                        let access = if self.service.is_read_only() {
                            "read-only"
                        } else {
                            "read-write"
                        };
                        Ok(CatalogAnswer::Databases(vec![(home.to_string(), access)]))
                    }
                    AdminCommand::CreateDatabase { .. }
                    | AdminCommand::AlterDatabaseAccess { .. } => Err((
                        codes::UNSUPPORTED,
                        "this server serves one database: it cannot create or alter databases"
                            .to_string(),
                    )),
                    AdminCommand::Use { name, query } if name == home => Ok(CatalogAnswer::Use {
                        name,
                        service: std::sync::Arc::clone(&self.service),
                        statement: query,
                    }),
                    AdminCommand::Use { name, .. } => Err((
                        codes::DATABASE_NOT_FOUND,
                        format!("database `{name}` does not exist"),
                    )),
                }
            }
            #[cfg(feature = "http")]
            DbResolver::Registry(registry) => {
                use crate::database_registry::{
                    CatalogError, CatalogOutcome, RegistryError, READ_ACCESS_REFUSAL,
                };
                let context = self.security_context();
                let read_access = access == crate::cypher::executor::Access::Read;
                match registry.run_command(command, context.as_ref(), read_access) {
                    Ok(CatalogOutcome::Databases(listed)) => Ok(CatalogAnswer::Databases(listed)),
                    Ok(CatalogOutcome::Done) => Ok(CatalogAnswer::Done),
                    Ok(CatalogOutcome::Use {
                        name,
                        service,
                        query,
                    }) => Ok(CatalogAnswer::Use {
                        name,
                        service,
                        statement: query,
                    }),
                    Err(CatalogError::ReadAccess) => {
                        Err((codes::ACCESS_MODE, READ_ACCESS_REFUSAL.to_string()))
                    }
                    Err(CatalogError::Forbidden(reason)) => {
                        self.security.record_forbidden(
                            &self.origin(),
                            self.signed_in.as_ref().map(|u| u.name.as_str()),
                            reason,
                            None,
                        );
                        Err((codes::FORBIDDEN, reason.to_string()))
                    }
                    Err(CatalogError::Registry(e)) => {
                        let code = match &e {
                            RegistryError::InvalidName(_) | RegistryError::InvalidOption(_) => {
                                codes::ARGUMENT_ERROR
                            }
                            RegistryError::AlreadyExists(_) => codes::DATABASE_EXISTS,
                            RegistryError::NotFound(_) => codes::DATABASE_NOT_FOUND,
                            RegistryError::ReadOnly => codes::FORBIDDEN_ON_READ_ONLY_DATABASE,
                            RegistryError::ProtectedDefault(_) | RegistryError::Storage { .. } => {
                                codes::STORAGE
                            }
                        };
                        Err((code, e.to_string()))
                    }
                }
            }
        }
    }

    /// A `FAILURE` when this session's explicit transaction ran past its
    /// `tx_timeout`, now or while the client was silent; the transaction is
    /// rolled back and the session fails until `RESET`.
    fn check_tx_deadline(&mut self) -> Option<Vec<ServerMessage>> {
        let expired = self
            .native_tx
            .as_ref()
            .and_then(|tx| tx.deadline)
            .filter(Deadline::expired);
        if let Some(deadline) = expired {
            self.roll_back_own_tx();
            self.timed_out = Some(deadline);
        }
        let deadline = self.timed_out.take()?;
        self.state = State::Failed;
        Some(vec![ServerMessage::Failure {
            metadata: exec_error_metadata(&deadline.error()),
        }])
    }

    /// Whether the signed-in user must change the password before anything
    /// else.
    fn must_change_password(&self) -> bool {
        self.signed_in
            .as_ref()
            .is_some_and(|u| u.password_change_required)
    }

    fn credentials_expired(&mut self) -> Vec<ServerMessage> {
        self.state = State::Failed;
        vec![ServerMessage::Failure {
            metadata: failure_metadata(
                crate::security::SecurityErrorKind::CredentialsExpired.code(),
                crate::security::CHANGE_PASSWORD_FIRST,
            ),
        }]
    }

    /// Run a user-management command and stream its rows like a query result.
    fn handle_security_command(
        &mut self,
        parsed: Result<crate::cypher::security_admin::SecurityCommand, String>,
        params: &HashMap<String, CypherValue>,
        in_tx: bool,
    ) -> Vec<ServerMessage> {
        use crate::security::{ParamValue, SecurityError};
        if in_tx {
            self.state = State::Failed;
            return vec![ServerMessage::Failure {
                metadata: failure_metadata(
                    codes::FORBIDDEN_DUE_TO_TRANSACTION_TYPE,
                    "user management commands change the server's users at once and cannot run \
                     inside an explicit transaction; run them in auto-commit mode",
                ),
            }];
        }
        let lookup = |name: &str| {
            params.get(name).map(|v| match v {
                CypherValue::String(s) => ParamValue::String(s.clone()),
                _ => ParamValue::Other,
            })
        };
        let current = self.signed_in.clone();
        let parsed = parsed.map_err(SecurityError::syntax);
        let changes_own_password = matches!(
            parsed,
            Ok(crate::cypher::security_admin::SecurityCommand::AlterCurrentUserPassword { .. })
        );
        let origin = self.origin();
        let outcome = parsed.and_then(|command| {
            self.security
                .execute_from(&origin, &command, current.as_ref(), &lookup)
        });
        let result = match outcome {
            Ok(result) => {
                if changes_own_password {
                    if let Some(user) = self.signed_in.as_mut() {
                        user.password_change_required = false;
                    }
                }
                result
            }
            Err(e) => {
                self.state = State::Failed;
                return vec![ServerMessage::Failure {
                    metadata: failure_metadata(e.kind.code(), &e.message),
                }];
            }
        };
        let cols = result.columns.clone();
        self.pending = Some(PendingResult {
            rows: result.rows.into_iter(),
        });
        self.state = State::Streaming;
        let mut md: BTreeMap<String, Value> = BTreeMap::new();
        md.insert(
            "fields".to_string(),
            Value::List(cols.into_iter().map(Value::String).collect()),
        );
        vec![ServerMessage::Success { metadata: md }]
    }

    fn handle_pull(&mut self, extra: BTreeMap<String, Value>) -> Vec<ServerMessage> {
        // Take ownership of the pending stream up front; if either
        // precondition fails, restore nothing and transition to Failed.
        let (mut pending, in_tx) = match (self.state, self.pending.take()) {
            (State::Streaming, Some(p)) => (p, false),
            (State::TxStreaming, Some(p)) => (p, true),
            _ => {
                self.state = State::Failed;
                return vec![ServerMessage::Failure {
                    metadata: failure_metadata(
                        codes::REQUEST_INVALID,
                        "PULL without an active result stream",
                    ),
                }];
            }
        };
        let n = extract_n(&extra);
        let mut out = Vec::new();
        let mut emitted: i64 = 0;
        let exhausted;
        loop {
            if n >= 0 && emitted >= n {
                // Pulled the requested batch - check whether more rows are
                // still queued WITHOUT consuming one. `pending.rows` is a
                // `std::vec::IntoIter`, so `as_slice()` exposes the remaining
                // items non-destructively. (The old
                // `.by_ref().peekable().peek()` built a throwaway `Peekable`
                // that pulled the next row into its buffer and then dropped
                // it - silently losing one row at every PULL batch boundary.)
                exhausted = pending.rows.as_slice().is_empty();
                break;
            }
            match pending.rows.next() {
                Some(row) => {
                    let element_ids = self.version.major >= 5;
                    let pack_row: Vec<Value> = row
                        .into_iter()
                        .map(cypher_to_pack)
                        .map(|v| if element_ids { with_element_ids(v) } else { v })
                        .collect();
                    out.push(ServerMessage::Record { fields: pack_row });
                    emitted += 1;
                }
                None => {
                    exhausted = true;
                    break;
                }
            }
        }
        let mut md: BTreeMap<String, Value> = BTreeMap::new();
        if exhausted {
            // A drained stream returns to TX_READY when we're inside an
            // explicit transaction, otherwise to READY. The explicit-tx
            // remains in flight until COMMIT / ROLLBACK.
            self.state = if in_tx { State::TxReady } else { State::Ready };
            md.insert("has_more".to_string(), Value::Boolean(false));
            // `type` per Bolt 4.4 spec: r / w / rw / s. We do not yet
            // distinguish - a query that mutated rows is captured by
            // ExecStats; we report `rw` so drivers don't assume
            // read-only and accidentally retry.
            md.insert("type".to_string(), Value::String("rw".to_string()));
        } else {
            // Restore the partially-drained stream so the next PULL /
            // DISCARD can continue from where we stopped.
            self.pending = Some(pending);
            md.insert("has_more".to_string(), Value::Boolean(true));
        }
        out.push(ServerMessage::Success { metadata: md });
        out
    }

    fn handle_discard(&mut self, extra: BTreeMap<String, Value>) -> Vec<ServerMessage> {
        let (mut pending, in_tx) = match (self.state, self.pending.take()) {
            (State::Streaming, Some(p)) => (p, false),
            (State::TxStreaming, Some(p)) => (p, true),
            _ => {
                self.state = State::Failed;
                return vec![ServerMessage::Failure {
                    metadata: failure_metadata(
                        codes::REQUEST_INVALID,
                        "DISCARD without an active result stream",
                    ),
                }];
            }
        };
        let n = extract_n(&extra);
        let mut dropped: i64 = 0;
        let exhausted;
        loop {
            if n >= 0 && dropped >= n {
                // Non-consuming remaining-rows check - see `handle_pull`; the
                // old `.by_ref().peekable().peek()` dropped one row per batch.
                exhausted = pending.rows.as_slice().is_empty();
                break;
            }
            if pending.rows.next().is_none() {
                exhausted = true;
                break;
            }
            dropped += 1;
        }
        let mut md: BTreeMap<String, Value> = BTreeMap::new();
        if exhausted {
            self.state = if in_tx { State::TxReady } else { State::Ready };
            md.insert("has_more".to_string(), Value::Boolean(false));
            md.insert("type".to_string(), Value::String("rw".to_string()));
        } else {
            self.pending = Some(pending);
            md.insert("has_more".to_string(), Value::Boolean(true));
        }
        vec![ServerMessage::Success { metadata: md }]
    }
}

impl Drop for Session<'_> {
    /// A connection that drops without `COMMIT` / `ROLLBACK` / `GOODBYE`
    /// (a hard disconnect, a cancelled task, a panicked handler) must not
    /// leak its open transaction. Rolling back our own transaction here
    /// closes that gap on every exit path. A no-op unless we still hold an
    /// open transaction (`COMMIT` / `ROLLBACK` / `RESET` / `GOODBYE` already
    /// cleared it).
    fn drop(&mut self) {
        self.roll_back_own_tx();
    }
}

// -------------------------------------------------------------------------
// run_session_sync_durable - drives the loop over a sync Read/Write pair.
// -------------------------------------------------------------------------

/// Read framed Bolt messages from `reader`, dispatch them through a
/// [`Session`] over the durable native store of record, and write framed
/// responses back to `writer`. Terminates when the reader hits clean EOF or the
/// session enters [`State::Defunct`].
///
/// # Errors
///
/// * [`BoltError::Eof`] - partial message at the end of the input.
/// * Any other [`BoltError`] surfaced by the codec / framing layers.
///
/// Errors raised *by the Cypher engine* are converted to `FAILURE`
/// responses on the wire and do not abort the loop; the function only
/// returns `Err` for codec-level failures that make further dispatch
/// impossible.
pub fn run_session_sync_durable<R: Read, W: Write>(
    reader: &mut R,
    writer: &mut W,
    service: std::sync::Arc<crate::native_service::NativeService>,
) -> BoltResult<()> {
    run_session_sync_inner(reader, writer, Session::new_durable(service))
}

/// Authenticating counterpart of [`run_session_sync_durable`]. Every `HELLO` is
/// checked against `authenticator`; a denial is reported as a
/// `Neo.ClientError.Security.Unauthorized` `FAILURE` and the loop returns (the
/// connection is closed). Phase 11 task `00074`.
///
/// # Errors
///
/// Same as [`run_session_sync_durable`].
pub fn run_session_sync_with_auth_durable<R: Read, W: Write>(
    reader: &mut R,
    writer: &mut W,
    service: std::sync::Arc<crate::native_service::NativeService>,
    authenticator: &dyn Authenticator,
) -> BoltResult<()> {
    run_session_sync_inner(
        reader,
        writer,
        Session::with_auth_durable(service, authenticator),
    )
}

fn run_session_sync_inner<R: Read, W: Write>(
    reader: &mut R,
    writer: &mut W,
    mut session: Session<'_>,
) -> BoltResult<()> {
    loop {
        let payload = match read_message(reader) {
            Ok(p) => p,
            Err(BoltError::Eof) => return Ok(()),
            Err(e) => return Err(e),
        };
        let (value, rest) = decode(&payload)?;
        if !rest.is_empty() {
            return Err(BoltError::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "trailing bytes after Bolt message",
            )));
        }
        let msg = match decode_client(&value) {
            Ok(m) => m,
            Err(e) => {
                // A bad-tag / bad-shape message ends up as FAILURE on
                // the wire so the driver gets a deterministic answer
                // instead of a torn TCP connection.
                let reply = ServerMessage::Failure {
                    metadata: failure_metadata(codes::PROTOCOL_VIOLATION, &format!("{e}")),
                };
                write_server(&reply, writer)?;
                continue;
            }
        };
        let replies = session.handle(msg);
        for reply in &replies {
            write_server(reply, writer)?;
        }
        if session.state() == State::Defunct {
            return Ok(());
        }
    }
}

fn write_server<W: Write>(msg: &ServerMessage, writer: &mut W) -> BoltResult<()> {
    let mut payload = Vec::new();
    encode(&encode_server(msg), &mut payload)?;
    write_message(&payload, writer)
}

// -------------------------------------------------------------------------
// PackStream ↔ Cypher value conversions.
// -------------------------------------------------------------------------

fn params_to_cypher(
    params: BTreeMap<String, Value>,
) -> Result<HashMap<String, CypherValue>, String> {
    let mut out = HashMap::with_capacity(params.len());
    for (k, v) in params {
        out.insert(k, pack_to_cypher(v)?);
    }
    Ok(out)
}

fn pack_to_cypher(v: Value) -> Result<CypherValue, String> {
    match v {
        Value::Null => Ok(CypherValue::Null),
        Value::Boolean(b) => Ok(CypherValue::Bool(b)),
        Value::Integer(i) => Ok(CypherValue::Integer(i)),
        Value::Float(f) => Ok(CypherValue::Float(f)),
        Value::String(s) => Ok(CypherValue::String(s)),
        Value::Bytes(_) => {
            Err("Bytes parameters are not yet supported by the Cypher engine".into())
        }
        Value::List(items) => {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                out.push(pack_to_cypher(item)?);
            }
            Ok(CypherValue::List(out))
        }
        Value::Dictionary(map) => {
            let mut out = BTreeMap::new();
            for (k, v) in map {
                out.insert(k, pack_to_cypher(v)?);
            }
            Ok(CypherValue::Map(out))
        }
        Value::Structure { tag, fields } => structure_param_to_cypher(tag, fields),
    }
}

// Bolt PackStream temporal structure tags (Neo4j Bolt spec).
const TAG_DATE: u8 = 0x44; // 'D' - days since epoch
const TAG_DATETIME_LEGACY: u8 = 0x46; // 'F' - local seconds + nanos + tz offset
const TAG_DATETIME_UTC: u8 = 0x49; // 'I' - UTC seconds + nanos + tz offset (Bolt 5.0)
const TAG_LOCAL_DATETIME: u8 = 0x64; // 'd' - seconds + nanos, no zone

/// Decode a PackStream **temporal** parameter structure into an ISO-8601 string.
///
/// graphiti (and any neo4j-driver client) serialises `datetime` parameters as
/// PackStream temporal structures. drevo's Cypher engine has no native temporal
/// type, so we render them as ISO-8601 text - which round-trips cleanly on the
/// client via Python's `datetime.fromisoformat` (graphiti `helpers.parse_db_date`).
/// Non-temporal structures (Node, Relationship, Path, …) remain invalid params.
fn structure_param_to_cypher(tag: u8, fields: Vec<Value>) -> Result<CypherValue, String> {
    match tag {
        TAG_DATETIME_LEGACY | TAG_DATETIME_UTC => {
            let secs = struct_int(&fields, 0, tag)?;
            let nanos = struct_int(&fields, 1, tag)?;
            let offset = struct_int(&fields, 2, tag)?;
            // Legacy 0x46 stores local wall-clock seconds (UTC = secs - offset);
            // 0x49 stores the UTC instant directly (offset is display-only).
            let utc = if tag == TAG_DATETIME_LEGACY {
                secs.checked_sub(offset).ok_or_else(|| out_of_range(tag))?
            } else {
                secs
            };
            in_date_range(utc.div_euclid(86_400), tag)?;
            Ok(CypherValue::String(format_iso_datetime(utc, nanos, true)))
        }
        TAG_LOCAL_DATETIME => {
            let secs = struct_int(&fields, 0, tag)?;
            let nanos = struct_int(&fields, 1, tag)?;
            in_date_range(secs.div_euclid(86_400), tag)?;
            Ok(CypherValue::String(format_iso_datetime(secs, nanos, false)))
        }
        TAG_DATE => {
            let days = struct_int(&fields, 0, tag)?;
            in_date_range(days, tag)?;
            let (y, m, d) = civil_from_days(days);
            Ok(CypherValue::String(format!("{y:04}-{m:02}-{d:02}")))
        }
        _ => Err(format!(
            "PackStream Structure(0x{tag:02X}) is not a valid Cypher parameter"
        )),
    }
}

/// Days either side of 1970-01-01 a temporal parameter may name: about a
/// billion years, Neo4j's range. Within it the calendar arithmetic of
/// [`civil_from_days`] cannot overflow.
const MAX_EPOCH_DAYS: i64 = 365_242_500_000;

fn in_date_range(days: i64, tag: u8) -> Result<(), String> {
    if days.unsigned_abs() > MAX_EPOCH_DAYS.unsigned_abs() {
        return Err(out_of_range(tag));
    }
    Ok(())
}

fn out_of_range(tag: u8) -> String {
    format!("PackStream Structure(0x{tag:02X}) is outside the supported date range")
}

fn struct_int(fields: &[Value], idx: usize, tag: u8) -> Result<i64, String> {
    match fields.get(idx) {
        Some(Value::Integer(i)) => Ok(*i),
        _ => Err(format!(
            "PackStream Structure(0x{tag:02X}) has a missing or non-integer field at index {idx}"
        )),
    }
}

/// Format an instant (epoch seconds + nanoseconds) as ISO-8601. When `utc` is
/// set the `+00:00` zone suffix is appended (drevo normalises zoned DateTimes to
/// UTC); otherwise the value is a zone-less LocalDateTime and no suffix is added.
/// Rendered at microsecond precision - the neo4j driver sends nanos as
/// `micros * 1000`, so 6 fractional digits is exact and `fromisoformat`-safe.
fn format_iso_datetime(epoch_seconds: i64, nanos: i64, utc: bool) -> String {
    let days = epoch_seconds.div_euclid(86_400);
    let sod = epoch_seconds.rem_euclid(86_400);
    let (y, m, d) = civil_from_days(days);
    let (hh, mm, ss) = (sod / 3600, (sod % 3600) / 60, sod % 60);
    let suffix = if utc { "+00:00" } else { "" };
    let micros = nanos.rem_euclid(1_000_000_000) / 1000;
    if micros > 0 {
        format!("{y:04}-{m:02}-{d:02}T{hh:02}:{mm:02}:{ss:02}.{micros:06}{suffix}")
    } else {
        format!("{y:04}-{m:02}-{d:02}T{hh:02}:{mm:02}:{ss:02}{suffix}")
    }
}

/// Civil `(year, month, day)` from days since 1970-01-01, via Howard Hinnant's
/// `civil_from_days` (valid across the full range, no external date library).
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097; // [0, 146096]
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365; // [0, 399]
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100); // [0, 365]
    let mp = (5 * doy + 2) / 153; // [0, 11]
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32; // [1, 31]
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32; // [1, 12]
    (if m <= 2 { y + 1 } else { y }, m, d)
}

fn cypher_to_pack(v: CypherValue) -> Value {
    match v {
        CypherValue::Null => Value::Null,
        CypherValue::Bool(b) => Value::Boolean(b),
        CypherValue::Integer(i) => Value::Integer(i),
        CypherValue::Float(f) => Value::Float(f),
        CypherValue::String(s) => Value::String(s),
        // A date, datetime or duration goes out as its ISO 8601 text.
        CypherValue::Temporal(t) => Value::String(t.to_string()),
        CypherValue::List(items) => Value::List(items.into_iter().map(cypher_to_pack).collect()),
        CypherValue::Map(m) => {
            let mut out = BTreeMap::new();
            for (k, val) in m {
                out.insert(k, cypher_to_pack(val));
            }
            Value::Dictionary(out)
        }
        CypherValue::Node(node) => {
            let labels = Value::List(
                node.labels
                    .iter()
                    .cloned()
                    .map(Value::String)
                    .collect::<Vec<_>>(),
            );
            let props = Value::Dictionary(
                node.properties
                    .iter()
                    .map(|(k, v)| (k.clone(), cypher_to_pack(v.clone())))
                    .collect(),
            );
            Value::Structure {
                tag: NODE_TAG,
                fields: vec![Value::Integer(node.id as i64), labels, props],
            }
        }
        CypherValue::Relationship(rel) => {
            let props = Value::Dictionary(
                rel.properties
                    .iter()
                    .map(|(k, v)| (k.clone(), cypher_to_pack(v.clone())))
                    .collect(),
            );
            Value::Structure {
                tag: RELATIONSHIP_TAG,
                fields: vec![
                    Value::Integer(rel.id as i64),
                    Value::Integer(rel.from_id as i64),
                    Value::Integer(rel.to_id as i64),
                    Value::String(rel.kind.clone()),
                    props,
                ],
            }
        }
        CypherValue::Path(path) => cypher_path_to_pack(&path),
    }
}

/// Add the Bolt 5 `element_id` fields to the nodes and relationships in
/// `v`: a node's id, and a relationship's id and its endpoints' ids, as
/// strings.
fn with_element_ids(v: Value) -> Value {
    let id = |field: &Value| match field {
        Value::Integer(i) => Value::String(i.to_string()),
        other => other.clone(),
    };
    match v {
        Value::Structure { tag, mut fields } => {
            match (tag, fields.len()) {
                (NODE_TAG, 3) | (UNBOUND_RELATIONSHIP_TAG, 3) => {
                    let element_id = id(&fields[0]);
                    fields.push(element_id);
                }
                (RELATIONSHIP_TAG, 5) => {
                    let ids = [id(&fields[0]), id(&fields[1]), id(&fields[2])];
                    fields.extend(ids);
                }
                (PATH_TAG, _) => {
                    fields = fields.into_iter().map(with_element_ids).collect();
                }
                _ => {}
            }
            Value::Structure { tag, fields }
        }
        Value::List(items) => Value::List(items.into_iter().map(with_element_ids).collect()),
        Value::Dictionary(map) => Value::Dictionary(
            map.into_iter()
                .map(|(k, v)| (k, with_element_ids(v)))
                .collect(),
        ),
        other => other,
    }
}

/// Encode a Cypher [`PathValue`](crate::cypher::executor::PathValue) as a Bolt
/// `Path` structure (tag `0x50`).
///
/// The Bolt wire form is three fields: a list of the **distinct** nodes, a list
/// of the **distinct** unbound relationships (tag `0x72` - id, type,
/// properties; endpoints are implied by the index sequence), and a flat list of
/// integer indices. The index list alternates `rel_index, node_index`: the
/// relationship index is 1-based into the unbound-relationship list and
/// **signed** (negative when the hop traverses the relationship against its
/// stored direction), and the node index is 0-based into the node list.
fn cypher_path_to_pack(path: &crate::cypher::executor::PathValue) -> Value {
    // Distinct nodes / relationships, preserving first-seen order.
    let mut uniq_nodes: Vec<u64> = Vec::new();
    let node_index = |id: u64, uniq: &mut Vec<u64>| -> i64 {
        match uniq.iter().position(|&n| n == id) {
            Some(i) => i as i64,
            None => {
                uniq.push(id);
                (uniq.len() - 1) as i64
            }
        }
    };

    let mut node_structs: Vec<Value> = Vec::new();
    let mut seen_nodes: Vec<u64> = Vec::new();
    for nv in &path.nodes {
        if !seen_nodes.contains(&nv.id) {
            seen_nodes.push(nv.id);
            node_structs.push(cypher_to_pack(CypherValue::Node(nv.clone())));
        }
    }

    let mut rel_structs: Vec<Value> = Vec::new();
    let mut rel_ids: Vec<u64> = Vec::new();
    for rv in &path.relationships {
        if !rel_ids.contains(&rv.id) {
            rel_ids.push(rv.id);
            let props = Value::Dictionary(
                rv.properties
                    .iter()
                    .map(|(k, v)| (k.clone(), cypher_to_pack(v.clone())))
                    .collect(),
            );
            rel_structs.push(Value::Structure {
                tag: UNBOUND_RELATIONSHIP_TAG,
                fields: vec![
                    Value::Integer(rv.id as i64),
                    Value::String(rv.kind.clone()),
                    props,
                ],
            });
        }
    }

    // Build the alternating index sequence by walking the path hop by hop.
    let mut indices: Vec<Value> = Vec::new();
    // Seed `uniq_nodes` with the head so node index 0 is the path start.
    if let Some(head) = path.nodes.first() {
        node_index(head.id, &mut uniq_nodes);
    }
    for (hop, rv) in path.relationships.iter().enumerate() {
        let from = &path.nodes[hop];
        let to = &path.nodes[hop + 1];
        let rel_pos = rel_ids.iter().position(|&id| id == rv.id).unwrap_or(0) as i64 + 1;
        // Positive when this hop goes with the stored direction.
        let signed = if rv.from_id == from.id {
            rel_pos
        } else {
            -rel_pos
        };
        indices.push(Value::Integer(signed));
        indices.push(Value::Integer(node_index(to.id, &mut uniq_nodes)));
    }

    Value::Structure {
        tag: PATH_TAG,
        fields: vec![
            Value::List(node_structs),
            Value::List(rel_structs),
            Value::List(indices),
        ],
    }
}

// -------------------------------------------------------------------------
// Failure metadata builders.
// -------------------------------------------------------------------------

fn failure_metadata(code: &str, message: &str) -> BTreeMap<String, Value> {
    let mut md = BTreeMap::new();
    md.insert("code".to_string(), Value::String(code.to_string()));
    md.insert("message".to_string(), Value::String(message.to_string()));
    md
}

/// Build a `FAILURE` metadata dictionary for protocol-level decode
/// errors (bad tag, mis-shaped fields). Exposed for callers that hand-
/// roll a Bolt loop on top of an async transport - see
/// [`crate::bolt::listener::accept_and_run_session_durable`].
pub fn protocol_failure_metadata(message: &str) -> BTreeMap<String, Value> {
    failure_metadata(codes::PROTOCOL_VIOLATION, message)
}

fn parse_error_metadata(e: &ParseError) -> BTreeMap<String, Value> {
    failure_metadata(codes::SYNTAX_ERROR, &format!("{e}"))
}

/// The gid argument of a statement that is exactly
/// `CALL drevo.tx.prepare(<gid>)` (#556), if that is what `query` is.
fn prepare_call(query: &crate::cypher::ast::Query) -> Option<&crate::cypher::ast::Expression> {
    use crate::cypher::ast::Clause;
    let [part] = query.parts.as_slice() else {
        return None;
    };
    let [Clause::Call(call)] = part.query.clauses.as_slice() else {
        return None;
    };
    let is_prepare = call.name.len() == 3
        && call.name[0] == "drevo"
        && call.name[1] == "tx"
        && call.name[2] == "prepare";
    match call.args.as_slice() {
        [gid] if is_prepare => Some(gid),
        _ => None,
    }
}

fn exec_error_metadata(e: &ExecError) -> BTreeMap<String, Value> {
    let code = match e {
        ExecError::Unsupported { .. } | ExecError::EngineCapability { .. } => codes::UNSUPPORTED,
        ExecError::UnboundVariable { .. }
        | ExecError::InvalidCreate(_)
        | ExecError::InvalidMutation(_)
        | ExecError::TypeMismatch { .. }
        | ExecError::InvalidFunctionCall { .. }
        | ExecError::InvalidProcedureCall { .. }
        | ExecError::UnionMismatch { .. }
        | ExecError::InvalidRegex { .. } => codes::SEMANTIC_ERROR,
        ExecError::MissingParameter(_) => codes::PARAMETER_MISSING,
        // An unknown / heuristically rolled-back gid in `drevo.tx.*` (#590):
        // a dedicated code so a coordinator classifies it without parsing text.
        ExecError::PreparedTransactionUnresolved { reason, .. } => reason.code(),
        // A schema command or prepared-transaction resolve inside an explicit
        // transaction (#608, #610), or a full-text search after a write with
        // no transaction to read it from: the statement does not fit the
        // transaction's state.
        ExecError::ForbiddenInTransaction { .. } | ExecError::IndexBehindWrites { .. } => {
            codes::FORBIDDEN_DUE_TO_TRANSACTION_TYPE
        }
        // Writes paused by a prepared two-phase-commit transaction (#556):
        // transient, so drivers back off and retry.
        ExecError::Storage(crate::error::DrevoError::PreparedTransactionPending(_)) => {
            codes::TRANSIENT_PREPARED_PENDING
        }
        // A declared constraint refused the write (#604).
        ExecError::Storage(crate::error::DrevoError::ConstraintViolation { .. }) => {
            codes::CONSTRAINT_FAILED
        }
        // A write to a read-only database (#642).
        ExecError::Storage(crate::error::DrevoError::ReadOnly) => {
            codes::FORBIDDEN_ON_READ_ONLY_DATABASE
        }
        // The explicit transaction reached its write limit (#751).
        ExecError::Storage(crate::error::DrevoError::TransactionTooLarge { .. }) => {
            codes::TRANSACTION_OUT_OF_MEMORY
        }
        ExecError::Storage(_) => codes::STORAGE,
        ExecError::Timeout { .. } => codes::TIMED_OUT,
        ExecError::ClientTimeout { .. } => codes::TIMED_OUT_CLIENT,
        ExecError::Terminated => codes::TERMINATED,
        // A trigger that runs before the commit failed (#643).
        ExecError::TriggerFailed { .. } => codes::TRANSACTION_HOOK_FAILED,
        // A missing privilege (#636).
        ExecError::Forbidden { .. } => codes::FORBIDDEN,
        // A write in a READ session or transaction (#825).
        ExecError::AccessMode { .. } => codes::ACCESS_MODE,
    };
    failure_metadata(code, &format!("{e}"))
}

fn extract_n(extra: &BTreeMap<String, Value>) -> i64 {
    match extra.get("n") {
        Some(Value::Integer(i)) => *i,
        _ => -1,
    }
}

/// Read the `tx_timeout` (milliseconds) from a `RUN` / `BEGIN` extra map.
/// Absent, null or `0` means no client timeout, as for Neo4j.
fn extract_tx_timeout(
    extra: &BTreeMap<String, Value>,
) -> Result<Option<std::time::Duration>, String> {
    match extra.get("tx_timeout") {
        None | Some(Value::Null) | Some(Value::Integer(0)) => Ok(None),
        Some(Value::Integer(ms)) if *ms > 0 => {
            Ok(Some(std::time::Duration::from_millis(ms.unsigned_abs())))
        }
        Some(other) => Err(format!(
            "tx_timeout must be a non-negative number of milliseconds, got {other:?}"
        )),
    }
}

/// Read the isolation a `BEGIN` asks for: `tx_metadata["drevo.isolation"]`,
/// `"snapshot"` or `"serializable"` (any case). Absent means the database's
/// default.
fn extract_isolation(
    extra: &BTreeMap<String, Value>,
) -> Result<Option<crate::native::Isolation>, String> {
    let Some(Value::Dictionary(meta)) = extra.get("tx_metadata") else {
        return Ok(None);
    };
    match meta.get("drevo.isolation") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(level)) => match level.to_ascii_lowercase().as_str() {
            "snapshot" => Ok(Some(crate::native::Isolation::Snapshot)),
            "serializable" => Ok(Some(crate::native::Isolation::Serializable)),
            _ => Err(format!(
                "drevo.isolation must be `snapshot` or `serializable`, got `{level}`"
            )),
        },
        Some(other) => Err(format!(
            "drevo.isolation must be a string (`snapshot` or `serializable`), got {other:?}"
        )),
    }
}

/// Read the `db` database selector from a `RUN` / `BEGIN` extra map.
///
/// Official Neo4j drivers put the target database in `extra["db"]` (a string)
/// when the caller passes `session(database="…")`. An absent, empty, or
/// non-string value means "the session default database" - returned as `None`
/// so the resolver falls back to the default.
/// The access a `BEGIN` or `RUN` asks for (#825): drivers send `mode: "r"`
/// for a READ session or transaction and omit it, or send `"w"`, for writing.
fn extract_access(
    extra: &BTreeMap<String, Value>,
) -> Result<crate::cypher::executor::Access, String> {
    use crate::cypher::executor::Access;
    match extra.get("mode") {
        None | Some(Value::Null) => Ok(Access::Write),
        Some(Value::String(m)) if m == "r" => Ok(Access::Read),
        Some(Value::String(m)) if m == "w" => Ok(Access::Write),
        Some(other) => Err(format!(
            "mode must be \"r\" (read) or \"w\" (write), got {other:?}"
        )),
    }
}

fn extract_db(extra: &BTreeMap<String, Value>) -> Option<&str> {
    match extra.get("db") {
        Some(Value::String(s)) if !s.is_empty() => Some(s.as_str()),
        _ => None,
    }
}

// -------------------------------------------------------------------------
// Inline tests.
// -------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cypher::executor;

    #[test]
    fn extract_n_defaults_to_all_when_missing() {
        let empty = BTreeMap::new();
        assert_eq!(extract_n(&empty), -1);
    }

    #[test]
    fn extract_n_reads_positive_value() {
        let mut m = BTreeMap::new();
        m.insert("n".to_string(), Value::Integer(5));
        assert_eq!(extract_n(&m), 5);
    }

    #[test]
    fn server_agent_is_neo4j_compatible() {
        // The official Neo4j drivers reject any server whose `server` agent
        // does not start with `Neo4j/` (UnsupportedServerProduct). drevo's
        // Bolt surface is a Neo4j-compatible drop-in, so the agent must carry
        // that prefix while still identifying drevo.
        let session = Session::new_durable(std::sync::Arc::new(
            crate::native_service::NativeService::in_memory(),
        ));
        let agent = session.server_agent();
        assert!(
            agent.starts_with("Neo4j/"),
            "bolt agent must start with `Neo4j/` for driver compatibility, got {agent:?}"
        );
        assert!(
            agent.contains("drevo"),
            "bolt agent should still identify drevo, got {agent:?}"
        );
    }

    #[test]
    fn batched_pull_does_not_drop_rows_across_batches() {
        // Regression: `handle_pull` checked for remaining rows with
        // `.by_ref().peekable().peek()`, which pulled the next row into a
        // throwaway `Peekable` and then dropped it - silently losing one row
        // at every PULL batch boundary. Pull three rows one at a time and
        // assert none go missing.
        let mut session = Session::new_durable(std::sync::Arc::new(
            crate::native_service::NativeService::in_memory(),
        ));
        session.state = State::Ready; // skip the HELLO handshake for the unit
        let run = session.handle_run(
            "UNWIND [1, 2, 3] AS x RETURN x".to_string(),
            BTreeMap::new(),
            BTreeMap::new(),
        );
        assert!(
            matches!(run.last(), Some(ServerMessage::Success { .. })),
            "RUN should succeed, got {run:?}"
        );

        let mut n1 = BTreeMap::new();
        n1.insert("n".to_string(), Value::Integer(1));
        let mut records: Vec<i64> = Vec::new();
        for _ in 0..3 {
            for msg in session.handle_pull(n1.clone()) {
                if let ServerMessage::Record { fields } = msg {
                    if let Some(Value::Integer(i)) = fields.first() {
                        records.push(*i);
                    }
                }
            }
        }
        assert_eq!(
            records,
            vec![1, 2, 3],
            "every row must survive batched PULL - none dropped by the exhaustion check"
        );
    }

    #[test]
    fn cypher_path_packs_as_bolt_path_structure() {
        use std::collections::BTreeMap;
        use std::sync::Arc;
        let node = |id: u64| {
            Arc::new(executor::NodeValue {
                id,
                uuid: [0; 16],
                labels: vec!["N".into()],
                properties: BTreeMap::new(),
            })
        };
        let path = executor::PathValue {
            nodes: vec![node(1), node(2)],
            relationships: vec![Arc::new(executor::RelationshipValue {
                id: 7,
                uuid: [0; 16],
                from_id: 1,
                to_id: 2,
                kind: "R".into(),
                properties: BTreeMap::new(),
            })],
        };
        let packed = cypher_to_pack(CypherValue::Path(Arc::new(path)));
        match packed {
            Value::Structure { tag, fields } => {
                assert_eq!(tag, PATH_TAG);
                assert_eq!(fields.len(), 3, "nodes, rels, indices");
                // Two distinct nodes, one unbound relationship.
                match (&fields[0], &fields[1], &fields[2]) {
                    (Value::List(ns), Value::List(rs), Value::List(idx)) => {
                        assert_eq!(ns.len(), 2);
                        assert_eq!(rs.len(), 1);
                        // One forward hop: rel index +1, target node index 1.
                        assert_eq!(idx, &vec![Value::Integer(1), Value::Integer(1)]);
                        // The unbound relationship omits endpoints (3 fields).
                        match &rs[0] {
                            Value::Structure { tag, fields } => {
                                assert_eq!(*tag, UNBOUND_RELATIONSHIP_TAG);
                                assert_eq!(fields.len(), 3);
                            }
                            other => panic!("expected unbound rel structure, got {other:?}"),
                        }
                    }
                    other => panic!("expected three lists, got {other:?}"),
                }
            }
            other => panic!("expected a Path structure, got {other:?}"),
        }
    }

    #[test]
    fn pack_to_cypher_translates_basic_types() {
        assert!(matches!(
            pack_to_cypher(Value::Null).unwrap(),
            CypherValue::Null
        ));
        assert!(matches!(
            pack_to_cypher(Value::Boolean(true)).unwrap(),
            CypherValue::Bool(true)
        ));
        assert!(matches!(
            pack_to_cypher(Value::Integer(7)).unwrap(),
            CypherValue::Integer(7)
        ));
    }

    #[test]
    fn pack_to_cypher_rejects_structure_parameter() {
        // Non-temporal structures (here a Node, 0x4E) are still not valid params.
        let err = pack_to_cypher(Value::Structure {
            tag: 0x4E,
            fields: vec![],
        })
        .unwrap_err();
        assert!(err.contains("Structure"));
    }

    fn cypher_string(v: CypherValue) -> String {
        match v {
            CypherValue::String(s) => s,
            other => panic!("expected String, got {other:?}"),
        }
    }

    #[test]
    fn pack_to_cypher_decodes_datetime_epoch_zero() {
        // DateTime (0x46): seconds, nanos, tz_offset. UTC epoch 0, offset 0.
        let v = pack_to_cypher(Value::Structure {
            tag: 0x46,
            fields: vec![Value::Integer(0), Value::Integer(0), Value::Integer(0)],
        })
        .unwrap();
        assert_eq!(cypher_string(v), "1970-01-01T00:00:00+00:00");
    }

    #[test]
    fn pack_to_cypher_decodes_datetime_known_instant_with_nanos() {
        // 1_000_000_000s since epoch = 2001-09-09T01:46:40Z; 123_456_000 ns -> .123456
        let v = pack_to_cypher(Value::Structure {
            tag: 0x46,
            fields: vec![
                Value::Integer(1_000_000_000),
                Value::Integer(123_456_000),
                Value::Integer(0),
            ],
        })
        .unwrap();
        assert_eq!(cypher_string(v), "2001-09-09T01:46:40.123456+00:00");
    }

    #[test]
    fn pack_to_cypher_datetime_0x46_subtracts_offset_to_utc() {
        // Legacy 0x46: `seconds` is local wall-clock; UTC instant = seconds - offset.
        // 1_000_000_000 local at +01:00 -> 999_996_400 UTC = 2001-09-09T00:46:40Z.
        let v = pack_to_cypher(Value::Structure {
            tag: 0x46,
            fields: vec![
                Value::Integer(1_000_000_000),
                Value::Integer(0),
                Value::Integer(3600),
            ],
        })
        .unwrap();
        assert_eq!(cypher_string(v), "2001-09-09T00:46:40+00:00");
    }

    #[test]
    fn pack_to_cypher_datetime_0x49_is_already_utc() {
        // Bolt 5 UTC DateTime (0x49): `seconds` is the UTC instant; offset is display-only.
        let v = pack_to_cypher(Value::Structure {
            tag: 0x49,
            fields: vec![
                Value::Integer(1_000_000_000),
                Value::Integer(0),
                Value::Integer(3600),
            ],
        })
        .unwrap();
        assert_eq!(cypher_string(v), "2001-09-09T01:46:40+00:00");
    }

    #[test]
    fn pack_to_cypher_decodes_local_datetime_as_naive() {
        // LocalDateTime (0x64): seconds, nanos - no zone, so no offset suffix.
        let v = pack_to_cypher(Value::Structure {
            tag: 0x64,
            fields: vec![Value::Integer(0), Value::Integer(0)],
        })
        .unwrap();
        assert_eq!(cypher_string(v), "1970-01-01T00:00:00");
    }

    #[test]
    fn pack_to_cypher_decodes_date() {
        // Date (0x44): days since epoch. day 0 = 1970-01-01, day 1 = 1970-01-02.
        assert_eq!(
            cypher_string(
                pack_to_cypher(Value::Structure {
                    tag: 0x44,
                    fields: vec![Value::Integer(0)],
                })
                .unwrap()
            ),
            "1970-01-01"
        );
        assert_eq!(
            cypher_string(
                pack_to_cypher(Value::Structure {
                    tag: 0x44,
                    fields: vec![Value::Integer(1)],
                })
                .unwrap()
            ),
            "1970-01-02"
        );
    }

    #[test]
    fn pack_to_cypher_datetime_malformed_fields_error() {
        // Wrong arity / non-integer fields must error, not panic.
        assert!(pack_to_cypher(Value::Structure {
            tag: 0x46,
            fields: vec![Value::Integer(0)],
        })
        .is_err());
        assert!(pack_to_cypher(Value::Structure {
            tag: 0x46,
            fields: vec![
                Value::String('x'.to_string()),
                Value::Integer(0),
                Value::Integer(0),
            ],
        })
        .is_err());
    }

    #[test]
    fn cypher_to_pack_roundtrips_simple_types() {
        assert_eq!(cypher_to_pack(CypherValue::Null), Value::Null);
        assert_eq!(cypher_to_pack(CypherValue::Integer(42)), Value::Integer(42));
    }

    #[test]
    fn a_write_to_a_read_only_database_fails_with_neo4js_code() {
        let md = exec_error_metadata(&ExecError::Storage(crate::error::DrevoError::ReadOnly));
        assert_eq!(
            md.get("code"),
            Some(&Value::String(
                "Neo.ClientError.General.ForbiddenOnReadOnlyDatabase".to_string()
            ))
        );
        assert!(
            matches!(md.get("message"), Some(Value::String(m)) if m.ends_with("the database is read-only")),
            "{md:?}"
        );
    }

    #[test]
    fn failure_metadata_carries_code_and_message_keys() {
        let md = failure_metadata("X", "msg");
        assert_eq!(md.get("code"), Some(&Value::String("X".to_string())));
        assert_eq!(md.get("message"), Some(&Value::String("msg".to_string())));
    }

    #[test]
    fn require_arity_rejects_mismatch() {
        let err = require_arity(&[Value::Null], 0, "X").unwrap_err();
        assert!(matches!(err, BoltError::Io(_)));
    }

    #[test]
    fn decode_client_rejects_non_structure() {
        let err = decode_client(&Value::Integer(1)).unwrap_err();
        assert!(matches!(err, BoltError::Io(_)));
    }

    #[test]
    fn decode_client_rejects_unknown_tag() {
        let err = decode_client(&Value::Structure {
            tag: 0xEE,
            fields: vec![],
        })
        .unwrap_err();
        assert!(matches!(err, BoltError::UnknownMarker(0xEE)));
    }

    #[test]
    fn encode_server_record_wraps_fields_in_list() {
        let v = encode_server(&ServerMessage::Record {
            fields: vec![Value::Integer(1)],
        });
        if let Value::Structure { tag, fields } = v {
            assert_eq!(tag, RECORD);
            assert!(matches!(fields[0], Value::List(_)));
        } else {
            panic!("expected structure");
        }
    }

    #[test]
    fn extract_db_reads_string_and_ignores_empty_or_absent() {
        let mut with = BTreeMap::new();
        with.insert("db".to_string(), Value::String("analytics".to_string()));
        assert_eq!(extract_db(&with), Some("analytics"));

        let mut empty = BTreeMap::new();
        empty.insert("db".to_string(), Value::String(String::new()));
        assert_eq!(extract_db(&empty), None, "empty db means the default");

        assert_eq!(
            extract_db(&BTreeMap::new()),
            None,
            "absent db is the default"
        );
    }

    #[test]
    fn single_session_ignores_db_selector() {
        // Back-compat: a session with no catalog wired runs every statement on
        // its one service regardless of the `db` selector - exactly the pre-#523
        // behaviour (the selector was silently dropped).
        let mut session = Session::new_durable(std::sync::Arc::new(
            crate::native_service::NativeService::in_memory(),
        ));
        session.state = State::Ready;
        let run = session.handle_run(
            "CREATE (:X)".to_string(),
            BTreeMap::new(),
            db_extra("does-not-exist"),
        );
        assert!(
            matches!(run.last(), Some(ServerMessage::Success { .. })),
            "single-database session must ignore the db selector, got {run:?}"
        );
    }

    /// A `RUN` / `BEGIN` extra map carrying a `db` database selector.
    fn db_extra(db: &str) -> BTreeMap<String, Value> {
        let mut m = BTreeMap::new();
        m.insert("db".to_string(), Value::String(db.to_string()));
        m
    }

    /// Run an autocommit `MATCH (n) RETURN count(n)` on `session`, routed by
    /// `extra`, and return the count - draining the stream so the session
    /// returns to `Ready`.
    #[cfg(feature = "http")]
    fn count_nodes(session: &mut Session, extra: BTreeMap<String, Value>) -> i64 {
        let run = session.handle_run(
            "MATCH (n) RETURN count(n)".to_string(),
            BTreeMap::new(),
            extra,
        );
        assert!(
            matches!(run.last(), Some(ServerMessage::Success { .. })),
            "count RUN should succeed, got {run:?}"
        );
        let mut pull_all = BTreeMap::new();
        pull_all.insert("n".to_string(), Value::Integer(-1));
        for msg in session.handle_pull(pull_all) {
            if let ServerMessage::Record { fields } = msg {
                if let Some(Value::Integer(i)) = fields.first() {
                    return *i;
                }
            }
        }
        panic!("count query returned no record");
    }

    #[cfg(feature = "http")]
    fn registry_with(names: &[&str]) -> std::sync::Arc<crate::database_registry::DatabaseRegistry> {
        let registry = std::sync::Arc::new(crate::database_registry::DatabaseRegistry::new(
            std::sync::Arc::new(crate::native_service::NativeService::in_memory()),
        ));
        for name in names {
            registry
                .create_in_memory(name)
                .expect("test database name is valid");
        }
        registry
    }

    #[cfg(feature = "http")]
    #[test]
    fn autocommit_run_routes_db_selector_to_named_database() {
        // A write with `db="b"` lands only in database `b`; the default database
        // stays empty and `b`'s own count sees the row - proving the autocommit
        // RUN routed to the named catalog entry, not the session default.
        let registry = registry_with(&["b"]);
        let mut session = Session::new_durable_with_registry(registry);
        session.state = State::Ready;

        let created = session.handle_run("CREATE (:X)".to_string(), BTreeMap::new(), db_extra("b"));
        assert!(
            matches!(created.last(), Some(ServerMessage::Success { .. })),
            "routed CREATE should succeed, got {created:?}"
        );
        // Drain the autocommit RUN's (empty) result stream so the session
        // returns to Ready before the follow-up count queries.
        let mut pull_all = BTreeMap::new();
        pull_all.insert("n".to_string(), Value::Integer(-1));
        session.handle_pull(pull_all);

        assert_eq!(
            count_nodes(&mut session, db_extra("b")),
            1,
            "the write must be visible in database `b`"
        );
        assert_eq!(
            count_nodes(&mut session, BTreeMap::new()),
            0,
            "the default database must stay untouched - routing kept the write in `b`"
        );
    }

    #[cfg(feature = "http")]
    #[test]
    fn autocommit_run_unknown_db_is_database_not_found() {
        let registry = registry_with(&[]);
        let mut session = Session::new_durable_with_registry(registry);
        session.state = State::Ready;

        let run = session.handle_run(
            "CREATE (:X)".to_string(),
            BTreeMap::new(),
            db_extra("ghost"),
        );
        match run.last() {
            Some(ServerMessage::Failure { metadata }) => {
                assert_eq!(
                    metadata.get("code"),
                    Some(&Value::String(codes::DATABASE_NOT_FOUND.to_string())),
                    "unknown db must fail with DatabaseNotFound, got {metadata:?}"
                );
            }
            other => panic!("expected a FAILURE for an unknown database, got {other:?}"),
        }
        assert_eq!(session.state(), State::Failed);
    }

    #[cfg(feature = "http")]
    #[test]
    fn explicit_transaction_routes_db_and_commit_persists_to_named_db() {
        // BEGIN fixes the database; the in-transaction CREATE and its COMMIT run
        // on `b`, so after commit only `b` holds the row.
        let registry = registry_with(&["b"]);
        let mut session = Session::new_durable_with_registry(registry);
        session.state = State::Ready;

        let begin = session.handle_begin(db_extra("b"));
        assert!(
            matches!(begin.last(), Some(ServerMessage::Success { .. })),
            "BEGIN on `b` should succeed, got {begin:?}"
        );
        assert_eq!(session.state(), State::TxReady);

        // RUN inside the transaction: db is fixed at BEGIN, so no selector here.
        let run = session.handle_run("CREATE (:X)".to_string(), BTreeMap::new(), BTreeMap::new());
        assert!(
            matches!(run.last(), Some(ServerMessage::Success { .. })),
            "in-tx CREATE should succeed, got {run:?}"
        );
        // Drain the RUN's result stream so COMMIT is legal from TxReady.
        let mut pull_all = BTreeMap::new();
        pull_all.insert("n".to_string(), Value::Integer(-1));
        session.handle_pull(pull_all);

        let commit = session.handle_commit();
        assert!(
            matches!(commit.last(), Some(ServerMessage::Success { .. })),
            "COMMIT should succeed, got {commit:?}"
        );
        assert_eq!(session.state(), State::Ready);

        assert_eq!(
            count_nodes(&mut session, db_extra("b")),
            1,
            "the committed write must be visible in `b`"
        );
        assert_eq!(
            count_nodes(&mut session, BTreeMap::new()),
            0,
            "the default database must stay empty after a routed transaction"
        );
    }

    #[cfg(feature = "http")]
    #[test]
    fn begin_unknown_db_is_database_not_found() {
        let registry = registry_with(&[]);
        let mut session = Session::new_durable_with_registry(registry);
        session.state = State::Ready;

        let begin = session.handle_begin(db_extra("ghost"));
        match begin.last() {
            Some(ServerMessage::Failure { metadata }) => {
                assert_eq!(
                    metadata.get("code"),
                    Some(&Value::String(codes::DATABASE_NOT_FOUND.to_string())),
                    "BEGIN on an unknown db must fail with DatabaseNotFound, got {metadata:?}"
                );
            }
            other => panic!("expected a FAILURE for an unknown database, got {other:?}"),
        }
        assert_eq!(session.state(), State::Failed);
        assert!(
            session.native_tx.is_none(),
            "a rejected BEGIN must not leave a dangling transaction"
        );
    }

    #[test]
    fn temporal_parameters_outside_the_date_range_are_refused() {
        let int = Value::Integer;
        for (tag, fields) in [
            (TAG_DATE, vec![int(i64::MAX)]),
            (TAG_DATE, vec![int(i64::MIN)]),
            (TAG_LOCAL_DATETIME, vec![int(i64::MAX), int(0)]),
            (TAG_DATETIME_LEGACY, vec![int(i64::MIN), int(0), int(1)]),
            (TAG_DATETIME_UTC, vec![int(i64::MAX), int(0), int(0)]),
        ] {
            let got = structure_param_to_cypher(tag, fields);
            assert!(got.is_err(), "0x{tag:02X}: {got:?}");
        }
        assert_eq!(
            structure_param_to_cypher(TAG_DATE, vec![int(20_000)]),
            Ok(CypherValue::String("2024-10-04".into()))
        );
    }
}
