//! Cypher executor - Phase 10 tasks `00063` (CREATE / MATCH / RETURN),
//! `00064` (mutations: SET, DELETE, MERGE, REMOVE), `00065` (WHERE on
//! `MATCH`), `00066` (aggregations), `00067` (`OPTIONAL MATCH`),
//! `00068` (`WITH` query pipelining), and `00069` (variable-length
//! paths). Phase 10 is fully complete at this point.
//!
//! The executor consumes the [`crate::cypher::ast::Query`] produced by
//! [`crate::cypher::parser::parse`] and runs it against the underlying
//! `Drevo` handle. The current cut covers the README
//! "critical path" prefix - `CREATE`, `MATCH`, `RETURN`, the full
//! mutation surface, `WHERE` predicates on `MATCH`, and aggregation
//! functions in `RETURN` - with enough expression evaluation to make
//! `RETURN`, `ORDER BY`, `SKIP`, `LIMIT`, `DISTINCT`, inline property
//! filters, `SET` / `REMOVE` / `DELETE` (incl. `DETACH DELETE`),
//! `MERGE` (with `ON CREATE` / `ON MATCH` actions), `WHERE` boolean /
//! comparison / `IN` / `IS NULL` predicates, and `COUNT` / `SUM` /
//! `AVG` / `MIN` / `MAX` / `COLLECT` (incl. `DISTINCT`) with implicit
//! `GROUP BY` semantics, all useful.
//!
//! # Aggregations (`00066`)
//!
//! `GROUP BY` is implicit: every projection in `RETURN` that does *not*
//! contain an aggregation function call forms a group key. Rows with
//! equal group keys are folded into one output row, with the
//! aggregation columns reduced across the group. A pure-aggregation
//! query (no group keys) always yields exactly one row, even on zero
//! input rows - `COUNT(*)` returns `0`, `MIN` / `MAX` / `AVG` return
//! `NULL`. Aggregations skip `NULL` per Cypher semantics; the
//! `DISTINCT` modifier inside an aggregation deduplicates per-row
//! argument values before folding.
//!
//! # OPTIONAL MATCH (`00067`)
//!
//! `OPTIONAL MATCH` is the Cypher analogue of SQL's LEFT OUTER JOIN.
//! For every input binding row, the pattern is matched as usual; if
//! it produces zero rows (either because the pattern doesn't match
//! or because the optional `WHERE` rejects every candidate), exactly
//! one synthetic row is emitted with every variable the pattern
//! *would* have introduced set to `NULL`. Variables already bound by
//! an upstream `MATCH` flow through unchanged. WHERE attached to an
//! `OPTIONAL MATCH` is part of the pattern (not a post-join filter):
//! rows that fail it are treated as "no match" and trigger the
//! null-row synthesis, so the upstream row is *never* dropped.
//!
//! # WITH (`00068`)
//!
//! `WITH` is the query-pipelining boundary. Like `RETURN` it projects
//! a set of expressions with optional aliases, applies `DISTINCT` /
//! `ORDER BY` / `SKIP` / `LIMIT`, and supports aggregation. Unlike
//! `RETURN` it isn't terminal - it converts the projected rows back
//! into bindings keyed by the column names, so the *next* clause
//! sees only the projected aliases (pattern variables that weren't
//! projected are dropped - `WITH` is the only point at which the
//! variable scope can be reshaped).
//!
//! `WITH` accepts a trailing `WHERE` that filters *after* projection
//! (and after aggregation). This is the canonical
//! aggregation-before-filter pattern: `MATCH (n) WITH n.team AS team,
//! count(*) AS c WHERE c >= 2 RETURN team, c`.
//!
//! Cypher requires every non-variable projection in `WITH` to have an
//! `AS alias` - otherwise downstream clauses have no name to
//! reference. We surface that as `ExecError::InvalidMutation` with a
//! "use `expr AS name`" pointer.
//!
//! # Variable-length paths (`00069`)
//!
//! `MATCH (a)-[*N..M]->(b)` performs a breadth-first expansion from
//! `a` through edges matching the relationship pattern at depths
//! `N..=M` inclusive. Forms supported:
//!
//! * `[*]` - one or more hops (capped at `VARLEN_DEFAULT_UPPER`
//!   when unbounded above).
//! * `[*N]` - exactly `N` hops.
//! * `[*N..M]` / `[*..M]` / `[*N..]` - bounded range.
//! * `[*0..M]` - includes the zero-hop "source = target" case.
//!
//! **Cypher trail uniqueness** is enforced: within a single path no
//! relationship is traversed twice (nodes may repeat), and the same holds
//! for the whole `MATCH` clause: its fixed hops, variable-length hops and
//! comma-separated patterns never bind one relationship twice. If the
//! relationship pattern has a variable (`[r*1..3]`), `r` is bound to
//! a [`Value::List`](crate::cypher::executor::Value::List) of the
//! traversed relationships in source order.
//!
//! Variable-length paths in `CREATE` are rejected - they have no
//! semantic meaning there (how many edges to create?).
//!
//! `UNION` / `UNION ALL` combine the result rows of two or more arms as
//! of task `00136`: `UNION ALL` concatenates every arm's rows in arm
//! order, `UNION` additionally removes duplicate rows across the combined
//! set. Every arm must project the same column names in the same order,
//! and a query may not mix the two operators - both cases surface as
//! [`ExecError::UnionMismatch`](crate::cypher::executor::ExecError::UnionMismatch).
//!
//! `EXISTS { [MATCH] pattern [WHERE predicate] }` is an existential
//! subquery as of task `00152` - `true` iff at least one match of the
//! enclosed pattern survives the optional inner `WHERE`, relative to the
//! current row. The brace-delimited, richer sibling of the bare pattern
//! predicate (`00151`): the braces let a single node (`EXISTS { (n) }`)
//! be a subquery rather than grouping, an optional leading `MATCH`
//! keyword is accepted, and the inner `WHERE` filters matches before the
//! existence test. (The deprecated `exists(n.prop)` *function* form is
//! not supported - `n.prop IS NOT NULL`, shipped in `00065`, replaces it.)
//!
//! Anything still unsupported surfaces as
//! [`ExecError::Unsupported`](crate::cypher::executor::ExecError::Unsupported)
//! with a pointer to the task that will ship it, so embedders get a
//! deterministic, actionable error rather than silent wrong answers.
//!
//! # Mapping between Cypher and drevo
//!
//! * A Cypher **label** maps to drevo's [`crate::model::Node::kind`].
//!   The primary label (drevo `kind`) is the one used by the kind
//!   index. Additional labels added via `SET n:Label` live in a
//!   reserved `_labels` property (a JSON array of strings); they are
//!   surfaced as part of the node's `labels` set but are not part of
//!   drevo's primary-kind index, so `MATCH (n:SecondaryLabel)` falls
//!   back to a full scan filtered by label. An indexed fast path lands
//!   with the planner work in task `00086`.
//! * A Cypher **relationship type** maps to drevo's
//!   [`crate::model::Edge::kind`].
//! * Cypher **properties** round-trip through drevo's
//!   [`crate::model::Properties`] map. The reserved property key
//!   `"title"` aliases [`crate::model::Node::title`] so the storage
//!   layer's title index stays useful from Cypher; if it is absent the
//!   node is stored with an empty title (#602). Older versions stored a
//!   placeholder (`__cypher__:<Label>:<uuid>`), which still reads as no
//!   title. Titles are not unique: any number of nodes may share one
//!   (#595). The `"body"` key aliases [`crate::model::Node::body`] for
//!   the same reason (the FTS index reads from `title` + `body`).
//! * **`DELETE`** of a node with connected relationships errors with
//!   [`ExecError::InvalidMutation`](crate::cypher::executor::ExecError::InvalidMutation) unless the user wrote
//!   `DETACH DELETE`. `DETACH DELETE` reuses the cascade behaviour of
//!   `Drevo::delete_node` (which removes every adjacency
//!   for the node).
//! * **`MERGE`** runs as MATCH-or-CREATE: the pattern is matched
//!   against existing data first; if no row matches, the pattern is
//!   created exactly once. `ON CREATE SET` runs only on the create
//!   branch, `ON MATCH SET` only on the match branch.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;

/// Safety cap for `[*]` / `[*N..]` unbounded variable-length paths.
///
/// Cypher's "trail" uniqueness (no relationship traversed twice within
/// a single path) already prevents infinite walks, but on a dense graph
/// with cycles the frontier can still grow exponentially before the
/// invariant kicks in. drevo is an in-memory store run from CLI / MCP /
/// agentic workloads, so we cap the search depth at this value when the
/// pattern is unbounded above - the cap is deliberately small relative
/// to Neo4j's default (which is effectively unlimited) so the
/// `agentic_workload_*` suites stay fast. Bounded patterns
/// (`[*1..N]` / `[*N]`) honour the user's stated upper bound verbatim.
const VARLEN_DEFAULT_UPPER: usize = 25;

/// The `drevo.entity.*` procedures and the resolution step of
/// `drevo.memory.rememberEntity`.
mod entity_procs;
/// `drevo.embed.fastrp` and `drevo.embed.fastrp.write`: structural node
/// embeddings.
mod fastrp_procs;

/// `drevo.rag.evaluate` and `drevo.rag.evaluateSummary`: retrieval
/// strategies scored against a gold set.
mod rag_eval_procs;
/// `drevo.rag.fitScope` and the learned scope decider of the graph-RAG
/// pipeline.
mod rag_scope_procs;
mod schema_procs;
/// `drevo.similarity.neighbours` and `drevo.linkprediction.*`: node
/// similarity and link prediction.
mod similarity_procs;

/// The `drevo.community.*` procedures and the global scope of the graph-RAG
/// pipeline.
mod community_procs;
pub(crate) use community_procs::opening_community_summarize;

use crate::cypher::ast::{
    BinaryOp, CallClause, CallSubquery, Clause, CreateClause, CreateConstraint, CreatePathIndex,
    CreateVectorIndex, Direction as AstDirection, DropConstraint, DropIndex, Expression,
    ForeachClause, LabelExpr, ListPredicateKind, MapLiteral, MapProjectionSelector, MatchClause,
    NamedPattern, NodePattern, OrderDirection, OrderItem, PathPattern, ProjectionItem, Query,
    RelLength, RelationshipPattern, ReturnClause, SearchClause, ShortestKind, SingleQuery,
    SubqueryImports, UnaryOp, UnionKind, UnwindClause, YieldItem,
};
use crate::cypher::entity_resolution::config::{Resolve, ResolveOptions};
use crate::cypher::lexer::Span;
use crate::cypher::provenance::{
    default_chunk_id, locate_quote, quote_at, quote_not_at, quote_not_found, remember_options,
    ChunkRef, ChunkSpec, Provenance, SourceRef, SourceSpec,
};
use crate::cypher::temporal::Duration;
use crate::engine::GraphEngine;
use crate::error::DrevoError;
use crate::model::{Direction as ModelDirection, Edge, NewEdge, NewNode, Node, Properties};
use crate::native_fts::FtsMatch;
use crate::semantic_index::{IndexMode, SemanticIndex};
use crate::vector::cosine_similarity;

// ===== Public types =========================================================

/// A Cypher runtime value.
///
/// `Node` and `Relationship` are reference-counted so they can be shared
/// cheaply across pattern bindings, ORDER BY keys, and RETURN rows.
#[derive(Debug, Clone)]
pub enum Value {
    /// The Cypher `NULL` literal - also the result of a missing property
    /// or an unresolved optional binding.
    Null,
    /// `TRUE` / `FALSE`.
    Bool(bool),
    /// 64-bit signed integer.
    Integer(i64),
    /// 64-bit float.
    Float(f64),
    /// UTF-8 string.
    String(String),
    /// Ordered list - order is preserved across all operations.
    List(Vec<Value>),
    /// Sorted-by-key map. Deterministic ordering keeps RETURN output
    /// stable across runs, which the parser-e2e suite relies on.
    Map(BTreeMap<String, Value>),
    /// A bound graph node.
    Node(Arc<NodeValue>),
    /// A bound relationship.
    Relationship(Arc<RelationshipValue>),
    /// A bound path - an alternating node / relationship sequence produced by
    /// a named pattern (`MATCH p = (a)-->(b)`). See [`PathValue`].
    Path(Arc<PathValue>),
    /// A date, a datetime or a duration (`date('2026-11-27')`,
    /// `datetime()`, `duration('P1D')`). Outside a query it is its ISO 8601
    /// text: that is what a client receives and what a property stores.
    Temporal(crate::cypher::temporal::Temporal),
}

/// A node as seen by the Cypher runtime.
///
/// Carries the labels and properties surfaced by Cypher - the drevo
/// [`Node`] beneath is captured via `id` + `uuid` so callers can look it
/// up again.
#[derive(Debug, Clone, PartialEq)]
pub struct NodeValue {
    /// Auto-increment storage id (matches [`crate::model::Node::id`]).
    pub id: u64,
    /// UUID v7 (matches [`crate::model::Node::uuid`]).
    pub uuid: [u8; 16],
    /// Cypher labels - one entry until `00064` lands multi-label nodes.
    pub labels: Vec<String>,
    /// Property map sourced from [`crate::model::Node::properties`]
    /// plus the synthesised `title` / `body` aliases (see module docs).
    pub properties: BTreeMap<String, Value>,
}

/// A path as seen by the Cypher runtime - the value bound by a named pattern
/// such as `MATCH p = (a)-[:R]->(b)`.
///
/// A path is an alternating sequence of nodes and relationships captured in
/// traversal order: `nodes[0]`, `relationships[0]`, `nodes[1]`, …,
/// `relationships[k-1]`, `nodes[k]`. The invariant
/// `nodes.len() == relationships.len() + 1` always holds, and `nodes` is
/// never empty (a single-node pattern `MATCH p = (a)` yields a length-0 path).
/// Endpoints that carry no Cypher variable are still recorded, so `nodes(p)`
/// surfaces anonymous intermediate hops.
#[derive(Debug, Clone, PartialEq)]
pub struct PathValue {
    /// Nodes in traversal order; `relationships.len() + 1` entries.
    pub nodes: Vec<Arc<NodeValue>>,
    /// Relationships in traversal order; one per hop.
    pub relationships: Vec<Arc<RelationshipValue>>,
}

impl PathValue {
    /// The number of relationships (hops) in the path - Cypher's `length(p)`.
    pub fn length(&self) -> usize {
        self.relationships.len()
    }
}

/// A relationship as seen by the Cypher runtime.
#[derive(Debug, Clone, PartialEq)]
pub struct RelationshipValue {
    /// Auto-increment storage id (matches [`crate::model::Edge::id`]).
    pub id: u64,
    /// UUID v7 (matches [`crate::model::Edge::uuid`]).
    pub uuid: [u8; 16],
    /// Source node id.
    pub from_id: u64,
    /// Target node id.
    pub to_id: u64,
    /// Relationship type (drevo `Edge::kind`).
    pub kind: String,
    /// Property map.
    pub properties: BTreeMap<String, Value>,
}

/// The full result of executing a query.
#[derive(Debug, Clone, PartialEq)]
pub struct ExecResult {
    /// Column names projected by the trailing `RETURN`. Empty if the
    /// query had no `RETURN`.
    pub columns: Vec<String>,
    /// Result rows, one inner `Vec` per row.
    pub rows: Vec<Vec<Value>>,
    /// Mutation statistics, mirroring Neo4j's `SummaryCounters`.
    pub stats: ExecStats,
}

/// Mutation statistics.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ExecStats {
    /// Total number of nodes created during this query.
    pub nodes_created: usize,
    /// Total number of relationships created during this query.
    pub relationships_created: usize,
    /// Total number of property assignments performed by `SET` /
    /// `REMOVE` / `MERGE`. A single `SET n = {a:1, b:2}` counts as two
    /// assignments. Label adds / removes are tracked separately by
    /// [`labels_added`](Self::labels_added) / [`labels_removed`](Self::labels_removed).
    pub properties_set: usize,
    /// Total number of nodes removed by `DELETE` / `DETACH DELETE`.
    pub nodes_deleted: usize,
    /// Total number of relationships removed by `DELETE` / `DETACH DELETE`
    /// (including the cascade-removed edges of `DETACH DELETE`).
    pub relationships_deleted: usize,
    /// Total number of labels added by `SET n:Label`.
    pub labels_added: usize,
    /// Total number of labels removed by `REMOVE n:Label`.
    pub labels_removed: usize,
}

/// Errors raised by the executor.
#[derive(Debug, thiserror::Error)]
pub enum ExecError {
    /// The query uses a clause, function or expression form the executor
    /// does not support, such as an unknown function or an aggregation in
    /// the body of a list comprehension.
    #[error("{feature} is not supported")]
    Unsupported {
        /// Short human-readable label of the form (`"function call `foo`"`).
        feature: String,
        /// Source span of the offending construct.
        span: Span,
    },
    /// A variable referenced in an expression was not bound by a prior
    /// pattern, projection, or parameter.
    #[error("unbound variable `{name}`")]
    UnboundVariable {
        /// Variable name as written in source.
        name: String,
        /// Span of the offending reference.
        span: Span,
    },
    /// A `$name` parameter was used but not provided.
    #[error("missing query parameter `{0}`")]
    MissingParameter(String),
    /// An expression operator received an operand of the wrong type.
    #[error("type mismatch: expected {expected}, got {got}")]
    TypeMismatch {
        /// Description of the expected type(s).
        expected: String,
        /// Description of the type actually received.
        got: String,
        /// Span of the offending operand.
        span: Span,
    },
    /// A `CREATE` pattern is structurally invalid for execution (e.g.
    /// `CREATE (a)-[r]->(b)` without a relationship type).
    #[error("invalid CREATE pattern: {0}")]
    InvalidCreate(String),
    /// A mutation clause (`SET` / `REMOVE` / `DELETE` / `MERGE`) saw a
    /// structurally invalid target - e.g. `SET` on a literal, `DELETE`
    /// of a connected node without `DETACH`.
    #[error("invalid mutation: {0}")]
    InvalidMutation(String),
    /// A scalar function call was structurally invalid - wrong arity, an
    /// argument of the wrong type, or (for `similar`) an underlying vector
    /// math error such as a dimension mismatch or zero-magnitude operand.
    #[error("invalid call to `{name}`: {message}")]
    InvalidFunctionCall {
        /// Function name as written (`"similar"`).
        name: String,
        /// Explanation of what was wrong.
        message: String,
        /// Source span of the offending call.
        span: Span,
    },
    /// A `CALL` clause named a procedure that does not exist, passed the
    /// wrong number of arguments, or `YIELD`ed a column the procedure does
    /// not produce. drevo ships only a small set of read-only built-in
    /// procedures (`db.labels`, `db.relationshipTypes`, `db.propertyKeys`),
    /// so the error names the offending procedure and what was wrong.
    #[error("invalid procedure call `{name}`: {message}")]
    InvalidProcedureCall {
        /// Procedure name as written (`"db.labels"`).
        name: String,
        /// Explanation of what was wrong (unknown name, wrong arity,
        /// unknown yield column).
        message: String,
        /// Source span of the offending `CALL`.
        span: Span,
    },
    /// `drevo.tx.commitPrepared` / `rollbackPrepared` / `heuristicRollback`
    /// named a gid that cannot be resolved (#590). The message reads like
    /// [`ExecError::InvalidProcedureCall`]'s; `reason` gives clients a stable
    /// code ([`UnresolvedPrepared::code`]) instead.
    #[error("invalid procedure call `{name}`: {message}")]
    PreparedTransactionUnresolved {
        /// Procedure name (`"drevo.tx.commitPrepared"`).
        name: String,
        /// Why the gid cannot be resolved.
        reason: UnresolvedPrepared,
        /// The engine's explanation, naming the gid.
        message: String,
        /// Source span of the offending `CALL`.
        span: Span,
    },
    /// A command that acts on the database outside the current transaction
    /// was run inside an explicit transaction. Resolving a prepared
    /// transaction (`drevo.tx.commitPrepared`, `rollbackPrepared`,
    /// `heuristicRollback`, `listPrepared`) and changing the schema
    /// (`CREATE INDEX`, `CREATE CONSTRAINT`, `drevo.semantic.register`, …)
    /// take effect at once and cannot be rolled back with the caller's
    /// transaction, so these run in auto-commit mode only.
    #[error(
        "`{procedure}` cannot run inside an explicit transaction; call it in auto-commit mode"
    )]
    ForbiddenInTransaction {
        /// Procedure or command name (`"drevo.tx.commitPrepared"`,
        /// `"CREATE INDEX"`).
        procedure: String,
        /// Source span of the offending `CALL` or schema command.
        span: Span,
    },
    /// The session or transaction asked for READ access (Bolt `mode: "r"`,
    /// `POST /cypher` `access: "read"`) and the statement writes, changes the
    /// schema or calls a procedure with effects outside the transaction
    /// (#825). Bolt reports `Neo.ClientError.Statement.AccessMode`.
    #[error("{message}")]
    AccessMode {
        /// What was refused and why.
        message: String,
    },
    /// The signed-in user lacks the privilege for a write, a schema command, a
    /// procedure or the database itself. Nothing of the statement is kept.
    #[error("{message}")]
    Forbidden {
        /// What was refused, naming the privilege.
        message: String,
    },
    /// A full-text procedure (`fts.search`, `db.index.fulltext.queryNodes`,
    /// …) ran after its statement had written, on an engine with no
    /// transaction attached ([`NativeQueryContext::tx`]). The full-text index
    /// covers committed data only, and a transaction is where the statement's
    /// own writes are read from; a statement run through
    /// [`NativeService`](crate::native_service::NativeService) always has
    /// one, so this is an error of the `execute_on_engine*` entry points
    /// only.
    #[error(
        "`{feature}` searches the full-text index, which covers committed data only, \
         and this statement has already written with no transaction to read its \
         writes from; search before writing"
    )]
    IndexBehindWrites {
        /// Procedure name (`"fts.search"`).
        feature: String,
    },
    /// The arms of a `UNION` are incompatible. Either the projected
    /// column names differ between arms (Neo4j requires every arm of a
    /// `UNION` to return the same column names in the same order), or a
    /// single query mixed `UNION` and `UNION ALL` (forbidden - a query
    /// must pick one or the other).
    #[error("invalid UNION: {message}")]
    UnionMismatch {
        /// Explanation of the incompatibility.
        message: String,
        /// Source span of the offending `UNION` arm.
        span: Span,
    },
    /// The right-hand side of a `=~` regex match was not a valid regular
    /// expression, or matching exceeded the engine's complexity budget.
    #[error("invalid regular expression: {message}")]
    InvalidRegex {
        /// Explanation of why the regex was rejected.
        message: String,
        /// Source span of the offending `=~` expression.
        span: Span,
    },
    /// Underlying storage / serialization failure.
    #[error("storage error: {0}")]
    Storage(#[from] DrevoError),
    /// The query used a service the executor was run without: the
    /// full-text index, the vector and semantic registry, the schema
    /// registry or a text embedder. A drevo server attaches them all (the
    /// embedder when one is configured); a bare graph engine has none, so
    /// `CALL fts.search('x', 5)` on a `NativeGraph` fails with this error.
    #[error(
        "`{feature}` is not available: this query runs without the service that provides it \
         (full-text index, vector or schema registry, or text embedder)"
    )]
    EngineCapability {
        /// Short label of the unavailable subsystem (`"fts.search"`).
        feature: String,
    },
    /// The statement ran past the configured statement timeout (#547) and was
    /// stopped. Like any failing statement it leaves none of its writes
    /// when run through [`crate::native_service::NativeService`].
    #[error("statement exceeded the {limit_ms} ms statement timeout")]
    Timeout {
        /// The configured limit, in milliseconds.
        limit_ms: u64,
    },
    /// The statement or its transaction ran past the timeout the client set
    /// for it (Bolt `tx_timeout`, HTTP `timeout_ms`) and was stopped.
    #[error("the transaction exceeded the {limit_ms} ms timeout the client set")]
    ClientTimeout {
        /// The client's limit, in milliseconds.
        limit_ms: u64,
    },
    /// The statement or its transaction was stopped by `TERMINATE
    /// TRANSACTIONS` (see [`crate::transactions`]).
    #[error("the transaction has been terminated")]
    Terminated,
    /// A trigger that runs before the commit (`apoc.trigger.install` with
    /// `phase: 'before'`) failed, so the statement's writes were rolled back.
    #[error("trigger `{name}` failed: {message}")]
    TriggerFailed {
        /// The trigger's name.
        name: String,
        /// Why its statement failed.
        message: String,
    },
}

/// A [`GraphEngine`] method returns the storage-agnostic
/// [`drevo_core::error::CoreError`] (Phase 7 slice 6). Lift it into the
/// executor's [`ExecError::Storage`] arm the same way an inherent KV
/// [`DrevoError`] is - the shared graph variants map through structurally (via
/// `From<CoreError> for DrevoError`), and `ExecError::Storage(_)` is the outer
/// arm the Bolt layer keys its status code on, so routing engine errors here is
/// behaviour-identical to the pre-seam `#[from] DrevoError` path.
impl From<drevo_core::error::CoreError> for ExecError {
    fn from(err: drevo_core::error::CoreError) -> Self {
        ExecError::Storage(err.into())
    }
}

/// Why a prepared transaction could not be resolved (#590).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnresolvedPrepared {
    /// No transaction is prepared under the gid: never prepared, or already
    /// committed or rolled back.
    UnknownGid,
    /// The server rolled the transaction back heuristically, so it cannot be
    /// committed.
    HeuristicRollback,
}

impl UnresolvedPrepared {
    /// The stable status code reported for this reason: the Bolt `FAILURE`
    /// code, and the `code` field of an HTTP error body.
    #[must_use]
    pub fn code(self) -> &'static str {
        match self {
            Self::UnknownGid => "Neo.ClientError.Transaction.UnknownPreparedTransaction",
            Self::HeuristicRollback => "Neo.ClientError.Transaction.HeuristicRollback",
        }
    }
}

impl ExecError {
    /// Return the [`Span`] of the offending source construct, when
    /// available.
    pub fn span(&self) -> Option<Span> {
        match self {
            Self::Unsupported { span, .. }
            | Self::UnboundVariable { span, .. }
            | Self::TypeMismatch { span, .. }
            | Self::InvalidFunctionCall { span, .. }
            | Self::InvalidProcedureCall { span, .. }
            | Self::PreparedTransactionUnresolved { span, .. }
            | Self::ForbiddenInTransaction { span, .. }
            | Self::UnionMismatch { span, .. }
            | Self::InvalidRegex { span, .. } => Some(*span),
            Self::MissingParameter(_)
            | Self::InvalidCreate(_)
            | Self::InvalidMutation(_)
            | Self::EngineCapability { .. }
            | Self::IndexBehindWrites { .. }
            | Self::Forbidden { .. }
            | Self::AccessMode { .. }
            | Self::Timeout { .. }
            | Self::ClientTimeout { .. }
            | Self::Terminated
            | Self::TriggerFailed { .. }
            | Self::Storage(_) => None,
        }
    }
}

/// Convenience alias for executor results.
pub type ExecResultT<T> = Result<T, ExecError>;

/// The per-statement deadline behind the opt-in statement timeout (#547).
///
/// A statement executes synchronously on one thread, so the deadline lives in
/// a thread-local that [`with_statement_timeout`] sets for exactly one call
/// and restores afterwards. The executor's hot paths (expression evaluation,
/// node enumeration, pattern expansion, path searches) call [`tick`], which
/// costs a counter bump and only reads the clock every [`TICK_STRIDE`] calls.
/// With no deadline set, `tick` is a single thread-local read.
mod distinct;
mod explain;
mod extract_procs;
mod ingest_procs;
mod temporal_fns;
pub(crate) use extract_procs::{ingest_failed, opens_with_ingest, upfront_ingest};
use extract_procs::{
    EXTRACT_CHUNKS, EXTRACT_ENTITIES, EXTRACT_FACTS, EXTRACT_INGEST, EXTRACT_STATUS,
};

pub(crate) mod deadline {
    use std::cell::{Cell, RefCell};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use super::{ExecError, ExecResultT};

    /// Clock reads are amortised over this many ticks.
    const TICK_STRIDE: u32 = 1024;

    thread_local! {
        /// The deadline of the statement running on this thread.
        static DEADLINE: Cell<Option<Deadline>> = const { Cell::new(None) };
        static TICKS: Cell<u32> = const { Cell::new(0) };
        /// Set by `TERMINATE TRANSACTIONS` for the statement on this thread.
        static CANCEL: RefCell<Option<Arc<AtomicBool>>> = const { RefCell::new(None) };
        /// Whether [`CANCEL`] holds a flag, read without borrowing it.
        static WATCHING: Cell<bool> = const { Cell::new(false) };
    }

    /// Run `work` stopping with [`ExecError::Terminated`] once `flag` is set
    /// (checked where the deadline is), restoring the previous flag after.
    pub(crate) fn with_cancel<R>(flag: Option<Arc<AtomicBool>>, work: impl FnOnce() -> R) -> R {
        let Some(flag) = flag else {
            return work();
        };
        let previous = CANCEL.with(|c| c.replace(Some(flag)));
        let was_watching = WATCHING.with(|w| w.replace(true));
        struct Restore(Option<Arc<AtomicBool>>, bool);
        impl Drop for Restore {
            fn drop(&mut self) {
                let previous = self.0.take();
                CANCEL.with(|c| *c.borrow_mut() = previous);
                WATCHING.with(|w| w.set(self.1));
            }
        }
        let _restore = Restore(previous, was_watching);
        work()
    }

    fn cancelled() -> bool {
        CANCEL.with(|c| {
            c.borrow()
                .as_ref()
                .is_some_and(|f| f.load(Ordering::Relaxed))
        })
    }

    /// Who set a [`Deadline`].
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(crate) enum Source {
        /// The server's statement timeout (`DREVO_QUERY_TIMEOUT_MS`).
        Server,
        /// The client, for its statement or transaction (Bolt and HTTP only).
        #[cfg_attr(target_arch = "wasm32", allow(dead_code))]
        Client,
    }

    /// When a statement or transaction has to stop, and whose limit that is.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(crate) struct Deadline {
        at: Instant,
        limit_ms: u64,
        source: Source,
    }

    fn millis(limit: Duration) -> u64 {
        u64::try_from(limit.as_millis()).unwrap_or(u64::MAX)
    }

    impl Deadline {
        /// The server's statement timeout, `limit` from now.
        pub(crate) fn server(limit: Duration) -> Self {
            Self {
                at: Instant::now() + limit,
                limit_ms: millis(limit),
                source: Source::Server,
            }
        }

        /// The timeout a client asked for, `limit` from now. The server's
        /// own limit caps it: a client cannot ask for more time than the
        /// server gives a statement.
        #[cfg_attr(target_arch = "wasm32", allow(dead_code))]
        pub(crate) fn client(limit: Duration, server: Option<Duration>) -> Self {
            match server {
                Some(server) if server < limit => Self::server(server),
                _ => Self {
                    at: Instant::now() + limit,
                    limit_ms: millis(limit),
                    source: Source::Client,
                },
            }
        }

        /// Whose limit it is.
        #[cfg(test)]
        pub(crate) fn source(&self) -> Source {
            self.source
        }

        /// Whether it has passed.
        pub(crate) fn expired(&self) -> bool {
            Instant::now() >= self.at
        }

        /// How long until it passes; zero once it has.
        #[cfg_attr(target_arch = "wasm32", allow(dead_code))]
        pub(crate) fn remaining(&self) -> Duration {
            self.at.saturating_duration_since(Instant::now())
        }

        /// The error of a statement that ran into it.
        pub(crate) fn error(&self) -> ExecError {
            let limit_ms = self.limit_ms;
            match self.source {
                Source::Server => ExecError::Timeout { limit_ms },
                Source::Client => ExecError::ClientTimeout { limit_ms },
            }
        }
    }

    /// Run `work` stopping at `deadline` (none when `None`), restoring
    /// whatever deadline was active before. The earlier of `deadline` and an
    /// active one applies, so a nested statement cannot clear or extend its
    /// caller's.
    pub(crate) fn with_deadline<R>(deadline: Option<Deadline>, work: impl FnOnce() -> R) -> R {
        let Some(mut deadline) = deadline else {
            return work();
        };
        let previous = DEADLINE.with(|d| d.get());
        if let Some(outer) = previous {
            if outer.at <= deadline.at {
                deadline = outer;
            }
        }
        DEADLINE.with(|d| d.set(Some(deadline)));
        struct Restore(Option<Deadline>);
        impl Drop for Restore {
            fn drop(&mut self) {
                DEADLINE.with(|d| d.set(self.0));
            }
        }
        let _restore = Restore(previous);
        work()
    }

    /// Run `work` with the server's statement timeout `limit` from now (none
    /// when `limit` is `None`); see [`with_deadline`].
    pub(crate) fn with_statement_timeout<R>(
        limit: Option<Duration>,
        work: impl FnOnce() -> R,
    ) -> R {
        with_deadline(limit.map(Deadline::server), work)
    }

    /// Fail with [`ExecError::Timeout`] (or [`ExecError::ClientTimeout`])
    /// once the running statement is past its deadline.
    pub(crate) fn tick() -> ExecResultT<()> {
        let deadline = DEADLINE.with(|d| d.get());
        let watching = WATCHING.with(|w| w.get());
        if deadline.is_none() && !watching {
            return Ok(());
        }
        let ticks = TICKS.with(|t| {
            let n = t.get().wrapping_add(1);
            t.set(n);
            n
        });
        if ticks % TICK_STRIDE != 0 {
            return Ok(());
        }
        if watching && cancelled() {
            return Err(ExecError::Terminated);
        }
        match deadline {
            Some(deadline) if deadline.expired() => Err(deadline.error()),
            _ => Ok(()),
        }
    }

    /// Like [`tick`], but reads the clock on every call: for the few
    /// checkpoints between coarse stages of one statement, where a stride of
    /// ticks may never be reached.
    pub(crate) fn check() -> ExecResultT<()> {
        if WATCHING.with(|w| w.get()) && cancelled() {
            return Err(ExecError::Terminated);
        }
        match DEADLINE.with(|d| d.get()) {
            Some(deadline) if deadline.expired() => Err(deadline.error()),
            _ => Ok(()),
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn check_reads_the_clock_on_every_call() {
            assert!(check().is_ok(), "no deadline, nothing to check");
            let early = with_statement_timeout(Some(Duration::from_secs(60)), check);
            assert!(early.is_ok(), "not yet: {early:?}");
            let err = with_statement_timeout(Some(Duration::from_millis(1)), || {
                std::thread::sleep(Duration::from_millis(5));
                check()
            });
            assert!(
                matches!(err, Err(ExecError::Timeout { limit_ms: 1 })),
                "{err:?}"
            );
            assert!(check().is_ok(), "deadline leaked out of its scope");
            let flag = Arc::new(AtomicBool::new(true));
            let stopped = with_cancel(Some(flag), check);
            assert!(matches!(stopped, Err(ExecError::Terminated)), "{stopped:?}");
        }

        fn spin_until_timeout() -> u64 {
            loop {
                if let Err(ExecError::Timeout { limit_ms }) = tick() {
                    return limit_ms;
                }
            }
        }

        #[test]
        fn tick_is_free_without_a_deadline() {
            for _ in 0..10 * TICK_STRIDE {
                assert!(tick().is_ok());
            }
        }

        #[test]
        fn tick_fails_after_the_deadline_and_the_scope_restores() {
            let limit = with_statement_timeout(Some(Duration::from_millis(5)), spin_until_timeout);
            assert_eq!(limit, 5);
            for _ in 0..10 * TICK_STRIDE {
                assert!(tick().is_ok(), "deadline leaked out of its scope");
            }
        }

        #[test]
        fn a_nested_scope_never_extends_the_outer_deadline() {
            let started = Instant::now();
            with_statement_timeout(Some(Duration::from_millis(5)), || {
                with_statement_timeout(Some(Duration::from_secs(60)), spin_until_timeout)
            });
            assert!(started.elapsed() < Duration::from_secs(5));
        }

        #[test]
        fn tick_stops_once_the_flag_is_set_and_the_scope_restores() {
            let flag = Arc::new(AtomicBool::new(false));
            with_cancel(Some(Arc::clone(&flag)), || {
                for _ in 0..(TICK_STRIDE * 2) {
                    assert!(tick().is_ok(), "not set yet");
                }
                flag.store(true, Ordering::Relaxed);
                let stopped =
                    (0..=TICK_STRIDE).any(|_| matches!(tick(), Err(ExecError::Terminated)));
                assert!(stopped, "a stride of ticks sees the flag");
            });
            for _ in 0..(TICK_STRIDE * 2) {
                assert!(tick().is_ok(), "the flag leaked out of its scope");
            }
        }

        #[test]
        fn cancel_and_deadline_work_together() {
            let flag = Arc::new(AtomicBool::new(false));
            let limit = with_cancel(Some(flag), || {
                with_statement_timeout(Some(Duration::from_millis(5)), spin_until_timeout)
            });
            assert_eq!(limit, 5);
        }

        fn spin_until_error() -> ExecError {
            loop {
                if let Err(e) = tick() {
                    return e;
                }
            }
        }

        #[test]
        fn a_client_deadline_fails_with_the_client_timeout() {
            let deadline = Deadline::client(Duration::from_millis(5), None);
            assert_eq!(deadline.source(), Source::Client);
            let err = with_deadline(Some(deadline), spin_until_error);
            assert!(
                matches!(err, ExecError::ClientTimeout { limit_ms: 5 }),
                "{err:?}"
            );
            assert!(deadline.expired());
            assert_eq!(deadline.remaining(), Duration::ZERO);
        }

        #[test]
        fn the_server_limit_caps_a_longer_client_timeout() {
            let capped = Deadline::client(Duration::from_secs(60), Some(Duration::from_millis(5)));
            assert_eq!(capped.source(), Source::Server);
            assert!(matches!(capped.error(), ExecError::Timeout { limit_ms: 5 }));
            // The client limit is far longer than any delay a loaded test
            // runner puts between two steps (#915), here 6 ms.
            let shorter = Deadline::client(Duration::from_secs(30), Some(Duration::from_secs(60)));
            assert_eq!(shorter.source(), Source::Client);
            assert!(matches!(
                shorter.error(),
                ExecError::ClientTimeout { limit_ms: 30_000 }
            ));
            std::thread::sleep(Duration::from_millis(6));
            assert!(!shorter.expired());
            assert!(shorter.remaining() <= Duration::from_secs(30));
        }

        #[test]
        fn the_earlier_deadline_and_its_source_win() {
            // The client's short limit inside the server's long one…
            let err = with_statement_timeout(Some(Duration::from_secs(60)), || {
                with_deadline(
                    Some(Deadline::client(Duration::from_millis(5), None)),
                    spin_until_error,
                )
            });
            assert!(matches!(err, ExecError::ClientTimeout { .. }), "{err:?}");
            // …and the server's short limit inside the client's long one.
            let err = with_deadline(
                Some(Deadline::client(Duration::from_secs(60), None)),
                || with_statement_timeout(Some(Duration::from_millis(5)), spin_until_error),
            );
            assert!(matches!(err, ExecError::Timeout { limit_ms: 5 }), "{err:?}");
            for _ in 0..10 * TICK_STRIDE {
                assert!(tick().is_ok(), "deadline leaked out of its scope");
            }
        }
    }
}

/// A time limit a caller set for one statement or a whole transaction,
/// counted from when it was made (see
/// [`NativeService::client_deadline`](crate::native_service::NativeService::client_deadline)).
/// Statements run inside [`run`](Self::run) stop once it passes, with
/// [`ExecError::ClientTimeout`], or [`ExecError::Timeout`] when the
/// server's shorter statement timeout capped it.
///
/// ```
/// use std::time::Duration;
/// use drevo::cypher::parser::parse;
/// use drevo::native_service::NativeService;
///
/// let svc = NativeService::in_memory();
/// let deadline = svc.client_deadline(Duration::from_secs(5));
/// let rows = deadline
///     .run(|| svc.execute(&parse("RETURN 1 AS one").unwrap(), Default::default()))
///     .unwrap()
///     .rows;
/// assert_eq!(rows.len(), 1);
/// assert!(!deadline.expired());
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClientDeadline(deadline::Deadline);

impl ClientDeadline {
    /// `limit` from now, capped by `server`, the statement timeout.
    pub(crate) fn starting_now(
        limit: std::time::Duration,
        server: Option<std::time::Duration>,
    ) -> Self {
        Self(deadline::Deadline::client(limit, server))
    }

    /// Run `work` (statements of this caller) stopping when the deadline
    /// passes.
    pub fn run<R>(&self, work: impl FnOnce() -> R) -> R {
        deadline::with_deadline(Some(self.0), work)
    }

    /// Whether the deadline has passed.
    pub fn expired(&self) -> bool {
        self.0.expired()
    }

    /// The error of a statement that ran into the deadline.
    pub fn error(&self) -> ExecError {
        self.0.error()
    }
}

/// One discovered path as `(relationships, nodes-after-source)`, both in
/// traversal order - the shape [`Executor::bfs_shortest_paths`] returns.
type ShortestPath = (Vec<Arc<RelationshipValue>>, Vec<Arc<NodeValue>>);

// ===== Value helpers ========================================================

impl PartialEq for Value {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Null, Self::Null) => true,
            (Self::Bool(a), Self::Bool(b)) => a == b,
            (Self::Integer(a), Self::Integer(b)) => a == b,
            (Self::Float(a), Self::Float(b)) => a == b,
            (Self::Integer(a), Self::Float(b)) | (Self::Float(b), Self::Integer(a)) => {
                (*a as f64) == *b
            }
            (Self::String(a), Self::String(b)) => a == b,
            (Self::List(a), Self::List(b)) => a == b,
            (Self::Map(a), Self::Map(b)) => a == b,
            (Self::Node(a), Self::Node(b)) => a.id == b.id,
            (Self::Relationship(a), Self::Relationship(b)) => a.id == b.id,
            // Two paths are equal when they traverse the same relationships in
            // the same order - the relationship ids fix the node sequence too.
            (Self::Path(a), Self::Path(b)) => {
                a.relationships.len() == b.relationships.len()
                    && a.nodes.first().map(|n| n.id) == b.nodes.first().map(|n| n.id)
                    && a.relationships
                        .iter()
                        .zip(b.relationships.iter())
                        .all(|(x, y)| x.id == y.id)
            }
            (Self::Temporal(a), Self::Temporal(b)) => a == b,
            // A stored date, datetime or duration is its ISO 8601 text: it
            // equals the value it reads as.
            (Self::Temporal(a), Self::String(text)) | (Self::String(text), Self::Temporal(a)) => {
                a.parse_same_kind(text).is_some_and(|b| b == *a)
            }
            _ => false,
        }
    }
}

impl Value {
    /// Human-readable type tag for error messages.
    pub fn type_name(&self) -> &'static str {
        match self {
            Self::Null => "Null",
            Self::Bool(_) => "Boolean",
            Self::Integer(_) => "Integer",
            Self::Float(_) => "Float",
            Self::String(_) => "String",
            Self::List(_) => "List",
            Self::Map(_) => "Map",
            Self::Node(_) => "Node",
            Self::Relationship(_) => "Relationship",
            Self::Path(_) => "Path",
            Self::Temporal(t) => t.type_name(),
        }
    }

    fn as_number(&self) -> Option<f64> {
        match self {
            Self::Integer(i) => Some(*i as f64),
            Self::Float(f) => Some(*f),
            _ => None,
        }
    }

    fn as_string(&self, span: Span) -> ExecResultT<&str> {
        match self {
            Self::String(s) => Ok(s.as_str()),
            other => Err(ExecError::TypeMismatch {
                expected: "String".into(),
                got: other.type_name().into(),
                span,
            }),
        }
    }
}

// ===== JSON <-> Value =======================================================

pub(crate) fn json_to_value(v: &serde_json::Value) -> Value {
    match v {
        serde_json::Value::Null => Value::Null,
        serde_json::Value::Bool(b) => Value::Bool(*b),
        serde_json::Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                Value::Integer(i)
            } else if let Some(f) = n.as_f64() {
                Value::Float(f)
            } else {
                Value::Null
            }
        }
        serde_json::Value::String(s) => Value::String(s.clone()),
        serde_json::Value::Array(a) => Value::List(a.iter().map(json_to_value).collect()),
        serde_json::Value::Object(o) => Value::Map(
            o.iter()
                .map(|(k, v)| (k.clone(), json_to_value(v)))
                .collect(),
        ),
    }
}

/// A stored property value as a Cypher value; a packed list of numbers
/// becomes a list without a JSON list in between.
pub(crate) fn stored_to_value(v: crate::model::ValueRef<'_>) -> Value {
    use drevo_core::model::{Numbers, ValueRef};
    match v {
        ValueRef::Json(v) => json_to_value(v),
        ValueRef::Numbers(Numbers::I32(n)) => {
            Value::List(n.iter().map(|&i| Value::Integer(i64::from(i))).collect())
        }
        ValueRef::Numbers(Numbers::I64(n)) => {
            Value::List(n.iter().map(|&i| Value::Integer(i)).collect())
        }
        ValueRef::Numbers(Numbers::F64(n)) => {
            Value::List(n.iter().map(|&f| Value::Float(f)).collect())
        }
    }
}

pub(crate) fn value_to_json(v: &Value) -> Option<serde_json::Value> {
    Some(match v {
        Value::Null => serde_json::Value::Null,
        Value::Bool(b) => serde_json::Value::Bool(*b),
        Value::Integer(i) => serde_json::Value::Number((*i).into()),
        Value::Float(f) => serde_json::Number::from_f64(*f)
            .map(serde_json::Value::Number)
            .unwrap_or(serde_json::Value::Null),
        Value::String(s) => serde_json::Value::String(s.clone()),
        Value::List(items) => {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                out.push(value_to_json(item)?);
            }
            serde_json::Value::Array(out)
        }
        Value::Map(map) => {
            let mut out = serde_json::Map::with_capacity(map.len());
            for (k, v) in map {
                out.insert(k.clone(), value_to_json(v)?);
            }
            serde_json::Value::Object(out)
        }
        // Nodes, relationships, and paths round-trip as opaque structures -
        // storing a bound graph value into a property map would be a
        // programming error and is rejected by InvalidCreate at the call site.
        Value::Node(_) | Value::Relationship(_) | Value::Path(_) => return None,
        // A property stores a temporal value as its ISO 8601 text.
        Value::Temporal(t) => serde_json::Value::String(t.to_string()),
    })
}

// The `_labels` secondary-label convention - the `SECONDARY_LABELS_KEY` constant
// and the `secondary_labels` parser - was extracted to the `drevo-core` crate
// (Phase 7 slice 5) so the native label index (also moving to core) shares the
// exact same source of truth. Re-exported here so the executor's many
// `SECONDARY_LABELS_KEY` / `secondary_labels(...)` call sites resolve unchanged.
pub(crate) use drevo_core::labels::{secondary_labels, SECONDARY_LABELS_KEY};

/// Whether `patch` gives any field of `stored` a value it does not have.
fn node_patch_changes(stored: &Node, patch: &crate::model::NodePatch) -> bool {
    patch.kind.as_ref().is_some_and(|v| *v != stored.kind)
        || patch.title.as_ref().is_some_and(|v| *v != stored.title)
        || patch.body.as_ref().is_some_and(|v| *v != stored.body)
        || patch
            .body_html
            .as_ref()
            .is_some_and(|v| *v != stored.body_html)
        || patch
            .properties
            .as_ref()
            .is_some_and(|v| *v != stored.properties)
}

/// [`node_patch_changes`] for a relationship.
fn edge_patch_changes(stored: &Edge, patch: &crate::model::EdgePatch) -> bool {
    patch.kind.as_ref().is_some_and(|v| *v != stored.kind)
        || patch
            .weight
            .is_some_and(|v| v.to_bits() != stored.weight.to_bits())
        || patch
            .properties
            .as_ref()
            .is_some_and(|v| *v != stored.properties)
}

pub(crate) fn node_to_value(node: &Node) -> Arc<NodeValue> {
    let mut properties = BTreeMap::new();
    // Surface `title` and `body` as ordinary properties so Cypher code
    // sees a homogeneous map. The user can override either via the
    // inline map; the executor uses these names as aliases when
    // creating nodes. An untitled node has an empty title; a placeholder
    // title older versions stored for one (`__cypher__:…`) is hidden the same
    // way, so `keys(n)` stays Neo4j-shaped and `SET b = properties(a)` never
    // copies it onto b.
    if !node.title.is_empty()
        && !node
            .title
            .starts_with(crate::native_service::SYNTHETIC_TITLE_PREFIX)
    {
        properties.insert("title".to_string(), Value::String(node.title.clone()));
    }
    if !node.body.is_empty() {
        properties.insert("body".to_string(), Value::String(node.body.clone()));
    }
    for (k, v) in node.properties.iter_ref() {
        if k == SECONDARY_LABELS_KEY {
            continue; // surfaced as labels below, never as a user property
        }
        properties.insert(k.to_string(), stored_to_value(v));
    }
    let mut labels = vec![node.kind.clone()];
    labels.extend(secondary_labels(node));
    Arc::new(NodeValue {
        id: node.id,
        uuid: node.uuid,
        labels,
        properties,
    })
}

pub(crate) fn edge_to_value(edge: &Edge) -> Arc<RelationshipValue> {
    let mut properties = BTreeMap::new();
    for (k, v) in edge.properties.iter_ref() {
        properties.insert(k.to_string(), stored_to_value(v));
    }
    Arc::new(RelationshipValue {
        id: edge.id,
        uuid: edge.uuid,
        from_id: edge.from_id,
        to_id: edge.to_id,
        kind: edge.kind.clone(),
        properties,
    })
}

// ===== Named-path accumulation ==============================================
//
// A named pattern (`MATCH p = (a)-->(b)`) binds its variable to an alternating
// node/relationship [`PathValue`]. The matcher records the path incrementally
// under this reserved binding key: [`Executor::match_head`] seeds it with the
// head node, and each matched segment appends the traversed relationship and
// target node. [`Executor::match_named_pattern`] then renames the entry to the
// user's variable. The leading double space makes the key impossible to
// collide with a user-written Cypher identifier.

const PATH_ACCUM_KEY: &str = "  path";

/// Seed the path accumulator in `row` with a single starting node.
fn seed_path(row: &mut Bindings, head: Arc<NodeValue>) {
    row.insert(
        PATH_ACCUM_KEY.to_string(),
        Value::Path(Arc::new(PathValue {
            nodes: vec![head],
            relationships: Vec::new(),
        })),
    );
}

/// Extend the path accumulator in `row` by one hop - relationship `rel`
/// reaching `node`. A no-op when no accumulator is present.
fn extend_path(row: &mut Bindings, rel: Arc<RelationshipValue>, node: Arc<NodeValue>) {
    if let Some(Value::Path(p)) = row.get(PATH_ACCUM_KEY) {
        let mut nodes = p.nodes.clone();
        let mut relationships = p.relationships.clone();
        nodes.push(node);
        relationships.push(rel);
        row.insert(
            PATH_ACCUM_KEY.to_string(),
            Value::Path(Arc::new(PathValue {
                nodes,
                relationships,
            })),
        );
    }
}

/// Extend the path accumulator in `row` by several hops at once - used by the
/// variable-length expander, where `rels[i]` reaches `nodes[i]`. The two
/// slices must be the same length. A no-op when no accumulator is present.
fn extend_path_multi(
    row: &mut Bindings,
    rels: &[Arc<RelationshipValue>],
    nodes: &[Arc<NodeValue>],
) {
    if let Some(Value::Path(p)) = row.get(PATH_ACCUM_KEY) {
        let mut all_nodes = p.nodes.clone();
        let mut all_rels = p.relationships.clone();
        all_nodes.extend(nodes.iter().cloned());
        all_rels.extend(rels.iter().cloned());
        row.insert(
            PATH_ACCUM_KEY.to_string(),
            Value::Path(Arc::new(PathValue {
                nodes: all_nodes,
                relationships: all_rels,
            })),
        );
    }
}

// ===== Relationships bound in one MATCH ======================================
//
// Cypher lets one relationship be bound at most once in the result of one
// `MATCH`, whatever the direction it is traversed in; nodes may repeat. The
// rule spans every relationship of the clause: fixed hops, variable-length
// hops and all its comma-separated patterns. The matcher keeps the ids bound
// so far under this reserved binding key, next to the path accumulator. The
// key is present only while a match with two or more relationship patterns
// runs: without it the helpers below do nothing, so the usual one-hop
// `MATCH` pays nothing.

const USED_RELS_KEY: &str = "  rels";

/// Start recording the relationships `row` binds: none so far.
fn track_used_rels(row: &mut Bindings) {
    row.insert(USED_RELS_KEY.to_string(), Value::List(Vec::new()));
}

/// The ids of the relationships `row` has bound in the running match; empty
/// when nothing is recorded.
fn used_rels(row: &Bindings) -> Vec<u64> {
    match row.get(USED_RELS_KEY) {
        Some(Value::List(ids)) => ids
            .iter()
            .filter_map(|id| match id {
                Value::Integer(id) => Some(*id as u64),
                _ => None,
            })
            .collect(),
        _ => Vec::new(),
    }
}

/// Whether the running match has bound relationship `id` in `row` already.
fn rel_is_used(row: &Bindings, id: u64) -> bool {
    match row.get(USED_RELS_KEY) {
        Some(Value::List(ids)) => ids
            .iter()
            .any(|used| matches!(used, Value::Integer(used) if *used as u64 == id)),
        _ => false,
    }
}

/// Record that `row` binds the relationships `ids`. A no-op when nothing is
/// recorded for the row.
fn mark_rels_used(row: &mut Bindings, ids: impl IntoIterator<Item = u64>) {
    if let Some(Value::List(used)) = row.get_mut(USED_RELS_KEY) {
        used.extend(ids.into_iter().map(|id| Value::Integer(id as i64)));
    }
}

// ===== Public entry point ===================================================

/// Execute a Cypher query over **any** [`GraphEngine`] - the native
/// `drevo-core` engine or the KV `Drevo` - without a KV secondary
/// store (RFC `docs/rfc-native-core.md`, #307, Phase 6).
///
/// Core graph work (node/edge/adjacency CRUD, MATCH, MERGE, SET, DELETE,
/// traversal) runs directly on `engine`. Queries that reach for a KV-only
/// secondary subsystem - full-text search, vector/semantic similarity, recency
/// scans, keyword extraction - fail with [`ExecError::EngineCapability`]
/// because those indexes are not (yet) fed to a non-KV engine.
///
/// # Errors
/// Returns the first [`ExecError`] encountered (see [`execute_on_engine`]).
pub fn execute_on_engine(
    query: &Query,
    engine: &dyn GraphEngine,
    params: HashMap<String, Value>,
) -> ExecResultT<ExecResult> {
    execute_inner(query, engine, &NativeQueryContext::default(), params)
}

/// Like [`execute_on_engine`], but with a native full-text index so
/// `CALL fts.search(...)` is answered on the native engine (RFC
/// `docs/rfc-native-core.md`, #307, Phase 6.3).
///
/// The caller owns the [`NativeFtsIndex`](crate::native_fts::NativeFtsIndex) and
/// is responsible for keeping it synced with the engine's change-feed (call its
/// `sync` before querying for read-your-writes). Other KV-only subsystems
/// (vector/semantic, recency, keyword extraction) still surface
/// [`ExecError::EngineCapability`].
///
/// # Errors
/// Returns the first [`ExecError`] encountered (see [`execute_on_engine`]).
pub fn execute_on_engine_with_fts(
    query: &Query,
    engine: &dyn GraphEngine,
    fts: &crate::native_fts::NativeFtsIndex,
    params: HashMap<String, Value>,
) -> ExecResultT<ExecResult> {
    let ctx = NativeQueryContext {
        fts: Some(fts),
        ..NativeQueryContext::default()
    };
    execute_inner(query, engine, &ctx, params)
}

/// Like [`execute_on_engine`], but with the native secondary indexes so
/// `CALL fts.search(...)`, `MATCH (n:Label)`, and `MATCH (n {key: value})` are
/// all served on the native engine without falling back to a full node scan
/// (RFC `docs/rfc-native-core.md`, #307, Phases 6.6-6.7).
///
/// The caller owns the indexes and is responsible for keeping them synced with
/// the engine's change-feed (call each one's `sync` before querying for
/// read-your-writes). Any may be `None`: a `None` label index means native label
/// scans fall back to `all_nodes`, a `None` property index means inline equality
/// patterns fall back to `all_nodes`, and a `None` FTS index means `fts.search`
/// surfaces [`ExecError::EngineCapability`]. Other KV-only subsystems
/// (vector/semantic, recency, keyword extraction) still surface
/// [`ExecError::EngineCapability`].
///
/// # Errors
/// Returns the first [`ExecError`] encountered (see [`execute_on_engine`]).
pub fn execute_on_engine_with_indexes(
    query: &Query,
    engine: &dyn GraphEngine,
    fts: Option<&crate::native_fts::NativeFtsIndex>,
    labels: Option<&crate::native_label_index::NativeLabelIndex>,
    props: Option<&crate::native_property_index::NativePropertyIndex>,
    params: HashMap<String, Value>,
) -> ExecResultT<ExecResult> {
    let ctx = NativeQueryContext {
        fts,
        labels,
        properties: props,
        ..NativeQueryContext::default()
    };
    execute_inner(query, engine, &ctx, params)
}

/// Like [`execute_on_engine_with_indexes`], additionally supplying a
/// [`NativeValueCache`](crate::native_value_cache::NativeValueCache) so
/// enumeration reuses each unchanged node's cached `NodeValue` projection
/// instead of rebuilding it per query. A hit is validated against the live
/// record with `Arc::ptr_eq`, so a stale (or never-synced) cache can only cost
/// speed, never correctness.
///
/// # Errors
/// Returns the first [`ExecError`] encountered (see [`execute_on_engine`]).
#[allow(clippy::too_many_arguments)]
pub fn execute_on_engine_with_indexes_and_values(
    query: &Query,
    engine: &dyn GraphEngine,
    fts: Option<&crate::native_fts::NativeFtsIndex>,
    labels: Option<&crate::native_label_index::NativeLabelIndex>,
    props: Option<&crate::native_property_index::NativePropertyIndex>,
    values: Option<&crate::native_value_cache::NativeValueCache>,
    params: HashMap<String, Value>,
) -> ExecResultT<ExecResult> {
    let ctx = NativeQueryContext {
        fts,
        labels,
        properties: props,
        values,
        ..NativeQueryContext::default()
    };
    execute_inner(query, engine, &ctx, params)
}

/// A borrowed handle to a server-side text embedder for the native path.
///
/// With the `http` feature this is the real
/// [`TextEmbedder`](crate::embeddings::TextEmbedder); without it the type is
/// uninhabited, so an `Option<QueryEmbedder>` is always `None` and every
/// signature stays feature-free.
#[cfg(feature = "http")]
pub type QueryEmbedder<'a> = &'a std::sync::Arc<dyn crate::embeddings::TextEmbedder>;
/// Feature-off placeholder - uninhabited, so the option is always `None`.
#[cfg(not(feature = "http"))]
pub type QueryEmbedder<'a> = &'a std::convert::Infallible;

/// Everything a non-KV engine can attach to a query: the native index stack
/// plus an optional server-side embedder (RFC #307 - the param-object form of
/// the `execute_on_engine_with_*` family).
#[derive(Default)]
pub struct NativeQueryContext<'a> {
    /// Full-text index (`fts.search`).
    pub fts: Option<&'a crate::native_fts::NativeFtsIndex>,
    /// Relationship full-text index (`fts.searchRelationships`).
    pub fts_rel: Option<&'a crate::native_fts::NativeFtsRelIndex>,
    /// Secondary-label index (`MATCH (n:Label)`).
    pub labels: Option<&'a crate::native_label_index::NativeLabelIndex>,
    /// Property-equality index (`MATCH (n {key: value})`).
    pub properties: Option<&'a crate::native_property_index::NativePropertyIndex>,
    /// Opt-in nested-path index (`WHERE n.meta.author = …`, issue #578).
    pub paths: Option<&'a crate::native_path_index::NativePathIndex>,
    /// Opt-in trigram text index (`WHERE n.title CONTAINS …`, issue #589).
    pub texts: Option<&'a crate::native_text_index::NativeTextIndex>,
    /// Opt-in point index (`drevo.spatial.nearest`, issue #764).
    pub points: Option<&'a crate::native_point_index::NativePointIndex>,
    /// `NodeValue` projection cache.
    pub values: Option<&'a crate::native_value_cache::NativeValueCache>,
    /// Server-side text embedder - lets `drevo.semantic.embed` /
    /// `drevo.semantic.query` / `drevo.semantic.queryRel` run without a KV
    /// secondary store.
    pub embedder: Option<QueryEmbedder<'a>>,
    /// The reranker of hybrid-search candidates (#900), used when a search's
    /// config asks for `rerank`.
    pub reranker: Option<&'a std::sync::Arc<dyn crate::rerank::Reranker>>,
    /// The native semantic control plane - lets `drevo.semantic.register` /
    /// `.registerRel` / `.status` manage the native registry without a KV
    /// secondary (issue #447).
    pub semantic: Option<&'a crate::native_service::NativeService>,
    /// The statement runs inside an explicit transaction (Bolt `BEGIN`,
    /// drevo-py `Transaction`): procedures that act outside it, such as
    /// `drevo.tx.commitPrepared`, are refused with
    /// [`ExecError::ForbiddenInTransaction`].
    pub in_transaction: bool,
    /// The transaction the statement runs in, with its graph. The full-text
    /// indexes cover committed data only, so every full-text search is
    /// completed with what this transaction has changed so far
    /// ([`NativeGraph::tx_changes`](crate::native::NativeGraph::tx_changes)):
    /// a statement finds what it, or an earlier statement of its
    /// transaction, wrote. Without one, a full-text search after the
    /// statement has written fails with [`ExecError::IndexBehindWrites`].
    pub tx: Option<(&'a crate::native::NativeGraph, crate::native::NativeTxId)>,
    /// Inside an explicit transaction, the nodes it wrote in earlier
    /// statements, when the label / property / path / text indexes are given
    /// for it: they describe the committed graph, which is the transaction's
    /// snapshot except for these nodes, so every index lookup is completed
    /// with them.
    pub tx_written: Option<&'a std::collections::HashSet<u64>>,
    /// The signed-in user's privileges and the database the statement runs
    /// in (#636); `None` checks nothing.
    pub restriction: Option<Restriction<'a>>,
    /// What the client allows the statement to do (#825): with
    /// [`Access::Read`] a write, a schema change, a procedure not in
    /// [`READ_PROCEDURES`] and embedding text are refused with
    /// [`ExecError::AccessMode`].
    pub access: Access,
}

/// What a statement may do: everything (`Write`, the default) or only read
/// (`Read`), as a client asks with Bolt's `mode: "r"` or `POST /cypher`'s
/// `access: "read"` (#825).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Access {
    /// Read, write and call any procedure the user may call.
    #[default]
    Write,
    /// Read only: no write, no schema change, no procedure with effects
    /// outside the transaction.
    Read,
}

/// The procedures a READ session or transaction may call (#825): they read
/// the graph or the server's state and act on nothing outside the
/// transaction. Every other procedure - one that writes, changes the schema,
/// calls a chat model, posts events, changes triggers, sequences, prepared
/// transactions or connections - is refused, and so is any procedure added
/// later until it is listed here. A listed procedure that would embed text
/// through the embedding service is refused when it tries to.
pub const READ_PROCEDURES: &[&str] = &[
    "apoc.trigger.list",
    "db.index.fulltext.queryNodes",
    "db.index.vector.queryNodes",
    "db.index.vector.queryRelationships",
    "db.labels",
    "db.propertyKeys",
    "db.relationshipTypes",
    "db.schema.nodeTypeProperties",
    "db.schema.relTypeProperties",
    "db.schema.visualization",
    "db.showConstraints",
    "db.showIndexes",
    "dbms.components",
    "dbms.listConnections",
    "dbms.showFunctions",
    "dbms.showProcedures",
    "dbms.showTransactions",
    "drevo.betweenness",
    "drevo.closeness",
    "drevo.community.of",
    "drevo.community.query",
    "drevo.community.stale",
    "drevo.embed.fastrp",
    "drevo.engine.status",
    "drevo.entity.aliases",
    "drevo.entity.candidates",
    "drevo.extract.chunks",
    "drevo.extract.status",
    "drevo.graph.expand",
    "drevo.indexes.secondary",
    "drevo.info",
    "drevo.ingest.errors",
    "drevo.ingest.list",
    "drevo.ingest.status",
    "drevo.linkprediction.score",
    "drevo.linkprediction.top",
    "drevo.louvain",
    "drevo.memory.evidence",
    "drevo.memory.factsAt",
    "drevo.memory.getConversation",
    "drevo.memory.recall",
    "drevo.memory.recallSemantic",
    "drevo.memory.recallVector",
    "drevo.pagerank",
    "drevo.pagerank.personalized",
    "drevo.path.reachable",
    "drevo.path.timetable",
    "drevo.path.weighted",
    "drevo.rag.evaluate",
    "drevo.rag.evaluateSummary",
    "drevo.rag.explain",
    "drevo.rag.replay",
    "drevo.rag.retrieve",
    "drevo.rag.traces",
    "drevo.ricciCurvature",
    "drevo.scc",
    "drevo.search.hybrid",
    "drevo.search.hybridRelationships",
    "drevo.semantic.info",
    "drevo.semantic.query",
    "drevo.semantic.queryRel",
    "drevo.semantic.status",
    "drevo.sequence.list",
    "drevo.similarity.neighbours",
    "drevo.spatial.nearest",
    "drevo.stableMatching",
    "drevo.storage.ids",
    "drevo.text.fuzzy",
    "drevo.triangles",
    "drevo.tx.listPrepared",
    "drevo.vector.query",
    "drevo.wcc",
    "fts.search",
    "fts.searchRelationships",
];

/// Why a READ session may not run `query`, checked before it runs: the first
/// clause that writes or changes the schema, or the first procedure not in
/// [`READ_PROCEDURES`], in any `UNION` arm. `None` when the statement only
/// reads.
#[must_use]
pub fn read_access_refusal(query: &Query) -> Option<String> {
    for clause in query.clauses_deep() {
        let refused = match clause {
            Clause::Create(_) => Some("write to the graph (CREATE)".to_string()),
            Clause::Merge(_) => Some("write to the graph (MERGE)".to_string()),
            Clause::Set(_) => Some("write to the graph (SET)".to_string()),
            Clause::Remove(_) => Some("write to the graph (REMOVE)".to_string()),
            Clause::Delete(_) => Some("write to the graph (DELETE)".to_string()),
            Clause::Foreach(_) => Some("write to the graph (FOREACH)".to_string()),
            Clause::CreateVectorIndex(_)
            | Clause::CreatePathIndex(_)
            | Clause::DropIndex(_)
            | Clause::CreateConstraint(_)
            | Clause::DropConstraint(_)
            | Clause::SchemaNoop(_) => Some("change the schema".to_string()),
            Clause::Call(call) => {
                let name = call.name.join(".");
                (!READ_PROCEDURES.contains(&name.as_str())).then(|| refused_procedure(&name))
            }
            // The clauses of its body are in `clauses_deep` themselves, and
            // so are those of a `PROFILE`; an `EXPLAIN` runs none.
            Clause::CallSubquery(_)
            | Clause::Explain(_)
            | Clause::Match(_)
            | Clause::With(_)
            | Clause::Return(_)
            | Clause::Unwind(_)
            | Clause::Search(_) => None,
        };
        if let Some(what) = refused {
            return Some(read_refusal(&what));
        }
    }
    None
}

#[cfg(test)]
mod read_procedures_tests {
    use super::*;

    /// Every function validation accepts is handled where it is evaluated.
    #[test]
    fn every_listed_function_is_handled() {
        let span = Span {
            start: 0,
            end: 0,
            line: 0,
            column: 0,
        };
        for name in SCALAR_FUNCTIONS {
            let lower = name.to_ascii_lowercase();
            assert!(is_builtin_scalar_function(&lower), "{name}");
            // With no arguments a function may refuse them, but `call_scalar`
            // must know it.
            if let Err(ExecError::Unsupported { feature, .. }) = call_scalar(&lower, vec![], span) {
                panic!("`{name}` is listed and not handled: {feature}");
            }
        }
        for name in STORE_FUNCTIONS {
            let parts: Vec<String> = name.split('.').map(str::to_string).collect();
            assert!(is_scalar_function_name(&parts), "{name}");
        }
        for name in AGGREGATIONS {
            assert!(is_aggregation_name(&[(*name).to_string()]), "{name}");
            assert!(is_aggregation_name(&[name.to_uppercase()]), "{name}");
        }
        let all = SCALAR_FUNCTIONS
            .iter()
            .chain(STORE_FUNCTIONS)
            .chain(AGGREGATIONS);
        let mut lowered: Vec<String> = all.map(|name| name.to_ascii_lowercase()).collect();
        let total = lowered.len();
        lowered.sort();
        lowered.dedup();
        assert_eq!(lowered.len(), total, "each function is listed once");
    }

    /// Every quoted dotted name in the executor's sources that is a
    /// procedure must be in `PROCEDURE_NAMES`, so `SHOW PROCEDURES` cannot
    /// miss a procedure added later.
    #[test]
    fn show_procedures_lists_every_procedure_the_executor_knows() {
        let sources = [
            include_str!("executor.rs"),
            include_str!("executor/community_procs.rs"),
            include_str!("executor/entity_procs.rs"),
            include_str!("executor/extract_procs.rs"),
            include_str!("executor/ingest_procs.rs"),
            include_str!("executor/rag_eval_procs.rs"),
            include_str!("executor/schema_procs.rs"),
        ];
        let mut missing: Vec<&str> = Vec::new();
        for source in sources {
            // Every piece between two quotes: code between two literals
            // is not a dotted name, so nothing but names passes below.
            for quoted in source.split('"') {
                let dotted = quoted.contains('.')
                    && quoted
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '_');
                if dotted
                    && procedure_columns(quoted).is_some()
                    && !PROCEDURE_NAMES.contains(&quoted)
                    && !missing.contains(&quoted)
                {
                    missing.push(quoted);
                }
            }
        }
        missing.sort_unstable();
        assert!(
            missing.is_empty(),
            "add to PROCEDURE_NAMES:\n{}",
            missing
                .iter()
                .map(|name| format!("    \"{name}\","))
                .collect::<Vec<_>>()
                .join("\n")
        );
        for name in PROCEDURE_NAMES {
            assert!(
                procedure_columns(name).is_some() || cfg!(not(feature = "http")),
                "PROCEDURE_NAMES lists `{name}`, which is not a procedure"
            );
        }
        let mut sorted = PROCEDURE_NAMES.to_vec();
        sorted.sort_unstable();
        sorted.dedup();
        assert_eq!(sorted, PROCEDURE_NAMES, "sorted, each name once");
    }

    #[test]
    fn every_read_procedure_is_a_procedure_and_listed_once() {
        for name in READ_PROCEDURES {
            assert!(
                procedure_columns(name).is_some(),
                "READ_PROCEDURES lists `{name}`, which is not a procedure"
            );
        }
        let mut sorted = READ_PROCEDURES.to_vec();
        sorted.sort_unstable();
        sorted.dedup();
        assert_eq!(
            sorted, READ_PROCEDURES,
            "keep the list sorted and without repeats"
        );
    }

    #[test]
    fn writing_procedures_are_not_read_procedures() {
        for name in [
            "drevo.memory.addMessage",
            "drevo.rag.context",
            "drevo.extract.entities",
            "drevo.extract.ingest",
            "drevo.semantic.embed",
            "drevo.semantic.register",
            "drevo.events.post",
            "apoc.trigger.install",
            "drevo.sequence.create",
            "drevo.tx.prepare",
            "dbms.killConnections",
            "dbms.terminateTransactions",
            "drevo.cypher.fromText",
            "drevo.community.summarize",
            "drevo.entity.merge",
            "drevo.entity.reject",
            "drevo.entity.fit",
            "drevo.rag.fitScope",
            "drevo.embed.fastrp.write",
            "drevo.ingest.submit",
        ] {
            assert!(!READ_PROCEDURES.contains(&name), "{name}");
        }
    }
}

/// The message of an [`ExecError::AccessMode`]: the session may not `what`.
fn read_refusal(what: &str) -> String {
    format!("a READ session or transaction may not {what}; open it for writing to do so")
}

fn refused_procedure(name: &str) -> String {
    format!("call `{name}`, which writes or acts outside the transaction")
}

/// Who runs a statement, and where: the session's
/// [`SecurityContext`](drevo_auth::privileges::SecurityContext) and the name
/// of the database the statement runs in.
#[derive(Clone, Copy)]
pub struct Restriction<'a> {
    /// The user's compiled privileges.
    pub context: &'a drevo_auth::privileges::SecurityContext,
    /// The database the statement runs in.
    pub database: &'a str,
}

impl Restriction<'_> {
    /// Whether every write to this database's graph is allowed, so writes
    /// need no checks.
    #[must_use]
    pub fn writes_everything(&self) -> bool {
        self.context.writes_everything(self.database)
    }
}

/// Every label, relationship type and property key a database holds, or has
/// held since it was opened: the names `NAME MANAGEMENT` governs. As with
/// Neo4j's tokens, a name stays known after the last element that used it is
/// gone (until the database is opened again).
#[derive(Debug, Default, Clone)]
pub struct KnownNames {
    labels: HashSet<String>,
    rel_types: HashSet<String>,
    property_keys: HashSet<String>,
}

/// The kind of name a write may bring into a database.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum NameKind {
    Label,
    RelationshipType,
    PropertyKey,
}

impl NameKind {
    fn noun(self) -> &'static str {
        match self {
            Self::Label => "label",
            Self::RelationshipType => "relationship type",
            Self::PropertyKey => "property key",
        }
    }
}

impl KnownNames {
    /// The names of every node and relationship in `engine`.
    ///
    /// # Errors
    ///
    /// A storage error while reading the graph.
    pub(crate) fn scan(engine: &dyn GraphEngine) -> Result<Self, DrevoError> {
        let mut names = Self::default();
        for node in engine.all_nodes()? {
            names.add_node(&node);
        }
        for edge in engine.all_edges()? {
            names.add_edge(&edge);
        }
        Ok(names)
    }

    /// Add the names a change brings in.
    pub(crate) fn add_op(&mut self, op: &crate::native::WalOp) {
        use crate::native::WalOp;
        match op {
            WalOp::UpsertNode(node) => self.add_node(node),
            WalOp::UpsertEdge(edge) => self.add_edge(edge),
            WalOp::Prepare { ops, .. } => ops.iter().for_each(|op| self.add_op(op)),
            _ => {}
        }
    }

    fn add_node(&mut self, node: &Node) {
        for label in node_labels_from_storage(node) {
            self.labels.insert(label);
        }
        for key in node_to_value(node).properties.keys() {
            if !self.property_keys.contains(key) {
                self.property_keys.insert(key.clone());
            }
        }
    }

    fn add_edge(&mut self, edge: &Edge) {
        if !self.rel_types.contains(&edge.kind) {
            self.rel_types.insert(edge.kind.clone());
        }
        for key in edge_to_value(edge).properties.keys() {
            if !self.property_keys.contains(key) {
                self.property_keys.insert(key.clone());
            }
        }
    }

    pub(crate) fn contains(&self, kind: NameKind, name: &str) -> bool {
        match kind {
            NameKind::Label => self.labels.contains(name),
            NameKind::RelationshipType => self.rel_types.contains(name),
            NameKind::PropertyKey => self.property_keys.contains(name),
        }
    }
}

/// Execute over any engine with a [`NativeQueryContext`] attached - the
/// durable-native serving entry (RFC #307 Phase 4/7).
///
/// # Errors
/// Returns the first [`ExecError`] encountered (see [`execute_on_engine`]).
pub fn execute_on_engine_with_context(
    query: &Query,
    engine: &dyn GraphEngine,
    ctx: &NativeQueryContext<'_>,
    params: HashMap<String, Value>,
) -> ExecResultT<ExecResult> {
    // A database without `ACCESS` cannot be used at all (#636).
    if let Some(r) = ctx.restriction {
        if !r.context.can_access(r.database) {
            return Err(ExecError::Forbidden {
                message: format!("access to database '{}' is not allowed", r.database),
            });
        }
    }
    // A READ statement that writes is refused before anything runs (#825).
    if ctx.access == Access::Read {
        if let Some(message) = read_access_refusal(query) {
            return Err(ExecError::AccessMode { message });
        }
    }
    execute_inner(query, engine, ctx, params)
}

fn execute_inner(
    query: &Query,
    engine: &dyn GraphEngine,
    ctx: &NativeQueryContext<'_>,
    params: HashMap<String, Value>,
) -> ExecResultT<ExecResult> {
    // Fast path - a query with no `UNION` is a single arm, executed
    // directly with no row combination.
    if query.parts.len() == 1 {
        return execute_single(&query.parts[0].query, engine, ctx, params);
    }

    // Multi-arm `UNION`. The parser guarantees `parts[i].union` is
    // `Some` for every `i > 0` and the *kind that joins arm `i-1` to arm
    // `i`*. A query must not mix `UNION` and `UNION ALL`, so collapse the
    // joining kinds into a single agreed kind (or reject the mix).
    let distinct = matches!(union_kind(query)?, Some(UnionKind::Distinct));

    // Execute every arm independently and concatenate the rows in arm
    // order. Every arm must project the same column names in the same
    // order; stats accumulate across all arms.
    let mut columns: Option<Vec<String>> = None;
    let mut rows: Vec<Vec<Value>> = Vec::new();
    let mut stats = ExecStats::default();
    for part in &query.parts {
        let arm = execute_single(&part.query, engine, ctx, params.clone())?;
        match &columns {
            None => columns = Some(arm.columns),
            Some(expected) if *expected != arm.columns => {
                return Err(ExecError::UnionMismatch {
                    message: format!(
                        "all arms of a UNION must return the same columns - \
                         expected {expected:?}, this arm returns {:?}",
                        arm.columns
                    ),
                    span: first_clause_span(&part.query.clauses),
                });
            }
            Some(_) => {}
        }
        rows.extend(arm.rows);
        stats = add_stats(stats, arm.stats);
    }

    if distinct {
        dedup_rows(&mut rows);
    }

    Ok(ExecResult {
        columns: columns.unwrap_or_default(),
        rows,
        stats,
    })
}

/// The start of a `PROFILE` measurement; nothing where there is no clock.
#[cfg(not(target_arch = "wasm32"))]
fn profile_clock() -> std::time::Instant {
    std::time::Instant::now()
}

#[cfg(target_arch = "wasm32")]
fn profile_clock() {}

/// Milliseconds since [`profile_clock`], to the microsecond; `null` where
/// there is no clock.
#[cfg(not(target_arch = "wasm32"))]
fn profile_elapsed_ms(started: std::time::Instant) -> Value {
    Value::Float((started.elapsed().as_micros() as f64) / 1000.0)
}

#[cfg(target_arch = "wasm32")]
fn profile_elapsed_ms((): ()) -> Value {
    Value::Null
}

/// The one kind of `UNION` that joins the arms of `query`: `None` for a
/// single arm, an error when `UNION` and `UNION ALL` are mixed.
fn union_kind(query: &Query) -> ExecResultT<Option<UnionKind>> {
    let mut kind: Option<UnionKind> = None;
    for part in query.parts.iter().skip(1) {
        // The parser guarantees `union` is `Some` for every arm after the
        // first; a `None` would be a parser bug, so skip it rather than
        // panic (no `unwrap`/`expect` in library code).
        let Some(this) = part.union else { continue };
        match kind {
            None => kind = Some(this),
            Some(prev) if prev != this => {
                return Err(ExecError::UnionMismatch {
                    message: "a query cannot mix UNION and UNION ALL: \
                              use one or the other for every arm"
                        .into(),
                    span: first_clause_span(&part.query.clauses),
                });
            }
            Some(_) => {}
        }
    }
    Ok(kind)
}

/// The count pushdown (RFC `docs/rfc-native-core.md` #307): recognise
/// exactly `MATCH (n)` / `MATCH (n:Label)` followed by a single
/// non-`DISTINCT` `RETURN count(*)` (or `count(n)` of the matched, never
/// `NULL`, node) - with no `OPTIONAL`, no `WHERE`, no inline properties, no
/// relationship legs, and no `ORDER BY` / `SKIP` / `LIMIT` - and answer it
/// from cardinalities instead of enumerating the graph.
///
/// Anything the detector does not recognise returns `Ok(None)` and takes
/// the ordinary path, so the pushdown can only change speed, never
/// semantics (cross-engine parity is pinned by the differential corpus).
///
/// The unlabelled form is answered by
/// [`GraphEngine::count_nodes`] on **any** engine. The labelled form needs
/// the full label semantics - primary kind **or** secondary `_labels` - so
/// it is answered only when a [`crate::native_label_index::NativeLabelIndex`]
/// is present (kind-bucket cardinality plus the index's extra ids,
/// deduplicated); the KV path has no complete label index and keeps its
/// ordinary scan.
fn try_count_pushdown(
    single: &SingleQuery,
    engine: &dyn GraphEngine,
    native_labels: Option<&crate::native_label_index::NativeLabelIndex>,
) -> ExecResultT<Option<ExecResult>> {
    let [Clause::Match(m), Clause::Return(r)] = single.clauses.as_slice() else {
        return Ok(None);
    };
    if m.optional || m.where_clause.is_some() || m.patterns.len() != 1 {
        return Ok(None);
    }
    let pattern = &m.patterns[0];
    if pattern.variable.is_some() || pattern.shortest.is_some() || !pattern.path.tail.is_empty() {
        return Ok(None);
    }
    let node = &pattern.path.head;
    // A label expression (#572) is not a single label count.
    if node.properties.is_some()
        || node.labels.len() > 1
        || node.label_expr.is_some()
        || node.predicate.is_some()
    {
        return Ok(None);
    }
    if r.distinct || !r.order_by.is_empty() || r.skip.is_some() || r.limit.is_some() {
        return Ok(None);
    }
    let [ProjectionItem::Expression { expr, alias, text }] = r.items.as_slice() else {
        return Ok(None);
    };
    let Expression::FunctionCall {
        name,
        distinct,
        args,
        ..
    } = expr
    else {
        return Ok(None);
    };
    if *distinct || name.len() != 1 || !name[0].eq_ignore_ascii_case("count") || args.len() != 1 {
        return Ok(None);
    }
    match &args[0] {
        // `count(*)`, or `count(n)` of the matched node - which a
        // non-OPTIONAL match never binds to NULL, so the two agree.
        Expression::Star(_) => {}
        Expression::Variable(v, _) if Some(v) == node.variable.as_ref() => {}
        _ => return Ok(None),
    }

    let count = match node.labels.first() {
        None => engine.count_nodes()?,
        Some(label) => {
            let Some(label_idx) = native_labels else {
                return Ok(None);
            };
            // Exact union: nodes whose primary kind is the label, plus the
            // index's secondary-label carriers that do not already have it
            // as their kind.
            let mut count = engine.count_nodes_by_kind(label)?;
            for id in label_idx.node_ids(label) {
                if let Some(carrier) = engine.get_node(id)? {
                    if carrier.kind != *label {
                        count += 1;
                    }
                }
            }
            count
        }
    };
    let column = alias.clone().unwrap_or_else(|| column_name(expr, text));
    Ok(Some(ExecResult {
        columns: vec![column],
        rows: vec![vec![Value::Integer(count as i64)]],
        stats: ExecStats::default(),
    }))
}

/// Execute one `UNION`-free arm against a fresh executor over the given engine
/// (and its optional native index stack).
fn execute_single(
    single: &SingleQuery,
    engine: &dyn GraphEngine,
    ctx: &NativeQueryContext<'_>,
    params: HashMap<String, Value>,
) -> ExecResultT<ExecResult> {
    // Upfront sweep - surface unsupported constructs before any side
    // effects run, so a query that would eventually fail on a varlen
    // path or a function call gets the deterministic error even when
    // the underlying graph is empty.
    validate_clauses_supported(&single.clauses)?;

    // Count pushdown (RFC #307): a bare `MATCH (n[:L]) RETURN count(*)`
    // needs no enumeration, no projection, and no row machinery - answer it
    // from the engine's cardinality (and the label index's) directly.
    // Not for a user who may not see everything: the count would include
    // what they cannot see (#636).
    let reads_everything = ctx
        .restriction
        .is_none_or(|r| r.context.reads_everything(r.database));
    if reads_everything {
        // The label count needs the index to describe the engine exactly.
        let labels = ctx
            .labels
            .filter(|_| ctx.tx_written.is_none_or(|w| w.is_empty()));
        if let Some(result) = try_count_pushdown(single, engine, labels)? {
            return Ok(result);
        }
    }

    let mut executor = Executor::new(engine, ctx, params);

    executor.run_clauses(&single.clauses)?;

    // A query that ends in `CALL … YIELD …` (or `SHOW … [YIELD …] [WHERE …]`)
    // returns the yielded columns, as in Neo4j.
    if let Some(Clause::Call(c)) = single.clauses.last() {
        executor.project_trailing_yield(c);
    }

    // The trailing RETURN (if any) populated `result_rows`; if no
    // RETURN was present, we hand back an empty rowset with the stats.
    Ok(executor.take_result())
}

/// Sum two [`ExecStats`] field-by-field - used to aggregate the mutation
/// counters of every arm of a `UNION` into one summary.
fn add_stats(a: ExecStats, b: ExecStats) -> ExecStats {
    ExecStats {
        nodes_created: a.nodes_created + b.nodes_created,
        relationships_created: a.relationships_created + b.relationships_created,
        properties_set: a.properties_set + b.properties_set,
        nodes_deleted: a.nodes_deleted + b.nodes_deleted,
        relationships_deleted: a.relationships_deleted + b.relationships_deleted,
        labels_added: a.labels_added + b.labels_added,
        labels_removed: a.labels_removed + b.labels_removed,
    }
}

/// Check the clauses of one single query (a statement, a `UNION` arm or
/// the body of a subquery) before any of them runs.
fn validate_clauses_supported(clauses: &[Clause]) -> ExecResultT<()> {
    for clause in clauses {
        validate_clause_supported(clause)?;
    }
    // The rows a subquery returns have to go somewhere.
    if let Some(Clause::CallSubquery(sub)) = clauses.last() {
        if subquery_returns(&sub.body) {
            return Err(ExecError::Unsupported {
                feature: "a query that ends with a CALL { ... } subquery returning rows \
                          (write a RETURN after it)"
                    .into(),
                span: sub.span,
            });
        }
    }
    Ok(())
}

/// Whether the body of a subquery ends with `RETURN`: its rows are then
/// joined to the outer row. A body that does not runs for its writes.
fn subquery_returns(body: &Query) -> bool {
    body.parts
        .iter()
        .any(|part| matches!(part.query.clauses.last(), Some(Clause::Return(_))))
}

/// Check a `CALL { ... }` subquery before it runs.
fn validate_subquery_supported(sub: &CallSubquery) -> ExecResultT<()> {
    if sub.in_transactions {
        return Err(ExecError::Unsupported {
            feature: "CALL { ... } IN TRANSACTIONS".into(),
            span: sub.span,
        });
    }
    union_kind(&sub.body)?;
    let returns = subquery_returns(&sub.body);
    for part in &sub.body.parts {
        let clauses = &part.query.clauses;
        if returns != matches!(clauses.last(), Some(Clause::Return(_))) {
            return Err(ExecError::UnionMismatch {
                message: "every arm of a UNION in a CALL { ... } subquery must end with RETURN, \
                          or none"
                    .into(),
                span: first_clause_span(clauses),
            });
        }
        for clause in clauses {
            if matches!(
                clause,
                Clause::CreateVectorIndex(_)
                    | Clause::CreatePathIndex(_)
                    | Clause::DropIndex(_)
                    | Clause::CreateConstraint(_)
                    | Clause::DropConstraint(_)
                    | Clause::SchemaNoop(_)
            ) {
                return Err(ExecError::Unsupported {
                    feature: "a schema command inside a CALL { ... } subquery".into(),
                    span: first_clause_span(std::slice::from_ref(clause)),
                });
            }
        }
        validate_clauses_supported(clauses)?;
    }
    Ok(())
}

fn validate_clause_supported(clause: &Clause) -> ExecResultT<()> {
    match clause {
        Clause::CallSubquery(sub) => validate_subquery_supported(sub)?,
        Clause::Explain(explain) => {
            union_kind(&explain.query)?;
            for part in &explain.query.parts {
                validate_clauses_supported(&part.query.clauses)?;
            }
            // Nothing runs under EXPLAIN, so a variable no clause bound is
            // looked for here; under PROFILE the run itself reports it.
            if !explain.profile {
                if let Some((name, span)) = crate::cypher::scope::unbound_variable(&explain.query) {
                    return Err(ExecError::UnboundVariable { name, span });
                }
            }
        }
        Clause::Match(m) => {
            if let Some(expr) = &m.where_clause {
                validate_expr_supported(expr)?;
            }
            for pattern in &m.patterns {
                validate_shortest_supported(pattern)?;
                validate_path_supported(&pattern.path, /*creating=*/ false)?;
            }
        }
        Clause::Create(c) => {
            for pattern in &c.patterns {
                validate_path_supported(&pattern.path, /*creating=*/ true)?;
            }
        }
        Clause::Return(r) => {
            for item in &r.items {
                if let ProjectionItem::Expression { expr, .. } = item {
                    validate_expr_supported_in_projection(expr)?;
                }
            }
            validate_order_by_supported(&r.order_by, &r.items)?;
            if let Some(e) = &r.skip {
                validate_expr_supported(e)?;
            }
            if let Some(e) = &r.limit {
                validate_expr_supported(e)?;
            }
        }
        Clause::Merge(m) => {
            validate_path_supported(&m.pattern.path, /*creating=*/ true)?;
            for item in m.on_create.iter().chain(m.on_match.iter()) {
                validate_set_item_supported(item)?;
            }
        }
        Clause::Delete(d) => {
            for target in &d.targets {
                validate_expr_supported(target)?;
            }
        }
        Clause::Set(s) => {
            for item in &s.items {
                validate_set_item_supported(item)?;
            }
        }
        Clause::Remove(r) => {
            for item in &r.items {
                match item {
                    crate::cypher::ast::RemoveItem::Property(expr) => {
                        validate_expr_supported(expr)?
                    }
                    crate::cypher::ast::RemoveItem::Labels { target, .. } => {
                        validate_expr_supported(target)?;
                    }
                }
            }
        }
        Clause::With(w) => {
            for item in &w.items {
                match item {
                    ProjectionItem::Star => {}
                    ProjectionItem::Expression { expr, alias, .. } => {
                        // Cypher requires an alias for every projection
                        // in WITH that isn't a bare variable - otherwise
                        // the projected column has no name downstream
                        // clauses can reference.
                        if alias.is_none() && !matches!(expr, Expression::Variable(..)) {
                            return Err(ExecError::InvalidMutation(
                                "WITH projection requires an alias for non-variable expression (use `expr AS name`)".into(),
                            ));
                        }
                        validate_expr_supported_in_projection(expr)?;
                    }
                }
            }
            validate_order_by_supported(&w.order_by, &w.items)?;
            if let Some(e) = &w.skip {
                validate_expr_supported(e)?;
            }
            if let Some(e) = &w.limit {
                validate_expr_supported(e)?;
            }
            if let Some(e) = &w.where_clause {
                validate_expr_supported(e)?;
            }
        }
        Clause::Unwind(u) => {
            validate_expr_supported(&u.expression)?;
        }
        Clause::Foreach(f) => {
            validate_expr_supported(&f.list)?;
            for inner in &f.clauses {
                validate_clause_supported(inner)?;
            }
        }
        Clause::Call(c) => {
            for arg in &c.args {
                validate_expr_supported(arg)?;
            }
            // Resolve the procedure upfront so an unknown name, wrong
            // arity, or a `YIELD` of a non-existent column is reported
            // deterministically before any side effects run - even on an
            // empty graph.
            let name = c.name.join(".");
            let columns =
                procedure_columns(&name).ok_or_else(|| ExecError::InvalidProcedureCall {
                    name: name.clone(),
                    message: "no such procedure - built-in procedures are \
                          db.labels, db.relationshipTypes, db.propertyKeys, \
                          drevo.vector.query, drevo.semantic.query, \
                          drevo.semantic.embed, \
                          drevo.semantic.reindex, drevo.semantic.register, \
                          drevo.semantic.status, drevo.semantic.info, \
                          drevo.info, \
                          drevo.tx.prepare, drevo.tx.commitPrepared, \
                          drevo.tx.rollbackPrepared, drevo.tx.listPrepared, \
                          drevo.tx.heuristicRollback, \
                          drevo.storage.ids, drevo.storage.vacuum, \
                          drevo.semantic.registerRel, drevo.semantic.queryRel, \
                          drevo.semantic.reindexRel, drevo.cypher.fromText, \
                          db.index.vector.queryNodes, db.index.fulltext.queryNodes, \
                          db.index.vector.queryRelationships, \
                          db.showIndexes (SHOW INDEXES), db.showConstraints (SHOW CONSTRAINTS), \
                          drevo.memory.recall, drevo.memory.recallVector, \
                          drevo.memory.recallSemantic, drevo.memory.getConversation, \
                          drevo.memory.addMessage, drevo.memory.recordReasoning, \
                          drevo.memory.rememberEntity, drevo.memory.assertFact, \
                          drevo.memory.retractFact, drevo.memory.factsAt, \
                          drevo.memory.addSource, drevo.memory.addChunks, \
                          drevo.memory.evidence, \
                          drevo.events.post, \
                          apoc.trigger.install, apoc.trigger.list, apoc.trigger.drop, \
                          apoc.trigger.dropAll, apoc.trigger.stop, apoc.trigger.start, \
                          drevo.sequence.create, drevo.sequence.drop, drevo.sequence.list, \
                          drevo.indexes.secondary, drevo.indexes.setSecondary, \
                          fts.search, fts.searchRelationships, \
                          drevo.search.hybrid, drevo.search.hybridRelationships, \
                          drevo.graph.expand, drevo.rag.retrieve, drevo.rag.context, \
                          drevo.entity.candidates, drevo.entity.merge, drevo.entity.aliases, \
                          drevo.entity.reject, drevo.entity.fit, \
                          drevo.similarity.neighbours, drevo.linkprediction.score, \
                          drevo.linkprediction.top, \
                          drevo.embed.fastrp, drevo.embed.fastrp.write, \
                          drevo.rag.traces, drevo.rag.explain, drevo.rag.replay, \
                          drevo.rag.pruneTraces, \
                          drevo.extract.entities, drevo.extract.facts, drevo.extract.ingest, \
                          drevo.extract.chunks, drevo.extract.status, \
                          drevo.rag.evaluate, drevo.rag.evaluateSummary, drevo.rag.fitScope, \
                          drevo.community.summarize, drevo.community.query, \
                          drevo.community.of, drevo.community.stale, \
                          drevo.ingest.submit, drevo.ingest.status, drevo.ingest.list, \
                          drevo.ingest.cancel, drevo.ingest.pause, drevo.ingest.resume, \
                          drevo.ingest.retryFailed, drevo.ingest.errors, drevo.ingest.purge"
                        .into(),
                    span: c.span,
                })?;
            let expected_args = procedure_arity(&name);
            let required_args = expected_args - procedure_optional_args(&name);
            if !(required_args..=expected_args).contains(&c.args.len()) {
                let expected = if required_args == expected_args {
                    expected_args.to_string()
                } else {
                    format!("{required_args} or {expected_args}")
                };
                return Err(ExecError::InvalidProcedureCall {
                    name,
                    message: format!("expected {expected} arguments, got {}", c.args.len()),
                    span: c.span,
                });
            }
            if let Some(items) = &c.yields {
                for item in items {
                    if !columns.contains(&item.name.as_str()) {
                        return Err(ExecError::InvalidProcedureCall {
                            name,
                            message: format!(
                                "procedure does not yield a column `{}` \
                                 (available: {})",
                                item.name,
                                columns.join(", ")
                            ),
                            span: item.span,
                        });
                    }
                }
            }
            if let Some(pred) = &c.where_clause {
                validate_expr_supported(pred)?;
            }
        }
        Clause::Search(s) => {
            validate_expr_supported(&s.query_vector)?;
            if let Some(pred) = &s.where_clause {
                validate_expr_supported(pred)?;
            }
            validate_expr_supported(&s.limit)?;
        }
        // Schema DDL (issue #532) carries no expressions to validate.
        Clause::CreateVectorIndex(_)
        | Clause::CreatePathIndex(_)
        | Clause::DropIndex(_)
        | Clause::CreateConstraint(_)
        | Clause::DropConstraint(_)
        | Clause::SchemaNoop(_) => {}
    }
    Ok(())
}

/// Check a `WHERE` written inside a node or relationship pattern (#867): a
/// predicate has no meaning where the pattern is created, and none per hop
/// of a variable-length relationship.
fn validate_pattern_predicate(
    predicate: Option<&Expression>,
    span: Span,
    creating: bool,
    variable_length: bool,
) -> ExecResultT<()> {
    let Some(predicate) = predicate else {
        return Ok(());
    };
    let refused = if creating {
        Some("WHERE inside a pattern of CREATE or MERGE (it filters what MATCH finds)")
    } else if variable_length {
        Some("WHERE inside a variable-length relationship")
    } else {
        None
    };
    match refused {
        Some(feature) => Err(ExecError::Unsupported {
            feature: feature.into(),
            span,
        }),
        None => validate_expr_supported(predicate),
    }
}

fn validate_path_supported(path: &PathPattern, creating: bool) -> ExecResultT<()> {
    if let Some(map) = &path.head.properties {
        for (_, expr) in &map.entries {
            validate_expr_supported(expr)?;
        }
    }
    validate_pattern_predicate(
        path.head.predicate.as_deref(),
        path.head.span,
        creating,
        false,
    )?;
    for segment in &path.tail {
        let rel = &segment.relationship;
        validate_pattern_predicate(
            rel.predicate.as_deref(),
            rel.span,
            creating,
            rel.length.is_some(),
        )?;
        validate_pattern_predicate(
            segment.node.predicate.as_deref(),
            segment.node.span,
            creating,
            false,
        )?;
        // Variable-length paths are MATCH-only; in CREATE they make
        // no semantic sense (how many edges should be created?) so
        // we keep the rejection there.
        if creating && rel.length.is_some() && !matches!(rel.length, Some(RelLength::Exact(1))) {
            return Err(ExecError::Unsupported {
                feature: "variable-length CREATE".into(),
                span: rel.span,
            });
        }
        // For MATCH, validate range bounds here so the upfront sweep
        // catches `[*5..2]` (lo > hi) before any side effects run.
        if !creating {
            if let Some(len) = &rel.length {
                validate_varlen_bounds(len)?;
            }
        }
        if let Some(map) = &rel.properties {
            for (_, expr) in &map.entries {
                validate_expr_supported(expr)?;
            }
        }
        if let Some(map) = &segment.node.properties {
            for (_, expr) in &map.entries {
                validate_expr_supported(expr)?;
            }
        }
    }
    Ok(())
}

/// The source spelling of a [`ShortestKind`], for error messages.
fn shortest_fn_name(kind: ShortestKind) -> &'static str {
    match kind {
        ShortestKind::Single => "shortestPath",
        ShortestKind::All => "allShortestPaths",
    }
}

/// Validate the shape of a `shortestPath(...)` / `allShortestPaths(...)`
/// pattern: Neo4j requires exactly one relationship between two nodes, and
/// that relationship must be variable-length (`-[*]-`, `-[*..n]-`, …). A
/// no-op for an ordinary (non-shortest) pattern.
fn validate_shortest_supported(pattern: &NamedPattern) -> ExecResultT<()> {
    let Some(kind) = pattern.shortest else {
        return Ok(());
    };
    let name = shortest_fn_name(kind);
    let path = &pattern.path;
    let segment = match path.tail.as_slice() {
        [seg] => seg,
        _ => {
            return Err(ExecError::InvalidFunctionCall {
                name: name.into(),
                message: "requires exactly one relationship between two nodes".into(),
                span: path.head.span,
            });
        }
    };
    if segment.relationship.length.is_none() {
        return Err(ExecError::InvalidFunctionCall {
            name: name.into(),
            message: "requires a variable-length relationship, e.g. -[*]-".into(),
            span: segment.relationship.span,
        });
    }
    Ok(())
}

fn validate_varlen_bounds(len: &RelLength) -> ExecResultT<()> {
    match len {
        RelLength::Any => Ok(()),
        RelLength::Exact(n) => {
            if *n < 0 {
                return Err(ExecError::InvalidMutation(format!(
                    "variable-length range [*{}] must be non-negative",
                    n
                )));
            }
            Ok(())
        }
        RelLength::Range { from, to } => {
            let lo = from.unwrap_or(1);
            if lo < 0 {
                return Err(ExecError::InvalidMutation(format!(
                    "variable-length range [*{}..] must have non-negative lower bound",
                    lo
                )));
            }
            if let Some(hi) = to {
                if *hi < lo {
                    return Err(ExecError::InvalidMutation(format!(
                        "variable-length range [*{}..{}] is invalid: lower bound exceeds upper",
                        lo, hi
                    )));
                }
                if *hi < 0 {
                    return Err(ExecError::InvalidMutation(format!(
                        "variable-length range [*..{}] must have non-negative upper bound",
                        hi
                    )));
                }
            }
            Ok(())
        }
    }
}

fn validate_set_item_supported(item: &crate::cypher::ast::SetItem) -> ExecResultT<()> {
    use crate::cypher::ast::SetItem;
    match item {
        SetItem::Property { target, value }
        | SetItem::Replace { target, value }
        | SetItem::Merge { target, value } => {
            validate_expr_supported(target)?;
            validate_expr_supported(value)?;
        }
        SetItem::Labels { target, .. } => validate_expr_supported(target)?,
    }
    Ok(())
}

fn validate_expr_supported(expr: &Expression) -> ExecResultT<()> {
    match expr {
        Expression::FunctionCall {
            name, args, span, ..
        } => {
            if is_scalar_function_name(name) {
                for arg in args {
                    validate_expr_supported(arg)?;
                }
                Ok(())
            } else if is_aggregation_name(name) {
                Err(misplaced_aggregate(name, *span))
            } else {
                Err(ExecError::Unsupported {
                    feature: format!("function call `{}`", name.join(".")),
                    span: *span,
                })
            }
        }
        Expression::Case {
            scrutinee,
            arms,
            else_branch,
            ..
        } => {
            if let Some(s) = scrutinee {
                validate_expr_supported(s)?;
            }
            for (when, then) in arms {
                validate_expr_supported(when)?;
                validate_expr_supported(then)?;
            }
            if let Some(e) = else_branch {
                validate_expr_supported(e)?;
            }
            Ok(())
        }
        Expression::Star(span) => Err(ExecError::Unsupported {
            feature: "`*` outside `count(*)`".into(),
            span: *span,
        }),
        Expression::Index { base, index, .. } => {
            validate_expr_supported(base)?;
            validate_expr_supported(index)
        }
        Expression::Slice { base, from, to, .. } => {
            validate_expr_supported(base)?;
            if let Some(f) = from {
                validate_expr_supported(f)?;
            }
            if let Some(t) = to {
                validate_expr_supported(t)?;
            }
            Ok(())
        }
        Expression::Binary { lhs, rhs, .. } => {
            validate_expr_supported(lhs)?;
            validate_expr_supported(rhs)?;
            Ok(())
        }
        Expression::Unary { expr, .. } => validate_expr_supported(expr),
        Expression::IsNull { expr, .. } => validate_expr_supported(expr),
        Expression::HasLabels { expr, .. } => validate_expr_supported(expr),
        Expression::In { expr, list, .. } => {
            validate_expr_supported(expr)?;
            validate_expr_supported(list)
        }
        Expression::Property { base, .. } => validate_expr_supported(base),
        Expression::List { items, .. } => {
            for item in items {
                validate_expr_supported(item)?;
            }
            Ok(())
        }
        Expression::Map(m) => {
            for (_, expr) in &m.entries {
                validate_expr_supported(expr)?;
            }
            Ok(())
        }
        // A list comprehension is supported as long as its sub-expressions
        // are. Aggregations are *not* allowed inside a comprehension (the
        // loop variable is per-element, not per-group), so every part is
        // checked with the non-aggregation validator - `collect(x)` inside a
        // comprehension stays `Unsupported` rather than silently misfolding.
        Expression::ListComprehension {
            list,
            predicate,
            projection,
            ..
        } => {
            validate_expr_supported(list)?;
            if let Some(pred) = predicate {
                validate_expr_supported(pred)?;
            }
            if let Some(proj) = projection {
                validate_expr_supported(proj)?;
            }
            Ok(())
        }
        // A list predicate (`all`/`any`/`none`/`single`) is supported when its
        // sub-expressions are; like a comprehension it loops a per-element
        // variable, so both parts use the non-aggregation validator.
        Expression::ListPredicate {
            list, predicate, ..
        } => {
            validate_expr_supported(list)?;
            validate_expr_supported(predicate)
        }
        // `reduce` loops a per-element variable plus a per-fold accumulator, so
        // (like a comprehension) aggregations are not meaningful inside it; all
        // three sub-expressions use the non-aggregation validator.
        Expression::Reduce {
            init, list, expr, ..
        } => {
            validate_expr_supported(init)?;
            validate_expr_supported(list)?;
            validate_expr_supported(expr)
        }
        // A map projection is supported when its base and any literal-entry
        // sub-expressions are. Like the comprehension family, an aggregation
        // is not meaningful inside a projection selector, so every part uses
        // the non-aggregation validator.
        Expression::MapProjection {
            base, selectors, ..
        } => {
            validate_expr_supported(base)?;
            for selector in selectors {
                if let MapProjectionSelector::Literal(_, expr) = selector {
                    validate_expr_supported(expr)?;
                }
            }
            Ok(())
        }
        // A pattern comprehension loops a per-match binding scope, so (like the
        // comprehension family) an aggregation inside it is not meaningful - its
        // optional predicate and mandatory projection use the non-aggregation
        // validator. The pattern itself is matched at runtime, exactly like a
        // `MATCH` pattern, so it needs no expression-level validation here.
        Expression::PatternComprehension {
            predicate,
            projection,
            ..
        } => {
            if let Some(pred) = predicate {
                validate_expr_supported(pred)?;
            }
            validate_expr_supported(projection)
        }
        // A pattern predicate is matched at runtime exactly like a `MATCH`
        // pattern (see `eval_pattern_predicate`), so it carries no
        // expression-level sub-parts to validate here.
        Expression::PatternPredicate { .. } => Ok(()),
        // An existential subquery matches its pattern at runtime like a `MATCH`;
        // its optional inner `WHERE` is evaluated per match (no aggregation),
        // so it uses the non-aggregation validator, mirroring the comprehension
        // family.
        Expression::ExistsSubquery { predicate, .. } => {
            if let Some(pred) = predicate {
                validate_expr_supported(pred)?;
            }
            Ok(())
        }
        // A counting subquery matches its pattern at runtime like a `MATCH` and
        // its optional inner `WHERE` is evaluated per match (no aggregation), so
        // it uses the non-aggregation validator, mirroring the existential
        // subquery.
        Expression::CountSubquery { predicate, .. } => {
            if let Some(pred) = predicate {
                validate_expr_supported(pred)?;
            }
            Ok(())
        }
        Expression::Integer(..)
        | Expression::Float(..)
        | Expression::String(..)
        | Expression::True(_)
        | Expression::False(_)
        | Expression::Null(_)
        | Expression::Variable(..)
        | Expression::Parameter(..) => Ok(()),
    }
}

/// Walk the patterns of a `MATCH` clause and return every node /
/// relationship variable name that appears, in source order with
/// duplicates removed.
///
/// Used by `OPTIONAL MATCH` to figure out which variables a missing
/// pattern would have bound, so the synthesised "no match" row can
/// fill them with `NULL` (Cypher's left-join semantics).
fn collect_pattern_variables(patterns: &[NamedPattern]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let push_unique = |name: &str, sink: &mut Vec<String>| {
        if !sink.iter().any(|n| n == name) {
            sink.push(name.to_string());
        }
    };
    for pattern in patterns {
        if let Some(name) = &pattern.path.head.variable {
            push_unique(name, &mut out);
        }
        for segment in &pattern.path.tail {
            if let Some(name) = &segment.relationship.variable {
                push_unique(name, &mut out);
            }
            if let Some(name) = &segment.node.variable {
                push_unique(name, &mut out);
            }
        }
    }
    out
}

/// Build the `OPTIONAL MATCH` "no match" row: the existing binding
/// plus a `NULL` entry for every variable the pattern *would* have
/// introduced (skipping any already bound by upstream clauses).
fn synthesise_null_row(existing: &Bindings, new_variables: &[String]) -> Bindings {
    let mut row = existing.clone();
    for name in new_variables {
        if !row.contains_key(name) {
            row.insert(name.clone(), Value::Null);
        }
    }
    row
}

/// The error for an aggregate function asked for the value of one row: in
/// `WHERE`, in `SET`, in `UNWIND`, inside a list comprehension. The function
/// exists, so the error names the rule and the way out, not "not supported".
fn misplaced_aggregate(name: &[String], span: Span) -> ExecError {
    ExecError::InvalidFunctionCall {
        name: name.join("."),
        message: "an aggregate function may stand only in RETURN, in WITH and in the ORDER BY \
                  after them; to filter on its value or use it further, aggregate in WITH \
                  first, as in `WITH key, count(x) AS c WHERE c > 0`"
            .to_string(),
        span,
    }
}

/// Fold the non-null values of an aggregate's argument, in row order, into
/// its answer: every aggregate but the percentiles, which also take a
/// fraction ([`Executor::eval_aggregate`]).
fn fold_values(func: &str, values: Vec<Value>, span: Span) -> ExecResultT<Value> {
    match func {
        "count" => Ok(Value::Integer(values.len() as i64)),
        "sum" => {
            if values.is_empty() {
                return Ok(Value::Integer(0));
            }
            // Integers add up exactly, in 64 bits; the first float turns
            // the total into a float, as `+` does.
            let mut total = Value::Integer(0);
            for v in &values {
                total = match (total, v) {
                    (Value::Integer(sum), Value::Integer(i)) => sum
                        .checked_add(*i)
                        .map(Value::Integer)
                        .ok_or_else(|| fn_err("sum", "integer overflow", span))?,
                    (Value::Integer(sum), Value::Float(f)) => Value::Float(sum as f64 + f),
                    (Value::Float(sum), Value::Integer(i)) => Value::Float(sum + *i as f64),
                    (Value::Float(sum), Value::Float(f)) => Value::Float(sum + f),
                    (_, other) => {
                        return Err(ExecError::TypeMismatch {
                            expected: "Integer or Float".into(),
                            got: other.type_name().into(),
                            span,
                        });
                    }
                };
            }
            Ok(total)
        }
        "avg" => {
            if values.is_empty() {
                return Ok(Value::Null);
            }
            let mut sum_f = 0.0f64;
            for v in &values {
                let n = v.as_number().ok_or_else(|| ExecError::TypeMismatch {
                    expected: "Integer or Float".into(),
                    got: v.type_name().into(),
                    span,
                })?;
                sum_f += n;
            }
            Ok(Value::Float(sum_f / values.len() as f64))
        }
        "min" => {
            let mut best: Option<Value> = None;
            for v in values {
                best = Some(match best {
                    None => v,
                    Some(prev) => {
                        if matches!(compare_values(&prev, &v), std::cmp::Ordering::Greater) {
                            v
                        } else {
                            prev
                        }
                    }
                });
            }
            Ok(best.unwrap_or(Value::Null))
        }
        "max" => {
            let mut best: Option<Value> = None;
            for v in values {
                best = Some(match best {
                    None => v,
                    Some(prev) => {
                        if matches!(compare_values(&prev, &v), std::cmp::Ordering::Less) {
                            v
                        } else {
                            prev
                        }
                    }
                });
            }
            Ok(best.unwrap_or(Value::Null))
        }
        "collect" => {
            within_nesting_limit(values.iter(), "collect", span)?;
            Ok(Value::List(values))
        }
        "stdev" | "stdevp" => {
            let nums = numeric_fold_values(&values, span)?;
            let n = nums.len();
            // `stDev` (sample) divides by `n - 1`, which is special-cased
            // to `0.0` for `n < 2`; `stDevP` (population) divides by `n`,
            // `0.0` for the empty group. Both match Neo4j.
            if n == 0 || (func == "stdev" && n < 2) {
                return Ok(Value::Float(0.0));
            }
            let mean = nums.iter().sum::<f64>() / n as f64;
            let ss: f64 = nums.iter().map(|x| (x - mean) * (x - mean)).sum();
            let divisor = if func == "stdev" {
                (n - 1) as f64
            } else {
                n as f64
            };
            Ok(Value::Float((ss / divisor).sqrt()))
        }
        _ => unreachable!("is_aggregation_name gated this call"),
    }
}

fn is_aggregation_name(name: &[String]) -> bool {
    if name.len() != 1 {
        return false;
    }
    AGGREGATIONS
        .iter()
        .any(|known| known.eq_ignore_ascii_case(&name[0]))
}

/// `true` when `lower` (an already-lowercased aggregation name) is one of the
/// two-argument percentile aggregations - `percentileCont` / `percentileDisc`,
/// which take `(value, fraction)`. Every other aggregation takes exactly one
/// argument (or `count(*)`).
fn is_percentile_aggregation(lower: &str) -> bool {
    matches!(lower, "percentilecont" | "percentiledisc")
}

/// The supported scalar (non-aggregation) functions: the built-in
/// string / numeric / list library ([`is_builtin_scalar_function`],
/// task `00138`), plus drevo's two domain extensions - `similar(...)`,
/// the joint graph+vector predicate (`00077`), and `keywords(...)`,
/// BM25-IDF keyword extraction (`00132`).
/// Which end of a relationship [`Executor::eval_endpoint_node`] resolves -
/// the tail (`startNode`) or the head (`endNode`). Issue #232.
#[derive(Clone, Copy)]
enum Endpoint {
    Start,
    End,
}

fn is_scalar_function_name(name: &[String]) -> bool {
    if name.len() != 1 {
        // Namespaced built-ins (`apoc.text.levenshteinDistance`, #593), and
        // the sequence functions, which read the store.
        let lower = name.join(".").to_ascii_lowercase();
        return is_sequence_function(&lower) || is_builtin_scalar_function(&lower);
    }
    let lower = name[0].to_ascii_lowercase();
    // `startnode` / `endnode` (issue #232) are DB-aware like `similar` /
    // `keywords` - they resolve a relationship's endpoint *id* to the actual
    // node - so they are evaluated in the executor, not `call_scalar`, but
    // must still be recognised here as valid scalar function names.
    lower == "similar"
        || lower == "keywords"
        || lower == "startnode"
        || lower == "endnode"
        || is_builtin_scalar_function(&lower)
}

/// `drevo.sequence.next` / `drevo.sequence.current` (#644), lowercased.
fn is_sequence_function(lower: &str) -> bool {
    matches!(lower, "drevo.sequence.next" | "drevo.sequence.current")
}

/// A sequence failure as the executor reports it: a read-only store as a
/// storage error (so clients see the read-only code), a missing or exhausted
/// sequence and bad arguments as an invalid call of `name`.
fn sequence_error(name: &str, e: crate::sequence::SequenceError, span: Span) -> ExecError {
    use crate::sequence::SequenceError as S;
    match e {
        S::ReadOnly => ExecError::Storage(DrevoError::ReadOnly),
        S::Io(m) => ExecError::Storage(DrevoError::Io(std::io::Error::other(m))),
        other => ExecError::InvalidProcedureCall {
            name: name.to_string(),
            message: other.to_string(),
            span,
        },
    }
}

/// The built-in scalar functions the executor evaluates in
/// [`Executor::call_scalar`], as they are written in the documentation.
/// A name is matched whatever its case.
///
/// This list is the functions' one source: validation accepts a name that
/// is here ([`is_builtin_scalar_function`]) and `SHOW FUNCTIONS` lists it.
/// A name here that `call_scalar` does not handle would pass the upfront
/// sweep and then fail as not supported; a test calls every one of them.
const SCALAR_FUNCTIONS: &[&str] = &[
    // Text.
    "toLower",
    "toUpper",
    "trim",
    "ltrim",
    "rtrim",
    "substring",
    "replace",
    "split",
    "left",
    "right",
    "reverse",
    "toString",
    "btrim",
    "char_length",
    "character_length",
    "normalize",
    "apoc.text.levenshteinDistance",
    "apoc.text.levenshteinSimilarity",
    "drevo.entity.normalise",
    // Numbers and conversions.
    "abs",
    "ceil",
    "floor",
    "round",
    "sign",
    "sqrt",
    "toInteger",
    "toFloat",
    "toBoolean",
    "toIntegerList",
    "toFloatList",
    "toBooleanList",
    "toStringList",
    "toIntegerOrNull",
    "toFloatOrNull",
    "toBooleanOrNull",
    "toStringOrNull",
    // Trigonometry and logarithms.
    "e",
    "exp",
    "log",
    "log10",
    "sin",
    "cos",
    "tan",
    "cot",
    "asin",
    "acos",
    "atan",
    "atan2",
    "degrees",
    "radians",
    "pi",
    "haversin",
    // Lists, maps and graph values.
    "size",
    "length",
    "head",
    "last",
    "tail",
    "coalesce",
    "nullIf",
    "valueType",
    "range",
    "keys",
    "labels",
    "type",
    "id",
    "elementId",
    "properties",
    "isEmpty",
    "isNaN",
    "nodes",
    "relationships",
    // A fresh value on every call.
    "rand",
    "randomUUID",
    // Time: `timestamp()` is epoch milliseconds, the rest are the temporal
    // values of issue #866.
    "timestamp",
    "datetime",
    "date",
    "duration",
    "duration.between",
    "duration.inMonths",
    "duration.inDays",
    "duration.inSeconds",
    // The cosine score of two vectors (issue #202), next to the `similar()`
    // threshold predicate.
    "cosine_similarity",
];

/// The scalar functions that read the store and so are evaluated by the
/// executor itself rather than `call_scalar`.
const STORE_FUNCTIONS: &[&str] = &[
    "similar",
    "keywords",
    "startNode",
    "endNode",
    "drevo.sequence.next",
    "drevo.sequence.current",
];

/// The aggregating functions.
const AGGREGATIONS: &[&str] = &[
    "count",
    "sum",
    "avg",
    "min",
    "max",
    "collect",
    "stDev",
    "stDevP",
    "percentileCont",
    "percentileDisc",
];

/// `true` when `lower` (an already-lowercased function name) is one of
/// [`SCALAR_FUNCTIONS`].
fn is_builtin_scalar_function(lower: &str) -> bool {
    SCALAR_FUNCTIONS
        .iter()
        .any(|name| name.eq_ignore_ascii_case(lower))
}

fn contains_aggregation(expr: &Expression) -> bool {
    match expr {
        Expression::FunctionCall { name, args, .. } => {
            is_aggregation_name(name) || args.iter().any(contains_aggregation)
        }
        Expression::Binary { lhs, rhs, .. } => {
            contains_aggregation(lhs) || contains_aggregation(rhs)
        }
        Expression::Unary { expr, .. } => contains_aggregation(expr),
        Expression::IsNull { expr, .. } => contains_aggregation(expr),
        Expression::HasLabels { expr, .. } => contains_aggregation(expr),
        Expression::In { expr, list, .. } => {
            contains_aggregation(expr) || contains_aggregation(list)
        }
        Expression::Property { base, .. } => contains_aggregation(base),
        Expression::List { items, .. } => items.iter().any(contains_aggregation),
        Expression::Map(m) => m.entries.iter().any(|(_, e)| contains_aggregation(e)),
        Expression::Case {
            scrutinee,
            arms,
            else_branch,
            ..
        } => {
            scrutinee
                .as_deref()
                .map(contains_aggregation)
                .unwrap_or(false)
                || arms
                    .iter()
                    .any(|(w, t)| contains_aggregation(w) || contains_aggregation(t))
                || else_branch
                    .as_deref()
                    .map(contains_aggregation)
                    .unwrap_or(false)
        }
        Expression::Index { base, index, .. } => {
            contains_aggregation(base) || contains_aggregation(index)
        }
        Expression::Slice { base, from, to, .. } => {
            contains_aggregation(base)
                || from.as_deref().map(contains_aggregation).unwrap_or(false)
                || to.as_deref().map(contains_aggregation).unwrap_or(false)
        }
        // The list a comprehension, list predicate or `reduce` walks can be
        // an aggregation (`[y IN collect(x) WHERE y > 1]`); the body runs once
        // per element and cannot hold one.
        Expression::ListComprehension { list, .. } | Expression::ListPredicate { list, .. } => {
            contains_aggregation(list)
        }
        Expression::Reduce { init, list, .. } => {
            contains_aggregation(init) || contains_aggregation(list)
        }
        _ => false,
    }
}

/// Validator for the `ORDER BY` of a `RETURN` / `WITH` with `items`.
///
/// After an aggregating projection `ORDER BY` may repeat one of its
/// aggregates (`RETURN p.name, count(*) ORDER BY count(*)`), so aggregation
/// calls are allowed there; [`order_by_over_projection`] later checks that
/// each one is an item of the projection.
fn validate_order_by_supported(
    order_by: &[OrderItem],
    items: &[ProjectionItem],
) -> ExecResultT<()> {
    let aggregating = items.iter().any(|item| match item {
        ProjectionItem::Expression { expr, .. } => contains_aggregation(expr),
        ProjectionItem::Star => false,
    });
    for item in order_by {
        if aggregating {
            validate_expr_supported_in_projection(&item.expression)?;
        } else {
            validate_expr_supported(&item.expression)?;
        }
    }
    Ok(())
}

/// The name column `index` of an aggregating projection is bound to while
/// its `ORDER BY` runs. No query can write it.
fn projected_column_binding(index: usize) -> String {
    format!("\u{0}column{index}")
}

/// Whether two expressions are the same but for where they stand in the
/// query text: `p.name` in `RETURN` and `p.name` in `ORDER BY`.
fn same_expression(a: &Expression, b: &Expression) -> bool {
    /// The expression's debug form without its source positions. Every part
    /// of the syntax tree is covered, patterns and subqueries included.
    fn without_positions(expr: &Expression) -> String {
        let text = format!("{expr:?}");
        let mut out = String::with_capacity(text.len());
        let mut rest = text.as_str();
        while let Some(at) = rest.find("Span { start: ") {
            out.push_str(&rest[..at]);
            rest = match rest[at..].find('}') {
                Some(end) => &rest[at + end + 1..],
                None => "",
            };
        }
        out.push_str(rest);
        out
    }
    std::mem::discriminant(a) == std::mem::discriminant(b)
        && without_positions(a) == without_positions(b)
}

/// Rewrite an `ORDER BY` expression that follows an aggregating projection
/// so that it reads the projected columns.
///
/// After an aggregation the rows are groups: the variables of the clauses
/// before it are gone, and what can be sorted by is what the projection
/// computed. Every part of `expr` that repeats a projected expression, be
/// it a grouping expression (`p.name`, `type(r)`) or an aggregate
/// (`count(*)`), becomes a reference to that column, so `ORDER BY
/// toLower(p.name)` works when `p.name` is returned. An aggregate that is
/// not an item of the projection is an error: it would need the rows the
/// grouping folded away.
fn order_by_over_projection(
    expr: &Expression,
    projections: &[Expression],
) -> ExecResultT<Expression> {
    if let Some(index) = projections.iter().position(|p| same_expression(p, expr)) {
        return Ok(Expression::Variable(
            projected_column_binding(index),
            expr.span(),
        ));
    }
    let over = |e: &Expression| order_by_over_projection(e, projections);
    let over_box = |e: &Expression| over(e).map(Box::new);
    let over_opt = |e: &Option<Box<Expression>>| e.as_deref().map(over_box).transpose();
    Ok(match expr {
        Expression::FunctionCall { name, span, .. } if is_aggregation_name(name) => {
            return Err(ExecError::InvalidFunctionCall {
                name: name.join("."),
                message: "an aggregation in ORDER BY must also be an item of the RETURN or \
                          WITH it sorts"
                    .into(),
                span: *span,
            });
        }
        Expression::FunctionCall {
            name,
            distinct,
            args,
            span,
        } => Expression::FunctionCall {
            name: name.clone(),
            distinct: *distinct,
            args: args.iter().map(over).collect::<ExecResultT<_>>()?,
            span: *span,
        },
        Expression::Property { base, name, span } => Expression::Property {
            base: over_box(base)?,
            name: name.clone(),
            span: *span,
        },
        Expression::List { items, span } => Expression::List {
            items: items.iter().map(over).collect::<ExecResultT<_>>()?,
            span: *span,
        },
        Expression::Map(map) => Expression::Map(crate::cypher::ast::MapLiteral {
            entries: map
                .entries
                .iter()
                .map(|(key, value)| Ok((key.clone(), over(value)?)))
                .collect::<ExecResultT<_>>()?,
            span: map.span,
        }),
        Expression::Unary { op, expr, span } => Expression::Unary {
            op: *op,
            expr: over_box(expr)?,
            span: *span,
        },
        Expression::Binary { op, lhs, rhs, span } => Expression::Binary {
            op: *op,
            lhs: over_box(lhs)?,
            rhs: over_box(rhs)?,
            span: *span,
        },
        Expression::IsNull {
            expr,
            negated,
            span,
        } => Expression::IsNull {
            expr: over_box(expr)?,
            negated: *negated,
            span: *span,
        },
        Expression::HasLabels { expr, labels, span } => Expression::HasLabels {
            expr: over_box(expr)?,
            labels: labels.clone(),
            span: *span,
        },
        Expression::In { expr, list, span } => Expression::In {
            expr: over_box(expr)?,
            list: over_box(list)?,
            span: *span,
        },
        Expression::Index { base, index, span } => Expression::Index {
            base: over_box(base)?,
            index: over_box(index)?,
            span: *span,
        },
        Expression::Slice {
            base,
            from,
            to,
            span,
        } => Expression::Slice {
            base: over_box(base)?,
            from: over_opt(from)?,
            to: over_opt(to)?,
            span: *span,
        },
        Expression::Case {
            scrutinee,
            arms,
            else_branch,
            span,
        } => Expression::Case {
            scrutinee: over_opt(scrutinee)?,
            arms: arms
                .iter()
                .map(|(when, then)| Ok((over(when)?, over(then)?)))
                .collect::<ExecResultT<_>>()?,
            else_branch: over_opt(else_branch)?,
            span: *span,
        },
        // A leaf, or a form with a scope of its own (a comprehension, a
        // subquery): it is sorted by as written.
        other => other.clone(),
    })
}

/// Validator for expressions written in a `RETURN` projection.
///
/// Identical to [`validate_expr_supported`] except that **aggregation**
/// function calls (`count` / `sum` / `avg` / `min` / `max` / `collect`)
/// are allowed, and `*` is allowed only as the sole argument of `count`.
/// Non-aggregation function calls are accepted when they name a built-in
/// scalar function (`size`, `toLower`, … - `00138`) or a drevo extension
/// (`similar` / `keywords`); every other name is rejected with a pointer to
/// the future scalar-function task.
fn validate_expr_supported_in_projection(expr: &Expression) -> ExecResultT<()> {
    match expr {
        Expression::FunctionCall {
            name,
            distinct,
            args,
            span,
        } => {
            if !is_aggregation_name(name) {
                // Scalar functions (the `00138` built-ins plus `similar` /
                // `keywords`) are allowed in a projection; validate their
                // arguments and accept.
                if is_scalar_function_name(name) {
                    // An argument may be an aggregation (`size(collect(x))`);
                    // `eval_with_agg` folds it before calling the function.
                    for arg in args {
                        validate_expr_supported_in_projection(arg)?;
                    }
                    return Ok(());
                }
                return Err(ExecError::Unsupported {
                    feature: format!("function call `{}`", name.join(".")),
                    span: *span,
                });
            }
            let lower = name[0].to_ascii_lowercase();
            // `count(*)` is the only context in which `Expression::Star`
            // is a legal sub-expression. Validate that special case
            // before the generic arg loop so the inner `Star` doesn't
            // hit the standalone-`*` reject branch.
            if lower == "count" && args.len() == 1 && matches!(args[0], Expression::Star(_)) {
                if *distinct {
                    return Err(ExecError::InvalidMutation(
                        "DISTINCT is not allowed with count(*)".into(),
                    ));
                }
                return Ok(());
            }
            // The percentile aggregations take `(value, fraction)`; every
            // other aggregation takes exactly one argument.
            let expected_arity = if is_percentile_aggregation(&lower) {
                2
            } else {
                1
            };
            if args.len() != expected_arity {
                return Err(ExecError::InvalidMutation(format!(
                    "aggregate `{}` takes exactly {} argument{}",
                    lower,
                    expected_arity,
                    if expected_arity == 1 { "" } else { "s" }
                )));
            }
            for arg in args {
                if contains_aggregation(arg) {
                    return Err(ExecError::InvalidMutation(format!(
                        "nested aggregations are not allowed inside `{}`",
                        lower
                    )));
                }
            }
            // Every argument must be a plain expression - no bare `*`.
            for arg in args {
                validate_expr_supported(arg)?;
            }
            Ok(())
        }
        Expression::Star(span) => Err(ExecError::Unsupported {
            feature: "`*` outside `count(*)`".into(),
            span: *span,
        }),
        Expression::Binary { lhs, rhs, .. } => {
            validate_expr_supported_in_projection(lhs)?;
            validate_expr_supported_in_projection(rhs)?;
            Ok(())
        }
        Expression::Unary { expr, .. } => validate_expr_supported_in_projection(expr),
        Expression::IsNull { expr, .. } => validate_expr_supported_in_projection(expr),
        Expression::HasLabels { expr, .. } => validate_expr_supported_in_projection(expr),
        Expression::In { expr, list, .. } => {
            validate_expr_supported_in_projection(expr)?;
            validate_expr_supported_in_projection(list)
        }
        Expression::Property { base, .. } => validate_expr_supported_in_projection(base),
        Expression::List { items, .. } => {
            for item in items {
                validate_expr_supported_in_projection(item)?;
            }
            Ok(())
        }
        Expression::Map(m) => {
            for (_, expr) in &m.entries {
                validate_expr_supported_in_projection(expr)?;
            }
            Ok(())
        }
        Expression::Case {
            scrutinee,
            arms,
            else_branch,
            ..
        } => {
            // CASE sub-expressions are validated with the *projection*
            // validator so that an aggregation nested inside any arm
            // (scrutinee, WHEN, THEN, or ELSE) is accepted - `eval_with_agg`
            // folds it over the group (`00142`). The projection validator
            // still rejects an aggregation nested *inside another*
            // aggregation, matching Neo4j.
            if let Some(s) = scrutinee {
                validate_expr_supported_in_projection(s)?;
            }
            for (when, then) in arms {
                validate_expr_supported_in_projection(when)?;
                validate_expr_supported_in_projection(then)?;
            }
            if let Some(e) = else_branch {
                validate_expr_supported_in_projection(e)?;
            }
            Ok(())
        }
        // Index / slice operands may be aggregations (`collect(x)[0]`,
        // `collect(x)[..3]`); `eval_with_agg` folds them first.
        Expression::Index { base, index, .. } => {
            validate_expr_supported_in_projection(base)?;
            validate_expr_supported_in_projection(index)
        }
        Expression::Slice { base, from, to, .. } => {
            validate_expr_supported_in_projection(base)?;
            if let Some(f) = from {
                validate_expr_supported_in_projection(f)?;
            }
            if let Some(t) = to {
                validate_expr_supported_in_projection(t)?;
            }
            Ok(())
        }
        // The list a comprehension, list predicate or `reduce` walks (and a
        // `reduce` seed) may be an aggregation (`[y IN collect(x) | y.name]`).
        // The predicate / projection / fold body runs once per element, so it
        // uses the non-aggregation validator, as in Neo4j.
        Expression::ListComprehension {
            list,
            predicate,
            projection,
            ..
        } => {
            validate_expr_supported_in_projection(list)?;
            if let Some(pred) = predicate {
                validate_expr_supported(pred)?;
            }
            if let Some(proj) = projection {
                validate_expr_supported(proj)?;
            }
            Ok(())
        }
        Expression::ListPredicate {
            list, predicate, ..
        } => {
            validate_expr_supported_in_projection(list)?;
            validate_expr_supported(predicate)
        }
        Expression::Reduce {
            init, list, expr, ..
        } => {
            validate_expr_supported_in_projection(init)?;
            validate_expr_supported_in_projection(list)?;
            validate_expr_supported(expr)
        }
        // A map projection is a group key (it never *contains* an aggregation -
        // see `validate_expr_supported`); its base and literal-entry
        // sub-expressions use the non-aggregation validator, mirroring the
        // comprehension / Index / Slice handling above.
        Expression::MapProjection {
            base, selectors, ..
        } => {
            validate_expr_supported(base)?;
            for selector in selectors {
                if let MapProjectionSelector::Literal(_, expr) = selector {
                    validate_expr_supported(expr)?;
                }
            }
            Ok(())
        }
        // A pattern comprehension is a group key (it never *contains* an
        // aggregation - see `validate_expr_supported`); its predicate and
        // projection use the non-aggregation validator, mirroring the
        // comprehension / map-projection handling above.
        Expression::PatternComprehension {
            predicate,
            projection,
            ..
        } => {
            if let Some(pred) = predicate {
                validate_expr_supported(pred)?;
            }
            validate_expr_supported(projection)
        }
        // A pattern predicate is a group key (it never *contains* an
        // aggregation - its match is a runtime existence test), so it needs no
        // recursion, mirroring the comprehension / map-projection handling.
        Expression::PatternPredicate { .. } => Ok(()),
        // An existential subquery is likewise a group key (it never *contains*
        // an aggregation); its optional inner `WHERE` uses the non-aggregation
        // validator, mirroring the comprehension / map-projection handling.
        Expression::ExistsSubquery { predicate, .. } => {
            if let Some(pred) = predicate {
                validate_expr_supported(pred)?;
            }
            Ok(())
        }
        // A counting subquery is likewise a group key (it never *contains* an
        // aggregation - its `count` is a per-row match tally, not a fold over
        // the outer rows); its optional inner `WHERE` uses the non-aggregation
        // validator, mirroring the existential subquery.
        Expression::CountSubquery { predicate, .. } => {
            if let Some(pred) = predicate {
                validate_expr_supported(pred)?;
            }
            Ok(())
        }
        Expression::Integer(..)
        | Expression::Float(..)
        | Expression::String(..)
        | Expression::True(_)
        | Expression::False(_)
        | Expression::Null(_)
        | Expression::Variable(..)
        | Expression::Parameter(..) => Ok(()),
    }
}

fn first_clause_span(clauses: &[Clause]) -> Span {
    if let Some(c) = clauses.first() {
        match c {
            Clause::Match(m) => m.span,
            Clause::Create(c) => c.span,
            Clause::Merge(m) => m.span,
            Clause::Delete(d) => d.span,
            Clause::Set(s) => s.span,
            Clause::Remove(r) => r.span,
            Clause::With(w) => w.span,
            Clause::Return(r) => r.span,
            Clause::Unwind(u) => u.span,
            Clause::Foreach(f) => f.span,
            Clause::Call(c) => c.span,
            Clause::CallSubquery(c) => c.span,
            Clause::Explain(e) => e.span,
            Clause::Search(s) => s.span,
            Clause::CreateVectorIndex(c) => c.span,
            Clause::CreatePathIndex(c) => c.span,
            Clause::DropIndex(d) => d.span,
            Clause::CreateConstraint(c) => c.span,
            Clause::DropConstraint(d) => d.span,
            Clause::SchemaNoop(s) => s.span,
        }
    } else {
        Span {
            start: 0,
            end: 0,
            line: 0,
            column: 0,
        }
    }
}

// ===== Executor state =======================================================

/// A row of variable bindings - column name to value.
type Bindings = HashMap<String, Value>;

/// A materialised projection row paired with the binding it came from.
/// Used by `RETURN`'s sort step so `ORDER BY` can reach both the
/// projected column names and the original pattern bindings (`n.name`).
type KeyedRows = Vec<(Vec<Value>, Bindings)>;

/// Pre-computed `ORDER BY` sort keys plus the [`KeyedRows`] entry they
/// describe. Used by [`Executor::sort_keyed`].
type SortableRows = Vec<(Vec<(Value, OrderDirection)>, (Vec<Value>, Bindings))>;

/// Rows of values, as a procedure yields them.
type Rows = Vec<Vec<Value>>;

/// What the clause after a MATCH does with its rows when it sorts them and
/// keeps the first few: the MATCH then keeps only those (#743).
#[derive(Clone)]
struct TopSpec {
    /// `SKIP + LIMIT` of the next clause.
    keep: usize,
    /// Its `ORDER BY`.
    order_by: Vec<OrderItem>,
    /// Its projections, so the sort key can name an alias (`… AS x ORDER BY x`).
    items: Vec<ProjectionItem>,
}

/// What the clause after a MATCH aggregates, when every aggregate in it can
/// take the rows one at a time: the MATCH then folds each row into its group
/// as it is made instead of keeping it (#944).
#[derive(Clone)]
struct FoldSpec {
    /// The next clause's columns and projections, resolved.
    columns: Vec<String>,
    projections: Vec<Expression>,
    /// Every aggregate call in the projections, in order.
    calls: Vec<Expression>,
    /// For each projection that aggregates, itself with its aggregate calls
    /// replaced by the variables [`fold_variable`] names: evaluated over
    /// their values and the group's first row (`count(n) + 1`).
    lifted: Vec<Option<Expression>>,
    /// Whether a lifted projection is more than one aggregate, so it needs
    /// the group's first row.
    first_row: bool,
}

/// The variable aggregate call `index` of a [`FoldSpec`] is bound to. No
/// query can write it.
fn fold_variable(index: usize) -> String {
    format!("\u{0}fold{index}")
}

/// Replace each aggregate call in `expr` by its [`fold_variable`], pushing
/// the call to `calls`; `false` when one of them cannot be folded.
fn lift_aggregates(expr: &mut Expression, calls: &mut Vec<Expression>) -> bool {
    let mut lift = |e: &mut Expression| lift_aggregates(e, calls);
    match expr {
        Expression::FunctionCall { name, args, .. } if is_aggregation_name(name) => {
            let folds = FOLDED_AGGREGATES
                .iter()
                .any(|f| f.eq_ignore_ascii_case(&name[0]))
                && args.len() == 1
                && !contains_aggregation(&args[0]);
            if !folds {
                return false;
            }
            let var = Expression::Variable(fold_variable(calls.len()), expr.span());
            calls.push(std::mem::replace(expr, var));
            true
        }
        Expression::FunctionCall { args, .. } => args.iter_mut().all(lift),
        Expression::Binary { lhs, rhs, .. } => lift(lhs) && lift(rhs),
        Expression::Unary { expr, .. }
        | Expression::IsNull { expr, .. }
        | Expression::HasLabels { expr, .. } => lift(expr),
        Expression::In { expr, list, .. } => lift(expr) && lift(list),
        Expression::Property { base, .. } => lift(base),
        Expression::List { items, .. } => items.iter_mut().all(lift),
        Expression::Map(m) => m.entries.iter_mut().all(|(_, e)| lift(e)),
        Expression::Case {
            scrutinee,
            arms,
            else_branch,
            ..
        } => {
            scrutinee.as_deref_mut().is_none_or(&mut lift)
                && arms.iter_mut().all(|(w, t)| lift(w) && lift(t))
                && else_branch.as_deref_mut().is_none_or(&mut lift)
        }
        Expression::Index { base, index, .. } => lift(base) && lift(index),
        Expression::Slice { base, from, to, .. } => {
            lift(base)
                && from.as_deref_mut().is_none_or(&mut lift)
                && to.as_deref_mut().is_none_or(&mut lift)
        }
        Expression::ListComprehension { list, .. } | Expression::ListPredicate { list, .. } => {
            lift(list)
        }
        Expression::Reduce { init, list, .. } => lift(init) && lift(list),
        // Nothing else holds an aggregate (`contains_aggregation`).
        _ => true,
    }
}

/// What the `RETURN` after a MATCH projects when it does not aggregate and
/// has no `LIMIT` (#944): the MATCH then projects each row and computes its
/// sort key as it is made, and keeps those instead of the row.
#[derive(Clone)]
struct ProjectSpec {
    columns: Vec<String>,
    projections: Vec<Expression>,
    order_by: Vec<OrderItem>,
}

/// A row projected by the MATCH: its sort key (empty without `ORDER BY`)
/// and its values.
type ProjectedRow = (Vec<(Value, OrderDirection)>, Vec<Value>);

/// The aggregates [`FoldSpec`] folds: each takes one argument and only the
/// values of it (the percentiles also take a fraction).
const FOLDED_AGGREGATES: &[&str] = &[
    "count", "sum", "avg", "min", "max", "collect", "stdev", "stdevp",
];

/// One aggregate of one group, as rows are folded into it.
enum Acc {
    /// `count(*)` or `count(x)`: how many rows, or non-null values.
    Count(i64),
    /// Any other: the non-null values of its argument.
    Values(Vec<Value>),
}

/// The groups of a [`FoldSpec`] so far, in the order rows first made them.
struct Folder {
    spec: FoldSpec,
    group_indices: Vec<usize>,
    agg_indices: Vec<usize>,
    /// Each group's key, the aggregates of its calls, and its first row
    /// when [`FoldSpec::first_row`].
    groups: Vec<(Vec<Value>, Vec<Acc>, Option<Bindings>)>,
    index: distinct::KeyIndex,
}

impl Folder {
    fn new(spec: FoldSpec) -> Self {
        let (agg_indices, group_indices) =
            (0..spec.projections.len()).partition(|&i| contains_aggregation(&spec.projections[i]));
        Folder {
            spec,
            group_indices,
            agg_indices,
            groups: Vec::new(),
            index: distinct::KeyIndex::new(),
        }
    }

    /// Empty aggregates for a new group.
    fn fresh(&self) -> Vec<Acc> {
        self.spec
            .calls
            .iter()
            .map(|call| match call {
                Expression::FunctionCall { name, distinct, .. }
                    if !distinct && name[0].eq_ignore_ascii_case("count") =>
                {
                    Acc::Count(0)
                }
                _ => Acc::Values(Vec::new()),
            })
            .collect()
    }
}

/// A row with its sort key and arrival number: ordered as the stable sort
/// of the next clause orders rows, so the `keep` smallest are exactly the
/// rows that sort first.
struct Ranked {
    key: Vec<(Value, OrderDirection)>,
    seq: usize,
    row: Bindings,
}

impl PartialEq for Ranked {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == std::cmp::Ordering::Equal
    }
}

impl Eq for Ranked {}

impl PartialOrd for Ranked {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for Ranked {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        compare_keys(&self.key, &other.key).then_with(|| self.seq.cmp(&other.seq))
    }
}

/// The `keep` rows that sort first among those pushed, in a max-heap whose
/// top is the worst kept row.
struct TopK {
    keep: usize,
    heap: std::collections::BinaryHeap<Ranked>,
    seq: usize,
}

impl TopK {
    fn new(keep: usize) -> Self {
        Self {
            keep,
            heap: std::collections::BinaryHeap::with_capacity(keep.saturating_add(1).min(1 << 16)),
            seq: 0,
        }
    }

    fn push(&mut self, key: Vec<(Value, OrderDirection)>, row: Bindings) {
        self.seq += 1;
        if self.keep == 0 {
            return;
        }
        let ranked = Ranked {
            key,
            seq: self.seq,
            row,
        };
        if self.heap.len() == self.keep {
            // Only a row better than the worst kept one gets in.
            if let Some(worst) = self.heap.peek() {
                if ranked >= *worst {
                    return;
                }
            }
            self.heap.pop();
        }
        self.heap.push(ranked);
    }

    /// The kept rows, best first.
    fn into_rows(self) -> Vec<Bindings> {
        self.heap
            .into_sorted_vec()
            .into_iter()
            .map(|r| r.row)
            .collect()
    }
}

/// Per-statement answers of the read filter (#636): for each label set (or
/// relationship type), whether it may be traversed and which properties may
/// be read.
#[derive(Default)]
struct ReadMemo {
    nodes: HashMap<Vec<String>, ElementView>,
    relationships: HashMap<String, ElementView>,
}

struct ElementView {
    traversable: bool,
    readable: HashMap<String, bool>,
}

struct Executor<'a> {
    /// The graph store viewed through the [`GraphEngine`] seam - the KV-backed
    /// `Drevo` or the native `drevo-core`. All node/edge/adjacency
    /// work goes through this.
    engine: &'a dyn GraphEngine,
    /// A native full-text index tailing the engine's change-feed, when running
    /// over a non-KV engine that has one. Lets `fts.search` be answered on the
    /// native engine; `None` on the KV path (which uses `secondary`) or when no
    /// index was supplied (then `fts.search` surfaces
    /// [`ExecError::EngineCapability`]).
    native_fts: Option<&'a crate::native_fts::NativeFtsIndex>,
    /// A native relationship full-text index tailing the engine's change-feed,
    /// when running over a non-KV engine that has one. Lets
    /// `fts.searchRelationships` be answered on the native engine; `None` on the
    /// KV path (which uses `secondary`) or when no index was supplied (then
    /// `fts.searchRelationships` surfaces [`ExecError::EngineCapability`]).
    native_fts_rel: Option<&'a crate::native_fts::NativeFtsRelIndex>,
    /// A native secondary-label index tailing the engine's change-feed, when
    /// running over a non-KV engine that has one. Lets `MATCH (n:Label)` gather
    /// candidates from `nodes_by_kind(label) ∪ node_ids(label)` instead of a
    /// full node scan. `None` on the KV path (which scans `list_recent`) or when
    /// no index was supplied (then native label scans fall back to `all_nodes`).
    native_labels: Option<&'a crate::native_label_index::NativeLabelIndex>,
    /// A native property-value index tailing the engine's change-feed, when
    /// running over a non-KV engine that has one. Lets an inline equality
    /// pattern `MATCH (n {key: value})` gather candidates from an index lookup
    /// instead of a full node scan. `None` on the KV path (which scans
    /// `list_recent`) or when no index was supplied (then the scan is used).
    native_props: Option<&'a crate::native_property_index::NativePropertyIndex>,
    /// The opt-in nested-path index (issue #578): serves `WHERE n.a.b …`
    /// pushdown when a declared path index covers the pattern. `None` when
    /// none was supplied.
    native_paths: Option<&'a crate::native_path_index::NativePathIndex>,
    /// The opt-in trigram text index (issue #589): serves `WHERE n.prop
    /// CONTAINS / STARTS WITH / ENDS WITH …` pushdown when a declared text
    /// index covers the pattern. `None` when none was supplied.
    native_texts: Option<&'a crate::native_text_index::NativeTextIndex>,
    /// The opt-in point index (issue #764): serves `drevo.spatial.nearest`
    /// when a declared point index covers the label and properties. `None`
    /// when none was supplied.
    native_points: Option<&'a crate::native_point_index::NativePointIndex>,
    /// Memoised `NodeValue` projections for unchanged native records; hits are
    /// `Arc::ptr_eq`-validated against the live node, so staleness can only
    /// cost speed, never correctness.
    native_values: Option<&'a crate::native_value_cache::NativeValueCache>,
    /// The nodes an explicit transaction wrote in earlier statements, added
    /// to every index lookup (see [`NativeQueryContext::tx_written`]).
    native_tx_written: Option<&'a std::collections::HashSet<u64>>,
    /// Once the statement has written: the nodes its transaction has written
    /// so far, this statement included, and how many of the transaction's
    /// writes they were read from (see [`Self::refresh_written`]).
    written_so_far: std::cell::RefCell<(usize, std::collections::HashSet<u64>)>,
    /// At most how many rows the MATCH being run has to produce: the next
    /// clause keeps only that many (`WITH … LIMIT k`, see `limit_cap`).
    match_cap: Option<usize>,
    /// The next clause sorts the MATCH's rows and keeps the first `keep`
    /// (`WITH … ORDER BY … LIMIT k`, see `top_cap`): the MATCH visits every
    /// candidate but holds only the `keep` best rows (#743).
    match_top: Option<TopSpec>,
    /// What the clause after the current MATCH aggregates, when the MATCH
    /// can fold its rows (see [`FoldSpec`]).
    match_fold: Option<FoldSpec>,
    /// The groups the last MATCH folded, for the aggregating clause after it.
    folded: Option<KeyedRows>,
    /// What the `RETURN` after the current MATCH projects, when the MATCH
    /// can project its rows as it makes them (see [`ProjectSpec`]).
    match_project: Option<ProjectSpec>,
    /// The rows the last MATCH projected, for the `RETURN` after it.
    projected: Option<Vec<ProjectedRow>>,
    /// A server-side text embedder for the native path (RFC #307 Phase
    /// 4/7): lets `drevo.semantic.embed` / `.query` / `.queryRel` run
    /// without a KV secondary store. `None` on the KV path (which uses the
    /// secondary's installed embedder) or when the serving layer has none.
    /// Only the `http`-gated semantic procedures read it.
    #[cfg_attr(not(feature = "http"), allow(dead_code))]
    native_embedder: Option<QueryEmbedder<'a>>,
    /// The reranker of hybrid-search candidates (#900), when installed.
    native_reranker: Option<&'a std::sync::Arc<dyn crate::rerank::Reranker>>,
    /// The native semantic control plane (register/status/reindex), when running
    /// over the durable-native serving layer (issue #447). Lets the
    /// `drevo.semantic.register` / `.registerRel` / `.status` procedures manage
    /// the native registry instead of the KV `secondary`. `None` on the KV path
    /// (which uses `secondary`) or when the serving layer did not supply one.
    native_semantic: Option<&'a crate::native_service::NativeService>,
    /// Whether the statement runs inside an explicit transaction
    /// ([`NativeQueryContext::in_transaction`]).
    in_transaction: bool,
    /// The statement's transaction and its graph
    /// ([`NativeQueryContext::tx`]).
    native_tx: Option<(&'a crate::native::NativeGraph, crate::native::NativeTxId)>,
    /// The signed-in user's privileges ([`NativeQueryContext::restriction`]).
    restriction: Option<Restriction<'a>>,
    /// The names the database held when this statement first needed them,
    /// for the `NAME MANAGEMENT` check of a user who lacks it.
    known_names: std::cell::OnceCell<Arc<KnownNames>>,
    /// What the client allows ([`NativeQueryContext::access`]).
    access: Access,
    /// [`restriction`](Self::restriction) when reads must be narrowed: the
    /// user may not see every node, relationship or property (#636).
    read_filter: Option<Restriction<'a>>,
    /// What [`read_filter`](Self::read_filter) decided, per node label set
    /// and relationship type, for this statement: one lookup per element
    /// instead of one privilege check per element and property.
    read_memo: std::cell::RefCell<ReadMemo>,
    /// Set while a procedure runs: what it evaluates (its arguments, its
    /// configuration map) reaches it with every temporal value as ISO 8601
    /// text, the form procedures were written for (`asOf: datetime()`).
    in_procedure: std::cell::Cell<bool>,
    /// How deep [`eval`](Self::eval) is in an expression, so that only the
    /// value of the whole expression is turned to text for a procedure.
    eval_depth: std::cell::Cell<u32>,
    /// The last question a graph-RAG call embedded and its vector: the
    /// learned scope decider and the search's vector leg embed the same
    /// question, and the embedding service is asked once.
    #[cfg(feature = "http")]
    rag_question_vector: std::cell::RefCell<Option<(String, Vec<f32>)>>,
    /// Conjunctive equality / `IN` constraints lifted from the current `MATCH`'s
    /// `WHERE` clause (`variable → [constraint]`), so a term like
    /// `WHERE n.status = 'open'` or `WHERE n.status IN ['open','pending']`
    /// narrows the head-node scan through the native property index exactly as an
    /// inline `{status: 'open'}` pattern would. Set per `MATCH` in
    /// [`run_match`](Self::run_match); empty for a `MATCH` with no `WHERE`. Only
    /// used on the native engine's scan path; the full `WHERE` predicate is still
    /// evaluated exactly afterwards, so this only ever narrows the candidate set,
    /// never changes the result.
    pushdown: HashMap<String, Vec<PushConstraint>>,
    params: HashMap<String, Value>,
    /// Pattern bindings produced so far. Each `MATCH` multiplies the
    /// binding set; `CREATE` augments every existing binding (or
    /// produces a single empty binding if none exist yet).
    bindings: Vec<Bindings>,
    stats: ExecStats,
    result_columns: Vec<String>,
    result_rows: Vec<Vec<Value>>,
}

impl<'a> Executor<'a> {
    /// An executor of one statement over `engine` with the indexes and
    /// privileges of `ctx`.
    fn new(
        engine: &'a dyn GraphEngine,
        ctx: &NativeQueryContext<'a>,
        params: HashMap<String, Value>,
    ) -> Self {
        Executor {
            engine,
            native_fts: ctx.fts,
            native_fts_rel: ctx.fts_rel,
            native_labels: ctx.labels,
            native_props: ctx.properties,
            native_paths: ctx.paths,
            native_texts: ctx.texts,
            native_points: ctx.points,
            native_values: ctx.values,
            native_tx_written: ctx.tx_written,
            written_so_far: std::cell::RefCell::default(),
            native_embedder: ctx.embedder,
            native_reranker: ctx.reranker,
            native_semantic: ctx.semantic,
            in_transaction: ctx.in_transaction,
            native_tx: ctx.tx,
            restriction: ctx.restriction,
            known_names: std::cell::OnceCell::new(),
            access: ctx.access,
            read_filter: ctx
                .restriction
                .filter(|r| !r.context.reads_everything(r.database)),
            read_memo: std::cell::RefCell::default(),
            in_procedure: std::cell::Cell::new(false),
            eval_depth: std::cell::Cell::new(0),
            #[cfg(feature = "http")]
            rag_question_vector: std::cell::RefCell::default(),
            pushdown: HashMap::new(),
            match_cap: None,
            match_top: None,
            match_fold: None,
            folded: None,
            match_project: None,
            projected: None,
            params,
            bindings: vec![HashMap::new()],
            stats: ExecStats::default(),
            result_columns: Vec::new(),
            result_rows: Vec::new(),
        }
    }
}

// Default initial result fields - Rust struct init helper.
impl<'a> Executor<'a> {
    /// `nv` as the signed-in user may see it (#636): `None` when the user may
    /// not traverse it, otherwise without the properties the user may not
    /// read.
    fn visible_node(&self, nv: Arc<NodeValue>) -> Option<Arc<NodeValue>> {
        let Some(r) = self.read_filter else {
            return Some(nv);
        };
        let mut memo = self.read_memo.borrow_mut();
        if !memo.nodes.contains_key(nv.labels.as_slice()) {
            let labels: Vec<&str> = nv.labels.iter().map(String::as_str).collect();
            let traversable = r.context.can_traverse_node(r.database, &labels);
            memo.nodes.insert(
                nv.labels.clone(),
                ElementView {
                    traversable,
                    readable: HashMap::new(),
                },
            );
        }
        let view = memo.nodes.get_mut(nv.labels.as_slice())?;
        if !view.traversable {
            return None;
        }
        let mut all = true;
        for key in nv.properties.keys() {
            let ok = match view.readable.get(key) {
                Some(&ok) => ok,
                None => {
                    let labels: Vec<&str> = nv.labels.iter().map(String::as_str).collect();
                    let element = drevo_auth::privileges::Element::Node(&labels);
                    let ok = r.context.can_read_property(r.database, element, key);
                    view.readable.insert(key.clone(), ok);
                    ok
                }
            };
            all &= ok;
        }
        if all {
            return Some(nv);
        }
        let mut redacted = (*nv).clone();
        redacted
            .properties
            .retain(|k, _| view.readable.get(k).copied().unwrap_or(false));
        Some(Arc::new(redacted))
    }

    /// The projection of a stored node, as the signed-in user may see it.
    fn seen_node(&self, node: &Arc<Node>) -> Option<Arc<NodeValue>> {
        self.visible_node(self.project_node(node))
    }

    /// Whether the signed-in user may traverse relationships of `edge`'s
    /// type. Its two nodes are checked where they are reached.
    fn edge_traversable(&self, edge: &Edge) -> bool {
        let Some(r) = self.read_filter else {
            return true;
        };
        let mut memo = self.read_memo.borrow_mut();
        if let Some(view) = memo.relationships.get(&edge.kind) {
            return view.traversable;
        }
        let traversable = r.context.can_traverse_relationship(r.database, &edge.kind);
        memo.relationships.insert(
            edge.kind.clone(),
            ElementView {
                traversable,
                readable: HashMap::new(),
            },
        );
        traversable
    }

    /// `rv` without the properties the signed-in user may not read.
    fn redact_relationship(&self, rv: Arc<RelationshipValue>) -> Arc<RelationshipValue> {
        let Some(r) = self.read_filter else {
            return rv;
        };
        if rv.properties.is_empty() {
            return rv;
        }
        let mut memo = self.read_memo.borrow_mut();
        let view = memo
            .relationships
            .entry(rv.kind.clone())
            .or_insert_with(|| ElementView {
                traversable: r.context.can_traverse_relationship(r.database, &rv.kind),
                readable: HashMap::new(),
            });
        let element = drevo_auth::privileges::Element::Relationship(&rv.kind);
        let mut all = true;
        for key in rv.properties.keys() {
            let ok = match view.readable.get(key) {
                Some(&ok) => ok,
                None => {
                    let ok = r.context.can_read_property(r.database, element, key);
                    view.readable.insert(key.clone(), ok);
                    ok
                }
            };
            all &= ok;
        }
        if all {
            return rv;
        }
        let mut redacted = (*rv).clone();
        redacted
            .properties
            .retain(|k, _| view.readable.get(k).copied().unwrap_or(false));
        Arc::new(redacted)
    }

    /// The value of a stored edge, as the signed-in user may see it.
    fn seen_edge(&self, edge: &Edge) -> Arc<RelationshipValue> {
        self.redact_relationship(edge_to_value(edge))
    }

    /// `rv` as the signed-in user may see it: `None` when its type or either
    /// of its nodes may not be traversed.
    fn visible_relationship(
        &self,
        rv: Arc<RelationshipValue>,
    ) -> ExecResultT<Option<Arc<RelationshipValue>>> {
        let Some(r) = self.read_filter else {
            return Ok(Some(rv));
        };
        if !r.context.can_traverse_relationship(r.database, &rv.kind) {
            return Ok(None);
        }
        for id in [rv.from_id, rv.to_id] {
            match self.engine().get_node(id)? {
                Some(n) if self.seen_node(&n).is_some() => {}
                _ => return Ok(None),
            }
        }
        Ok(Some(self.redact_relationship(rv)))
    }

    /// A value as the signed-in user may see it, for procedure output: `None`
    /// when it is (or a path through) something hidden; lists drop hidden
    /// members and maps redact theirs.
    fn visible_value(&self, v: Value) -> ExecResultT<Option<Value>> {
        if self.read_filter.is_none() {
            return Ok(Some(v));
        }
        Ok(match v {
            Value::Node(nv) => self.visible_node(nv).map(Value::Node),
            Value::Relationship(rv) => self.visible_relationship(rv)?.map(Value::Relationship),
            Value::Path(p) => {
                let mut nodes = Vec::with_capacity(p.nodes.len());
                for n in &p.nodes {
                    match self.visible_node(n.clone()) {
                        Some(n) => nodes.push(n),
                        None => return Ok(None),
                    }
                }
                let mut relationships = Vec::with_capacity(p.relationships.len());
                for r in &p.relationships {
                    match self.visible_relationship(r.clone())? {
                        Some(r) => relationships.push(r),
                        None => return Ok(None),
                    }
                }
                Some(Value::Path(Arc::new(PathValue {
                    nodes,
                    relationships,
                })))
            }
            Value::List(items) => {
                let mut out = Vec::with_capacity(items.len());
                for item in items {
                    if let Some(item) = self.visible_value(item)? {
                        out.push(item);
                    }
                }
                Some(Value::List(out))
            }
            Value::Map(m) => {
                let mut out = BTreeMap::new();
                for (k, item) in m {
                    out.insert(k, self.visible_value(item)?.unwrap_or(Value::Null));
                }
                Some(Value::Map(out))
            }
            other => Some(other),
        })
    }

    /// Procedure output as the signed-in user may see it: a row holding
    /// something hidden is dropped.
    fn visible_rows(&self, rows: Vec<Vec<Value>>) -> ExecResultT<Vec<Vec<Value>>> {
        if self.read_filter.is_none() {
            return Ok(rows);
        }
        let mut out = Vec::with_capacity(rows.len());
        'rows: for row in rows {
            let mut kept = Vec::with_capacity(row.len());
            for v in row {
                match self.visible_value(v)? {
                    Some(v) => kept.push(v),
                    None => continue 'rows,
                }
            }
            out.push(kept);
        }
        Ok(out)
    }

    /// Refuse a graph write the signed-in user may not make (#636).
    fn guard_write(
        &self,
        action: drevo_auth::privileges::Action,
        element: drevo_auth::privileges::Element<'_>,
        name: Option<&str>,
    ) -> ExecResultT<()> {
        let Some(r) = self.restriction else {
            return Ok(());
        };
        if r.writes_everything() || r.context.can_write(action, r.database, element, name) {
            return Ok(());
        }
        let what = match element {
            drevo_auth::privileges::Element::Node(labels) => format!("node :{}", labels.join(":")),
            drevo_auth::privileges::Element::Relationship(t) => format!("relationship :{t}"),
            drevo_auth::privileges::Element::None => "the graph".to_string(),
        };
        let name = name.map(|n| format!(" `{n}`")).unwrap_or_default();
        Err(ExecError::Forbidden {
            message: format!(
                "{}{name} on {what} is not allowed in database '{}'",
                action.keyword(),
                r.database
            ),
        })
    }

    /// Refuse a write to node `nv` (create, delete, a property or a label).
    fn guard_node(
        &self,
        action: drevo_auth::privileges::Action,
        labels: &[String],
        name: Option<&str>,
    ) -> ExecResultT<()> {
        if self.restriction.is_none_or(|r| r.writes_everything()) {
            return Ok(());
        }
        let labels: Vec<&str> = labels.iter().map(String::as_str).collect();
        self.guard_write(action, drevo_auth::privileges::Element::Node(&labels), name)
    }

    /// Refuse a write to a relationship of `kind`.
    fn guard_relationship(
        &self,
        action: drevo_auth::privileges::Action,
        kind: &str,
        name: Option<&str>,
    ) -> ExecResultT<()> {
        self.guard_write(
            action,
            drevo_auth::privileges::Element::Relationship(kind),
            name,
        )
    }

    /// `NAME MANAGEMENT`: a write that would bring in a label, relationship
    /// type or property key the database does not know yet needs it, as in
    /// Neo4j. `WRITE` alone covers only the names already there. A name is
    /// known once a node or relationship has carried it since the database
    /// was opened.
    ///
    /// Writes a built-in procedure makes for itself (a `ContextTrace`, a
    /// `Source`, an `IngestJob`, ...) use names the procedure defines, not
    /// the user's; the procedure is gated by `EXECUTE PROCEDURE` and `WRITE`.
    fn guard_new_name(&self, kind: NameKind, name: &str) -> ExecResultT<()> {
        use drevo_auth::privileges::Action;
        let Some(r) = self.restriction else {
            return Ok(());
        };
        if self.in_procedure.get() {
            return Ok(());
        }
        if r.context.can_database(Action::NameManagement, r.database) {
            return Ok(());
        }
        let known = match self.known_names.get() {
            Some(known) => Arc::clone(known),
            None => {
                let known = match self.native_semantic {
                    Some(svc) => svc.known_names()?,
                    None => Arc::new(KnownNames::scan(self.engine())?),
                };
                Arc::clone(self.known_names.get_or_init(|| known))
            }
        };
        if known.contains(kind, name) {
            return Ok(());
        }
        Err(ExecError::Forbidden {
            message: format!(
                "creating the new {} `{name}` needs {} in database '{}'",
                kind.noun(),
                Action::NameManagement.keyword(),
                r.database
            ),
        })
    }

    /// `guard_new_name` for each property key in `keys` that gets a value.
    fn guard_new_keys<'k>(
        &self,
        keys: impl IntoIterator<Item = (&'k String, &'k Value)>,
    ) -> ExecResultT<()> {
        for (key, value) in keys {
            if !matches!(value, Value::Null) {
                self.guard_new_name(NameKind::PropertyKey, key)?;
            }
        }
        Ok(())
    }

    /// `EXECUTE FUNCTION`: a user-defined function (a namespaced one, like
    /// `apoc.text.levenshteinDistance`) the user may not execute fails the
    /// statement, as a denied procedure does. As in Neo4j, built-in functions
    /// (`toUpper`, `size`, ...) are not governed by the privilege. `PUBLIC`
    /// holds `EXECUTE FUNCTION *` by default.
    fn guard_function(&self, name: &[String]) -> ExecResultT<()> {
        let Some(r) = self.restriction else {
            return Ok(());
        };
        if name.len() < 2 {
            return Ok(());
        }
        let name = name.join(".");
        if !r.context.can_execute_function(&name) {
            return Err(ExecError::Forbidden {
                message: format!("executing function `{name}` is not allowed"),
            });
        }
        Ok(())
    }

    /// Refuse a `CALL` the signed-in user may not make: every procedure needs
    /// `EXECUTE PROCEDURE`; the two-phase-commit resolvers also need `EXECUTE
    /// ADMIN PROCEDURES`, and the ones that build vector indexes `INDEX
    /// MANAGEMENT`.
    fn guard_procedure(&self, name: &str) -> ExecResultT<()> {
        use drevo_auth::privileges::Action;
        if self.access == Access::Read && !READ_PROCEDURES.contains(&name) {
            return Err(ExecError::AccessMode {
                message: read_refusal(&refused_procedure(name)),
            });
        }
        let Some(r) = self.restriction else {
            return Ok(());
        };
        if !r.context.can_execute_procedure(name) {
            return Err(ExecError::Forbidden {
                message: format!("executing procedure `{name}` is not allowed"),
            });
        }
        match name {
            "drevo.tx.commitPrepared"
            | "drevo.tx.rollbackPrepared"
            | "drevo.tx.heuristicRollback"
            | "drevo.tx.listPrepared"
            | "drevo.storage.vacuum" => {
                if !r.context.has_dbms(Action::ExecuteAdminProcedures) {
                    return Err(ExecError::Forbidden {
                        message: format!(
                            "`{name}` is an administration procedure and needs EXECUTE ADMIN PROCEDURES"
                        ),
                    });
                }
                Ok(())
            }
            "drevo.semantic.register"
            | "drevo.semantic.registerRel"
            | "drevo.semantic.reindex"
            | "drevo.semantic.reindexRel"
            | "drevo.indexes.setSecondary" => self.guard_database(Action::IndexManagement),
            RAG_PRUNE => {
                if !r.context.has_dbms(Action::ExecuteAdminProcedures) {
                    return Err(ExecError::Forbidden {
                        message: format!(
                            "`{name}` deletes context traces and needs EXECUTE ADMIN PROCEDURES"
                        ),
                    });
                }
                Ok(())
            }
            "drevo.sequence.create" | "drevo.sequence.drop" => {
                if !r.context.has_dbms(Action::ExecuteAdminProcedures) {
                    return Err(ExecError::Forbidden {
                        message: format!(
                            "`{name}` changes sequences and needs EXECUTE ADMIN PROCEDURES"
                        ),
                    });
                }
                Ok(())
            }
            // A trigger runs its statement for every later commit, so
            // changing triggers is administration, as in APOC.
            name if name.starts_with("apoc.trigger.") && name != "apoc.trigger.list" => {
                if !r.context.has_dbms(Action::ExecuteAdminProcedures) {
                    return Err(ExecError::Forbidden {
                        message: format!(
                            "`{name}` changes triggers and needs EXECUTE ADMIN PROCEDURES"
                        ),
                    });
                }
                Ok(())
            }
            _ => Ok(()),
        }
    }

    /// Refuse a database privilege (index or constraint management, …).
    fn guard_database(&self, action: drevo_auth::privileges::Action) -> ExecResultT<()> {
        let Some(r) = self.restriction else {
            return Ok(());
        };
        if r.context.can_database(action, r.database) {
            return Ok(());
        }
        Err(ExecError::Forbidden {
            message: format!(
                "{} is not allowed in database '{}'",
                action.keyword(),
                r.database
            ),
        })
    }

    /// The graph store viewed through the [`GraphEngine`] seam (RFC
    /// `docs/rfc-native-core.md`, #307). Node/edge/adjacency paths go through
    /// this rather than reaching into a concrete store's inherent methods, so
    /// they follow the engine when a native `drevo-core` is swapped in. The
    /// returned reference carries the `'a` lifetime of the borrowed store (not
    /// `&self`), so it composes in `&mut self` contexts exactly like a direct
    /// field access.
    fn engine(&self) -> &'a dyn GraphEngine {
        self.engine
    }

    /// The capability error raised when a query reaches for a secondary
    /// subsystem (FTS, vector/semantic, keyword extraction) that the active
    /// engine does not carry - i.e. no native index/service was attached for
    /// it. Since the retirement of the KV executor entry there is no KV
    /// fallback: the durable-native serving layer supplies these through its
    /// native index stack, and every other engine fails deterministically here
    /// instead of panicking or answering wrongly.
    fn engine_capability(feature: &str) -> ExecError {
        ExecError::EngineCapability {
            feature: feature.to_string(),
        }
    }

    /// The best `limit` full-text matches of `query` among the nodes this
    /// statement sees, as `(id, BM25 score)`, best first: the committed
    /// index, completed with what the statement's transaction has changed so
    /// far - the hits and scores the search gives once it commits.
    fn full_text_nodes(
        &self,
        feature: &str,
        query: &str,
        limit: usize,
        mode: FtsMatch,
    ) -> ExecResultT<Vec<(u64, f32)>> {
        let index = self
            .native_fts
            .ok_or_else(|| Self::engine_capability(feature))?;
        Ok(match self.full_text_changes(feature)? {
            Some(changes) => index.search_matching_with_changes(query, limit, mode, &changes.nodes),
            None => index.search_matching(query, limit, mode),
        })
    }

    /// [`full_text_nodes`](Self::full_text_nodes) for relationships.
    fn full_text_relationships(
        &self,
        feature: &str,
        query: &str,
        limit: usize,
        mode: FtsMatch,
    ) -> ExecResultT<Vec<(u64, f32)>> {
        let index = self
            .native_fts_rel
            .ok_or_else(|| Self::engine_capability(feature))?;
        Ok(match self.full_text_changes(feature)? {
            Some(changes) => index.search_matching_with_changes(query, limit, mode, &changes.edges),
            None => index.search_matching(query, limit, mode),
        })
    }

    /// The optional config argument of `fts.search` /
    /// `fts.searchRelationships`: `{ftsMode: 'all' | 'any'}`, `'all'` when
    /// absent or `null`.
    fn full_text_config(
        &self,
        name: &str,
        arg: Option<&Expression>,
        span: Span,
    ) -> ExecResultT<FtsMatch> {
        let refuse = |message: String| ExecError::InvalidProcedureCall {
            name: name.to_string(),
            message,
            span,
        };
        let config = match arg {
            Some(arg) => self.eval(arg, &Bindings::new())?,
            None => Value::Null,
        };
        let map = match config {
            Value::Null => return Ok(FtsMatch::All),
            Value::Map(map) => map,
            other => {
                return Err(refuse(format!(
                    "the config must be a map, got {}",
                    other.type_name()
                )))
            }
        };
        let mut mode = FtsMatch::All;
        for (key, value) in &map {
            match key.as_str() {
                "ftsMode" if matches!(value, Value::Null) => {}
                "ftsMode" => {
                    mode = crate::cypher::hybrid::parse_fts_mode(value).map_err(refuse)?;
                }
                other => {
                    return Err(refuse(format!(
                        "unknown config key `{other}`; expected ftsMode"
                    )))
                }
            }
        }
        Ok(mode)
    }

    /// What the statement's transaction has changed so far, for a full-text
    /// search to read; `None` when that is nothing. A statement that has
    /// written with no transaction attached is refused with
    /// [`ExecError::IndexBehindWrites`]: full-text has no exact-scan fallback
    /// that could see those writes.
    fn full_text_changes(&self, feature: &str) -> ExecResultT<Option<crate::native::TxChanges>> {
        match self.native_tx {
            Some((graph, tx)) => Ok(graph.tx_changes(tx).filter(|c| !c.is_empty())),
            None if self.statement_has_written() => Err(ExecError::IndexBehindWrites {
                feature: feature.to_string(),
            }),
            None => Ok(None),
        }
    }

    /// Embed query text server-side through the native path's attached
    /// embedder. Without one, surfaces the engine-capability error - there is
    /// no KV secondary embedder to fall back to.
    #[cfg(feature = "http")]
    fn embed_query_text(&self, proc_name: &str, text: &str, span: Span) -> ExecResultT<Vec<f32>> {
        // The embedding service is outside the transaction: a READ session
        // does not send it text (#825).
        if self.access == Access::Read && self.native_embedder.is_some() {
            return Err(ExecError::AccessMode {
                message: read_refusal(&format!(
                    "embed text through the embedding service (`{proc_name}`)"
                )),
            });
        }
        let embed_err = |e: crate::embeddings::EmbeddingsError| ExecError::InvalidProcedureCall {
            name: proc_name.to_string(),
            message: e.to_string(),
            span,
        };
        if let Some(embedder) = self.native_embedder {
            return embedder.embed_query(text).map_err(embed_err);
        }
        Err(Self::engine_capability("semantic embedding"))
    }

    /// Project the rows of a query whose last clause is `CALL … YIELD …`: the
    /// yielded columns (by alias, else name), one row per binding. A `CALL`
    /// without `YIELD` already set the result itself.
    fn project_trailing_yield(&mut self, c: &CallClause) {
        let Some(items) = &c.yields else {
            return;
        };
        let names: Vec<String> = if items.is_empty() {
            procedure_columns(&c.name.join("."))
                .unwrap_or(&[])
                .iter()
                .map(|col| (*col).to_string())
                .collect()
        } else {
            items
                .iter()
                .map(|i| i.alias.clone().unwrap_or_else(|| i.name.clone()))
                .collect()
        };
        self.result_rows = self
            .bindings
            .iter()
            .map(|row| {
                names
                    .iter()
                    .map(|n| row.get(n).cloned().unwrap_or(Value::Null))
                    .collect()
            })
            .collect();
        self.result_columns = names;
    }

    fn take_result(self) -> ExecResult {
        ExecResult {
            columns: self.result_columns,
            rows: self.result_rows,
            stats: self.stats,
        }
    }

    /// Run the clauses of one single query in order over the current rows.
    fn run_clauses(&mut self, clauses: &[Clause]) -> ExecResultT<()> {
        for (i, clause) in clauses.iter().enumerate() {
            // A MATCH whose rows the next clause cuts to a LIMIT need not
            // produce more than that (#714).
            let next = clauses.get(i + 1);
            (self.match_cap, self.match_top) = match clause {
                Clause::Match(_) => (self.limit_cap(next), self.top_cap(next)),
                _ => (None, None),
            };
            self.match_fold = match clause {
                Clause::Match(_) => self.fold_spec(next),
                _ => None,
            };
            self.match_project = match clause {
                Clause::Match(_)
                    if self.match_cap.is_none()
                        && self.match_top.is_none()
                        && self.match_fold.is_none() =>
                {
                    self.project_spec(next)
                }
                _ => None,
            };
            self.run_clause(clause)?;
            if !matches!(clause, Clause::Match(_)) {
                self.folded = None;
                self.projected = None;
            }
        }
        self.match_cap = None;
        self.match_top = None;
        self.match_fold = None;
        self.folded = None;
        self.match_project = None;
        self.projected = None;
        Ok(())
    }

    /// `CALL { ... }` (issue #865): run the body once for each incoming row.
    ///
    /// The body starts from one row holding the variables it imports. When
    /// it ends with `RETURN`, each row it returns is joined to the incoming
    /// row, and an incoming row with no returned row is dropped. When it
    /// does not, it runs for its writes and the incoming row passes through.
    /// The body runs in this executor, so its writes, their counters, the
    /// transaction, the privileges and the time limit are the statement's.
    fn run_call_subquery(&mut self, sub: &CallSubquery) -> ExecResultT<()> {
        let returns = subquery_returns(&sub.body);
        let distinct = matches!(union_kind(&sub.body)?, Some(UnionKind::Distinct));
        let outer = std::mem::take(&mut self.bindings);
        let mut joined = Vec::with_capacity(outer.len());
        for row in outer {
            let start = self.subquery_scope(sub, &row)?;
            let mut columns: Option<Vec<String>> = None;
            let mut rows: Vec<Vec<Value>> = Vec::new();
            for part in &sub.body.parts {
                self.bindings = vec![start.clone()];
                self.run_clauses(&part.query.clauses)?;
                if !returns {
                    continue;
                }
                let arm_columns = std::mem::take(&mut self.result_columns);
                rows.append(&mut self.result_rows);
                match &columns {
                    None => columns = Some(arm_columns),
                    Some(expected) if *expected != arm_columns => {
                        return Err(ExecError::UnionMismatch {
                            message: format!(
                                "all arms of a UNION must return the same columns: \
                                 expected {expected:?}, this arm returns {arm_columns:?}"
                            ),
                            span: first_clause_span(&part.query.clauses),
                        });
                    }
                    Some(_) => {}
                }
            }
            if !returns {
                joined.push(row);
                continue;
            }
            if distinct {
                dedup_rows(&mut rows);
            }
            let columns = columns.unwrap_or_default();
            if let Some(taken) = columns.iter().find(|column| row.contains_key(*column)) {
                return Err(ExecError::InvalidMutation(format!(
                    "the CALL {{ ... }} subquery returns `{taken}`, which is already a variable \
                     of the outer query; return it under another name"
                )));
            }
            for values in rows {
                let mut out = row.clone();
                out.extend(columns.iter().cloned().zip(values));
                joined.push(out);
            }
        }
        self.bindings = joined;
        Ok(())
    }

    /// The row a subquery's body starts from: the outer variables it
    /// imports out of `row`.
    fn subquery_scope(&self, sub: &CallSubquery, row: &Bindings) -> ExecResultT<Bindings> {
        match &sub.imports {
            SubqueryImports::All => Ok(row.clone()),
            SubqueryImports::Variables(names) => {
                let mut scope = Bindings::with_capacity(names.len());
                for name in names {
                    let value = row.get(name).ok_or_else(|| ExecError::UnboundVariable {
                        name: name.clone(),
                        span: sub.span,
                    })?;
                    scope.insert(name.clone(), value.clone());
                }
                Ok(scope)
            }
            // A leading `WITH` picks the outer variables it names; a body
            // that starts with anything else sees none.
            SubqueryImports::LeadingWith => {
                let imports = sub
                    .body
                    .parts
                    .iter()
                    .all(|part| matches!(part.query.clauses.first(), Some(Clause::With(_))));
                Ok(if imports {
                    row.clone()
                } else {
                    Bindings::new()
                })
            }
        }
    }

    /// `EXPLAIN query` / `PROFILE query` (issue #868): the steps of the
    /// query as the statement's rows.
    ///
    /// `EXPLAIN` runs nothing: the query was checked in the upfront sweep,
    /// and its plan is written from the text and the indexes the store
    /// has. `PROFILE` runs every clause in this executor - its writes
    /// happen and are counted - and adds to the last step of each clause
    /// the rows the clause left and the time it took.
    fn run_explain(&mut self, e: &crate::cypher::ast::ExplainClause) -> ExecResultT<()> {
        let mut planner = explain::Planner::new(explain::Indexes {
            properties: self.native_props.is_some(),
            labels: self.native_labels.is_some(),
        });
        let text = |s: &str| Value::String(s.to_string());
        let mut rows: Vec<Vec<Value>> = Vec::new();
        let mut push = |steps: Vec<explain::Step>, measured: Option<(usize, Value)>| {
            let last = steps.len().saturating_sub(1);
            for (i, step) in steps.into_iter().enumerate() {
                let mut row = vec![
                    Value::Integer(rows.len() as i64 + 1),
                    text(step.operator),
                    Value::String(step.details),
                ];
                if e.profile {
                    match &measured {
                        Some((produced, ms)) if i == last => {
                            row.push(Value::Integer(*produced as i64));
                            row.push(ms.clone());
                        }
                        _ => row.extend([Value::Null, Value::Null]),
                    }
                }
                rows.push(row);
            }
        };
        if e.profile {
            for part in &e.query.parts {
                if let Some(kind) = part.union {
                    let union = explain::Step {
                        operator: "Union",
                        details: format!("{kind:?}").to_uppercase(),
                    };
                    push(vec![union], None);
                }
                planner.start_arm();
                self.bindings = vec![Bindings::new()];
                let clauses = &part.query.clauses;
                for (i, clause) in clauses.iter().enumerate() {
                    let next = clauses.get(i + 1);
                    (self.match_cap, self.match_top) = match clause {
                        Clause::Match(_) => (self.limit_cap(next), self.top_cap(next)),
                        _ => (None, None),
                    };
                    let started = profile_clock();
                    self.run_clause(clause)?;
                    let ms = profile_elapsed_ms(started);
                    let produced = match clause {
                        Clause::Return(_) => self.result_rows.len(),
                        _ => self.bindings.len(),
                    };
                    push(planner.clause(clause), Some((produced, ms)));
                }
                self.match_cap = None;
                self.match_top = None;
                // The rows of the query itself are not the statement's.
                self.result_rows.clear();
            }
        } else {
            push(planner.query(&e.query), None);
        }
        self.result_columns = ["step", "operator", "details"]
            .into_iter()
            .chain(e.profile.then_some(["rows", "ms"]).into_iter().flatten())
            .map(str::to_string)
            .collect();
        self.result_rows = rows;
        self.bindings = Vec::new();
        Ok(())
    }

    fn run_clause(&mut self, clause: &Clause) -> ExecResultT<()> {
        match clause {
            Clause::CallSubquery(sub) => self.run_call_subquery(sub),
            Clause::Explain(e) => self.run_explain(e),
            Clause::Match(m) => self.run_match(m),
            Clause::Create(c) => self.run_create(c),
            Clause::Return(r) => self.run_return(r),
            Clause::Merge(m) => self.run_merge(m),
            Clause::Delete(d) => self.run_delete(d),
            Clause::Set(s) => self.run_set(s),
            Clause::Remove(r) => self.run_remove(r),
            Clause::With(w) => self.run_with(w),
            Clause::Unwind(u) => self.run_unwind(u),
            Clause::Foreach(f) => self.run_foreach(f),
            Clause::Call(c) => self.run_call(c),
            Clause::Search(s) => self.run_search(s),
            Clause::CreateVectorIndex(c) => self.run_create_vector_index(c),
            Clause::CreatePathIndex(c) => self.run_create_path_index(c),
            Clause::DropIndex(d) => self.run_drop_index(d),
            Clause::CreateConstraint(c) => self.run_create_constraint(c),
            Clause::DropConstraint(d) => self.run_drop_constraint(d),
            // Accepted, no-op (drevo auto-indexes), but still a schema
            // command: it needs the privilege a real one would.
            Clause::SchemaNoop(n) => self.guard_database(if n.kind == "constraint" {
                drevo_auth::privileges::Action::ConstraintManagement
            } else {
                drevo_auth::privileges::Action::IndexManagement
            }),
        }
    }

    /// `CREATE CONSTRAINT … REQUIRE …` (issues #604, #606): declare the
    /// constraint in the native service, which enforces it from now on.
    /// Produces no rows, like Neo4j schema commands.
    fn run_create_constraint(&mut self, c: &CreateConstraint) -> ExecResultT<()> {
        self.outside_transaction("CREATE CONSTRAINT", c.span)?;
        self.guard_database(drevo_auth::privileges::Action::ConstraintManagement)?;
        let svc = self
            .native_semantic
            .ok_or_else(|| Self::engine_capability("CREATE CONSTRAINT"))?;
        svc.constraint_create(
            c.name.as_deref(),
            &c.label,
            c.kind,
            &c.properties,
            c.if_not_exists,
        )
        .map_err(|e| match e {
            crate::constraint_registry::ConstraintError::Save(e) => ExecError::Storage(e.into()),
            e => ExecError::InvalidMutation(e.to_string()),
        })
    }

    /// `DROP CONSTRAINT <name> [IF EXISTS]` (issue #604).
    fn run_drop_constraint(&mut self, d: &DropConstraint) -> ExecResultT<()> {
        self.outside_transaction("DROP CONSTRAINT", d.span)?;
        self.guard_database(drevo_auth::privileges::Action::ConstraintManagement)?;
        let svc = self
            .native_semantic
            .ok_or_else(|| Self::engine_capability("DROP CONSTRAINT"))?;
        svc.constraint_drop(&d.name, d.if_exists)
            .map_err(|e| match e {
                crate::constraint_registry::ConstraintError::Save(e) => {
                    ExecError::Storage(e.into())
                }
                e => ExecError::InvalidMutation(e.to_string()),
            })
    }

    /// `CREATE INDEX … ON (n.a.b, …)` (issue #578) / `CREATE TEXT INDEX … ON
    /// (n.prop)` (issue #589): register the index definition in the native
    /// service; the index is built before the next statement. Produces no
    /// rows, like Neo4j schema commands.
    fn run_create_path_index(&mut self, c: &CreatePathIndex) -> ExecResultT<()> {
        self.outside_transaction("CREATE INDEX", c.span)?;
        self.guard_database(drevo_auth::privileges::Action::IndexManagement)?;
        let svc = self
            .native_semantic
            .ok_or_else(|| Self::engine_capability("CREATE INDEX"))?;
        svc.path_index_create(
            c.name.as_deref(),
            c.kind,
            c.label.as_deref(),
            c.paths.clone(),
            c.if_not_exists,
        )
        .map_err(|e| match e {
            crate::path_index_registry::IndexError::Save(e) => ExecError::Storage(e.into()),
            e => ExecError::InvalidMutation(e.to_string()),
        })
    }

    /// `DROP INDEX <name> [IF EXISTS]` (issue #578): drop a path or vector index.
    fn run_drop_index(&mut self, d: &DropIndex) -> ExecResultT<()> {
        self.outside_transaction("DROP INDEX", d.span)?;
        self.guard_database(drevo_auth::privileges::Action::IndexManagement)?;
        let svc = self
            .native_semantic
            .ok_or_else(|| Self::engine_capability("DROP INDEX"))?;
        svc.index_drop(&d.name, d.if_exists).map_err(|e| match e {
            crate::path_index_registry::IndexError::Save(e) => ExecError::Storage(e.into()),
            e => ExecError::InvalidMutation(e.to_string()),
        })
    }

    /// `CREATE VECTOR INDEX` (issue #532): register the name→(label, property)
    /// binding in the native service's durable registry, so
    /// `db.index.vector.queryNodes(<name>, …)` can later resolve it. Produces no
    /// rows (Neo4j schema commands return an empty result), only a registration.
    fn run_create_vector_index(&mut self, c: &CreateVectorIndex) -> ExecResultT<()> {
        self.outside_transaction("CREATE VECTOR INDEX", c.span)?;
        self.guard_database(drevo_auth::privileges::Action::IndexManagement)?;
        let svc = self
            .native_semantic
            .ok_or_else(|| Self::engine_capability("CREATE VECTOR INDEX"))?;
        let entity = if c.relationship {
            crate::vector_index_registry::VectorIndexEntity::Relationship
        } else {
            crate::vector_index_registry::VectorIndexEntity::Node
        };
        // A name held by a path index is taken too (names are unique across
        // index kinds); `IF NOT EXISTS` makes that a no-op, as in Neo4j.
        if c.if_not_exists && svc.path_index_list().iter().any(|i| i.name == c.name) {
            return Ok(());
        }
        svc.vector_index_create(&c.name, &c.label, &c.property, entity, c.if_not_exists)
            .map_err(|e| match e {
                crate::vector_index_registry::VectorIndexError::Save(e) => {
                    ExecError::Storage(e.into())
                }
                e => ExecError::InvalidMutation(e.to_string()),
            })?;
        Ok(())
    }

    // ----- MATCH -----------------------------------------------------------

    /// How many rows the clause after a MATCH keeps, when that is all it
    /// does with them: a `WITH` / `RETURN` with a constant `LIMIT` (plus
    /// `SKIP`), no `ORDER BY`, `DISTINCT`, aggregation, or `WITH … WHERE`.
    /// Rows past the cap would be dropped unseen, so the MATCH may stop there.
    fn limit_cap(&self, next: Option<&Clause>) -> Option<usize> {
        let (distinct, items, order_by, skip, limit, filtered) = match next? {
            Clause::With(w) => (
                w.distinct,
                &w.items,
                &w.order_by,
                &w.skip,
                &w.limit,
                w.where_clause.is_some(),
            ),
            Clause::Return(r) => (r.distinct, &r.items, &r.order_by, &r.skip, &r.limit, false),
            _ => return None,
        };
        if distinct || filtered || !order_by.is_empty() {
            return None;
        }
        let aggregates = items.iter().any(|item| match item {
            ProjectionItem::Expression { expr, .. } => contains_aggregation(expr),
            ProjectionItem::Star => false,
        });
        if aggregates {
            return None;
        }
        // Only constants (literals, parameters): a row-dependent or invalid
        // value is the projection's to report.
        let count = |e: &Option<Expression>| -> Option<usize> {
            match e {
                None => Some(0),
                Some(e) => match self.eval(e, &Bindings::new()) {
                    Ok(Value::Integer(n)) if n >= 0 => usize::try_from(n).ok(),
                    _ => None,
                },
            }
        };
        limit.as_ref()?;
        count(skip)?.checked_add(count(limit)?)
    }

    /// The sort and cut the clause after a MATCH applies, when that is all
    /// it does: a `WITH` / `RETURN` with an `ORDER BY` and a constant `LIMIT`
    /// (plus `SKIP`), no `DISTINCT`, aggregation or `WITH … WHERE`. The
    /// MATCH then keeps only the rows that will survive the cut.
    /// The projection the MATCH makes for a `RETURN` after it that neither
    /// aggregates nor cuts its rows (see [`ProjectSpec`]).
    fn project_spec(&self, next: Option<&Clause>) -> Option<ProjectSpec> {
        let Some(Clause::Return(r)) = next else {
            return None;
        };
        // `*` names the variables of the rows, known once they are made.
        if r.limit.is_some()
            || r.items
                .iter()
                .any(|item| matches!(item, ProjectionItem::Star))
        {
            return None;
        }
        let (columns, projections) = self.resolve_projections(&r.items).ok()?;
        if projections.iter().any(contains_aggregation) {
            return None;
        }
        Some(ProjectSpec {
            columns,
            projections,
            order_by: r.order_by.clone(),
        })
    }

    /// `row` projected as the `RETURN` of `spec` projects it, with the sort
    /// key `sort_keyed` gives it.
    fn project_row(&self, spec: &ProjectSpec, row: &Bindings) -> ExecResultT<ProjectedRow> {
        let mut values = Vec::with_capacity(spec.projections.len());
        for proj in &spec.projections {
            values.push(self.eval(proj, row)?);
        }
        let mut key = Vec::with_capacity(spec.order_by.len());
        if !spec.order_by.is_empty() {
            let mut scope = row.clone();
            for (col, val) in spec.columns.iter().zip(values.iter()) {
                scope.entry(col.clone()).or_insert_with(|| val.clone());
            }
            for item in &spec.order_by {
                key.push((self.eval(&item.expression, &scope)?, item.direction));
            }
        }
        Ok((key, values))
    }

    fn fold_spec(&self, next: Option<&Clause>) -> Option<FoldSpec> {
        let items = match next? {
            Clause::With(w) => &w.items,
            Clause::Return(r) => &r.items,
            _ => return None,
        };
        // An invalid projection is the clause's to report.
        let (columns, projections) = self.resolve_projections(items).ok()?;
        let mut calls = Vec::new();
        let mut lifted = Vec::with_capacity(projections.len());
        let mut first_row = false;
        for p in &projections {
            if !contains_aggregation(p) {
                lifted.push(None);
                continue;
            }
            let mut e = p.clone();
            if !lift_aggregates(&mut e, &mut calls) {
                return None;
            }
            first_row |= !matches!(e, Expression::Variable(..));
            lifted.push(Some(e));
        }
        (!calls.is_empty()).then_some(FoldSpec {
            columns,
            projections,
            calls,
            lifted,
            first_row,
        })
    }

    /// Fold `row` into its group of `folder`, as
    /// [`aggregate_rows`](Self::aggregate_rows) groups and
    /// [`eval_aggregate`](Self::eval_aggregate) reads it.
    fn fold_row(&self, folder: &mut Folder, row: &Bindings) -> ExecResultT<()> {
        let mut key = Vec::with_capacity(folder.group_indices.len());
        for &gi in &folder.group_indices {
            key.push(self.eval(&folder.spec.projections[gi], row)?);
        }
        let groups = &folder.groups;
        let pos = match folder
            .index
            .find_or_add(&key, |number| groups[number].0.as_slice())
        {
            Some(pos) => pos,
            None => {
                let fresh = folder.fresh();
                let first = folder.spec.first_row.then(|| row.clone());
                folder.groups.push((key, fresh, first));
                folder.groups.len() - 1
            }
        };
        for (slot, call) in folder.spec.calls.iter().enumerate() {
            let Expression::FunctionCall { args, .. } = call else {
                continue;
            };
            let value = match &args[0] {
                Expression::Star(_) => Value::Bool(true),
                arg => self.eval(arg, row)?,
            };
            if matches!(value, Value::Null) {
                continue;
            }
            match &mut folder.groups[pos].1[slot] {
                Acc::Count(n) => *n += 1,
                Acc::Values(values) => values.push(value),
            }
        }
        Ok(())
    }

    /// The rows of the groups `folder` made, as
    /// [`aggregate_rows`](Self::aggregate_rows) returns them.
    fn finish_fold(&self, mut folder: Folder) -> ExecResultT<KeyedRows> {
        let mut groups = std::mem::take(&mut folder.groups);
        if folder.group_indices.is_empty() && groups.is_empty() {
            // Over no rows a pure aggregation still answers one row.
            groups.push((Vec::new(), folder.fresh(), None));
        }
        let projections = &folder.spec.projections;
        let mut out: KeyedRows = Vec::with_capacity(groups.len());
        for (key, accs, first) in groups {
            let mut row = vec![Value::Null; projections.len()];
            for (slot, &gi) in folder.group_indices.iter().enumerate() {
                row[gi] = key[slot].clone();
            }
            // The aggregates are evaluated over the group's first row, as
            // `eval_with_agg` evaluates what surrounds them.
            let mut scope = first.unwrap_or_default();
            for (index, (acc, call)) in accs.into_iter().zip(&folder.spec.calls).enumerate() {
                let Expression::FunctionCall {
                    name,
                    distinct,
                    span,
                    ..
                } = call
                else {
                    continue;
                };
                let value = match acc {
                    Acc::Count(n) => Value::Integer(n),
                    Acc::Values(mut values) => {
                        if *distinct {
                            dedup_values(&mut values);
                        }
                        fold_values(&name[0].to_ascii_lowercase(), values, *span)?
                    }
                };
                scope.insert(fold_variable(index), value);
            }
            for &ai in &folder.agg_indices {
                if let Some(e) = &folder.spec.lifted[ai] {
                    row[ai] = self.eval(e, &scope)?;
                }
            }
            let mut scope: Bindings = HashMap::new();
            for (index, (col, val)) in folder.spec.columns.iter().zip(row.iter()).enumerate() {
                scope.insert(col.clone(), val.clone());
                scope.insert(projected_column_binding(index), val.clone());
            }
            out.push((row, scope));
        }
        Ok(out)
    }

    fn top_cap(&self, next: Option<&Clause>) -> Option<TopSpec> {
        let (distinct, items, order_by, skip, limit, filtered) = match next? {
            Clause::With(w) => (
                w.distinct,
                &w.items,
                &w.order_by,
                &w.skip,
                &w.limit,
                w.where_clause.is_some(),
            ),
            Clause::Return(r) => (r.distinct, &r.items, &r.order_by, &r.skip, &r.limit, false),
            _ => return None,
        };
        if distinct || filtered || order_by.is_empty() {
            return None;
        }
        let aggregates = items.iter().any(|item| match item {
            ProjectionItem::Expression { expr, .. } => contains_aggregation(expr),
            ProjectionItem::Star => false,
        });
        if aggregates {
            return None;
        }
        let count = |e: &Option<Expression>| -> Option<usize> {
            match e {
                None => Some(0),
                Some(e) => match self.eval(e, &Bindings::new()) {
                    Ok(Value::Integer(n)) if n >= 0 => usize::try_from(n).ok(),
                    _ => None,
                },
            }
        };
        limit.as_ref()?;
        let keep = count(skip)?.checked_add(count(limit)?)?;
        Some(TopSpec {
            keep,
            order_by: order_by.clone(),
            items: items.clone(),
        })
    }

    /// The sort key of `row` for the clause `spec` describes: its `ORDER BY`
    /// expressions over the row plus the clause's projected columns, as
    /// `sort_keyed` evaluates them.
    fn top_key(
        &self,
        spec: &TopSpec,
        projected: &(Vec<String>, Vec<Expression>),
        row: &Bindings,
    ) -> ExecResultT<Vec<(Value, OrderDirection)>> {
        let (columns, projections) = projected;
        let mut scope = row.clone();
        for (col, proj) in columns.iter().zip(projections.iter()) {
            if !scope.contains_key(col) {
                let value = self.eval(proj, row)?;
                scope.insert(col.clone(), value);
            }
        }
        let mut key = Vec::with_capacity(spec.order_by.len());
        for item in &spec.order_by {
            key.push((self.eval(&item.expression, &scope)?, item.direction));
        }
        Ok(key)
    }

    fn run_match(&mut self, m: &MatchClause) -> ExecResultT<()> {
        // Lift conjunctive equality / IN constraints out of this MATCH's WHERE so
        // the head-node scan can push them into the native property index (see
        // `native_property_candidates`). Recomputed per MATCH - empty when there
        // is no WHERE - so it never leaks into a later clause. This only narrows
        // candidates; the full WHERE below still runs as the exact filter.
        let mut pushdown = HashMap::new();
        if let Some(expr) = &m.where_clause {
            extract_pushdown_constraints(expr, &mut pushdown);
        }
        self.pushdown = pushdown;

        // Process each prior binding independently so OPTIONAL MATCH
        // can fall back to a single all-null row per input when no
        // pattern matches (Cypher's left-join semantics - see
        // `synthesise_null_row` below).
        let mut new_bindings: Vec<Bindings> = Vec::new();
        let prior = std::mem::take(&mut self.bindings);
        let new_variables: Vec<String> = if m.optional {
            collect_pattern_variables(&m.patterns)
        } else {
            Vec::new()
        };

        let cap = self.match_cap;
        // The rows the next clause keeps after sorting, when it keeps few
        // (#743): every candidate is visited, few are held.
        let top = self.match_top.clone();
        let projected = match &top {
            Some(spec) => Some(self.resolve_projections(&spec.items)?),
            None => None,
        };
        let mut topk = top.as_ref().map(|spec| TopK::new(spec.keep));
        // When the next clause aggregates, each row goes into its group as
        // it is made and no row is kept (#944).
        let mut folder = self.match_fold.take().map(Folder::new);
        // When the next clause only projects, each row is projected as it
        // is made and only the projection is kept (#944).
        let project = self.match_project.take();
        let mut projected_rows: Vec<ProjectedRow> = Vec::new();
        for existing in prior.into_iter() {
            if cap.is_some_and(|cap| new_bindings.len() >= cap) {
                break;
            }
            // One node, no path: stop enumerating at the cap instead of
            // projecting every candidate first; or, under a sort and cut,
            // hold only the rows that will survive it.
            let cut = cap
                .or_else(|| top.as_ref().map(|_| usize::MAX))
                .filter(|_| folder.is_none());
            if let (Some(cap), [pattern]) = (cut, m.patterns.as_slice()) {
                let head = &pattern.path.head;
                let bound = head
                    .variable
                    .as_ref()
                    .is_some_and(|v| existing.contains_key(v));
                if !m.optional
                    && pattern.shortest.is_none()
                    && pattern.variable.is_none()
                    && pattern.path.tail.is_empty()
                    && !bound
                {
                    let mut failure = None;
                    self.for_each_node_match(head, &existing, |nv| {
                        let mut row = existing.clone();
                        if let Some(name) = &head.variable {
                            row.insert(name.clone(), Value::Node(nv));
                        }
                        let keep = match &m.where_clause {
                            None => true,
                            Some(expr) => match self.eval(expr, &row) {
                                Ok(Value::Bool(b)) => b,
                                Ok(Value::Null) => false,
                                Ok(other) => {
                                    failure = Some(ExecError::TypeMismatch {
                                        expected: "Boolean".into(),
                                        got: other.type_name().into(),
                                        span: expr.span(),
                                    });
                                    return Ok(false);
                                }
                                Err(e) => {
                                    failure = Some(e);
                                    return Ok(false);
                                }
                            },
                        };
                        if keep {
                            match (&top, &projected, &mut topk) {
                                (Some(spec), Some(projected), Some(topk)) => {
                                    match self.top_key(spec, projected, &row) {
                                        Ok(key) => topk.push(key, row),
                                        Err(e) => {
                                            failure = Some(e);
                                            return Ok(false);
                                        }
                                    }
                                }
                                _ => new_bindings.push(row),
                            }
                        }
                        Ok(new_bindings.len() < cap)
                    })?;
                    if let Some(e) = failure {
                        return Err(e);
                    }
                    continue;
                }
            }
            // The MATCH may contain multiple comma-separated patterns;
            // each one further multiplies the current binding row.
            let mut current = vec![existing.clone()];
            // One relationship is bound at most once in the whole clause, so
            // with two or more relationship patterns each row records the
            // ones it has bound (see `USED_RELS_KEY`).
            let unique_rels = m.patterns.iter().map(|p| p.path.tail.len()).sum::<usize>() > 1;
            if unique_rels {
                current.iter_mut().for_each(track_used_rels);
            }
            // WHERE is applied *per input row* - for OPTIONAL MATCH
            // a row whose pattern matched but failed WHERE is treated
            // as "no match", which then triggers the null-row
            // synthesis below (Cypher spec: WHERE on OPTIONAL MATCH
            // is part of the pattern, not a post-join filter).
            let keeps = |row: &Bindings| -> ExecResultT<bool> {
                let Some(expr) = &m.where_clause else {
                    return Ok(true);
                };
                match self.eval(expr, row)? {
                    Value::Bool(b) => Ok(b),
                    Value::Null => Ok(false),
                    other => Err(ExecError::TypeMismatch {
                        expected: "Boolean".into(),
                        got: other.type_name().into(),
                        span: expr.span(),
                    }),
                }
            };
            let mut produced = 0usize;
            if let [pattern] = m.patterns.as_slice() {
                // One pattern: each row meets WHERE as soon as it is made,
                // so only the rows WHERE keeps are held (#944).
                let start = current.pop().unwrap_or_else(|| existing.clone());
                let room = match (&top, cap) {
                    (None, Some(cap)) => Some(cap.saturating_sub(new_bindings.len())),
                    _ => None,
                };
                self.for_each_pattern_match(pattern, &start, &mut |mut row| {
                    if unique_rels {
                        row.remove(USED_RELS_KEY);
                    }
                    if keeps(&row)? {
                        produced += 1;
                        match (folder.as_mut(), &project) {
                            (Some(folder), _) => self.fold_row(folder, &row)?,
                            (None, Some(spec)) => {
                                projected_rows.push(self.project_row(spec, &row)?)
                            }
                            (None, None) => current.push(row),
                        }
                    }
                    Ok(room.is_none_or(|room| current.len() < room))
                })?;
            } else {
                for pattern in &m.patterns {
                    let mut next = Vec::new();
                    for row in current.drain(..) {
                        for produced in self.match_named_pattern(pattern, &row)? {
                            next.push(produced);
                        }
                    }
                    current = next;
                }
                let mut kept: Vec<Bindings> = Vec::with_capacity(current.len());
                for mut row in current.drain(..) {
                    if unique_rels {
                        // The record ends with the clause: WHERE, a later
                        // MATCH and the projection never see it.
                        row.remove(USED_RELS_KEY);
                    }
                    if keeps(&row)? {
                        kept.push(row);
                    }
                }
                produced = kept.len();
                current = kept;
            }

            if m.optional && produced == 0 {
                current.push(synthesise_null_row(&existing, &new_variables));
            }
            if let Some(folder) = folder.as_mut() {
                for row in current.drain(..) {
                    self.fold_row(folder, &row)?;
                }
            }
            if let Some(spec) = &project {
                for row in current.drain(..) {
                    projected_rows.push(self.project_row(spec, &row)?);
                }
            }

            match (&top, &projected, &mut topk) {
                (Some(spec), Some(projected), Some(topk)) => {
                    for row in current {
                        let key = self.top_key(spec, projected, &row)?;
                        topk.push(key, row);
                    }
                }
                _ => new_bindings.extend(current),
            }
        }
        if let Some(cap) = cap {
            new_bindings.truncate(cap);
        }
        if let Some(topk) = topk {
            new_bindings = topk.into_rows();
        }
        if let Some(folder) = folder {
            self.folded = Some(self.finish_fold(folder)?);
        }
        if project.is_some() {
            self.projected = Some(projected_rows);
        }

        self.bindings = new_bindings;
        Ok(())
    }

    fn match_named_pattern(
        &self,
        pattern: &NamedPattern,
        existing: &Bindings,
    ) -> ExecResultT<Vec<Bindings>> {
        // A `shortestPath(...)` / `allShortestPaths(...)` wrapper searches for
        // the shortest connecting path(s) rather than enumerating every match.
        if let Some(kind) = pattern.shortest {
            return self.match_shortest_pattern(pattern, kind, existing);
        }
        // A path variable triggers accumulation: `match_head` seeds the
        // reserved [`PATH_ACCUM_KEY`] entry and each segment extends it, so by
        // the time the rows return the full alternating node/relationship
        // sequence is recorded. We then rename that entry to the user's
        // variable. When there is no variable we skip the bookkeeping entirely.
        let build_path = pattern.variable.is_some();
        let mut rows = self.match_path(&pattern.path, existing, build_path)?;
        if let Some(var) = &pattern.variable {
            for row in rows.iter_mut() {
                if let Some(path) = row.remove(PATH_ACCUM_KEY) {
                    row.insert(var.clone(), path);
                }
            }
        }
        Ok(rows)
    }

    /// Call `f` with each row [`match_named_pattern`](Self::match_named_pattern)
    /// returns, in the same order, until it returns `false`. The rows of one
    /// head node are made together and handed over before the next head node
    /// is read, so a caller that keeps few rows never holds them all (#944).
    fn for_each_pattern_match(
        &self,
        pattern: &NamedPattern,
        existing: &Bindings,
        f: &mut dyn FnMut(Bindings) -> ExecResultT<bool>,
    ) -> ExecResultT<()> {
        let head = &pattern.path.head;
        let bound = head
            .variable
            .as_ref()
            .is_some_and(|v| existing.contains_key(v));
        if pattern.shortest.is_some() || bound {
            for row in self.match_named_pattern(pattern, existing)? {
                if !f(row)? {
                    break;
                }
            }
            return Ok(());
        }
        let build_path = pattern.variable.is_some();
        self.for_each_node_match(head, existing, |nv| {
            let mut row = existing.clone();
            if build_path {
                seed_path(&mut row, nv.clone());
            }
            if let Some(name) = &head.variable {
                row.insert(name.clone(), Value::Node(nv.clone()));
            }
            let mut rows = vec![(row, nv)];
            for segment in &pattern.path.tail {
                let mut next = Vec::new();
                for (row, prev_node) in rows.drain(..) {
                    next.extend(self.match_segment(&prev_node, segment, &row, build_path)?);
                }
                rows = next;
            }
            for (mut row, _) in rows {
                if let Some(var) = &pattern.variable {
                    if let Some(path) = row.remove(PATH_ACCUM_KEY) {
                        row.insert(var.clone(), path);
                    }
                }
                if !f(row)? {
                    return Ok(false);
                }
            }
            Ok(true)
        })
    }

    /// Match a `shortestPath(...)` / `allShortestPaths(...)` pattern.
    ///
    /// The wrapped pattern is a single variable-length leg `(a)-[*]-(b)`
    /// (validated upfront by [`validate_shortest_supported`], re-checked here
    /// defensively). Both endpoints are resolved exactly like an ordinary
    /// MATCH - a bound variable is reused, an unbound one is enumerated - then
    /// a breadth-first search finds the shortest connecting path(s). For
    /// `shortestPath` the first path at the minimum length is returned; for
    /// `allShortestPaths` every path of that minimum length yields a row.
    fn match_shortest_pattern(
        &self,
        pattern: &NamedPattern,
        kind: ShortestKind,
        existing: &Bindings,
    ) -> ExecResultT<Vec<Bindings>> {
        let path = &pattern.path;
        let segment = match path.tail.as_slice() {
            [seg] => seg,
            _ => {
                return Err(ExecError::InvalidFunctionCall {
                    name: shortest_fn_name(kind).into(),
                    message: "requires exactly one relationship between two nodes".into(),
                    span: path.head.span,
                });
            }
        };
        let rel = &segment.relationship;
        let (lo, hi) = match &rel.length {
            Some(RelLength::Exact(n)) => (*n, Some(*n)),
            Some(RelLength::Any) => (1, None),
            Some(RelLength::Range { from, to }) => (from.unwrap_or(1), *to),
            None => {
                return Err(ExecError::InvalidFunctionCall {
                    name: shortest_fn_name(kind).into(),
                    message: "requires a variable-length relationship, e.g. -[*]-".into(),
                    span: rel.span,
                });
            }
        };
        let lower = lo.max(0) as usize;
        let upper = hi.map(|h| h as usize).unwrap_or(VARLEN_DEFAULT_UPPER);

        // Resolve the source endpoints. `match_head` verifies a bound head
        // variable and enumerates an unbound one, binding it into the row;
        // the search builds its own path so we skip path accumulation here.
        let head_rows = self.match_head(&path.head, existing, /*build_path=*/ false)?;
        let path_var = pattern.variable.as_ref();
        let mut out: Vec<Bindings> = Vec::new();

        for (row, source) in head_rows {
            // Resolve the target endpoint(s): a bound tail variable searches
            // to exactly that node, an unbound one to every matching node.
            let targets: Vec<Arc<NodeValue>> = match &segment.node.variable {
                Some(name) => match row.get(name) {
                    Some(Value::Node(nv)) => {
                        if !node_matches_pattern(nv, &segment.node, &row, self)? {
                            continue;
                        }
                        vec![nv.clone()]
                    }
                    Some(other) => {
                        return Err(ExecError::TypeMismatch {
                            expected: "Node".into(),
                            got: other.type_name().into(),
                            span: segment.node.span,
                        });
                    }
                    None => self.enumerate_nodes(&segment.node, &row)?,
                },
                None => self.enumerate_nodes(&segment.node, &row)?,
            };

            // One breadth-first pass per source answers every target (#546);
            // the per-pair trail search remains for the shapes it cannot
            // cover (see `bfs_shortest_from`).
            let shared = if lower <= 1 {
                let wanted: HashSet<u64> = targets
                    .iter()
                    .map(|t| t.id)
                    .filter(|id| *id != source.id)
                    .collect();
                Some(self.bfs_shortest_from(&source, &wanted, rel, &row, upper, kind)?)
            } else {
                None
            };
            for target in targets {
                let found = match &shared {
                    Some(by_target) if target.id != source.id => {
                        by_target.get(&target.id).cloned().unwrap_or_default()
                    }
                    _ => {
                        self.bfs_shortest_paths(&source, &target, rel, &row, lower, upper, kind)?
                    }
                };
                for (rels, nodes) in found {
                    let mut bindings = row.clone();
                    if let Some(name) = &segment.node.variable {
                        bindings.insert(name.clone(), Value::Node(target.clone()));
                    }
                    if let Some(name) = &rel.variable {
                        let list: Vec<Value> = rels
                            .iter()
                            .map(|e| Value::Relationship(e.clone()))
                            .collect();
                        bindings.insert(name.clone(), Value::List(list));
                    }
                    if let Some(var) = path_var {
                        let mut all_nodes = Vec::with_capacity(nodes.len() + 1);
                        all_nodes.push(source.clone());
                        all_nodes.extend(nodes.iter().cloned());
                        bindings.insert(
                            var.clone(),
                            Value::Path(Arc::new(PathValue {
                                nodes: all_nodes,
                                relationships: rels,
                            })),
                        );
                    }
                    out.push(bindings);
                }
            }
        }
        Ok(out)
    }

    /// One breadth-first pass from `source` answering **every** target in
    /// `wanted` at once (#546) - the fast path of
    /// [`match_shortest_pattern`](Self::match_shortest_pattern).
    ///
    /// A node-visited BFS is exact here: a minimum-length connecting path
    /// never repeats a node, so the trail enumeration of
    /// [`bfs_shortest_paths`](Self::bfs_shortest_paths) (`O(deg^depth)` per
    /// pair) finds nothing a layered BFS (`O(V + E)` per source) does not.
    /// Every node records its predecessors one layer closer to the source -
    /// all of them for [`ShortestKind::All`] (parallel relationships are
    /// distinct paths), the first for [`ShortestKind::Single`] - and paths are
    /// rebuilt backwards from each reached target. The search stops early
    /// once every wanted target is reached (after finishing that layer, so
    /// `All` sees every tie).
    ///
    /// Callers keep the trail search for the shapes this does not cover: a
    /// lower bound above 1 (the minimum *admissible* path need not be a
    /// shortest one) and `source == target`.
    #[allow(clippy::too_many_arguments)]
    fn bfs_shortest_from(
        &self,
        source: &Arc<NodeValue>,
        wanted: &HashSet<u64>,
        rel: &RelationshipPattern,
        existing: &Bindings,
        upper: usize,
        kind: ShortestKind,
    ) -> ExecResultT<HashMap<u64, Vec<ShortestPath>>> {
        let dir = rel.direction;
        let model_dir = match dir {
            AstDirection::Outgoing => ModelDirection::Outgoing,
            AstDirection::Incoming => ModelDirection::Incoming,
            AstDirection::Undirected => ModelDirection::Both,
        };
        // node id → (BFS depth, projected node, predecessors one layer up).
        type Pred = (u64, Arc<RelationshipValue>);
        let mut seen: HashMap<u64, (usize, Arc<NodeValue>, Vec<Pred>)> = HashMap::new();
        seen.insert(source.id, (0, source.clone(), Vec::new()));
        let mut remaining = wanted.len();
        let mut frontier = vec![source.id];
        let mut depth = 0;
        while !frontier.is_empty() && depth < upper && remaining > 0 {
            depth += 1;
            let mut next = Vec::new();
            for &from in &frontier {
                for edge in self.engine().edges_of(from, model_dir)? {
                    deadline::tick()?;
                    match dir {
                        AstDirection::Outgoing if edge.from_id != from => continue,
                        AstDirection::Incoming if edge.to_id != from => continue,
                        _ => {}
                    }
                    let to = if edge.from_id == from {
                        edge.to_id
                    } else {
                        edge.from_id
                    };
                    let reached_at = seen.get(&to).map(|(d, _, _)| *d);
                    // Already settled closer to the source (incl. self-loops).
                    if reached_at.is_some_and(|d| d < depth) {
                        continue;
                    }
                    // A second shortest route to a node of this layer only
                    // matters when every tie is wanted.
                    if reached_at.is_some() && matches!(kind, ShortestKind::Single) {
                        continue;
                    }
                    if !edge_matches_pattern(&edge, rel, existing, self)? {
                        continue;
                    }
                    if !self.edge_traversable(&edge) {
                        continue;
                    }
                    let pred = (from, self.seen_edge(&edge));
                    if let Some((_, _, preds)) = seen.get_mut(&to) {
                        preds.push(pred);
                        continue;
                    }
                    let Some(node) = self.engine().get_node(to)? else {
                        continue;
                    };
                    let Some(nv) = self.seen_node(&node) else {
                        continue;
                    };
                    seen.insert(to, (depth, nv, vec![pred]));
                    if wanted.contains(&to) {
                        remaining -= 1;
                    }
                    next.push(to);
                }
            }
            frontier = next;
        }

        let mut out = HashMap::new();
        for &target in wanted {
            if !seen.contains_key(&target) {
                continue;
            }
            // Walk predecessors back to the source; each stack entry is the
            // node reached so far plus the partial path from it to the
            // target, stored target-first.
            let mut paths: Vec<ShortestPath> = Vec::new();
            let mut stack: Vec<(u64, ShortestPath)> = vec![(target, (Vec::new(), Vec::new()))];
            while let Some((node, (rels, nodes))) = stack.pop() {
                if node == source.id {
                    let mut rels = rels;
                    let mut nodes = nodes;
                    rels.reverse();
                    nodes.reverse();
                    paths.push((rels, nodes));
                    if matches!(kind, ShortestKind::Single) {
                        break;
                    }
                    continue;
                }
                let (_, value, preds) = &seen[&node];
                for (prev, edge) in preds.iter().rev() {
                    let mut rels = rels.clone();
                    let mut nodes = nodes.clone();
                    rels.push(edge.clone());
                    nodes.push(value.clone());
                    stack.push((*prev, (rels, nodes)));
                }
            }
            out.insert(target, paths);
        }
        Ok(out)
    }

    /// Breadth-first search for the shortest path(s) from `source` to
    /// `target` over a variable-length relationship pattern `rel`.
    ///
    /// Returns the traversed `(relationships, intermediate-and-target nodes)`
    /// of each shortest path (the source node is *not* included in the node
    /// list - the caller prepends it). Cypher "trail" uniqueness applies (no
    /// relationship is reused within one path). BFS expands one hop per
    /// level, so the first level (at or above `lower`) that reaches `target`
    /// is the minimum length: [`ShortestKind::Single`] returns the first such
    /// path, [`ShortestKind::All`] every path at that level.
    ///
    /// This enumerates trails (`O(deg^depth)`) for one `(source, target)`
    /// pair, so it is only the fallback for the shapes
    /// [`bfs_shortest_from`](Self::bfs_shortest_from) does not cover: a lower
    /// length bound above 1, and a path from a node back to itself.
    #[allow(clippy::too_many_arguments)]
    fn bfs_shortest_paths(
        &self,
        source: &Arc<NodeValue>,
        target: &Arc<NodeValue>,
        rel: &RelationshipPattern,
        existing: &Bindings,
        lower: usize,
        upper: usize,
        kind: ShortestKind,
    ) -> ExecResultT<Vec<ShortestPath>> {
        let dir = rel.direction;

        struct State {
            node: Arc<NodeValue>,
            rels: Vec<Arc<RelationshipValue>>,
            nodes: Vec<Arc<NodeValue>>,
            used_ids: Vec<u64>,
        }

        let mut frontier: Vec<State> = vec![State {
            node: source.clone(),
            rels: Vec::new(),
            nodes: Vec::new(),
            used_ids: Vec::new(),
        }];

        for depth in 0..=upper {
            if depth >= lower {
                let mut found: Vec<ShortestPath> = Vec::new();
                for state in &frontier {
                    if state.node.id == target.id {
                        found.push((state.rels.clone(), state.nodes.clone()));
                        if matches!(kind, ShortestKind::Single) {
                            return Ok(found);
                        }
                    }
                }
                // BFS reaches the minimum length first, so the first level
                // with any hit holds *all* shortest paths.
                if !found.is_empty() {
                    return Ok(found);
                }
            }
            if depth == upper {
                break;
            }
            let mut next: Vec<State> = Vec::new();
            for state in &frontier {
                let edges = match dir {
                    AstDirection::Outgoing => self
                        .engine()
                        .edges_of(state.node.id, ModelDirection::Outgoing)?,
                    AstDirection::Incoming => self
                        .engine()
                        .edges_of(state.node.id, ModelDirection::Incoming)?,
                    AstDirection::Undirected => self
                        .engine()
                        .edges_of(state.node.id, ModelDirection::Both)?,
                };
                for edge in edges {
                    deadline::tick()?;
                    if state.used_ids.contains(&edge.id) {
                        continue;
                    }
                    if !edge_matches_pattern(&edge, rel, existing, self)? {
                        continue;
                    }
                    if !self.edge_traversable(&edge) {
                        continue;
                    }
                    match dir {
                        AstDirection::Outgoing if edge.from_id != state.node.id => continue,
                        AstDirection::Incoming if edge.to_id != state.node.id => continue,
                        _ => {}
                    }
                    let other_id = if edge.from_id == state.node.id {
                        edge.to_id
                    } else {
                        edge.from_id
                    };
                    let next_node = match self.engine().get_node(other_id)? {
                        Some(n) => match self.seen_node(&n) {
                            Some(v) => v,
                            None => continue,
                        },
                        None => continue,
                    };
                    let mut rels = state.rels.clone();
                    let mut nodes = state.nodes.clone();
                    let mut used_ids = state.used_ids.clone();
                    rels.push(self.seen_edge(&edge));
                    nodes.push(next_node.clone());
                    used_ids.push(edge.id);
                    next.push(State {
                        node: next_node,
                        rels,
                        nodes,
                        used_ids,
                    });
                }
            }
            frontier = next;
            if frontier.is_empty() {
                break;
            }
        }
        Ok(Vec::new())
    }

    fn match_path(
        &self,
        path: &PathPattern,
        existing: &Bindings,
        build_path: bool,
    ) -> ExecResultT<Vec<Bindings>> {
        // Each in-progress row carries the *actual* endpoint node reached so
        // far, threaded forward directly rather than re-derived from the
        // bindings. This is what lets an **anonymous** head or intermediate
        // node - which binds no variable to look up later - still chain into
        // the next segment: `match_head` hands back the head node it just
        // matched, and every segment returns its target node as the new
        // endpoint. (Pattern lengths are short, so the extra `Arc` clone per
        // row is negligible.)
        let mut rows = self.match_head(&path.head, existing, build_path)?;
        for segment in &path.tail {
            let mut next: Vec<(Bindings, Arc<NodeValue>)> = Vec::new();
            for (row, prev_node) in rows.drain(..) {
                next.extend(self.match_segment(&prev_node, segment, &row, build_path)?);
            }
            rows = next;
        }
        Ok(rows.into_iter().map(|(bindings, _)| bindings).collect())
    }

    /// [`match_path`](Self::match_path) for a pattern that is a match of its
    /// own: a pattern predicate, a pattern comprehension, `EXISTS { }`,
    /// `COUNT { }`. Its relationships differ from each other, and it may bind
    /// a relationship the enclosing `MATCH` has bound.
    fn match_own_path(&self, path: &PathPattern, row: &Bindings) -> ExecResultT<Vec<Bindings>> {
        let unique_rels = path.tail.len() > 1;
        if !unique_rels && !row.contains_key(USED_RELS_KEY) {
            return self.match_path(path, row, false);
        }
        let mut own = row.clone();
        if unique_rels {
            track_used_rels(&mut own);
        } else {
            own.remove(USED_RELS_KEY);
        }
        let mut rows = self.match_path(path, &own, false)?;
        for found in rows.iter_mut() {
            found.remove(USED_RELS_KEY);
        }
        Ok(rows)
    }

    fn match_head(
        &self,
        head: &NodePattern,
        existing: &Bindings,
        build_path: bool,
    ) -> ExecResultT<Vec<(Bindings, Arc<NodeValue>)>> {
        // If the head's variable is already bound, just verify it
        // matches the requested label/properties - otherwise enumerate.
        // Each returned row is paired with the head node it matched so the
        // caller can thread it into the next segment.
        if let Some(name) = &head.variable {
            if let Some(value) = existing.get(name) {
                if let Value::Node(nv) = value {
                    if !node_matches_pattern(nv, head, existing, self)? {
                        return Ok(vec![]);
                    }
                    let mut row = existing.clone();
                    if build_path {
                        seed_path(&mut row, nv.clone());
                    }
                    return Ok(vec![(row, nv.clone())]);
                } else {
                    return Err(ExecError::TypeMismatch {
                        expected: "Node".into(),
                        got: value.type_name().into(),
                        span: head.span,
                    });
                }
            }
        }

        let candidates = self.enumerate_nodes(head, existing)?;
        let mut out = Vec::with_capacity(candidates.len());
        for nv in candidates {
            let mut bindings = existing.clone();
            if build_path {
                seed_path(&mut bindings, nv.clone());
            }
            if let Some(name) = &head.variable {
                bindings.insert(name.clone(), Value::Node(nv.clone()));
            }
            out.push((bindings, nv));
        }
        Ok(out)
    }

    fn enumerate_nodes(
        &self,
        pattern: &NodePattern,
        row: &Bindings,
    ) -> ExecResultT<Vec<Arc<NodeValue>>> {
        let mut out = Vec::new();
        self.for_each_node_match(pattern, row, |nv| {
            out.push(nv);
            Ok(true)
        })?;
        Ok(out)
    }

    /// Call `f` with each node matching `pattern` (labels and inline
    /// properties; not a WHERE), in [`enumerate_nodes`](Self::enumerate_nodes)
    /// order, until it returns `false`. Nodes are projected one at a time, so
    /// stopping early costs only what was visited.
    fn for_each_node_match(
        &self,
        pattern: &NodePattern,
        row: &Bindings,
        mut f: impl FnMut(Arc<NodeValue>) -> ExecResultT<bool>,
    ) -> ExecResultT<()> {
        // The candidate set must be a *superset* of the real matches; the
        // per-candidate `node_matches_pattern` filter below does the exact test.
        // Pick the most selective correct source available:
        //
        //  * KV engine - a full id-ascending scan (`collect_all_nodes`), which
        //    surfaces secondary-label nodes too. This deliberately matches the
        //    native engine's scan order, so an unordered `MATCH` enumerates
        //    rows identically on both engines - the row-order convergence the
        //    `DREVO_ENGINE` flip depends on (Cypher leaves order unspecified
        //    without `ORDER BY`, so equalising it is allowed; it also drops
        //    the per-scan `updated_at` sort `list_recent` paid).
        //  * Native engine - up to two index-derived candidate sets:
        //      - by **label** (`nodes_by_kind(label) ∪ NativeLabelIndex`, a
        //        complete superset), available when a label index is present;
        //      - by **property** (`native_property_candidates`, the intersection
        //        of the indexable inline pairs' postings), available when a
        //        property index can narrow the pattern.
        //    The property set wins when it exists: it is already narrow, and the
        //    exact filter checks labels, so building the label set only to
        //    intersect would cost O(label size) for nothing (#600). Otherwise
        //    the label set is used; if neither exists, a full node scan through
        //    the seam.
        // Engine-independent id seek FIRST: a conjunctive `WHERE id(var) = X` /
        // `id(var) IN [...]` resolves through `get_node` point lookups on any
        // engine - no scan, no index. The exact filter below still enforces
        // labels, inline properties, and the full WHERE.
        if let Some(seeked) = self.id_seek_candidates(pattern, row)? {
            for node in &seeked {
                let Some(nv) = self.seen_node(node) else {
                    continue;
                };
                if !node_matches_pattern(&nv, pattern, row, self)? {
                    continue;
                }
                if !f(nv)? {
                    break;
                }
            }
            return Ok(());
        }

        let first_label = pattern.labels.first();
        // A label candidate set is only *complete* when a label index is present
        // (it catches secondary-label-only matches that `nodes_by_kind` alone
        // would miss); without one, leave label narrowing to the exact filter and
        // rely on the property set / scan. An engine with no native index stack
        // (e.g. a bare KV `Drevo` served through `execute_on_engine`) supplies
        // neither, so it falls through to a full id-ascending scan.
        //
        // Neither index may be trusted once THIS statement has written: the
        // indexes are synced from the change-feed between statements, so a
        // candidate set narrowed through them can be missing this statement's own
        // writes - a false negative that would drop rows. Falling back to the scan
        // + exact filter (which reads the live engine) keeps a stale index costing
        // only speed, never answers.
        // Once this statement has written, the indexes still describe the
        // graph as it found it; the nodes its transaction has written so far,
        // read here, complete them. Without a transaction to read them from,
        // fall back to the scan.
        let wrote = self.statement_has_written();
        let fresh = wrote && self.refresh_written();
        let indexes_trusted = !wrote || fresh;
        let prop_cands = if indexes_trusted {
            self.native_property_candidates(pattern, row)?
        } else {
            None
        };
        // Index candidates are already a narrow superset, and the exact
        // filter below checks every label, so loading all nodes of the label
        // to intersect would only cost time: O(label size) per query (#600).
        let label_cands = match (self.native_labels, first_label) {
            (Some(label_idx), Some(label)) if indexes_trusted && prop_cands.is_none() => {
                Some(self.native_label_candidate_ids(label_idx, label)?)
            }
            _ => None,
        };
        let mut visit = |node: &Arc<Node>| -> ExecResultT<bool> {
            deadline::tick()?;
            let Some(nv) = self.seen_node(node) else {
                return Ok(true);
            };
            if !node_matches_pattern(&nv, pattern, row, self)? {
                return Ok(true);
            }
            f(nv)
        };
        // Each source hands the nodes over one at a time, so a scan that
        // keeps few of them never holds them all: on disk a node is read
        // when its turn comes (#944).
        if let Some(nodes) = prop_cands {
            for node in &self.with_tx_written(nodes, fresh)? {
                if !visit(node)? {
                    break;
                }
            }
        } else if let Some(ids) = label_cands {
            for id in self.with_tx_written_ids(ids, fresh) {
                if let Some(node) = self.engine().get_node(id)? {
                    if !visit(&node)? {
                        break;
                    }
                }
            }
        } else {
            let mut failure = None;
            self.engine().scan_nodes(&mut |node| match visit(&node) {
                Ok(go_on) => go_on,
                Err(e) => {
                    failure = Some(e);
                    false
                }
            })?;
            if let Some(e) = failure {
                return Err(e);
            }
        }
        Ok(())
    }

    /// Reads the nodes the statement's transaction wrote since the last
    /// call into [`Self::written_so_far`]; `false` when there is no
    /// transaction, or something was committed since it began, so the
    /// indexes cannot be completed.
    fn refresh_written(&self) -> bool {
        let Some((graph, tx)) = self.native_tx else {
            return false;
        };
        let mut written = self.written_so_far.borrow_mut();
        let (seen, nodes) = &mut *written;
        match graph.tx_index_overlay_since(tx, *seen, nodes) {
            Some(now) => {
                *seen = now;
                true
            }
            None => false,
        }
    }

    /// Label candidate ids, completed with the nodes the explicit
    /// transaction wrote in earlier statements, as
    /// [`with_tx_written`](Self::with_tx_written) does with nodes; with
    /// `fresh`, with every node it has written, this statement included.
    fn with_tx_written_ids(&self, mut ids: Vec<u64>, fresh: bool) -> Vec<u64> {
        let so_far = fresh.then(|| self.written_so_far.borrow());
        let written = match &so_far {
            Some(so_far) => Some(&so_far.1),
            None => self.native_tx_written,
        };
        let Some(written) = written.filter(|w| !w.is_empty()) else {
            return ids;
        };
        let have: std::collections::HashSet<u64> = ids.iter().copied().collect();
        let before = ids.len();
        ids.extend(written.iter().copied().filter(|id| !have.contains(id)));
        if ids.len() > before {
            ids.sort_unstable();
            ids.dedup();
        }
        ids
    }

    /// Index candidates `nodes`, completed with the nodes the explicit
    /// transaction wrote in earlier statements, as the transaction sees them;
    /// with `fresh`, with every node it has written, this statement included.
    fn with_tx_written(
        &self,
        mut nodes: Vec<Arc<Node>>,
        fresh: bool,
    ) -> ExecResultT<Vec<Arc<Node>>> {
        let so_far = fresh.then(|| self.written_so_far.borrow());
        let written = match &so_far {
            Some(so_far) => Some(&so_far.1),
            None => self.native_tx_written,
        };
        let Some(written) = written.filter(|w| !w.is_empty()) else {
            return Ok(nodes);
        };
        let have: std::collections::HashSet<u64> = nodes.iter().map(|n| n.id).collect();
        let mut extra = Vec::new();
        for &id in written {
            if !have.contains(&id) {
                if let Some(node) = self.engine().get_node(id)? {
                    extra.push(node);
                }
            }
        }
        if !extra.is_empty() {
            nodes.extend(extra);
            nodes.sort_unstable_by_key(|n| n.id);
        }
        Ok(nodes)
    }

    /// `true` once this statement has performed any write - the point after
    /// which the pre-statement index snapshots may be missing this
    /// statement's own effects and must not narrow candidate sets.
    fn statement_has_written(&self) -> bool {
        let s = &self.stats;
        s.nodes_created > 0
            || s.relationships_created > 0
            || s.properties_set > 0
            || s.nodes_deleted > 0
            || s.relationships_deleted > 0
            || s.labels_added > 0
            || s.labels_removed > 0
    }

    /// The `NodeValue` projection of a live record - served from the value
    /// cache when its `Arc::ptr_eq` validity check passes, rebuilt otherwise.
    fn project_node(&self, node: &Arc<Node>) -> Arc<NodeValue> {
        if let Some(cache) = self.native_values {
            if let Some(hit) = cache.value_for(node) {
                return hit;
            }
        }
        node_to_value(node)
    }

    /// Candidate nodes carrying `label` on the native engine -
    /// `nodes_by_kind(label) ∪ NativeLabelIndex::node_ids(label)`, i.e. every
    /// node with the label as its primary kind or a secondary label. A
    /// *complete* superset of the label matches (RFC `docs/rfc-native-core.md`,
    /// #307, Phase 6.6).
    ///
    /// Ids only: the caller reads each node when its turn comes.
    fn native_label_candidate_ids(
        &self,
        label_idx: &crate::native_label_index::NativeLabelIndex,
        label: &str,
    ) -> ExecResultT<Vec<u64>> {
        let mut acc = self.engine().node_ids_by_kind(label)?;
        let mut seen: std::collections::HashSet<u64> = acc.iter().copied().collect();
        for id in label_idx.node_ids(label) {
            if seen.insert(id) {
                acc.push(id);
            }
        }
        Ok(acc)
    }

    /// Candidate nodes for an equality pattern narrowed through the native
    /// property index (RFC `docs/rfc-native-core.md`, #307, Phases 6.7-6.9).
    ///
    /// Two constraint sources are intersected: the pattern's **inline**
    /// properties `MATCH (n {key: value})` and the conjunctive equality terms
    /// lifted from the current `MATCH`'s `WHERE` into
    /// [`pushdown_eq`](Self::pushdown_eq) for this pattern's variable
    /// (`WHERE n.key = value`).
    ///
    /// Returns `Ok(None)` when the index cannot narrow the pattern - no index
    /// present, or no indexable equality constraint from either source - so the
    /// caller uses another source (label candidates, or a full scan). Otherwise
    /// the returned nodes are the intersection of the indexable pairs' postings:
    /// a *superset* of the real matches (only the indexable equality constraints
    /// are applied here), which the exact `node_matches_pattern` / `WHERE` filter
    /// then narrows to the precise set - including any non-indexable constraints.
    /// Candidate nodes for `pattern` resolved through **storage-id point
    /// seeks** (`WHERE id(var) = X` / `id(var) IN [...]` pushdown), on any
    /// engine. Returns `None` when no id constraint can narrow - an eval
    /// failure, a non-integer value, or a list with a non-integer element all
    /// *skip* narrowing (never fabricate an empty set), so the ordinary path
    /// reproduces the exact semantics, errors included. A genuine integer id
    /// that matches no node yields an empty candidate set, which is exact: the
    /// full WHERE would reject every row anyway.
    fn id_seek_candidates(
        &self,
        pattern: &NodePattern,
        row: &Bindings,
    ) -> ExecResultT<Option<Vec<Arc<Node>>>> {
        let Some(var) = &pattern.variable else {
            return Ok(None);
        };
        let Some(constraints) = self.pushdown.get(var) else {
            return Ok(None);
        };

        let mut ids: Option<std::collections::BTreeSet<u64>> = None;
        for constraint in constraints {
            let allowed: std::collections::BTreeSet<u64> = match constraint {
                PushConstraint::IdEq { value } => {
                    let Ok(value) = self.eval(value, row) else {
                        continue;
                    };
                    match value {
                        // A negative id can never match - an empty set is exact.
                        Value::Integer(i) if i >= 0 => std::iter::once(i as u64).collect(),
                        Value::Integer(_) => std::collections::BTreeSet::new(),
                        // An element id (`elementId(n) = '42'`): the id as text.
                        Value::String(s) => element_id_number(&s).into_iter().collect(),
                        // Non-integer comparison semantics belong to the exact
                        // WHERE - skip narrowing entirely.
                        _ => continue,
                    }
                }
                PushConstraint::IdIn { list } => {
                    let Ok(list) = self.eval(list, row) else {
                        continue;
                    };
                    let Value::List(items) = list else {
                        continue;
                    };
                    let mut set = std::collections::BTreeSet::new();
                    let mut all_integers = true;
                    for item in &items {
                        match item {
                            Value::Integer(i) if *i >= 0 => {
                                set.insert(*i as u64);
                            }
                            Value::Integer(_) => {}
                            Value::String(s) => set.extend(element_id_number(s)),
                            _ => {
                                all_integers = false;
                                break;
                            }
                        }
                    }
                    if !all_integers {
                        continue;
                    }
                    set
                }
                // Property constraints are handled by the index paths.
                _ => continue,
            };
            ids = Some(match ids.take() {
                None => allowed,
                Some(prev) => prev.intersection(&allowed).copied().collect(),
            });
        }

        let Some(ids) = ids else {
            return Ok(None);
        };
        let mut nodes = Vec::with_capacity(ids.len());
        for id in ids {
            if let Some(node) = self.engine().get_node(id)? {
                nodes.push(node);
            }
        }
        Ok(Some(nodes))
    }

    fn native_property_candidates(
        &self,
        pattern: &NodePattern,
        row: &Bindings,
    ) -> ExecResultT<Option<Vec<Arc<Node>>>> {
        if self.native_props.is_none() && self.native_paths.is_none() && self.native_texts.is_none()
        {
            return Ok(None);
        }
        // The posting store and key serving a property path: the always-on
        // top-level index for `n.key`, a declared path index covering this
        // pattern's labels for `n.a.b…` (#578), or `None` (cannot narrow).
        let index_for = |path: &[String]| -> Option<(
            &crate::native_property_index::NativePropertyIndex,
            String,
        )> {
            match path {
                [key] => self.native_props.map(|idx| (idx, key.clone())),
                _ => self
                    .native_paths
                    .and_then(|paths| paths.covering_key(&pattern.labels, path)),
            }
        };

        let mut candidate_ids: Option<std::collections::BTreeSet<u64>> = None;
        // Intersect an `allowed` id set (one constraint's matching ids) into the
        // running candidate set; returns true when that drove it empty (no rows).
        let intersect = |acc: &mut Option<std::collections::BTreeSet<u64>>,
                         allowed: std::collections::BTreeSet<u64>| {
            *acc = Some(match acc.take() {
                None => allowed,
                Some(prev) => prev.intersection(&allowed).copied().collect(),
            });
            acc.as_ref().is_some_and(|s| s.is_empty())
        };

        // Inline pattern properties are always equalities. A row-dependent value
        // that fails to evaluate abandons the index path so the caller's exact
        // filter re-evaluates and surfaces the identical error rather than a
        // silently different one.
        if let (Some(map), Some(idx)) = (&pattern.properties, self.native_props) {
            for (key, expr) in &map.entries {
                let Ok(value) = self.eval(expr, row) else {
                    return Ok(None);
                };
                // A non-indexable value cannot narrow through the index; skip it
                // (the exact check still applies it).
                let Some(allowed) = eq_allowed(idx, key, &value) else {
                    continue;
                };
                if intersect(&mut candidate_ids, allowed) {
                    return Ok(Some(Vec::new()));
                }
            }
        }

        // WHERE-pushdown constraints (equality and `IN`) on this pattern's
        // variable. An eval failure or a constraint the index cannot represent is
        // *skipped*, not abandoned - the full WHERE predicate runs afterwards and
        // surfaces any error, so a term we cannot push simply does not narrow.
        if let Some(var) = &pattern.variable {
            if let Some(constraints) = self.pushdown.get(var) {
                // A lower and an upper bound on one path are one bounded
                // index scan: the upper is served with its lower.
                let partners = range_partners(constraints);
                for (at, constraint) in constraints.iter().enumerate() {
                    if partners.iter().any(|pair| pair.1 == at) {
                        continue;
                    }
                    let allowed = match constraint {
                        PushConstraint::Eq { path, value } => {
                            let Some((idx, key)) = index_for(path) else {
                                continue;
                            };
                            let Ok(value) = self.eval(value, row) else {
                                continue;
                            };
                            match eq_allowed(idx, &key, &value) {
                                Some(a) => a,
                                None => continue,
                            }
                        }
                        PushConstraint::In { path, list } => {
                            let Some((idx, key)) = index_for(path) else {
                                continue;
                            };
                            let Ok(list) = self.eval(list, row) else {
                                continue;
                            };
                            match in_allowed(idx, &key, &list) {
                                Some(a) => a,
                                None => continue,
                            }
                        }
                        PushConstraint::Range { path, op, bound } => {
                            let Some((idx, key)) = index_for(path) else {
                                continue;
                            };
                            let Ok(bound) = self.eval(bound, row) else {
                                continue;
                            };
                            let upper =
                                partners.iter().find(|pair| pair.0 == at).and_then(|pair| {
                                    match &constraints[pair.1] {
                                        PushConstraint::Range { op, bound, .. } => {
                                            Some((*op, self.eval(bound, row).ok()?))
                                        }
                                        _ => None,
                                    }
                                });
                            let served = match &upper {
                                Some((upper_op, upper)) => range_between_allowed(
                                    idx,
                                    &key,
                                    (*op, &bound),
                                    (*upper_op, upper),
                                )
                                .or_else(|| range_allowed(idx, &key, *op, &bound)),
                                None => range_allowed(idx, &key, *op, &bound),
                            };
                            match served {
                                Some(a) => a,
                                None => continue,
                            }
                        }
                        PushConstraint::Text { path, op, needle } => {
                            let Some(texts) = self.native_texts else {
                                continue;
                            };
                            // A non-string needle is the exact filter's to
                            // reject (or to null out).
                            let Ok(Value::String(needle)) = self.eval(needle, row) else {
                                continue;
                            };
                            match texts.candidates(&pattern.labels, path, *op, &needle) {
                                Some(a) => a,
                                None => continue,
                            }
                        }
                        // Id seeks are resolved engine-independently by
                        // `id_seek_candidates`, before any index path runs.
                        PushConstraint::IdEq { .. } | PushConstraint::IdIn { .. } => continue,
                    };
                    if intersect(&mut candidate_ids, allowed) {
                        return Ok(Some(Vec::new()));
                    }
                }
            }
        }

        // No indexable constraint narrowed the set → let the caller full-scan.
        let Some(ids) = candidate_ids else {
            return Ok(None);
        };
        let mut nodes = Vec::with_capacity(ids.len());
        for id in ids {
            if let Some(node) = self.engine().get_node(id)? {
                nodes.push(node);
            }
        }
        Ok(Some(nodes))
    }

    fn match_segment(
        &self,
        prev_node: &Arc<NodeValue>,
        segment: &crate::cypher::ast::PathSegment,
        existing: &Bindings,
        build_path: bool,
    ) -> ExecResultT<Vec<(Bindings, Arc<NodeValue>)>> {
        let rel_pattern = &segment.relationship;
        // Variable-length path? Hand off to the BFS expander. The
        // single-hop fast path below still handles the common
        // `(a)-[:R]->(b)` and the explicit `[*1]` / `[*1..1]` cases.
        let (varlen_lo, varlen_hi) = match &rel_pattern.length {
            None => (None, None),
            Some(RelLength::Exact(n)) => (Some(*n), Some(*n)),
            Some(RelLength::Any) => (Some(1), None),
            Some(RelLength::Range { from, to }) => (Some(from.unwrap_or(1)), *to),
        };
        let is_varlen = match (varlen_lo, varlen_hi) {
            (None, _) => false, // no [*…] at all
            (Some(lo), Some(hi)) => lo != 1 || hi != 1,
            _ => true,
        };
        if is_varlen {
            return self.match_varlen_segment(
                prev_node,
                segment,
                existing,
                varlen_lo.unwrap_or(1),
                varlen_hi,
                build_path,
            );
        }
        let dir = rel_pattern.direction;
        let mut out = Vec::new();
        let edges = match dir {
            AstDirection::Outgoing => self
                .engine()
                .edges_of(prev_node.id, ModelDirection::Outgoing)?,
            AstDirection::Incoming => self
                .engine()
                .edges_of(prev_node.id, ModelDirection::Incoming)?,
            AstDirection::Undirected => {
                self.engine().edges_of(prev_node.id, ModelDirection::Both)?
            }
        };
        for edge in edges {
            deadline::tick()?;
            // Bound earlier in this match: not a candidate again.
            if rel_is_used(existing, edge.id) {
                continue;
            }
            if !edge_matches_pattern(&edge, rel_pattern, existing, self)? {
                continue;
            }
            if !self.edge_traversable(&edge) {
                continue;
            }
            // Identify the "other" endpoint of this relationship for
            // the segment's target node pattern.
            let other_id = if edge.from_id == prev_node.id {
                edge.to_id
            } else {
                edge.from_id
            };
            // Honour direction: for Outgoing, the source must equal
            // prev_node; for Incoming, the target must equal prev_node.
            match dir {
                AstDirection::Outgoing if edge.from_id != prev_node.id => continue,
                AstDirection::Incoming if edge.to_id != prev_node.id => continue,
                _ => {}
            }
            let target = match self.engine().get_node(other_id)? {
                Some(n) => match self.seen_node(&n) {
                    Some(v) => v,
                    None => continue,
                },
                None => continue,
            };
            if !node_matches_pattern(&target, &segment.node, existing, self)? {
                continue;
            }
            // Confirm previously-bound variables (if any) still agree.
            let mut bindings = existing.clone();
            if let Some(name) = &segment.relationship.variable {
                if let Some(existing_val) = existing.get(name) {
                    if let Value::Relationship(rv) = existing_val {
                        if rv.id != edge.id {
                            continue;
                        }
                    } else {
                        return Err(ExecError::TypeMismatch {
                            expected: "Relationship".into(),
                            got: existing_val.type_name().into(),
                            span: rel_pattern.span,
                        });
                    }
                }
                bindings.insert(name.clone(), Value::Relationship(self.seen_edge(&edge)));
            }
            if let Some(name) = &segment.node.variable {
                if let Some(existing_val) = existing.get(name) {
                    if let Value::Node(nv) = existing_val {
                        if nv.id != target.id {
                            continue;
                        }
                    } else {
                        return Err(ExecError::TypeMismatch {
                            expected: "Node".into(),
                            got: existing_val.type_name().into(),
                            span: segment.node.span,
                        });
                    }
                }
                bindings.insert(name.clone(), Value::Node(target.clone()));
            }
            if build_path {
                extend_path(&mut bindings, self.seen_edge(&edge), target.clone());
            }
            mark_rels_used(&mut bindings, [edge.id]);
            out.push((bindings, target));
        }
        Ok(out)
    }

    /// BFS expansion for a variable-length path segment `[*lo..hi]`.
    ///
    /// Cypher "trail" uniqueness applies - no relationship is traversed
    /// twice within a single path; nodes may repeat. If the rel pattern
    /// has a variable, it's bound to a [`Value::List`] of the
    /// traversed relationships (one element per hop, source-order).
    ///
    /// When `hi == None` (unbounded above), we cap expansion at
    /// [`VARLEN_DEFAULT_UPPER`] to keep runaway cycles bounded even
    /// after trail-uniqueness - Neo4j's actual cap is much higher but
    /// drevo runs in-memory and the agentic-workload suite must stay
    /// fast. Tests can lower this with the dedicated unit covering
    /// trail uniqueness.
    fn match_varlen_segment(
        &self,
        src: &Arc<NodeValue>,
        segment: &crate::cypher::ast::PathSegment,
        existing: &Bindings,
        lo: i64,
        hi: Option<i64>,
        build_path: bool,
    ) -> ExecResultT<Vec<(Bindings, Arc<NodeValue>)>> {
        let rel_pattern = &segment.relationship;
        let dir = rel_pattern.direction;
        let upper = hi.map(|h| h as usize).unwrap_or(VARLEN_DEFAULT_UPPER);
        let lower = lo.max(0) as usize;

        // BFS frontier entries - each represents one in-progress path
        // ending at `node`, with the relationships already traversed
        // recorded for trail-uniqueness and for the optional rel
        // variable binding. `used_nodes` mirrors `used_edges` (the node
        // reached by each hop, excluding `src`) so a named path can record
        // every intermediate endpoint.
        struct VarlenState {
            node: Arc<NodeValue>,
            used_edges: Vec<Arc<RelationshipValue>>,
            used_nodes: Vec<Arc<NodeValue>>,
            used_ids: Vec<u64>,
        }

        // The trail starts with the relationships the match has bound before
        // this hop, so it never walks over one of them.
        let mut frontier: Vec<VarlenState> = vec![VarlenState {
            node: src.clone(),
            used_edges: Vec::new(),
            used_nodes: Vec::new(),
            used_ids: used_rels(existing),
        }];
        let mut results: Vec<(Bindings, Arc<NodeValue>)> = Vec::new();

        for depth in 0..=upper {
            if depth >= lower {
                for state in &frontier {
                    if !node_matches_pattern(&state.node, &segment.node, existing, self)? {
                        continue;
                    }
                    let mut bindings = existing.clone();
                    if let Some(name) = &rel_pattern.variable {
                        let list: Vec<Value> = state
                            .used_edges
                            .iter()
                            .map(|e| Value::Relationship(e.clone()))
                            .collect();
                        if let Some(existing_val) = existing.get(name) {
                            // Pre-bound varlen rel variable would be
                            // exotic - keep behaviour deterministic by
                            // rejecting (mirrors single-hop logic
                            // returning `continue` on mismatch).
                            if let Value::List(prev) = existing_val {
                                if prev.len() != list.len() {
                                    continue;
                                }
                            } else {
                                return Err(ExecError::TypeMismatch {
                                    expected: "List".into(),
                                    got: existing_val.type_name().into(),
                                    span: rel_pattern.span,
                                });
                            }
                        }
                        bindings.insert(name.clone(), Value::List(list));
                    }
                    if let Some(name) = &segment.node.variable {
                        if let Some(existing_val) = existing.get(name) {
                            if let Value::Node(nv) = existing_val {
                                if nv.id != state.node.id {
                                    continue;
                                }
                            } else {
                                return Err(ExecError::TypeMismatch {
                                    expected: "Node".into(),
                                    got: existing_val.type_name().into(),
                                    span: segment.node.span,
                                });
                            }
                        }
                        bindings.insert(name.clone(), Value::Node(state.node.clone()));
                    }
                    if build_path {
                        // Append this segment's hops to the path accumulated up
                        // to `src` by `match_head` / earlier segments.
                        extend_path_multi(&mut bindings, &state.used_edges, &state.used_nodes);
                    }
                    mark_rels_used(&mut bindings, state.used_edges.iter().map(|e| e.id));
                    results.push((bindings, state.node.clone()));
                }
            }
            if depth == upper {
                break;
            }
            // Expand the frontier by one hop.
            let mut next_frontier: Vec<VarlenState> = Vec::new();
            for state in &frontier {
                let edges = match dir {
                    AstDirection::Outgoing => self
                        .engine()
                        .edges_of(state.node.id, ModelDirection::Outgoing)?,
                    AstDirection::Incoming => self
                        .engine()
                        .edges_of(state.node.id, ModelDirection::Incoming)?,
                    AstDirection::Undirected => self
                        .engine()
                        .edges_of(state.node.id, ModelDirection::Both)?,
                };
                for edge in edges {
                    deadline::tick()?;
                    if state.used_ids.contains(&edge.id) {
                        continue;
                    }
                    if !edge_matches_pattern(&edge, rel_pattern, existing, self)? {
                        continue;
                    }
                    if !self.edge_traversable(&edge) {
                        continue;
                    }
                    match dir {
                        AstDirection::Outgoing if edge.from_id != state.node.id => continue,
                        AstDirection::Incoming if edge.to_id != state.node.id => continue,
                        _ => {}
                    }
                    let other_id = if edge.from_id == state.node.id {
                        edge.to_id
                    } else {
                        edge.from_id
                    };
                    let next_node = match self.engine().get_node(other_id)? {
                        Some(n) => match self.seen_node(&n) {
                            Some(v) => v,
                            None => continue,
                        },
                        None => continue,
                    };
                    let mut next_used_edges = state.used_edges.clone();
                    let mut next_used_nodes = state.used_nodes.clone();
                    let mut next_used_ids = state.used_ids.clone();
                    next_used_edges.push(self.seen_edge(&edge));
                    next_used_nodes.push(next_node.clone());
                    next_used_ids.push(edge.id);
                    next_frontier.push(VarlenState {
                        node: next_node,
                        used_edges: next_used_edges,
                        used_nodes: next_used_nodes,
                        used_ids: next_used_ids,
                    });
                }
            }
            frontier = next_frontier;
            if frontier.is_empty() {
                break;
            }
        }

        Ok(results)
    }

    // ----- CREATE ----------------------------------------------------------

    fn run_create(&mut self, c: &CreateClause) -> ExecResultT<()> {
        // CREATE multiplies every current driving row by the created pattern.
        // The query begins with a single empty driving row (seeded in
        // `execute_single`), so a standalone `CREATE` still runs once. When a
        // prior clause produced ZERO rows - `UNWIND [] AS x`, or a MATCH with
        // no results - the driving table is legitimately empty and CREATE must
        // run zero times. Resurrecting an empty row here (as an earlier guard
        // did) instead evaluated the now-unbound loop variable and raised
        // "unbound variable" (issue #300); iterate whatever rows exist.
        let mut new_bindings = Vec::with_capacity(self.bindings.len());
        for mut row in std::mem::take(&mut self.bindings).into_iter() {
            for pattern in &c.patterns {
                let path_value = self.create_path(&pattern.path, &mut row)?;
                if let Some(var) = &pattern.variable {
                    row.insert(var.clone(), Value::Path(Arc::new(path_value)));
                }
            }
            new_bindings.push(row);
        }
        self.bindings = new_bindings;
        Ok(())
    }

    /// Create the nodes and relationships of a pattern, returning the
    /// resulting [`PathValue`] so a named `CREATE p = …` can bind it.
    fn create_path(&mut self, path: &PathPattern, row: &mut Bindings) -> ExecResultT<PathValue> {
        let head_value = self.ensure_node_for_create(&path.head, row)?;
        let mut nodes = vec![head_value.clone()];
        let mut relationships = Vec::new();
        let mut prev_node = head_value;
        for segment in &path.tail {
            let target_value = self.ensure_node_for_create(&segment.node, row)?;
            let rel =
                self.create_relationship(&prev_node, &segment.relationship, &target_value, row)?;
            relationships.push(rel);
            nodes.push(target_value.clone());
            prev_node = target_value;
        }
        Ok(PathValue {
            nodes,
            relationships,
        })
    }

    fn ensure_node_for_create(
        &mut self,
        pattern: &NodePattern,
        row: &mut Bindings,
    ) -> ExecResultT<Arc<NodeValue>> {
        // If the node already has a binding (e.g. it was matched in a
        // prior MATCH), reuse it - Cypher CREATE on a bound variable
        // does NOT re-create the node.
        if let Some(name) = &pattern.variable {
            if let Some(value) = row.get(name) {
                return match value {
                    Value::Node(nv) => Ok(nv.clone()),
                    other => Err(ExecError::TypeMismatch {
                        expected: "Node".into(),
                        got: other.type_name().into(),
                        span: pattern.span,
                    }),
                };
            }
        }

        let label = pattern.labels.first().cloned().ok_or_else(|| {
            ExecError::InvalidCreate(
                "CREATE node must have exactly one label (use `(n:Label)`)".into(),
            )
        })?;
        let extra_labels: Vec<String> = pattern.labels.iter().skip(1).cloned().collect();

        let mut props = self.eval_map(&pattern.properties, row)?;
        self.guard_node(
            drevo_auth::privileges::Action::Create,
            &pattern.labels,
            None,
        )?;
        for label in &pattern.labels {
            self.guard_new_name(NameKind::Label, label)?;
        }
        self.guard_new_keys(props.iter())?;
        for key in props.keys() {
            self.guard_node(
                drevo_auth::privileges::Action::SetProperty,
                &pattern.labels,
                Some(key),
            )?;
        }
        let title = match props.remove("title") {
            Some(Value::String(s)) => s,
            Some(Value::Null) | None => String::new(),
            Some(other) => {
                return Err(ExecError::TypeMismatch {
                    expected: "String".into(),
                    got: other.type_name().into(),
                    span: pattern.span,
                });
            }
        };
        let body = match props.remove("body") {
            Some(Value::String(s)) => s,
            Some(Value::Null) | None => String::new(),
            Some(other) => {
                return Err(ExecError::TypeMismatch {
                    expected: "String".into(),
                    got: other.type_name().into(),
                    span: pattern.span,
                });
            }
        };

        let mut storage_props = std::collections::HashMap::new();
        for (k, v) in props.iter() {
            if k == SECONDARY_LABELS_KEY {
                continue;
            }
            let json = value_to_json(v).ok_or_else(|| {
                ExecError::InvalidCreate(format!(
                    "cannot store value of type {} as property `{}`",
                    v.type_name(),
                    k
                ))
            })?;
            storage_props.insert(k.clone(), json);
        }
        if !extra_labels.is_empty() {
            storage_props.insert(
                SECONDARY_LABELS_KEY.to_string(),
                serde_json::Value::Array(
                    extra_labels
                        .iter()
                        .map(|l| serde_json::Value::String(l.clone()))
                        .collect(),
                ),
            );
        }

        let mut new_node = NewNode {
            kind: label,
            title,
            body,
            body_html: String::new(),
            properties: Properties::from(storage_props),
        };
        // Native auto-embed on ingest (#447): the KV engine embeds inside
        // `Drevo::create_node`, but the native `GraphEngine::create_node` does
        // not, so apply it here through the native serving layer before the
        // write. Gated on `native_semantic`, so the KV path never double-embeds.
        if let Some(svc) = self.native_semantic {
            let fields = crate::native_service::NodeTextFields {
                title: &new_node.title,
                body: &new_node.body,
            };
            svc.apply_auto_embeddings(&new_node.kind, &mut new_node.properties, fields, None);
        }
        let stored = self.engine().create_node(new_node)?;
        self.stats.nodes_created += 1;
        let nv = node_to_value(&stored);
        if let Some(name) = &pattern.variable {
            row.insert(name.clone(), Value::Node(nv.clone()));
        }
        Ok(nv)
    }

    fn create_relationship(
        &mut self,
        from_node: &Arc<NodeValue>,
        rel: &RelationshipPattern,
        to_node: &Arc<NodeValue>,
        row: &mut Bindings,
    ) -> ExecResultT<Arc<RelationshipValue>> {
        if rel.length.is_some() {
            return Err(ExecError::Unsupported {
                feature: "variable-length CREATE".into(),
                span: rel.span,
            });
        }
        if rel.types.len() != 1 {
            return Err(ExecError::InvalidCreate(
                "CREATE relationship requires exactly one type (use `[:TYPE]`)".into(),
            ));
        }
        let (from_id, to_id) = match rel.direction {
            AstDirection::Outgoing => (from_node.id, to_node.id),
            AstDirection::Incoming => (to_node.id, from_node.id),
            AstDirection::Undirected => {
                return Err(ExecError::InvalidCreate(
                    "CREATE relationship must be directed (use `->` or `<-`)".into(),
                ));
            }
        };
        let mut storage_props = std::collections::HashMap::new();
        let rel_props = self.eval_map(&rel.properties, row)?;
        self.guard_relationship(drevo_auth::privileges::Action::Create, &rel.types[0], None)?;
        self.guard_new_name(NameKind::RelationshipType, &rel.types[0])?;
        self.guard_new_keys(rel_props.iter())?;
        for key in rel_props.keys() {
            self.guard_relationship(
                drevo_auth::privileges::Action::SetProperty,
                &rel.types[0],
                Some(key),
            )?;
        }
        for (k, v) in rel_props.iter() {
            let json = value_to_json(v).ok_or_else(|| {
                ExecError::InvalidCreate(format!(
                    "cannot store value of type {} as property `{}`",
                    v.type_name(),
                    k
                ))
            })?;
            storage_props.insert(k.clone(), json);
        }
        let mut new_edge = NewEdge {
            from_id,
            to_id,
            kind: rel.types[0].clone(),
            weight: 1.0,
            properties: Properties::from(storage_props),
        };
        // Native relationship auto-embed on ingest (#447), mirroring the node
        // path above; the KV engine does this inside `Drevo::create_edge`.
        if let Some(svc) = self.native_semantic {
            svc.apply_auto_embeddings_edge(&new_edge.kind, &mut new_edge.properties, None);
        }
        let stored = self.engine().create_edge(new_edge)?;
        self.stats.relationships_created += 1;
        let rv = edge_to_value(&stored);
        if let Some(name) = &rel.variable {
            row.insert(name.clone(), Value::Relationship(rv.clone()));
        }
        Ok(rv)
    }

    // ----- SET / REMOVE / DELETE / MERGE -----------------------------------

    fn run_set(&mut self, s: &crate::cypher::ast::SetClause) -> ExecResultT<()> {
        use crate::cypher::ast::SetItem;
        // If no MATCH preceded the SET, the binding set is empty - Cypher
        // semantics say SET is a per-row mutation, so it does nothing.
        let bindings = std::mem::take(&mut self.bindings);
        let mut updated_bindings = Vec::with_capacity(bindings.len());
        for mut row in bindings.into_iter() {
            for item in &s.items {
                match item {
                    SetItem::Property { target, value } => {
                        self.apply_set_property(target, value, &mut row)?;
                    }
                    SetItem::Replace { target, value } => {
                        self.apply_set_replace(target, value, &mut row, /*merge=*/ false)?;
                    }
                    SetItem::Merge { target, value } => {
                        self.apply_set_replace(target, value, &mut row, /*merge=*/ true)?;
                    }
                    SetItem::Labels { target, labels } => {
                        self.apply_set_labels(target, labels, &mut row)?;
                    }
                }
            }
            updated_bindings.push(row);
        }
        self.bindings = updated_bindings;
        Ok(())
    }

    fn run_remove(&mut self, r: &crate::cypher::ast::RemoveClause) -> ExecResultT<()> {
        use crate::cypher::ast::RemoveItem;
        let bindings = std::mem::take(&mut self.bindings);
        let mut updated_bindings = Vec::with_capacity(bindings.len());
        for mut row in bindings.into_iter() {
            for item in &r.items {
                match item {
                    RemoveItem::Property(target) => {
                        self.apply_remove_property(target, &mut row)?;
                    }
                    RemoveItem::Labels { target, labels } => {
                        self.apply_remove_labels(target, labels, &mut row)?;
                    }
                }
            }
            updated_bindings.push(row);
        }
        self.bindings = updated_bindings;
        Ok(())
    }

    fn run_delete(&mut self, d: &crate::cypher::ast::DeleteClause) -> ExecResultT<()> {
        // Collect ids first, then delete - this avoids issues if the
        // same node is bound under different variable names across rows.
        let mut node_ids: Vec<u64> = Vec::new();
        let mut rel_ids: Vec<u64> = Vec::new();
        for row in &self.bindings {
            for target in &d.targets {
                let v = self.eval(target, row)?;
                match v {
                    Value::Node(nv) => {
                        if !node_ids.contains(&nv.id) {
                            self.guard_node(
                                drevo_auth::privileges::Action::Delete,
                                &nv.labels,
                                None,
                            )?;
                            node_ids.push(nv.id);
                        }
                    }
                    Value::Relationship(rv) => {
                        if !rel_ids.contains(&rv.id) {
                            self.guard_relationship(
                                drevo_auth::privileges::Action::Delete,
                                &rv.kind,
                                None,
                            )?;
                            rel_ids.push(rv.id);
                        }
                    }
                    Value::Null => {}
                    other => {
                        return Err(ExecError::InvalidMutation(format!(
                            "DELETE expects a Node or Relationship, got {}",
                            other.type_name()
                        )));
                    }
                }
            }
        }
        // Relationships first so they're not cascade-deleted by node removal.
        for id in &rel_ids {
            if self.engine().get_edge(*id)?.is_some() {
                self.engine().delete_edge(*id)?;
                self.stats.relationships_deleted += 1;
            }
        }
        for id in &node_ids {
            if let Some(_node) = self.engine().get_node(*id)? {
                let connected = self.engine().edges_of(*id, ModelDirection::Both)?;
                if !d.detach && !connected.is_empty() {
                    return Err(ExecError::InvalidMutation(format!(
                        "cannot DELETE node {} - it has {} connected relationship(s); use DETACH DELETE",
                        id, connected.len()
                    )));
                }
                let edge_count = connected.len();
                self.engine().delete_node(*id)?;
                self.stats.nodes_deleted += 1;
                if d.detach {
                    self.stats.relationships_deleted += edge_count;
                }
            }
        }
        Ok(())
    }

    fn run_merge(&mut self, m: &crate::cypher::ast::MergeClause) -> ExecResultT<()> {
        // Like CREATE, MERGE runs once per current driving row. The initial
        // seeded empty row (see `execute_single`) lets a standalone MERGE run
        // once; an empty driving table after a zero-row `UNWIND []` / MATCH
        // means MERGE runs zero times rather than resurrecting an empty row
        // and dereferencing the unbound loop variable (issue #300).
        let prior = std::mem::take(&mut self.bindings);
        let mut new_bindings: Vec<Bindings> = Vec::new();
        let path_var = m.pattern.variable.as_ref();
        for existing in prior.into_iter() {
            // Try to MATCH the pattern first.
            let matched = self.match_path(&m.pattern.path, &existing, path_var.is_some())?;
            if !matched.is_empty() {
                for mut row in matched {
                    if let Some(var) = path_var {
                        if let Some(path) = row.remove(PATH_ACCUM_KEY) {
                            row.insert(var.clone(), path);
                        }
                    }
                    self.apply_set_items(&m.on_match, &mut row)?;
                    new_bindings.push(row);
                }
            } else {
                // No match - CREATE the pattern and run ON CREATE actions.
                let mut row = existing.clone();
                let created = self.create_path(&m.pattern.path, &mut row)?;
                if let Some(var) = path_var {
                    row.insert(var.clone(), Value::Path(Arc::new(created)));
                }
                self.apply_set_items(&m.on_create, &mut row)?;
                new_bindings.push(row);
            }
        }
        self.bindings = new_bindings;
        Ok(())
    }

    fn apply_set_items(
        &mut self,
        items: &[crate::cypher::ast::SetItem],
        row: &mut Bindings,
    ) -> ExecResultT<()> {
        use crate::cypher::ast::SetItem;
        for item in items {
            match item {
                SetItem::Property { target, value } => {
                    self.apply_set_property(target, value, row)?;
                }
                SetItem::Replace { target, value } => {
                    self.apply_set_replace(target, value, row, /*merge=*/ false)?;
                }
                SetItem::Merge { target, value } => {
                    self.apply_set_replace(target, value, row, /*merge=*/ true)?;
                }
                SetItem::Labels { target, labels } => {
                    self.apply_set_labels(target, labels, row)?;
                }
            }
        }
        Ok(())
    }

    fn apply_set_property(
        &mut self,
        target: &Expression,
        value: &Expression,
        row: &mut Bindings,
    ) -> ExecResultT<()> {
        let Expression::Property { base, name, span } = target else {
            return Err(ExecError::InvalidMutation(
                "SET target must be a property access (`var.prop`)".into(),
            ));
        };
        let var_name = match base.as_ref() {
            Expression::Variable(n, _) => n.clone(),
            _ => {
                return Err(ExecError::InvalidMutation(
                    "SET target must be of the form `variable.property`".into(),
                ));
            }
        };
        let new_value = self.eval(value, row)?;
        let entity = row
            .get(&var_name)
            .cloned()
            .ok_or_else(|| ExecError::UnboundVariable {
                name: var_name.clone(),
                span: *span,
            })?;
        match entity {
            Value::Node(nv) => {
                self.write_node_property(&nv, name, new_value.clone(), row, &var_name)?;
            }
            Value::Relationship(rv) => {
                self.write_edge_property(&rv, name, new_value.clone(), row, &var_name)?;
            }
            other => {
                return Err(ExecError::TypeMismatch {
                    expected: "Node or Relationship".into(),
                    got: other.type_name().into(),
                    span: *span,
                });
            }
        }
        self.stats.properties_set += 1;
        Ok(())
    }

    fn apply_set_replace(
        &mut self,
        target: &Expression,
        value: &Expression,
        row: &mut Bindings,
        merge: bool,
    ) -> ExecResultT<()> {
        let Expression::Variable(var_name, span) = target else {
            return Err(ExecError::InvalidMutation(
                "SET = / SET += target must be a variable".into(),
            ));
        };
        let entity = row
            .get(var_name)
            .cloned()
            .ok_or_else(|| ExecError::UnboundVariable {
                name: var_name.clone(),
                span: *span,
            })?;
        let new_map = match self.eval(value, row)? {
            Value::Map(m) => m,
            other => {
                return Err(ExecError::TypeMismatch {
                    expected: "Map".into(),
                    got: other.type_name().into(),
                    span: *span,
                });
            }
        };
        let count = new_map.len();
        match entity {
            Value::Node(nv) => {
                self.replace_node_properties(&nv, new_map, merge, row, var_name)?;
            }
            Value::Relationship(rv) => {
                self.replace_edge_properties(&rv, new_map, merge, row, var_name)?;
            }
            other => {
                return Err(ExecError::TypeMismatch {
                    expected: "Node or Relationship".into(),
                    got: other.type_name().into(),
                    span: *span,
                });
            }
        }
        self.stats.properties_set += count;
        Ok(())
    }

    fn apply_set_labels(
        &mut self,
        target: &Expression,
        labels: &[String],
        row: &mut Bindings,
    ) -> ExecResultT<()> {
        let Expression::Variable(var_name, span) = target else {
            return Err(ExecError::InvalidMutation(
                "SET :Label target must be a variable".into(),
            ));
        };
        let entity = row
            .get(var_name)
            .cloned()
            .ok_or_else(|| ExecError::UnboundVariable {
                name: var_name.clone(),
                span: *span,
            })?;
        let Value::Node(nv) = entity else {
            return Err(ExecError::TypeMismatch {
                expected: "Node".into(),
                got: entity.type_name().into(),
                span: *span,
            });
        };
        for label in labels {
            self.guard_node(
                drevo_auth::privileges::Action::SetLabel,
                &nv.labels,
                Some(label),
            )?;
            self.guard_new_name(NameKind::Label, label)?;
        }
        let stored = self
            .engine()
            .get_node(nv.id)?
            .ok_or_else(|| ExecError::InvalidMutation(format!("node {} not found", nv.id)))?;
        let mut current = node_labels_from_storage(&stored);
        let mut changed = 0usize;
        for label in labels {
            if !current.iter().any(|l| l == label) {
                current.push(label.clone());
                changed += 1;
            }
        }
        if changed > 0 {
            self.persist_node_labels(&stored, &current)?;
            self.stats.labels_added += changed;
            // Refresh binding so subsequent clauses see the new labels.
            if let Some(refreshed) = self.engine().get_node(nv.id)? {
                row.insert(var_name.clone(), Value::Node(node_to_value(&refreshed)));
            }
        }
        Ok(())
    }

    fn apply_remove_property(
        &mut self,
        target: &Expression,
        row: &mut Bindings,
    ) -> ExecResultT<()> {
        let Expression::Property { base, name, span } = target else {
            return Err(ExecError::InvalidMutation(
                "REMOVE target must be a property access (`var.prop`)".into(),
            ));
        };
        let var_name = match base.as_ref() {
            Expression::Variable(n, _) => n.clone(),
            _ => {
                return Err(ExecError::InvalidMutation(
                    "REMOVE target must be of the form `variable.property`".into(),
                ));
            }
        };
        let entity = row
            .get(&var_name)
            .cloned()
            .ok_or_else(|| ExecError::UnboundVariable {
                name: var_name.clone(),
                span: *span,
            })?;
        match entity {
            Value::Node(nv) => {
                self.remove_node_property(&nv, name, row, &var_name)?;
            }
            Value::Relationship(rv) => {
                self.remove_edge_property(&rv, name, row, &var_name)?;
            }
            other => {
                return Err(ExecError::TypeMismatch {
                    expected: "Node or Relationship".into(),
                    got: other.type_name().into(),
                    span: *span,
                });
            }
        }
        self.stats.properties_set += 1;
        Ok(())
    }

    fn apply_remove_labels(
        &mut self,
        target: &Expression,
        labels: &[String],
        row: &mut Bindings,
    ) -> ExecResultT<()> {
        let Expression::Variable(var_name, span) = target else {
            return Err(ExecError::InvalidMutation(
                "REMOVE :Label target must be a variable".into(),
            ));
        };
        let entity = row
            .get(var_name)
            .cloned()
            .ok_or_else(|| ExecError::UnboundVariable {
                name: var_name.clone(),
                span: *span,
            })?;
        let Value::Node(nv) = entity else {
            return Err(ExecError::TypeMismatch {
                expected: "Node".into(),
                got: entity.type_name().into(),
                span: *span,
            });
        };
        for label in labels {
            self.guard_node(
                drevo_auth::privileges::Action::RemoveLabel,
                &nv.labels,
                Some(label),
            )?;
        }
        let stored = self
            .engine()
            .get_node(nv.id)?
            .ok_or_else(|| ExecError::InvalidMutation(format!("node {} not found", nv.id)))?;
        // Cannot remove the primary label (drevo `kind`).
        for label in labels {
            if &stored.kind == label {
                return Err(ExecError::InvalidMutation(format!(
                    "cannot REMOVE primary label `{}` - drevo nodes always carry their `kind`",
                    label
                )));
            }
        }
        let mut current = node_labels_from_storage(&stored);
        let before = current.len();
        current.retain(|l| !labels.iter().any(|rm| rm == l));
        let removed = before - current.len();
        if removed > 0 {
            self.persist_node_labels(&stored, &current)?;
            self.stats.labels_removed += removed;
            if let Some(refreshed) = self.engine().get_node(nv.id)? {
                row.insert(var_name.clone(), Value::Node(node_to_value(&refreshed)));
            }
        }
        Ok(())
    }

    fn write_node_property(
        &mut self,
        nv: &Arc<NodeValue>,
        prop_name: &str,
        new_value: Value,
        row: &mut Bindings,
        var_name: &str,
    ) -> ExecResultT<()> {
        self.guard_node(
            drevo_auth::privileges::Action::SetProperty,
            &nv.labels,
            Some(prop_name),
        )?;
        if !matches!(new_value, Value::Null) {
            self.guard_new_name(NameKind::PropertyKey, prop_name)?;
        }
        let stored = self
            .engine()
            .get_node(nv.id)?
            .ok_or_else(|| ExecError::InvalidMutation(format!("node {} not found", nv.id)))?;
        let mut patch = crate::model::NodePatch::default();
        let mut props = stored.properties.clone();
        match prop_name {
            "title" => {
                patch.title = Some(value_as_string_for_alias(&new_value, "title")?);
            }
            "body" => {
                patch.body = Some(value_as_string_for_alias(&new_value, "body")?);
            }
            _ => {
                if matches!(new_value, Value::Null) {
                    props.remove(prop_name);
                } else {
                    let json = value_to_json(&new_value).ok_or_else(|| {
                        ExecError::InvalidMutation(format!(
                            "cannot store value of type {} as property `{}`",
                            new_value.type_name(),
                            prop_name
                        ))
                    })?;
                    props.insert(prop_name, json);
                }
            }
        }
        // Native re-embed on update (#447), mirroring `Drevo::update_node`;
        // passing the pre-image skips when the source text is unchanged. It
        // runs for a `title` / `body` SET too, since a target may read those
        // fields (#536).
        if let Some(svc) = self.native_semantic {
            let fields = crate::native_service::NodeTextFields {
                title: patch.title.as_deref().unwrap_or(&stored.title),
                body: patch.body.as_deref().unwrap_or(&stored.body),
            };
            let old = (
                &stored.properties,
                crate::native_service::NodeTextFields::of(&stored),
            );
            svc.apply_auto_embeddings(&stored.kind, &mut props, fields, Some(old));
        }
        // A title / body SET leaves the property map alone unless it gained an
        // embedding.
        if !matches!(prop_name, "title" | "body") || props != stored.properties {
            patch.properties = Some(props);
        }
        self.write_node_patch(&stored, patch, row, var_name)
    }

    fn write_edge_property(
        &mut self,
        rv: &Arc<RelationshipValue>,
        prop_name: &str,
        new_value: Value,
        row: &mut Bindings,
        var_name: &str,
    ) -> ExecResultT<()> {
        self.guard_relationship(
            drevo_auth::privileges::Action::SetProperty,
            &rv.kind,
            Some(prop_name),
        )?;
        if !matches!(new_value, Value::Null) {
            self.guard_new_name(NameKind::PropertyKey, prop_name)?;
        }
        let stored = self.engine().get_edge(rv.id)?.ok_or_else(|| {
            ExecError::InvalidMutation(format!("relationship {} not found", rv.id))
        })?;
        let mut props = stored.properties.clone();
        if matches!(new_value, Value::Null) {
            props.remove(prop_name);
        } else {
            let json = value_to_json(&new_value).ok_or_else(|| {
                ExecError::InvalidMutation(format!(
                    "cannot store value of type {} as property `{}`",
                    new_value.type_name(),
                    prop_name
                ))
            })?;
            props.insert(prop_name, json);
        }
        // Native re-embed on update (#447), mirroring `Drevo::update_edge`.
        if let Some(svc) = self.native_semantic {
            svc.apply_auto_embeddings_edge(&stored.kind, &mut props, Some(&stored.properties));
        }
        let patch = crate::model::EdgePatch {
            properties: Some(props),
            ..Default::default()
        };
        self.write_edge_patch(&stored, patch, row, var_name)
    }

    fn replace_node_properties(
        &mut self,
        nv: &Arc<NodeValue>,
        new_map: BTreeMap<String, Value>,
        merge: bool,
        row: &mut Bindings,
        var_name: &str,
    ) -> ExecResultT<()> {
        // `SET n = {…}` sets the keys it names and removes the others.
        for key in new_map.keys().chain(
            nv.properties
                .keys()
                .filter(|k| !merge && !new_map.contains_key(*k)),
        ) {
            self.guard_node(
                drevo_auth::privileges::Action::SetProperty,
                &nv.labels,
                Some(key),
            )?;
        }
        self.guard_new_keys(new_map.iter())?;
        let stored = self
            .engine()
            .get_node(nv.id)?
            .ok_or_else(|| ExecError::InvalidMutation(format!("node {} not found", nv.id)))?;
        // Start either from existing storage props (merge) or empty (replace).
        // Always preserve the reserved `_labels` key - it carries Cypher
        // labels orthogonal to user properties.
        let mut next_props = if merge {
            stored.properties.clone()
        } else {
            let mut p = crate::model::Properties::default();
            if let Some(v) = stored.properties.get(SECONDARY_LABELS_KEY) {
                p.insert(SECONDARY_LABELS_KEY, v.into_owned());
            }
            p
        };
        let mut patch = crate::model::NodePatch::default();
        for (k, v) in &new_map {
            match k.as_str() {
                "title" => {
                    patch.title = Some(value_as_string_for_alias(v, "title")?);
                }
                "body" => {
                    patch.body = Some(value_as_string_for_alias(v, "body")?);
                }
                _ => {
                    if matches!(v, Value::Null) {
                        next_props.remove(k);
                    } else {
                        let json = value_to_json(v).ok_or_else(|| {
                            ExecError::InvalidMutation(format!(
                                "cannot store value of type {} as property `{}`",
                                v.type_name(),
                                k
                            ))
                        })?;
                        next_props.insert(k.clone(), json);
                    }
                }
            }
        }
        // On replace, clear title/body if not provided in the new map.
        if !merge {
            if !new_map.contains_key("title") {
                patch.title = Some(String::new());
            }
            if !new_map.contains_key("body") {
                patch.body = Some(String::new());
            }
        }
        // Native re-embed on update (#447): the merged/replaced map (and the
        // resulting title / body, #536) is the new source of truth, so embed it
        // against the pre-image (skip-unchanged).
        if let Some(svc) = self.native_semantic {
            let fields = crate::native_service::NodeTextFields {
                title: patch.title.as_deref().unwrap_or(&stored.title),
                body: patch.body.as_deref().unwrap_or(&stored.body),
            };
            let old = (
                &stored.properties,
                crate::native_service::NodeTextFields::of(&stored),
            );
            svc.apply_auto_embeddings(&stored.kind, &mut next_props, fields, Some(old));
        }
        patch.properties = Some(next_props);
        self.write_node_patch(&stored, patch, row, var_name)
    }

    fn replace_edge_properties(
        &mut self,
        rv: &Arc<RelationshipValue>,
        new_map: BTreeMap<String, Value>,
        merge: bool,
        row: &mut Bindings,
        var_name: &str,
    ) -> ExecResultT<()> {
        for key in new_map.keys().chain(
            rv.properties
                .keys()
                .filter(|k| !merge && !new_map.contains_key(*k)),
        ) {
            self.guard_relationship(
                drevo_auth::privileges::Action::SetProperty,
                &rv.kind,
                Some(key),
            )?;
        }
        self.guard_new_keys(new_map.iter())?;
        let stored = self.engine().get_edge(rv.id)?.ok_or_else(|| {
            ExecError::InvalidMutation(format!("relationship {} not found", rv.id))
        })?;
        let mut next = if merge {
            stored.properties.clone()
        } else {
            crate::model::Properties::default()
        };
        for (k, v) in &new_map {
            if matches!(v, Value::Null) {
                next.remove(k);
            } else {
                let json = value_to_json(v).ok_or_else(|| {
                    ExecError::InvalidMutation(format!(
                        "cannot store value of type {} as property `{}`",
                        v.type_name(),
                        k
                    ))
                })?;
                next.insert(k.clone(), json);
            }
        }
        // Native re-embed on update (#447), mirroring the node replace path.
        if let Some(svc) = self.native_semantic {
            svc.apply_auto_embeddings_edge(&stored.kind, &mut next, Some(&stored.properties));
        }
        let patch = crate::model::EdgePatch {
            properties: Some(next),
            ..Default::default()
        };
        self.write_edge_patch(&stored, patch, row, var_name)
    }

    fn remove_node_property(
        &mut self,
        nv: &Arc<NodeValue>,
        prop_name: &str,
        row: &mut Bindings,
        var_name: &str,
    ) -> ExecResultT<()> {
        self.guard_node(
            drevo_auth::privileges::Action::SetProperty,
            &nv.labels,
            Some(prop_name),
        )?;
        let stored = self
            .engine()
            .get_node(nv.id)?
            .ok_or_else(|| ExecError::InvalidMutation(format!("node {} not found", nv.id)))?;
        let mut patch = crate::model::NodePatch::default();
        match prop_name {
            "title" => patch.title = Some(String::new()),
            "body" => patch.body = Some(String::new()),
            _ => {
                let mut props = stored.properties.clone();
                props.remove(prop_name);
                patch.properties = Some(props);
            }
        }
        self.write_node_patch(&stored, patch, row, var_name)
    }

    fn remove_edge_property(
        &mut self,
        rv: &Arc<RelationshipValue>,
        prop_name: &str,
        row: &mut Bindings,
        var_name: &str,
    ) -> ExecResultT<()> {
        self.guard_relationship(
            drevo_auth::privileges::Action::SetProperty,
            &rv.kind,
            Some(prop_name),
        )?;
        let stored = self.engine().get_edge(rv.id)?.ok_or_else(|| {
            ExecError::InvalidMutation(format!("relationship {} not found", rv.id))
        })?;
        let mut props = stored.properties.clone();
        props.remove(prop_name);
        let patch = crate::model::EdgePatch {
            properties: Some(props),
            ..Default::default()
        };
        self.write_edge_patch(&stored, patch, row, var_name)
    }

    fn persist_node_labels(&mut self, stored: &Node, labels: &[String]) -> ExecResultT<()> {
        let mut props = stored.properties.clone();
        let secondary: Vec<&String> = labels.iter().skip(1).collect();
        if secondary.is_empty() {
            props.remove(SECONDARY_LABELS_KEY);
        } else {
            props.insert(
                SECONDARY_LABELS_KEY,
                serde_json::Value::Array(
                    secondary
                        .iter()
                        .map(|s| serde_json::Value::String((*s).clone()))
                        .collect(),
                ),
            );
        }
        let patch = crate::model::NodePatch {
            properties: Some(props),
            ..Default::default()
        };
        if node_patch_changes(stored, &patch) {
            self.engine().update_node(stored.id, patch)?;
        }
        Ok(())
    }

    /// Write `patch` over `stored` and bind `var_name` to the result. A patch
    /// that gives every field the value it has changes nothing, so nothing is
    /// written: a re-sync of unchanged rows reads its nodes and leaves them.
    fn write_node_patch(
        &mut self,
        stored: &Node,
        patch: crate::model::NodePatch,
        row: &mut Bindings,
        var_name: &str,
    ) -> ExecResultT<()> {
        if !node_patch_changes(stored, &patch) {
            row.insert(var_name.to_string(), Value::Node(node_to_value(stored)));
            return Ok(());
        }
        self.engine().update_node(stored.id, patch)?;
        if let Some(refreshed) = self.engine().get_node(stored.id)? {
            row.insert(var_name.to_string(), Value::Node(node_to_value(&refreshed)));
        }
        Ok(())
    }

    /// [`Self::write_node_patch`] for a relationship.
    fn write_edge_patch(
        &mut self,
        stored: &Edge,
        patch: crate::model::EdgePatch,
        row: &mut Bindings,
        var_name: &str,
    ) -> ExecResultT<()> {
        if !edge_patch_changes(stored, &patch) {
            row.insert(
                var_name.to_string(),
                Value::Relationship(edge_to_value(stored)),
            );
            return Ok(());
        }
        self.engine().update_edge(stored.id, patch)?;
        if let Some(refreshed) = self.engine().get_edge(stored.id)? {
            row.insert(
                var_name.to_string(),
                Value::Relationship(edge_to_value(&refreshed)),
            );
        }
        Ok(())
    }

    // ----- RETURN ----------------------------------------------------------

    fn run_return(&mut self, r: &ReturnClause) -> ExecResultT<()> {
        // Materialise rows by evaluating each projection over every
        // binding row. Keep a parallel vector of the originating
        // bindings so ORDER BY can reach `n.prop` even when only `prop`
        // is in the projection list.
        if let Some(mut projected) = self.projected.take() {
            // The MATCH before projected its rows and their sort keys.
            if !r.order_by.is_empty() {
                projected.sort_by(|a, b| compare_keys(&a.0, &b.0));
            }
            let rows = projected.into_iter().map(|(_, row)| row).collect();
            let (columns, _) = self.resolve_projections(&r.items)?;
            return self.finish_return(r, columns, rows);
        }
        let (columns, projections) = self.resolve_projections(&r.items)?;
        let has_aggregation = projections.iter().any(contains_aggregation);
        let mut keyed: KeyedRows = if has_aggregation {
            match self.folded.take() {
                // The MATCH before folded its rows into these groups.
                Some(groups) => groups,
                None => self.aggregate_rows(&columns, &projections)?,
            }
        } else {
            let mut keyed = Vec::with_capacity(self.bindings.len());
            for binding in &self.bindings {
                let mut row = Vec::with_capacity(projections.len());
                for proj in &projections {
                    let value = self.eval(proj, binding)?;
                    row.push(value);
                }
                keyed.push((row, binding.clone()));
            }
            keyed
        };

        if !r.order_by.is_empty() {
            self.sort_projected(&mut keyed, &r.order_by, &columns, &projections)?;
        }

        let rows: Vec<Vec<Value>> = keyed.into_iter().map(|(r, _)| r).collect();
        self.finish_return(r, columns, rows)
    }

    /// The `DISTINCT`, `SKIP` and `LIMIT` of `RETURN` `r` over its sorted
    /// `rows`, which become the result.
    fn finish_return(
        &mut self,
        r: &ReturnClause,
        columns: Vec<String>,
        mut rows: Vec<Vec<Value>>,
    ) -> ExecResultT<()> {
        if r.distinct {
            dedup_rows(&mut rows);
        }

        if let Some(skip_expr) = &r.skip {
            let n = self.eval_usize(skip_expr, &HashMap::new())?;
            if n >= rows.len() {
                rows.clear();
            } else {
                rows.drain(..n);
            }
        }
        if let Some(limit_expr) = &r.limit {
            let n = self.eval_usize(limit_expr, &HashMap::new())?;
            if rows.len() > n {
                rows.truncate(n);
            }
        }

        self.result_columns = columns;
        self.result_rows = rows;
        Ok(())
    }

    /// Run a `WITH` projection - the query-pipelining boundary.
    ///
    /// Mirrors `run_return` for the projection / ORDER BY / SKIP /
    /// LIMIT / DISTINCT pipeline, then:
    ///
    /// 1. Applies the trailing `WHERE` (post-projection filter - this
    ///    is how aggregation-before-filter works: `WITH count(*) AS c
    ///    WHERE c >= 2 …`).
    /// 2. Converts each surviving projected row back into a binding
    ///    keyed by the projection column names, so downstream clauses
    ///    see only the projected aliases - pattern variables that
    ///    weren't projected are dropped, matching Cypher's "WITH is
    ///    the only point at which the variable scope can be reshaped"
    ///    rule.
    fn run_with(&mut self, w: &crate::cypher::ast::WithClause) -> ExecResultT<()> {
        let (columns, projections) = self.resolve_projections(&w.items)?;
        let has_aggregation = projections.iter().any(contains_aggregation);
        let mut keyed: KeyedRows = if has_aggregation {
            match self.folded.take() {
                // The MATCH before folded its rows into these groups.
                Some(groups) => groups,
                None => self.aggregate_rows(&columns, &projections)?,
            }
        } else {
            let mut keyed = Vec::with_capacity(self.bindings.len());
            for binding in &self.bindings {
                let mut row = Vec::with_capacity(projections.len());
                for proj in &projections {
                    let value = self.eval(proj, binding)?;
                    row.push(value);
                }
                keyed.push((row, binding.clone()));
            }
            keyed
        };

        if !w.order_by.is_empty() {
            self.sort_projected(&mut keyed, &w.order_by, &columns, &projections)?;
        }

        let mut rows: Vec<Vec<Value>> = keyed.into_iter().map(|(r, _)| r).collect();

        if w.distinct {
            dedup_rows(&mut rows);
        }

        if let Some(skip_expr) = &w.skip {
            let n = self.eval_usize(skip_expr, &HashMap::new())?;
            if n >= rows.len() {
                rows.clear();
            } else {
                rows.drain(..n);
            }
        }
        if let Some(limit_expr) = &w.limit {
            let n = self.eval_usize(limit_expr, &HashMap::new())?;
            if rows.len() > n {
                rows.truncate(n);
            }
        }

        // Convert projected rows back into bindings keyed by column
        // names so downstream clauses see exactly the projected scope.
        let mut new_bindings: Vec<Bindings> = Vec::with_capacity(rows.len());
        for row in rows {
            let mut scope: Bindings = HashMap::new();
            for (col, val) in columns.iter().zip(row) {
                scope.insert(col.clone(), val);
            }
            new_bindings.push(scope);
        }

        // Post-projection WHERE - references aliased columns, applied
        // *after* aggregation so `WITH count(*) AS c WHERE c >= 2` is
        // the canonical aggregation-then-filter.
        if let Some(expr) = &w.where_clause {
            let mut filtered: Vec<Bindings> = Vec::with_capacity(new_bindings.len());
            for row in new_bindings.into_iter() {
                let value = self.eval(expr, &row)?;
                match value {
                    Value::Bool(true) => filtered.push(row),
                    Value::Bool(false) | Value::Null => {}
                    other => {
                        return Err(ExecError::TypeMismatch {
                            expected: "Boolean".into(),
                            got: other.type_name().into(),
                            span: expr.span(),
                        });
                    }
                }
            }
            new_bindings = filtered;
        }

        self.bindings = new_bindings;
        Ok(())
    }

    // ----- UNWIND ----------------------------------------------------------

    /// `UNWIND list AS x` - expand a list expression into one binding
    /// row per element, carrying every existing binding forward and
    /// adding `x` bound to the element.
    ///
    /// Semantics mirror Neo4j:
    /// - `UNWIND [1, 2, 3] AS x` multiplies each input row by the list,
    ///   preserving element order.
    /// - `UNWIND [] AS x` drops the input row (zero elements → zero
    ///   rows).
    /// - `UNWIND null AS x` likewise yields zero rows - `null` is the
    ///   empty expansion, not a type error.
    /// - A non-list, non-null value is an [`ExecError::TypeMismatch`].
    ///
    /// A leading `UNWIND` works because [`execute_single`] seeds `bindings`
    /// with a single empty row; an `UNWIND` after a `MATCH` that
    /// produced no rows correctly yields nothing because there is no
    /// input row to expand (the seed row was already consumed).
    fn run_unwind(&mut self, u: &UnwindClause) -> ExecResultT<()> {
        let prior = std::mem::take(&mut self.bindings);
        let mut new_bindings: Vec<Bindings> = Vec::new();
        for row in &prior {
            let value = self.eval(&u.expression, row)?;
            match value {
                Value::List(items) => {
                    for item in items {
                        let mut next = row.clone();
                        next.insert(u.alias.clone(), item);
                        new_bindings.push(next);
                    }
                }
                // `UNWIND null` expands to zero rows (Neo4j semantics).
                Value::Null => {}
                other => {
                    return Err(ExecError::TypeMismatch {
                        expected: "List".into(),
                        got: other.type_name().into(),
                        span: u.expression.span(),
                    });
                }
            }
        }
        self.bindings = new_bindings;
        Ok(())
    }

    /// `CALL proc.name(args) [YIELD col [AS alias] … [WHERE pred]]`.
    ///
    /// Invokes a built-in read-only procedure and folds its output rows
    /// into the binding stream. With `YIELD`, each yielded column is bound
    /// (under its `AS` alias when present) as the cross-product of the
    /// prior rows with the procedure output - exactly like `UNWIND` - and
    /// an optional `WHERE` filters the result. Without `YIELD`, the call
    /// is a standalone query whose result columns are the procedure's full
    /// output signature.
    fn run_call(&mut self, c: &CallClause) -> ExecResultT<()> {
        let outer = self.in_procedure.replace(true);
        let depth = self.eval_depth.replace(0);
        let result = self.run_procedure(c);
        self.in_procedure.set(outer);
        self.eval_depth.set(depth);
        result
    }

    fn run_procedure(&mut self, c: &CallClause) -> ExecResultT<()> {
        let name = c.name.join(".");
        // `procedure_columns` / arity / yield-column validity were all
        // checked in the upfront sweep, so resolution here cannot fail on
        // a known procedure; fall back to the same error for safety.
        let columns = procedure_columns(&name).ok_or_else(|| ExecError::InvalidProcedureCall {
            name: name.clone(),
            message: "no such procedure".into(),
            span: c.span,
        })?;
        self.guard_procedure(&name)?;
        if name == "drevo.events.post" {
            return self.run_events_post(c, columns);
        }
        if name == WEIGHTED_PATH {
            return self.run_weighted_path(c, columns);
        }
        if name == TIMETABLE {
            return self.run_timetable(c, columns);
        }
        if name == REACHABLE {
            return self.run_reachable(c, columns);
        }
        if name == EXPAND {
            return self.run_expand(c, columns);
        }
        if name == NEAREST {
            return self.run_nearest(c, columns);
        }
        if name == PERSONALIZED_PAGERANK {
            return self.run_personalized_pagerank(c, columns);
        }
        if name == entity_procs::CANDIDATES {
            return self.run_entity_candidates(c, columns);
        }
        if name == entity_procs::ALIASES {
            return self.run_entity_aliases(c, columns);
        }
        if name == entity_procs::MERGE {
            return self.run_entity_merge(c, columns);
        }
        if name == entity_procs::REJECT {
            return self.run_entity_reject(c, columns);
        }
        if name == entity_procs::FIT {
            return self.run_entity_fit(c, columns);
        }
        if name == rag_scope_procs::FIT_SCOPE {
            return self.run_rag_fit_scope(c, columns);
        }
        if name == similarity_procs::NEIGHBOURS {
            return self.run_similarity_neighbours(c, columns);
        }
        if name == similarity_procs::SCORE {
            return self.run_link_score(c, columns);
        }
        if name == similarity_procs::TOP {
            return self.run_link_top(c, columns);
        }
        if name == fastrp_procs::STREAM {
            return self.run_fastrp_stream(c, columns);
        }
        if name == fastrp_procs::WRITE {
            return self.run_fastrp_write(c, columns);
        }
        if extract_procs::is_extract_procedure(&name) {
            return self.run_extract(&name, c, columns);
        }
        if name == community_procs::SUMMARIZE {
            return self.run_community_summarize(c, columns);
        }
        if name == community_procs::QUERY {
            return self.run_community_query(c, columns);
        }
        if name == community_procs::OF {
            return self.run_community_of(c, columns);
        }
        if name == community_procs::STALE {
            return self.run_community_stale(c, columns);
        }
        if ingest_procs::is_ingest_procedure(&name) {
            return self.run_ingest(&name, c, columns);
        }
        // Every other procedure runs once per input row, its arguments read
        // from that row. One that does not write the graph and whose
        // arguments read nothing from the row gives every row the same
        // answer, so it is asked once.
        let row_args: Vec<usize> = (0..c.args.len())
            .filter(|&i| mentions_variable(&c.args[i]))
            .collect();
        let args = row_arguments(&c.args, &row_args);
        let shared = row_args.is_empty() && !writes_graph(&name);
        let mut answer: Option<Rows> = None;
        let outcome = self.run_per_row_mut(c, columns, &mut |exec, row| {
            if let Some(rows) = answer.as_ref().filter(|_| shared) {
                return Ok(rows.clone());
            }
            for &i in &row_args {
                let value = exec.eval(&c.args[i], row)?;
                exec.params.insert(row_argument_key(i), value);
            }
            let rows = exec.call_procedure(&name, &args, c.span)?;
            if shared {
                answer = Some(rows.clone());
            }
            Ok(rows)
        });
        for &i in &row_args {
            self.params.remove(&row_argument_key(i));
        }
        outcome
    }

    /// Run the procedure `name` with `args` and return its output rows, each
    /// a positional vector aligned with [`procedure_columns`]. `args` are
    /// evaluated with no row: [`Self::run_call`] hands over the ones that
    /// read the row as parameters ([`row_arguments`]).
    fn call_procedure(&mut self, name: &str, args: &[Expression], span: Span) -> ExecResultT<Rows> {
        // Write procedures mutate the graph, so they run here with `&mut self`
        // (through the regular CREATE path, and so its privilege checks)
        // rather than in the read-only `invoke_procedure`.
        match name {
            "drevo.memory.addMessage" => self.proc_memory_add_message(args, span),
            "drevo.memory.recordReasoning" => self.proc_memory_record_reasoning(args, span),
            "drevo.memory.rememberEntity" => self.proc_memory_remember_entity(args, span),
            "drevo.memory.assertFact" => self.proc_memory_assert_fact(args, span),
            "drevo.memory.retractFact" => self.proc_memory_retract_fact(args, span),
            "drevo.memory.addSource" => self.proc_memory_add_source(args, span),
            "drevo.memory.addChunks" => self.proc_memory_add_chunks(args, span),
            // A context records its trace when asked to.
            RAG_CONTEXT => self.proc_rag_context(args, span),
            RAG_PRUNE => self.proc_rag_prune(args, span),
            _ => self.invoke_procedure(name, args, span),
        }
    }

    /// `CALL drevo.events.post(name, payload) [YIELD name]` - post a named
    /// application event, once per row, published when the statement (or
    /// its explicit transaction) commits. The arguments may use the row's
    /// variables; the payload is any value but a node, relationship or path.
    /// The rows pass through unchanged, with `name` when yielded.
    fn run_events_post(&mut self, c: &CallClause, columns: &[&str]) -> ExecResultT<()> {
        let prior = std::mem::take(&mut self.bindings);
        let mut kept = Vec::with_capacity(prior.len());
        let mut names = Vec::with_capacity(prior.len());
        for row in prior {
            let name = match self.eval(&c.args[0], &row)? {
                Value::String(name) if !name.trim().is_empty() => name,
                Value::String(_) => {
                    return Err(ExecError::InvalidProcedureCall {
                        name: "drevo.events.post".into(),
                        message: "the event name is empty".into(),
                        span: c.span,
                    });
                }
                other => {
                    return Err(ExecError::TypeMismatch {
                        expected: "String".into(),
                        got: other.type_name().into(),
                        span: c.args[0].span(),
                    });
                }
            };
            let payload = self.eval(&c.args[1], &row)?;
            let Some(payload) = value_to_json(&payload) else {
                return Err(ExecError::TypeMismatch {
                    expected: "a value without nodes, relationships or paths".into(),
                    got: payload.type_name().into(),
                    span: c.args[1].span(),
                });
            };
            if !crate::event_bus::post(crate::event_bus::Pending {
                name: name.clone(),
                payload,
                kind: crate::event_bus::EventKind::Posted,
            }) {
                return Err(Self::engine_capability("drevo.events.post"));
            }
            let mut next = row;
            if let Some(items) = &c.yields {
                for item in items {
                    let key = item.alias.clone().unwrap_or_else(|| item.name.clone());
                    next.insert(key, Value::String(name.clone()));
                }
                if let Some(pred) = &c.where_clause {
                    match self.eval(pred, &next)? {
                        Value::Bool(true) => {}
                        Value::Bool(false) | Value::Null => continue,
                        other => {
                            return Err(ExecError::TypeMismatch {
                                expected: "Boolean".into(),
                                got: other.type_name().into(),
                                span: pred.span(),
                            });
                        }
                    }
                }
            }
            names.push(vec![Value::String(name)]);
            kept.push(next);
        }
        self.bindings = kept;
        if c.yields.is_none() {
            self.result_columns = columns.iter().map(|c| c.to_string()).collect();
            self.result_rows = names;
        }
        Ok(())
    }

    /// `CALL drevo.path.weighted(start, end, options) YIELD path, cost` - the
    /// lowest-cost path from `start` to `end`, once per row, so both ends may
    /// come from the row (`MATCH (a …), (b …) CALL drevo.path.weighted(a, b,
    /// {…})`). A row with a `null` end, or whose ends are not connected within
    /// the options, yields nothing. The options map is described at
    /// [`weighted_path_options`].
    fn run_weighted_path(&mut self, c: &CallClause, columns: &[&str]) -> ExecResultT<()> {
        let prior = std::mem::take(&mut self.bindings);
        let mut kept = Vec::new();
        let mut standalone = Vec::new();
        let items = match &c.yields {
            Some(items) if items.is_empty() => Some(yield_all(columns, c.span)),
            Some(items) => Some(items.clone()),
            None => None,
        };
        for row in prior {
            let start = path_endpoint(&self.eval(&c.args[0], &row)?, WEIGHTED_PATH, c.span)?;
            let end = path_endpoint(&self.eval(&c.args[1], &row)?, WEIGHTED_PATH, c.span)?;
            let options = weighted_path_options(&self.eval(&c.args[2], &row)?, c.span)?;
            let (Some(start), Some(end)) = (start, end) else {
                continue;
            };
            let Some(found) = self.find_weighted_path(start, end, &options, c.span)? else {
                continue;
            };
            for out_row in self.visible_rows(vec![found])? {
                let Some(items) = &items else {
                    standalone.push(out_row);
                    continue;
                };
                let mut next = row.clone();
                for item in items {
                    let idx = columns
                        .iter()
                        .position(|col| *col == item.name)
                        .unwrap_or(0);
                    let key = item.alias.clone().unwrap_or_else(|| item.name.clone());
                    next.insert(key, out_row[idx].clone());
                }
                if let Some(pred) = &c.where_clause {
                    match self.eval(pred, &next)? {
                        Value::Bool(true) => {}
                        Value::Bool(false) | Value::Null => continue,
                        other => {
                            return Err(ExecError::TypeMismatch {
                                expected: "Boolean".into(),
                                got: other.type_name().into(),
                                span: pred.span(),
                            });
                        }
                    }
                }
                kept.push(next);
            }
        }
        self.bindings = kept;
        if c.yields.is_none() {
            self.result_columns = columns.iter().map(|c| c.to_string()).collect();
            self.result_rows = standalone;
        }
        Ok(())
    }

    /// `CALL drevo.path.reachable(start, options) YIELD node, cost, path` -
    /// every node within the options' `maxCost` of `start`, cheapest first,
    /// once per row; `path` is `null` unless the options ask for it. A row
    /// with a `null` start yields nothing. The options map is described at
    /// [`reachable_options`].
    fn run_reachable(&mut self, c: &CallClause, columns: &[&str]) -> ExecResultT<()> {
        self.run_per_row(c, columns, &mut |exec, row| {
            let start = path_endpoint(&exec.eval(&c.args[0], row)?, REACHABLE, c.span)?;
            let call = reachable_options(&exec.eval(&c.args[1], row)?, c.span)?;
            match start {
                Some(start) => exec.find_reachable(start, &call, c.span),
                None => Ok(Vec::new()),
            }
        })
    }

    /// `CALL drevo.graph.expand(seeds[, config]) YIELD node, distance, via,
    /// truncated` - the seeds and every node within the config's `hops` of
    /// them, each once at its shortest distance, with the relationship that
    /// first reached it ([`crate::traversal::expand_bfs`]); once per input
    /// row, so the seeds may come from the row. No seeds give no rows. Nodes
    /// and relationships the signed-in user may not traverse are neither
    /// returned nor walked through. The config is described at
    /// [`crate::cypher::expand::expand_options`].
    fn run_expand(&mut self, c: &CallClause, columns: &[&str]) -> ExecResultT<()> {
        use crate::cypher::expand::{ceilings, expand_options, seed_ids};
        let refuse = |message: String| ExecError::InvalidProcedureCall {
            name: EXPAND.into(),
            message,
            span: c.span,
        };
        self.run_per_row(c, columns, &mut |exec, row| {
            let seeds = seed_ids(&exec.eval(&c.args[0], row)?).map_err(refuse)?;
            let config = match c.args.get(1) {
                Some(arg) => exec.eval(arg, row)?,
                None => Value::Null,
            };
            let options = expand_options(&config, ceilings()).map_err(refuse)?;
            if seeds.is_empty() {
                return Ok(Vec::new());
            }
            exec.expand_rows(&seeds, &options).map_err(|e| match e {
                ExecError::Storage(DrevoError::InvalidArgument(message)) => refuse(message),
                other => other,
            })
        })
    }

    /// One `drevo.graph.expand` walk over the statement's view of the graph,
    /// as the signed-in user may see it, as `[node, distance, via,
    /// truncated]` rows.
    fn expand_rows(
        &self,
        seeds: &[u64],
        options: &crate::traversal::ExpandOptions,
    ) -> ExecResultT<Vec<Vec<Value>>> {
        let (found, mut seen) = self.expand_walk(seeds, options)?;
        let truncated = Value::Bool(found.truncated);
        let mut rows = Vec::with_capacity(found.nodes.len());
        for reached in found.nodes {
            let Some(node) = seen.remove(&reached.id) else {
                continue;
            };
            rows.push(vec![
                Value::Node(node),
                Value::Integer(i64::try_from(reached.distance).unwrap_or(i64::MAX)),
                reached.via.as_ref().map_or(Value::Null, via_value),
                truncated.clone(),
            ]);
        }
        Ok(rows)
    }

    /// The breadth-first walk of `drevo.graph.expand` over the statement's
    /// view of the graph, through what the signed-in user may see: the
    /// expansion, and each node it returned as that user sees it.
    fn expand_walk(
        &self,
        seeds: &[u64],
        options: &crate::traversal::ExpandOptions,
    ) -> ExecResultT<(crate::traversal::Expansion, HashMap<u64, Arc<NodeValue>>)> {
        let engine = self.engine();
        let mut seen: HashMap<u64, Arc<NodeValue>> = HashMap::new();
        let found = crate::traversal::expand_bfs(
            seeds,
            options,
            &mut |id| {
                let Some(node) = engine.get_node(id).map_err(DrevoError::from)? else {
                    return Ok(None);
                };
                let Some(nv) = self.seen_node(&node) else {
                    return Ok(None);
                };
                let labels = nv.labels.clone();
                seen.insert(id, nv);
                Ok(Some(labels))
            },
            &mut |id, direction, f| {
                engine
                    .for_each_edge_of(id, direction, &mut |edge| {
                        if self.edge_traversable(edge) {
                            f(edge);
                        }
                    })
                    .map_err(DrevoError::from)
            },
        )
        .map_err(ExecError::Storage)?;
        Ok((found, seen))
    }

    /// `CALL drevo.spatial.nearest(label, {lat, lon}[, options]) YIELD node,
    /// meters` - the nodes with `label` nearest to a point, nearest first;
    /// once per input row. A `null` label or point gives no rows. The options
    /// are described at [`nearest_options`].
    fn run_nearest(&mut self, c: &CallClause, columns: &[&str]) -> ExecResultT<()> {
        self.run_per_row(c, columns, &mut |exec, row| {
            let label = match exec.eval(&c.args[0], row)? {
                Value::Null => return Ok(Vec::new()),
                Value::String(label) => label,
                other => {
                    return Err(nearest_refusal(
                        format!("the label must be a string, got {}", other.type_name()),
                        c.span,
                    ));
                }
            };
            let Some(from) = nearest_point(&exec.eval(&c.args[1], row)?, c.span)? else {
                return Ok(Vec::new());
            };
            let options = match c.args.get(2) {
                Some(arg) => nearest_options(&exec.eval(arg, row)?, c.span)?,
                None => crate::spatial::NearestOptions::default(),
            };
            exec.find_nearest(&label, from, &options, c.span)
        })
    }

    /// One `drevo.spatial.nearest` lookup over the statement's view of the
    /// graph, as `[node, meters]` rows. The point index answers until the
    /// statement writes; after that it may miss the statement's own changes,
    /// so the nodes are scanned.
    fn find_nearest(
        &self,
        label: &str,
        from: (f64, f64),
        options: &crate::spatial::NearestOptions,
        span: Span,
    ) -> ExecResultT<Vec<Vec<Value>>> {
        let refuse = |e: DrevoError| match e {
            DrevoError::InvalidArgument(message) => nearest_refusal(message, span),
            e => ExecError::Storage(e),
        };
        crate::spatial::validate(from, options).map_err(refuse)?;
        let engine = self.engine();
        let found = crate::spatial::nearest(
            self.native_points.filter(|_| !self.statement_has_written()),
            label,
            from,
            options,
            &|id| engine.get_node(id).map_err(DrevoError::from),
            &|f| self.scan_label(label, f),
        )
        .map_err(refuse)?;
        Ok(found
            .into_iter()
            .map(|(node, meters)| vec![Value::Node(node_to_value(&node)), Value::Float(meters)])
            .collect())
    }

    /// Hand `f` the nodes that may carry `label`, one at a time, until it
    /// returns `false`: those of the label when the label index can be
    /// trusted, otherwise every node.
    fn scan_label(
        &self,
        label: &str,
        f: &mut dyn FnMut(Arc<Node>) -> bool,
    ) -> Result<(), DrevoError> {
        let engine = self.engine();
        let wrote = self.statement_has_written();
        let fresh = wrote && self.refresh_written();
        match self.native_labels.filter(|_| !wrote || fresh) {
            Some(label_idx) => {
                let mut ids = engine.node_ids_by_kind(label)?;
                ids.extend(label_idx.node_ids(label));
                ids.sort_unstable();
                ids.dedup();
                for id in self.with_tx_written_ids(ids, fresh) {
                    if let Some(node) = engine.get_node(id)? {
                        if !f(node) {
                            break;
                        }
                    }
                }
                Ok(())
            }
            None => engine.scan_nodes(f).map_err(DrevoError::from),
        }
    }

    /// Run a procedure once per input row: `rows_for` gives the procedure's
    /// output rows for one input row, which are joined to it through `YIELD`
    /// (and its `WHERE`), or, without `YIELD`, become the statement's result.
    fn run_per_row(
        &mut self,
        c: &CallClause,
        columns: &[&str],
        rows_for: &mut dyn FnMut(&Self, &Bindings) -> ExecResultT<Rows>,
    ) -> ExecResultT<()> {
        self.run_per_row_mut(c, columns, &mut |exec, row| rows_for(exec, row))
    }

    /// [`Self::run_per_row`] for a procedure that writes: `rows_for` gets
    /// the executor mutably.
    fn run_per_row_mut(
        &mut self,
        c: &CallClause,
        columns: &[&str],
        rows_for: &mut dyn FnMut(&mut Self, &Bindings) -> ExecResultT<Rows>,
    ) -> ExecResultT<()> {
        let prior = std::mem::take(&mut self.bindings);
        let mut kept = Vec::new();
        let mut standalone = Vec::new();
        let items = match &c.yields {
            Some(items) if items.is_empty() => Some(yield_all(columns, c.span)),
            Some(items) => Some(items.clone()),
            None => None,
        };
        for row in prior {
            let found = rows_for(self, &row)?;
            for out_row in self.visible_rows(found)? {
                let Some(items) = &items else {
                    standalone.push(out_row);
                    continue;
                };
                let mut next = row.clone();
                for item in items {
                    let idx = columns
                        .iter()
                        .position(|col| *col == item.name)
                        .unwrap_or(0);
                    let key = item.alias.clone().unwrap_or_else(|| item.name.clone());
                    next.insert(key, out_row[idx].clone());
                }
                if let Some(pred) = &c.where_clause {
                    match self.eval(pred, &next)? {
                        Value::Bool(true) => {}
                        Value::Bool(false) | Value::Null => continue,
                        other => {
                            return Err(ExecError::TypeMismatch {
                                expected: "Boolean".into(),
                                got: other.type_name().into(),
                                span: pred.span(),
                            });
                        }
                    }
                }
                kept.push(next);
            }
        }
        self.bindings = kept;
        if c.yields.is_none() {
            self.result_columns = columns.iter().map(|c| c.to_string()).collect();
            self.result_rows = standalone;
        }
        Ok(())
    }

    /// `CALL drevo.path.timetable(starts, ends, options) YIELD arriveAt,
    /// departAt, transfers, legs` - public-transport journeys from any of
    /// `starts` to any of `ends`, one row per journey that arrives earlier
    /// than every journey with fewer transfers, ordered by arrival - or, with
    /// `arriveBy`, that leaves later, the latest first; once per input row. `starts` and `ends` are lists of `{node, cost}` maps; the
    /// options map is described at
    /// [`timetable_options`].
    fn run_timetable(&mut self, c: &CallClause, columns: &[&str]) -> ExecResultT<()> {
        let prior = std::mem::take(&mut self.bindings);
        let mut kept = Vec::new();
        let mut standalone = Vec::new();
        let items = match &c.yields {
            Some(items) if items.is_empty() => Some(yield_all(columns, c.span)),
            Some(items) => Some(items.clone()),
            None => None,
        };
        for row in prior {
            let starts = timetable_endpoints(&self.eval(&c.args[0], &row)?, "start", c.span)?;
            let ends = timetable_endpoints(&self.eval(&c.args[1], &row)?, "end", c.span)?;
            let (options, arrive_by) = timetable_options(&self.eval(&c.args[2], &row)?, c.span)?;
            let found = self.plan_journeys(&starts, &ends, &options, arrive_by, c.span)?;
            for out_row in self.visible_rows(found)? {
                let Some(items) = &items else {
                    standalone.push(out_row);
                    continue;
                };
                let mut next = row.clone();
                for item in items {
                    let idx = columns
                        .iter()
                        .position(|col| *col == item.name)
                        .unwrap_or(0);
                    let key = item.alias.clone().unwrap_or_else(|| item.name.clone());
                    next.insert(key, out_row[idx].clone());
                }
                if let Some(pred) = &c.where_clause {
                    match self.eval(pred, &next)? {
                        Value::Bool(true) => {}
                        Value::Bool(false) | Value::Null => continue,
                        other => {
                            return Err(ExecError::TypeMismatch {
                                expected: "Boolean".into(),
                                got: other.type_name().into(),
                                span: pred.span(),
                            });
                        }
                    }
                }
                kept.push(next);
            }
        }
        self.bindings = kept;
        if c.yields.is_none() {
            self.result_columns = columns.iter().map(|c| c.to_string()).collect();
            self.result_rows = standalone;
        }
        Ok(())
    }

    /// One `drevo.path.timetable` search over the statement's view of the
    /// graph, as `[arriveAt, departAt, transfers, legs]` rows: the earliest
    /// arrivals after `options.depart_at`, or the latest departures that are
    /// there by `arrive_by` when it is given.
    fn plan_journeys(
        &self,
        starts: &[crate::timetable::Endpoint],
        ends: &[crate::timetable::Endpoint],
        options: &crate::timetable::TimetableOptions,
        arrive_by: Option<i64>,
        span: Span,
    ) -> ExecResultT<Vec<Vec<Value>>> {
        use crate::timetable::LegMode;
        let engine = self.engine();
        let edges_of = |id, dir, f: &mut dyn FnMut(&Edge)| {
            engine
                .for_each_edge_of(id, dir, f)
                .map_err(DrevoError::from)
        };
        let planned = match arrive_by {
            Some(t) => crate::timetable::latest_departures(starts, ends, t, options, &edges_of),
            None => crate::timetable::earliest_arrivals(starts, ends, options, &edges_of),
        };
        let journeys = match planned {
            Ok(journeys) => journeys,
            Err(DrevoError::InvalidArgument(message)) => {
                return Err(ExecError::InvalidProcedureCall {
                    name: TIMETABLE.into(),
                    message,
                    span,
                });
            }
            Err(e) => return Err(ExecError::Storage(e)),
        };
        let node = |id: Option<u64>| -> ExecResultT<Value> {
            let Some(id) = id else {
                return Ok(Value::Null);
            };
            let node = engine
                .get_node(id)?
                .ok_or(ExecError::Storage(DrevoError::NodeNotFound(id)))?;
            Ok(Value::Node(node_to_value(&node)))
        };
        let mut rows = Vec::with_capacity(journeys.len());
        for journey in journeys {
            let mut legs = Vec::with_capacity(journey.legs.len());
            for leg in journey.legs {
                let mut hops = Vec::with_capacity(leg.hops.len());
                for id in leg.hops {
                    let edge = engine
                        .get_edge(id)?
                        .ok_or(ExecError::Storage(DrevoError::EdgeNotFound(id)))?;
                    hops.push(Value::Relationship(edge_to_value(&edge)));
                }
                let mode = match leg.mode {
                    LegMode::Access => "access",
                    LegMode::Ride => "ride",
                    LegMode::Walk => "walk",
                    LegMode::Egress => "egress",
                };
                legs.push(Value::Map(BTreeMap::from([
                    ("mode".to_string(), Value::String(mode.into())),
                    ("from".to_string(), node(leg.from)?),
                    ("to".to_string(), node(leg.to)?),
                    ("depart".to_string(), Value::Integer(leg.depart)),
                    ("arrive".to_string(), Value::Integer(leg.arrive)),
                    (
                        "trip".to_string(),
                        leg.trip.map_or(Value::Null, Value::Integer),
                    ),
                    ("hops".to_string(), Value::List(hops)),
                ])));
            }
            rows.push(vec![
                Value::Integer(journey.arrive_at),
                Value::Integer(journey.depart_at),
                Value::Integer(i64::try_from(journey.transfers).unwrap_or(i64::MAX)),
                Value::List(legs),
            ]);
        }
        Ok(rows)
    }

    /// One `drevo.path.weighted` search over the statement's view of the
    /// graph, as a `[path, cost]` row.
    fn find_weighted_path(
        &self,
        start: u64,
        end: u64,
        options: &crate::weighted_path::WeightedPathOptions,
        span: Span,
    ) -> ExecResultT<Option<Vec<Value>>> {
        let engine = self.engine();
        let found = crate::weighted_path::weighted_path(
            start,
            end,
            options,
            &|id| engine.get_node(id).map_err(DrevoError::from),
            &|id, dir, f| {
                engine
                    .for_each_edge_of(id, dir, f)
                    .map_err(DrevoError::from)
            },
        );
        let found = match found {
            Ok(Some(found)) => found,
            Ok(None) => return Ok(None),
            Err(DrevoError::InvalidArgument(message)) => {
                return Err(ExecError::InvalidProcedureCall {
                    name: WEIGHTED_PATH.into(),
                    message,
                    span,
                });
            }
            Err(e) => return Err(ExecError::Storage(e)),
        };
        Ok(Some(vec![
            self.weighted_path_value(&found)?,
            Value::Float(found.cost),
        ]))
    }

    /// A found path as a Cypher path value of its nodes and relationships.
    fn weighted_path_value(
        &self,
        found: &crate::weighted_path::WeightedPath,
    ) -> ExecResultT<Value> {
        let engine = self.engine();
        let mut nodes = Vec::with_capacity(found.nodes.len());
        for id in &found.nodes {
            let node = engine
                .get_node(*id)?
                .ok_or(ExecError::Storage(DrevoError::NodeNotFound(*id)))?;
            nodes.push(node_to_value(&node));
        }
        let mut relationships = Vec::with_capacity(found.edges.len());
        for id in &found.edges {
            let edge = engine
                .get_edge(*id)?
                .ok_or(ExecError::Storage(DrevoError::EdgeNotFound(*id)))?;
            relationships.push(edge_to_value(&edge));
        }
        Ok(Value::Path(Arc::new(PathValue {
            nodes,
            relationships,
        })))
    }

    /// One `drevo.path.reachable` search over the statement's view of the
    /// graph, as `[node, cost, path]` rows, cheapest first.
    fn find_reachable(
        &self,
        start: u64,
        call: &ReachableCall,
        span: Span,
    ) -> ExecResultT<Vec<Vec<Value>>> {
        let engine = self.engine();
        let found = crate::weighted_path::reachable(
            start,
            &call.options,
            &call.reach,
            &|id| match &call.label {
                None => Ok(true),
                Some(label) => {
                    Ok(engine
                        .get_node(id)
                        .map_err(DrevoError::from)?
                        .is_some_and(|node| {
                            node_labels_from_storage(&node).iter().any(|l| l == label)
                        }))
                }
            },
            &|id, dir, f| {
                engine
                    .for_each_edge_of(id, dir, f)
                    .map_err(DrevoError::from)
            },
        );
        let found = match found {
            Ok(found) => found,
            Err(DrevoError::InvalidArgument(message)) => {
                return Err(ExecError::InvalidProcedureCall {
                    name: REACHABLE.into(),
                    message,
                    span,
                });
            }
            Err(e) => return Err(ExecError::Storage(e)),
        };
        let mut rows = Vec::with_capacity(found.len());
        for reached in &found {
            let node = engine
                .get_node(reached.node)?
                .ok_or(ExecError::Storage(DrevoError::NodeNotFound(reached.node)))?;
            let path = match &reached.path {
                Some(path) => self.weighted_path_value(path)?,
                None => Value::Null,
            };
            rows.push(vec![
                Value::Node(node_to_value(&node)),
                Value::Float(reached.cost),
                path,
            ]);
        }
        Ok(rows)
    }

    /// `SEARCH var IN (VECTOR INDEX Label.property FOR expr [WHERE pred]
    /// LIMIT k) [SCORE AS alias]` - declarative vector search (issue #430),
    /// lowered to the same cosine [`vector_scan`](Self::vector_scan) the
    /// `drevo.vector.query` procedure uses.
    ///
    /// The search variable is overwritten by the scan results, so input rows
    /// that differ *only* in that variable collapse into one search group (one
    /// scan). This yields the correct cardinality - `MATCH (n:Movie) SEARCH n IN
    /// (… LIMIT k)` returns `k` rows, not `k × |Movie|` - while still running a
    /// separate scan for each distinct combination of the *other* bound
    /// variables (whose `query_vector` may differ).
    fn run_search(&mut self, s: &SearchClause) -> ExecResultT<()> {
        let prior = std::mem::take(&mut self.bindings);
        let groups: Vec<Bindings> = if prior.is_empty() {
            vec![Bindings::new()]
        } else {
            let mut groups: Vec<Bindings> = Vec::new();
            for mut row in prior {
                row.remove(&s.variable);
                if !groups.contains(&row) {
                    groups.push(row);
                }
            }
            groups
        };

        let mut out: Vec<Bindings> = Vec::new();
        for group in &groups {
            let query_value = self.eval(&s.query_vector, group)?;
            let query = similar_operand(&query_value, "SEARCH", "query_vector", s.span)?;
            let k = self.eval_usize(&s.limit, group)?;
            for scan_row in
                self.vector_scan(&s.index_label, &s.index_property, &query, k, s.span)?
            {
                let mut next = group.clone();
                next.insert(s.variable.clone(), scan_row[0].clone());
                if let Some(alias) = &s.score_alias {
                    next.insert(alias.clone(), scan_row[1].clone());
                }
                match &s.where_clause {
                    None => out.push(next),
                    Some(pred) => match self.eval(pred, &next)? {
                        Value::Bool(true) => out.push(next),
                        Value::Bool(false) | Value::Null => {}
                        other => {
                            return Err(ExecError::TypeMismatch {
                                expected: "Boolean".into(),
                                got: other.type_name().into(),
                                span: pred.span(),
                            });
                        }
                    },
                }
            }
        }
        self.bindings = out;
        Ok(())
    }

    /// `CALL drevo.vector.query(label, property, query, k) YIELD node, score`
    /// (issue #202) - the top-`k` nodes of `label` ranked by cosine
    /// similarity between their `property` embedding and the `query` vector.
    ///
    /// Emits `(node, score)` rows (a `Value::Node` and a `Value::Float` in
    /// `[-1, 1]`), so the caller can `YIELD node, score`, post-filter with a
    /// `WHERE` on any node property (e.g. `node.book_id = $b`), and
    /// `RETURN … ORDER BY score DESC`.
    ///
    /// Semantics: this is a brute-force scan (score every `label` node that
    /// carries the `property`) - correct and sub-millisecond at per-book
    /// scale, per the issue. Nodes without the property, whose property is
    /// not a numeric list, or whose dimensionality does not match the query
    /// are skipped (like a `WHERE c.embedding IS NOT NULL` guard). The
    /// arguments are evaluated with no row: [`Self::run_call`] hands over
    /// the ones that read the row as parameters.
    ///
    /// NOTE: `k` is applied *before* any post-`YIELD` `WHERE`, so
    /// `… query(…, $k) YIELD node, score WHERE node.book_id = $b` returns the
    /// global top-`k` then filters. For pre-filtered per-book retrieval use
    /// the `cosine_similarity` scalar over a `MATCH (c:Chunk {book_id:$b})`.
    /// `CALL drevo.cypher.fromText(prompt) YIELD cypher` (issue #429).
    ///
    /// Translates a natural-language `prompt` into a Cypher query by forwarding
    /// it - with the live graph schema (labels / relationship types / property
    /// keys) - to the process-global text-to-Cypher generator
    /// ([`crate::text2cypher`]), installed at server startup from
    /// `DREVO_TEXT2CYPHER_*`. Returns the generated query text as one `cypher`
    /// row; it is **not** executed here (the client decides). When no generator
    /// is installed, or the upstream call fails, a clear
    /// [`ExecError::InvalidProcedureCall`] carries the reason.
    #[cfg(feature = "http")]
    fn proc_cypher_from_text(
        &self,
        args: &[Expression],
        span: Span,
    ) -> ExecResultT<Vec<Vec<Value>>> {
        // Arity (1) is already enforced by the upfront validation sweep.
        let empty = Bindings::new();
        let prompt = self.eval(&args[0], &empty)?;
        let prompt = prompt.as_string(span)?.to_string();

        let generator =
            crate::text2cypher::installed().ok_or_else(|| ExecError::InvalidProcedureCall {
                name: "drevo.cypher.fromText".to_string(),
                message: crate::text2cypher::Text2CypherError::NotConfigured.to_string(),
                span,
            })?;

        // Live schema, enumerated exactly as `db.labels` / `db.relationshipTypes`
        // / `db.propertyKeys` do, so the model sees the graph it will query.
        let mut labels: Vec<String> = Vec::new();
        for node in self.engine().all_nodes()? {
            for label in node_labels_from_storage(&node) {
                if !labels.contains(&label) {
                    labels.push(label);
                }
            }
        }
        labels.sort();
        let mut rel_types: Vec<String> = Vec::new();
        for edge in self.engine().all_edges()? {
            if !rel_types.contains(&edge.kind) {
                rel_types.push(edge.kind.clone());
            }
        }
        rel_types.sort();
        let mut prop_keys: Vec<String> = Vec::new();
        for node in self.engine().all_nodes()? {
            for key in node_to_value(&node).properties.keys() {
                if !prop_keys.contains(key) {
                    prop_keys.push(key.clone());
                }
            }
        }
        for edge in self.engine().all_edges()? {
            for key in edge_to_value(&edge).properties.keys() {
                if !prop_keys.contains(key) {
                    prop_keys.push(key.clone());
                }
            }
        }
        prop_keys.sort();

        let system = crate::text2cypher::build_system_prompt(&labels, &rel_types, &prop_keys);
        let cypher =
            generator
                .generate(&system, &prompt)
                .map_err(|e| ExecError::InvalidProcedureCall {
                    name: "drevo.cypher.fromText".to_string(),
                    message: e.to_string(),
                    span,
                })?;
        Ok(vec![vec![Value::String(cypher)]])
    }

    fn proc_vector_query(&self, args: &[Expression], span: Span) -> ExecResultT<Vec<Vec<Value>>> {
        // Arity (4) is already enforced by the upfront validation sweep.
        let empty = Bindings::new();
        let label = self.eval(&args[0], &empty)?;
        let label = label.as_string(span)?.to_string();
        let property = self.eval(&args[1], &empty)?;
        let property = property.as_string(span)?.to_string();
        let query_val = self.eval(&args[2], &empty)?;
        let query = similar_operand(&query_val, "drevo.vector.query", "query", span)?;
        let k = self.eval_usize(&args[3], &empty)?;

        self.vector_scan(&label, &property, &query, k, span)
    }

    /// Brute-force cosine-similarity scan shared by `drevo.vector.query`
    /// (vector-in) and `drevo.semantic.query` (text-in, embedded server-side).
    ///
    /// Scores every node of `label` that carries a numeric `property` embedding
    /// against `query`, returns the top-`k` as `(node, score)` rows ordered by
    /// descending cosine similarity (ties broken by ascending node id). Nodes
    /// missing the property, whose property is not a numeric list, or whose
    /// dimensionality does not match `query` are skipped (a `WHERE embedding IS
    /// NOT NULL` guard). Correct and sub-millisecond at per-book scale.
    fn vector_scan(
        &self,
        label: &str,
        property: &str,
        query: &[f32],
        k: usize,
        span: Span,
    ) -> ExecResultT<Vec<Vec<Value>>> {
        self.vector_scan_where(label, property, query, k, span, |_| true)
    }

    /// [`Self::vector_scan`] restricted to the `label` nodes for which `keep`
    /// holds - the predicate runs before scoring, so a scoped scan (e.g. one
    /// agent-memory session) ranks only its own candidates and `k` counts only
    /// kept nodes.
    fn vector_scan_where(
        &self,
        label: &str,
        property: &str,
        query: &[f32],
        k: usize,
        span: Span,
        keep: impl Fn(&NodeValue) -> bool,
    ) -> ExecResultT<Vec<Vec<Value>>> {
        let mut scored: Vec<(f32, Arc<NodeValue>)> = Vec::new();
        for node in self.engine().all_nodes()? {
            if !node_labels_from_storage(&node).iter().any(|l| l == label) {
                continue;
            }
            let nv = node_to_value(&node);
            if !keep(&nv) {
                continue;
            }
            let Some(embedding_val) = nv.properties.get(property) else {
                continue; // no embedding on this node - skip
            };
            let Ok(embedding) =
                similar_operand(embedding_val, "drevo.vector.query", "embedding", span)
            else {
                continue; // property is not a numeric list - skip
            };
            let Ok(score) = cosine_similarity(&embedding, query) else {
                continue; // dimension mismatch / zero vector - skip
            };
            scored.push((score, nv));
        }

        // Highest cosine similarity first; ties broken by node id for a
        // deterministic order.
        scored.sort_by(|a, b| {
            b.0.partial_cmp(&a.0)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| a.1.id.cmp(&b.1.id))
        });
        scored.truncate(k);
        Ok(scored
            .into_iter()
            .map(|(score, nv)| vec![Value::Node(nv), Value::Float(f64::from(score))])
            .collect())
    }

    /// `CALL db.index.vector.queryNodes(indexName, k, queryVector) YIELD node,
    /// score` (issue #532) - the Neo4j-compatible spelling of `drevo.vector.query`.
    ///
    /// Resolves the **named** index to the `(label, property)` it was created for
    /// (`CREATE VECTOR INDEX`), then runs the same cosine [`Self::vector_scan`].
    /// This is the surface the Neo4j GenAI stack (neo4j-graphrag,
    /// neo4j-agent-memory, LangChain `Neo4jVector`, …) calls, so those clients
    /// run against drevo unmodified. Errors if no index of that name exists.
    fn proc_db_index_vector_query_nodes(
        &self,
        args: &[Expression],
        span: Span,
    ) -> ExecResultT<Vec<Vec<Value>>> {
        // Arity (3) is already enforced by the upfront validation sweep.
        let empty = Bindings::new();
        let name = self.eval(&args[0], &empty)?.as_string(span)?.to_string();
        let k = self.eval_usize(&args[1], &empty)?;
        let query_val = self.eval(&args[2], &empty)?;
        let query = similar_operand(&query_val, "db.index.vector.queryNodes", "query", span)?;

        let index = self.named_vector_index(
            "db.index.vector.queryNodes",
            &name,
            crate::vector_index_registry::VectorIndexEntity::Node,
            span,
        )?;
        self.vector_scan(&index.label, &index.property, &query, k, span)
    }

    /// Resolve a named vector index for `proc_name`, which serves `entity`
    /// indexes. Errors when no index has that name, or when it indexes the
    /// other kind of entity (naming the procedure that serves it).
    fn named_vector_index(
        &self,
        proc_name: &str,
        name: &str,
        entity: crate::vector_index_registry::VectorIndexEntity,
        span: Span,
    ) -> ExecResultT<crate::vector_index_registry::VectorIndex> {
        use crate::vector_index_registry::VectorIndexEntity;
        let svc = self
            .native_semantic
            .ok_or_else(|| Self::engine_capability(proc_name))?;
        let err = |message: String| ExecError::InvalidProcedureCall {
            name: proc_name.to_string(),
            message,
            span,
        };
        let index = svc.vector_index_get(name).ok_or_else(|| {
            err(format!(
                "no vector index named `{name}` - create it with \
                 `CREATE VECTOR INDEX {name} FOR (n:Label) ON (n.property)`"
            ))
        })?;
        if index.entity != entity {
            let (kind, other) = match index.entity {
                VectorIndexEntity::Node => ("node", "db.index.vector.queryNodes"),
                VectorIndexEntity::Relationship => {
                    ("relationship", "db.index.vector.queryRelationships")
                }
            };
            return Err(err(format!(
                "`{name}` is a {kind} vector index - query it with {other}"
            )));
        }
        Ok(index)
    }

    /// `CALL db.index.vector.queryRelationships(indexName, k, queryVector)
    /// YIELD relationship, score` (issue #532) - the relationship counterpart
    /// of `queryNodes`: resolves a relationship vector index (`CREATE VECTOR
    /// INDEX … FOR ()-[r:TYPE]-() ON (r.property)`) and cosine-ranks the edges
    /// of that type. What neo4j-graphrag calls for relationship embeddings.
    fn proc_db_index_vector_query_relationships(
        &self,
        args: &[Expression],
        span: Span,
    ) -> ExecResultT<Vec<Vec<Value>>> {
        const PROC: &str = "db.index.vector.queryRelationships";
        // Arity (3) is already enforced by the upfront validation sweep.
        let empty = Bindings::new();
        let name = self.eval(&args[0], &empty)?.as_string(span)?.to_string();
        let k = self.eval_usize(&args[1], &empty)?;
        let query_val = self.eval(&args[2], &empty)?;
        let query = similar_operand(&query_val, PROC, "query", span)?;
        let index = self.named_vector_index(
            PROC,
            &name,
            crate::vector_index_registry::VectorIndexEntity::Relationship,
            span,
        )?;
        self.rel_vector_scan(&index.label, &index.property, &query, k, span)
    }

    /// The transaction ids a `SHOW` / `TERMINATE TRANSACTIONS` names: strings,
    /// or lists of them, flattened.
    fn transaction_ids(&self, args: &[Expression], span: Span) -> ExecResultT<Vec<String>> {
        fn collect(v: Value, out: &mut Vec<String>, span: Span) -> ExecResultT<()> {
            match v {
                Value::String(s) => out.push(s),
                Value::List(items) => {
                    for item in items {
                        collect(item, out, span)?;
                    }
                }
                Value::Null => {}
                other => {
                    return Err(ExecError::TypeMismatch {
                        expected: "a transaction id (String)".into(),
                        got: other.type_name().into(),
                        span,
                    })
                }
            }
            Ok(())
        }
        let mut ids = Vec::new();
        collect(self.eval(&args[0], &Bindings::new())?, &mut ids, span)?;
        Ok(ids)
    }

    /// Whether the signed-in user may see and terminate `t`: their own, or
    /// with `TRANSACTION MANAGEMENT` for its user on its database. Everything
    /// when nothing is checked.
    #[cfg(not(target_arch = "wasm32"))]
    fn may_manage(&self, t: &crate::transactions::TransactionInfo) -> bool {
        let Some(r) = self.restriction else {
            return true;
        };
        let me = crate::transactions::current_caller().and_then(|c| c.user);
        if me.is_some() && me == t.user {
            return true;
        }
        r.context
            .can_manage_transactions(&t.database, t.user.as_deref().unwrap_or(""))
    }

    /// `SHOW TRANSACTION[S] [ids] [YIELD …] [WHERE …]` (issue #639), run as
    /// `CALL dbms.showTransactions(ids)`: the running statements and open
    /// transactions of the server that the user may see, oldest first.
    fn proc_show_transactions(
        &self,
        args: &[Expression],
        span: Span,
    ) -> ExecResultT<Vec<Vec<Value>>> {
        let ids = self.transaction_ids(args, span)?;
        #[cfg(not(target_arch = "wasm32"))]
        {
            let Some(svc) = self.native_semantic else {
                return Ok(Vec::new());
            };
            let rows = svc
                .transactions()
                .list()
                .into_iter()
                .filter(|t| ids.is_empty() || ids.contains(&t.id))
                .filter(|t| self.may_manage(t))
                .map(|t| transaction_row(&t))
                .collect();
            Ok(rows)
        }
        #[cfg(target_arch = "wasm32")]
        {
            let _ = ids;
            Ok(Vec::new())
        }
    }

    /// `TERMINATE TRANSACTION[S] ids` (issue #639), run as `CALL
    /// dbms.terminateTransactions(ids)`: one row per id, saying whether it was
    /// terminated. Someone else's transaction the user may not manage reads
    /// as not found.
    fn proc_terminate_transactions(
        &self,
        args: &[Expression],
        span: Span,
    ) -> ExecResultT<Vec<Vec<Value>>> {
        let ids = self.transaction_ids(args, span)?;
        let mut rows = Vec::with_capacity(ids.len());
        for id in ids {
            // The terminated transaction's user, when one was terminated.
            #[cfg(not(target_arch = "wasm32"))]
            let found: Option<Option<String>> = self.native_semantic.and_then(|svc| {
                let txs = svc.transactions();
                let t = txs.get(&id).filter(|t| self.may_manage(t))?;
                txs.terminate(&t.id).map(|t| t.user)
            });
            #[cfg(target_arch = "wasm32")]
            let found: Option<Option<String>> = None;
            rows.push(match found {
                Some(user) => vec![
                    Value::String(id),
                    user.map_or(Value::Null, Value::String),
                    Value::String("Transaction terminated.".into()),
                ],
                None => vec![
                    Value::String(id),
                    Value::Null,
                    Value::String("Transaction not found.".into()),
                ],
            });
        }
        Ok(rows)
    }

    /// Whether the signed-in user may see and close connection `c`: their
    /// own, or any with `ALL DBMS PRIVILEGES` (the `admin` role). Everything
    /// when nothing is checked.
    #[cfg(not(target_arch = "wasm32"))]
    fn may_manage_connection(&self, c: &crate::transactions::ConnectionInfo) -> bool {
        let Some(r) = self.restriction else {
            return true;
        };
        let me = crate::transactions::current_caller().and_then(|c| c.user);
        (me.is_some() && me == c.user)
            || r.context.has_dbms(drevo_auth::privileges::Action::AllDbms)
    }

    /// `SHOW CONNECTION[S] [YIELD …] [WHERE …]` (issue #669), run as `CALL
    /// dbms.listConnections()`: the server's open Bolt connections and the
    /// Web UI's signed-in sessions that the user may see.
    fn proc_list_connections(&self) -> Vec<Vec<Value>> {
        #[cfg(not(target_arch = "wasm32"))]
        {
            let Some(svc) = self.native_semantic else {
                return Vec::new();
            };
            let opt = |s: &Option<String>| s.clone().map_or(Value::Null, Value::String);
            svc.transactions()
                .connections()
                .into_iter()
                .filter(|c| self.may_manage_connection(c))
                .map(|c| {
                    vec![
                        Value::String(c.id.clone()),
                        Value::String(iso8601_utc(c.connected_ms)),
                        Value::String(c.connector.to_string()),
                        opt(&c.user),
                        opt(&c.user_agent),
                        opt(&c.client),
                    ]
                })
                .collect()
        }
        #[cfg(target_arch = "wasm32")]
        {
            Vec::new()
        }
    }

    /// `TERMINATE CONNECTION[S] ids` (issue #669), run as `CALL
    /// dbms.killConnections(ids)`: one row per id, saying whether it was
    /// closed. A Bolt connection is closed and its transaction rolled back;
    /// a Web UI session ends. Someone else's the user may not manage reads
    /// as not found.
    fn proc_kill_connections(
        &self,
        args: &[Expression],
        span: Span,
    ) -> ExecResultT<Vec<Vec<Value>>> {
        let ids = self.transaction_ids(args, span)?;
        let mut rows = Vec::with_capacity(ids.len());
        for id in ids {
            #[cfg(not(target_arch = "wasm32"))]
            let found: Option<Option<String>> = self.native_semantic.and_then(|svc| {
                let txs = svc.transactions();
                let c = txs
                    .connection(&id)
                    .filter(|c| self.may_manage_connection(c))?;
                txs.terminate_connection(&c.id).map(|c| c.user)
            });
            #[cfg(target_arch = "wasm32")]
            let found: Option<Option<String>> = None;
            rows.push(match found {
                Some(user) => vec![
                    Value::String(id),
                    user.map_or(Value::Null, Value::String),
                    Value::String("Connection found".into()),
                ],
                None => vec![
                    Value::String(id),
                    Value::Null,
                    Value::String("No connection found".into()),
                ],
            });
        }
        Ok(rows)
    }

    /// `SHOW [type] INDEXES [YIELD …] [WHERE …]` (issue #532), run as
    /// `CALL db.showIndexes(type)`: one row per named vector index, in Neo4j's
    /// `SHOW INDEXES` column layout (see [`procedure_columns`]). `type` is the
    /// optional type word (`VECTOR`, `RANGE`, …) or `ALL`. drevo names three
    /// kinds of index: `VECTOR` indexes, nested-path indexes listed as
    /// `RANGE` (issue #578) and trigram text indexes listed as `TEXT` (issue
    /// #589), the latter two with their paths as `properties`. The automatic
    /// top-level property / label / full-text indexes have no names and are
    /// not listed.
    fn proc_show_indexes(&self, args: &[Expression], span: Span) -> ExecResultT<Vec<Vec<Value>>> {
        use crate::path_index_registry::IndexKind;
        use crate::vector_index_registry::VectorIndexEntity;
        let empty = Bindings::new();
        let filter = self.eval(&args[0], &empty)?.as_string(span)?.to_uppercase();
        let want_vector = filter == "ALL" || filter == "VECTOR";
        let want_range = filter == "ALL" || filter == "RANGE" || filter == "BTREE";
        let want_text = filter == "ALL" || filter == "TEXT";
        let want_point = filter == "ALL" || filter == "POINT";
        let Some(svc) = self.native_semantic else {
            return Ok(Vec::new());
        };
        let strings = |items: &[&str]| {
            Value::List(
                items
                    .iter()
                    .map(|s| Value::String((*s).to_string()))
                    .collect(),
            )
        };
        let mut rows = Vec::new();
        let vectors = if want_vector {
            svc.vector_index_list()
        } else {
            Vec::new()
        };
        for (i, index) in vectors.into_iter().enumerate() {
            let entity = match index.entity {
                VectorIndexEntity::Node => "NODE",
                VectorIndexEntity::Relationship => "RELATIONSHIP",
            };
            let options = Value::Map(BTreeMap::from([
                (
                    "indexProvider".to_string(),
                    Value::String("vector-2.0".to_string()),
                ),
                (
                    "indexConfig".to_string(),
                    Value::Map(BTreeMap::from([(
                        "vector.similarity_function".to_string(),
                        Value::String("COSINE".to_string()),
                    )])),
                ),
            ]));
            rows.push(vec![
                Value::Integer(i64::try_from(i).unwrap_or(i64::MAX) + 1),
                Value::String(index.name.clone()),
                Value::String("ONLINE".to_string()),
                Value::Float(100.0),
                Value::String("VECTOR".to_string()),
                Value::String(entity.to_string()),
                strings(&[index.label.as_str()]),
                strings(&[index.property.as_str()]),
                Value::String("vector-2.0".to_string()),
                Value::Null,
                options,
            ]);
        }
        for index in svc.path_index_list() {
            let (kind, provider) = match index.kind {
                IndexKind::Range if want_range => ("RANGE", "range-1.0"),
                IndexKind::Text if want_text => ("TEXT", "text-2.0"),
                IndexKind::Point if want_point => ("POINT", "point-1.0"),
                _ => continue,
            };
            let id = i64::try_from(rows.len()).unwrap_or(i64::MAX) + 1;
            rows.push(vec![
                Value::Integer(id),
                Value::String(index.name.clone()),
                Value::String("ONLINE".to_string()),
                Value::Float(100.0),
                Value::String(kind.to_string()),
                Value::String("NODE".to_string()),
                Value::List(index.label.iter().cloned().map(Value::String).collect()),
                Value::List(
                    index
                        .paths
                        .iter()
                        .map(|p| Value::String(p.to_string()))
                        .collect(),
                ),
                Value::String(provider.to_string()),
                Value::Null,
                Value::Map(BTreeMap::from([(
                    "indexProvider".to_string(),
                    Value::String(provider.to_string()),
                )])),
            ]);
        }
        Ok(rows)
    }

    /// `SHOW [type] CONSTRAINTS [YIELD …] [WHERE …]` (issue #532), run as
    /// `CALL db.showConstraints(type)`: one row per declared constraint
    /// (issues #604, #606) in Neo4j's column layout, with type `UNIQUENESS`,
    /// `NODE_PROPERTY_EXISTENCE` or `NODE_KEY`. `type` is `ALL` or Neo4j's
    /// filter words (`UNIQUE`, `NODE EXISTENCE`, `KEY`, …); relationship
    /// filters list nothing.
    fn proc_show_constraints(
        &self,
        args: &[Expression],
        span: Span,
    ) -> ExecResultT<Vec<Vec<Value>>> {
        use crate::constraint_registry::ConstraintKind;
        let filter = self
            .eval(&args[0], &Bindings::new())?
            .as_string(span)?
            .to_uppercase()
            .replace('_', " ");
        let wanted = |kind: ConstraintKind| match filter.as_str() {
            "ALL" => true,
            "UNIQUE" | "UNIQUENESS" | "NODE UNIQUE" | "NODE UNIQUENESS" => {
                kind == ConstraintKind::Unique
            }
            "EXIST"
            | "EXISTS"
            | "EXISTENCE"
            | "NODE EXIST"
            | "NODE EXISTENCE"
            | "PROPERTY EXIST"
            | "PROPERTY EXISTENCE"
            | "NODE PROPERTY EXIST"
            | "NODE PROPERTY EXISTENCE" => kind == ConstraintKind::NotNull,
            "KEY" | "NODE KEY" => kind == ConstraintKind::NodeKey,
            _ => false,
        };
        let Some(svc) = self.native_semantic else {
            return Ok(Vec::new());
        };
        Ok(svc
            .constraint_list()
            .into_iter()
            .enumerate()
            .filter(|(_, c)| wanted(c.kind))
            .map(|(i, c)| {
                // Neo4j backs uniqueness and node keys with an index named
                // after the constraint; existence has none.
                let owned_index = match c.kind {
                    ConstraintKind::NotNull => Value::Null,
                    ConstraintKind::Unique | ConstraintKind::NodeKey => {
                        Value::String(c.name.clone())
                    }
                };
                vec![
                    Value::Integer(i64::try_from(i).unwrap_or(i64::MAX) + 1),
                    Value::String(c.name),
                    Value::String(c.kind.show_type().to_string()),
                    Value::String("NODE".to_string()),
                    Value::List(vec![Value::String(c.label)]),
                    Value::List(c.properties.into_iter().map(Value::String).collect()),
                    owned_index,
                    Value::Null,
                ]
            })
            .collect())
    }

    /// `CALL db.index.fulltext.queryNodes(indexName, queryString) YIELD node,
    /// score` (issue #532) - the Neo4j-compatible spelling over drevo's
    /// full-text index.
    ///
    /// drevo maintains a single global full-text index over node title/body
    /// (`fts.search`), not per-name indexes, so `indexName` is accepted for
    /// compatibility but not used to select an index; the query runs against the
    /// one FTS index and returns the top matches by BM25 score. Mirrors
    /// [`Self::proc_fts_search`] (the transaction's own writes included),
    /// with a fixed result cap since the Neo4j signature takes no `k`.
    fn proc_db_index_fulltext_query_nodes(
        &self,
        args: &[Expression],
        span: Span,
    ) -> ExecResultT<Vec<Vec<Value>>> {
        // Arity (2) is already enforced by the upfront validation sweep.
        const DEFAULT_FULLTEXT_LIMIT: usize = 100;
        let empty = Bindings::new();
        // Index name accepted but unused - drevo's FTS is a single global index.
        let _index_name = self.eval(&args[0], &empty)?.as_string(span)?.to_string();
        let query = self.eval(&args[1], &empty)?.as_string(span)?.to_string();

        let hits = self.full_text_nodes(
            "db.index.fulltext.queryNodes",
            &query,
            DEFAULT_FULLTEXT_LIMIT,
            FtsMatch::All,
        )?;
        let mut rows = Vec::new();
        for (id, score) in hits {
            if let Some(node) = self.engine().get_node(id)? {
                rows.push(vec![
                    Value::Node(node_to_value(&node)),
                    Value::Float(f64::from(score)),
                ]);
            }
        }
        Ok(rows)
    }

    /// `CALL drevo.memory.recall(session, query, k) YIELD node, score` (issue
    /// #533) - session-scoped agent-memory recall.
    ///
    /// The top-`k` `:Message` nodes of `session` whose text best matches `query`
    /// by BM25, ranked best-first. Reuses the full-text index (`fts.search`),
    /// then keeps only messages in `session` - so an agent recalls what *this*
    /// conversation said about something, server-side in one call. Read-only;
    /// the short-term memory chain it reads is written via `add_message`
    /// (drevo-mcp) / Cypher today, and a native `drevo.memory.addMessage` write
    /// procedure is a follow-up. `:Message { session, seq, role, text, body }`
    /// is the schema the agent-memory MCP writes (`body = text`, so FTS reaches
    /// it).
    fn proc_memory_recall(&self, args: &[Expression], span: Span) -> ExecResultT<Vec<Vec<Value>>> {
        // Arity (3) is enforced by the upfront validation sweep.
        let empty = Bindings::new();
        let session = self.eval(&args[0], &empty)?.as_string(span)?.to_string();
        let query = self.eval(&args[1], &empty)?.as_string(span)?.to_string();
        let k = self.eval_usize(&args[2], &empty)?;

        // Over-fetch FTS candidates (the index is graph-wide, not per-session),
        // then keep this session's messages in BM25 order until we have `k`.
        let candidates = k.saturating_mul(8).max(50);
        let hits =
            self.full_text_nodes("drevo.memory.recall", &query, candidates, FtsMatch::All)?;
        let mut rows = Vec::new();
        for (id, score) in hits {
            if rows.len() >= k {
                break;
            }
            let Some(node) = self.engine().get_node(id)? else {
                continue;
            };
            if !node_labels_from_storage(&node)
                .iter()
                .any(|l| l == "Message")
            {
                continue;
            }
            let nv = node_to_value(&node);
            let in_session =
                matches!(nv.properties.get("session"), Some(Value::String(s)) if *s == session);
            if !in_session {
                continue;
            }
            rows.push(vec![Value::Node(nv), Value::Float(f64::from(score))]);
        }
        Ok(rows)
    }

    /// The property `:Message` embeddings live in: the `embedding_property` of a
    /// registered `Message` semantic target (`drevo.semantic.register('Message',
    /// …)`, which is also what auto-embed writes), else `embedding`.
    fn message_embedding_property(&self) -> String {
        self.native_semantic
            .and_then(|svc| {
                svc.semantic_status()
                    .into_iter()
                    .find(|t| t.label == "Message")
                    .map(|t| t.embedding_property)
            })
            .unwrap_or_else(|| "embedding".to_string())
    }

    /// Cosine-rank `session`'s `:Message` nodes against `query` - the shared
    /// core of `recallVector` / `recallSemantic`.
    fn memory_vector_recall(
        &self,
        session: &str,
        query: &[f32],
        k: usize,
        span: Span,
    ) -> ExecResultT<Vec<Vec<Value>>> {
        let property = self.message_embedding_property();
        self.vector_scan_where(
            "Message",
            &property,
            query,
            k,
            span,
            |nv| matches!(nv.properties.get("session"), Some(Value::String(s)) if s == session),
        )
    }

    /// `CALL drevo.memory.recallVector(session, vector, k) YIELD node, score`
    /// (issue #533) - session-scoped agent-memory recall by **meaning**, with a
    /// caller-supplied query vector.
    ///
    /// The top-`k` `:Message` nodes of `session` by cosine similarity between
    /// their embedding and `vector`, best-first. Unlike the BM25
    /// [`Self::proc_memory_recall`] it finds paraphrases that share no token
    /// with the query. Messages without an embedding are skipped. Needs no
    /// server-side embedder; see `drevo.memory.recallSemantic` for the variant
    /// that embeds query text on the server.
    fn proc_memory_recall_vector(
        &self,
        args: &[Expression],
        span: Span,
    ) -> ExecResultT<Vec<Vec<Value>>> {
        // Arity (3) is enforced by the upfront validation sweep.
        let empty = Bindings::new();
        let session = self.eval(&args[0], &empty)?.as_string(span)?.to_string();
        let query_val = self.eval(&args[1], &empty)?;
        let query = similar_operand(&query_val, "drevo.memory.recallVector", "vector", span)?;
        let k = self.eval_usize(&args[2], &empty)?;
        self.memory_vector_recall(&session, &query, k, span)
    }

    /// `CALL drevo.memory.recallSemantic(session, text, k) YIELD node, score`
    /// (issue #533) - [`Self::proc_memory_recall_vector`] with the query
    /// **text** embedded server-side (the same embedder as
    /// `drevo.semantic.query`), so an agent recalls by meaning without hosting
    /// an embedder. Errors with the engine-capability "semantic embedding"
    /// error when no embedder is installed; fall back to `drevo.memory.recall`.
    #[cfg(feature = "http")]
    fn proc_memory_recall_semantic(
        &self,
        args: &[Expression],
        span: Span,
    ) -> ExecResultT<Vec<Vec<Value>>> {
        // Arity (3) is enforced by the upfront validation sweep.
        let empty = Bindings::new();
        let session = self.eval(&args[0], &empty)?.as_string(span)?.to_string();
        let text = self.eval(&args[1], &empty)?.as_string(span)?.to_string();
        let k = self.eval_usize(&args[2], &empty)?;
        let query = self.embed_query_text("drevo.memory.recallSemantic", &text, span)?;
        self.memory_vector_recall(&session, &query, k, span)
    }

    /// The newest `:Message` of `session` (highest `seq`) with its `seq`, if the
    /// session has any messages.
    fn memory_latest_message(&self, session: &str) -> ExecResultT<Option<(i64, Arc<NodeValue>)>> {
        let mut latest: Option<(i64, Arc<NodeValue>)> = None;
        for node in self.engine().all_nodes()? {
            if !node_labels_from_storage(&node)
                .iter()
                .any(|l| l == "Message")
            {
                continue;
            }
            let nv = node_to_value(&node);
            if !matches!(nv.properties.get("session"), Some(Value::String(s)) if s == session) {
                continue;
            }
            let seq = match nv.properties.get("seq") {
                Some(Value::Integer(i)) => *i,
                _ => 0,
            };
            if latest.as_ref().is_none_or(|(best, _)| seq > *best) {
                latest = Some((seq, nv));
            }
        }
        Ok(latest)
    }

    /// A pattern property map for `props`: each value is bound to a scratch
    /// variable in `row`, which the map references, so the regular `CREATE`
    /// evaluation reads it back unchanged.
    fn memory_scratch_map(props: Vec<(&str, Value)>, row: &mut Bindings, span: Span) -> MapLiteral {
        let mut entries = Vec::with_capacity(props.len());
        for (key, value) in props {
            let var = format!("__drevo_memory_{key}");
            row.insert(var.clone(), value);
            entries.push((key.to_string(), Expression::Variable(var, span)));
        }
        MapLiteral { entries, span }
    }

    /// Create a node with `labels` (the first is its primary label) and
    /// `props` through the regular `CREATE` path
    /// ([`Self::ensure_node_for_create`]), so a write procedure gets exactly
    /// what a Cypher `CREATE` gets: `title`/`body` handling, native auto-embed,
    /// and mutation stats.
    fn memory_create_node(
        &mut self,
        labels: &[&str],
        props: Vec<(&str, Value)>,
        span: Span,
    ) -> ExecResultT<Arc<NodeValue>> {
        let mut row = Bindings::new();
        let properties = Self::memory_scratch_map(props, &mut row, span);
        let pattern = NodePattern {
            variable: None,
            labels: labels.iter().map(|l| (*l).to_string()).collect(),
            label_expr: None,
            properties: Some(properties),
            predicate: None,
            span,
        };
        self.ensure_node_for_create(&pattern, &mut row)
    }

    /// Create a `(from)-[:rel_type {props}]->(to)` edge through the regular
    /// `CREATE` path ([`Self::create_relationship`]).
    fn memory_link(
        &mut self,
        from: &Arc<NodeValue>,
        rel_type: &str,
        to: &Arc<NodeValue>,
        props: Vec<(&str, Value)>,
        span: Span,
    ) -> ExecResultT<Arc<RelationshipValue>> {
        let mut row = Bindings::new();
        let properties =
            (!props.is_empty()).then(|| Self::memory_scratch_map(props, &mut row, span));
        let rel = RelationshipPattern {
            direction: AstDirection::Outgoing,
            variable: None,
            types: vec![rel_type.to_string()],
            length: None,
            properties,
            predicate: None,
            span,
        };
        self.create_relationship(from, &rel, to, &mut row)
    }

    /// `CALL drevo.memory.addMessage(session, role, text) YIELD node` (issue
    /// #533) - append a turn to a session's short-term memory chain.
    ///
    /// Creates `:Message { id, session, seq, role, text, body, created_at }`
    /// with `seq = latest + 1` (1 for a new session) and `body = text` (so the
    /// full-text index and `drevo.memory.recall` reach it), plus a `:NEXT` edge
    /// from the session's previous newest message. The same graph the
    /// agent-memory MCP's `add_message` writes, in one server-side call. It goes
    /// through the regular `CREATE` path, so a registered `'auto'` `Message`
    /// semantic target embeds the turn on write.
    fn proc_memory_add_message(
        &mut self,
        args: &[Expression],
        span: Span,
    ) -> ExecResultT<Vec<Vec<Value>>> {
        // Arity (3) is enforced by the upfront validation sweep.
        let empty = Bindings::new();
        let session = self.eval(&args[0], &empty)?.as_string(span)?.to_string();
        let role = self.eval(&args[1], &empty)?.as_string(span)?.to_string();
        let text = self.eval(&args[2], &empty)?.as_string(span)?.to_string();

        let prev = self.memory_latest_message(&session)?;
        let seq = prev.as_ref().map_or(0, |(seq, _)| *seq) + 1;
        let message = self.memory_create_node(
            &["Message"],
            vec![
                ("id", scalar_random_uuid(Vec::new(), span)?),
                ("session", Value::String(session)),
                ("seq", Value::Integer(seq)),
                ("role", Value::String(role)),
                ("text", Value::String(text.clone())),
                ("body", Value::String(text)),
                ("created_at", now_text()),
            ],
            span,
        )?;
        if let Some((_, prev)) = prev {
            self.memory_link(&prev, "NEXT", &message, Vec::new(), span)?;
        }
        Ok(vec![vec![Value::Node(message)]])
    }

    /// `CALL drevo.memory.recordReasoning(session, step, tool, outcome) YIELD
    /// node` (issue #533) - persist a reasoning/decision trace.
    ///
    /// Creates `:ReasoningTrace { id, session, step, tool, outcome, created_at }`
    /// (`tool` / `outcome` may be `null`) linked `:INITIATED_BY` to the
    /// session's newest message, so the decision stays anchored to the turn that
    /// prompted it; no edge when the session has no messages yet. Mirrors the
    /// agent-memory MCP's `record_reasoning`.
    fn proc_memory_record_reasoning(
        &mut self,
        args: &[Expression],
        span: Span,
    ) -> ExecResultT<Vec<Vec<Value>>> {
        // Arity (4) is enforced by the upfront validation sweep.
        let empty = Bindings::new();
        let session = self.eval(&args[0], &empty)?.as_string(span)?.to_string();
        let step = self.eval(&args[1], &empty)?.as_string(span)?.to_string();
        let tool = self.eval(&args[2], &empty)?;
        let outcome = self.eval(&args[3], &empty)?;

        let anchor = self.memory_latest_message(&session)?;
        let trace = self.memory_create_node(
            &["ReasoningTrace"],
            vec![
                ("id", scalar_random_uuid(Vec::new(), span)?),
                ("session", Value::String(session)),
                ("step", Value::String(step)),
                ("tool", tool),
                ("outcome", outcome),
                ("created_at", now_text()),
            ],
            span,
        )?;
        if let Some((_, message)) = anchor {
            self.memory_link(&trace, "INITIATED_BY", &message, Vec::new(), span)?;
        }
        Ok(vec![vec![Value::Node(trace)]])
    }

    /// Every node carrying `label` (primary or secondary) whose `name` is
    /// `name`.
    fn memory_nodes_named(&self, label: &str, name: &str) -> ExecResultT<Vec<Arc<NodeValue>>> {
        let mut out = Vec::new();
        for node in self.engine().all_nodes()? {
            if !node_labels_from_storage(&node).iter().any(|l| l == label) {
                continue;
            }
            let nv = node_to_value(&node);
            if matches!(nv.properties.get("name"), Some(Value::String(n)) if n == name) {
                out.push(nv);
            }
        }
        Ok(out)
    }

    /// The one long-term memory `:Entity` called `name`, for a fact endpoint.
    /// Errors when there is none, or when the name is shared by entities of
    /// several types (the caller must disambiguate by renaming).
    fn memory_entity(
        &self,
        proc_name: &str,
        name: &str,
        span: Span,
    ) -> ExecResultT<Arc<NodeValue>> {
        let mut found = self.memory_nodes_named("Entity", name)?;
        match found.len() {
            1 => Ok(found.remove(0)),
            0 => Err(ExecError::InvalidProcedureCall {
                name: proc_name.to_string(),
                message: format!(
                    "no memory entity named `{name}` - create it first with \
                     drevo.memory.rememberEntity"
                ),
                span,
            }),
            _ => Err(ExecError::InvalidProcedureCall {
                name: proc_name.to_string(),
                message: format!(
                    "{} entities are named `{name}` (one per type); facts need an \
                     unambiguous name",
                    found.len()
                ),
                span,
            }),
        }
    }

    /// Current wall-clock time as the ISO-8601 UTC string `datetime()` returns.
    /// Temporal validity compares these strings, whose fixed format orders
    /// lexicographically in time.
    fn memory_now(_span: Span) -> ExecResultT<Value> {
        Ok(now_text())
    }

    /// The relation name of a `RELATED_TO` fact edge: its `type` property, or
    /// `relation_type` as written by neo4j-agent-memory's extraction path.
    fn memory_fact_relation(rel: &RelationshipValue) -> Option<&str> {
        ["type", "relation_type"]
            .iter()
            .find_map(|key| match rel.properties.get(*key) {
                Some(Value::String(s)) => Some(s.as_str()),
                _ => None,
            })
    }

    /// Whether a fact edge is still open (no `valid_until`).
    fn memory_fact_is_current(rel: &RelationshipValue) -> bool {
        matches!(rel.properties.get("valid_until"), None | Some(Value::Null))
    }

    /// The currently-valid `RELATED_TO` facts leaving `subject` with relation
    /// `relation`.
    fn memory_current_facts(
        &self,
        subject: &NodeValue,
        relation: &str,
    ) -> ExecResultT<Vec<Arc<RelationshipValue>>> {
        Ok(self
            .engine()
            .edges_of(subject.id, ModelDirection::Outgoing)?
            .iter()
            .filter(|e| e.kind == "RELATED_TO")
            .map(edge_to_value)
            .filter(|rv| {
                Self::memory_fact_relation(rv) == Some(relation) && Self::memory_fact_is_current(rv)
            })
            .collect())
    }

    /// End a fact: set its `valid_until` to `at` (the regular `SET` path).
    /// Returns the updated edge.
    fn memory_close_fact(
        &mut self,
        rel: &Arc<RelationshipValue>,
        at: Value,
    ) -> ExecResultT<Arc<RelationshipValue>> {
        let mut row = Bindings::new();
        self.write_edge_property(rel, "valid_until", at, &mut row, "__drevo_memory_rel")?;
        self.stats.properties_set += 1;
        match row.remove("__drevo_memory_rel") {
            Some(Value::Relationship(updated)) => Ok(updated),
            _ => Ok(rel.clone()),
        }
    }

    /// `CALL drevo.memory.rememberEntity(session, name, type, description)
    /// YIELD node` (issue #533) - long-term memory: upsert a POLE+O entity.
    ///
    /// `type` is one of `PERSON`, `OBJECT`, `LOCATION`, `EVENT`,
    /// `ORGANIZATION` (case-insensitive). The entity is
    /// `:Entity:<Type> { id, name, type, description, created_at }`, keyed on
    /// `(name, type)` like neo4j-agent-memory's `MERGE`: a known entity is
    /// reused, its `description` refreshed when a new non-null one is given
    /// (with `updated_at`). When `session` has messages, the newest one gets a
    /// `:MENTIONS` edge to the entity (once). `session` may be `null`.
    ///
    /// An optional fifth `provenance` map names the chunk the entity was read
    /// in: the entity gets `-[:MENTIONED_IN {offset, length, surface}]->` that
    /// chunk, once per `(entity, chunk, offset)`. `surface` defaults to the
    /// quote, else the entity's name; `offset` / `length` default to where the
    /// surface occurs in the chunk's text.
    ///
    /// The same map may carry `resolve`: `'exact'` (the default) keys on the
    /// name as above; `'alias'` also reuses the entity of the type an `:Alias`
    /// with the same normalised name points at; `'fuzzy'` then reuses the one
    /// entity of the type whose name scores at least `threshold` (0.9), and
    /// otherwise creates the entity with `-[:POSSIBLY_SAME {score}]->` its
    /// near-misses.
    fn proc_memory_remember_entity(
        &mut self,
        args: &[Expression],
        span: Span,
    ) -> ExecResultT<Vec<Vec<Value>>> {
        const PROC: &str = "drevo.memory.rememberEntity";
        // Arity (4 or 5) is enforced by the upfront validation sweep.
        let empty = Bindings::new();
        let session = match self.eval(&args[0], &empty)? {
            Value::Null => None,
            v => Some(v.as_string(span)?.to_string()),
        };
        let name = self.eval(&args[1], &empty)?.as_string(span)?.to_string();
        let raw_type = self.eval(&args[2], &empty)?.as_string(span)?.to_string();
        let description = match self.eval(&args[3], &empty)? {
            Value::Null => None,
            v => Some(v.as_string(span)?.to_string()),
        };
        let entity_type = raw_type.to_uppercase();
        let label = MEMORY_ENTITY_TYPES
            .iter()
            .find(|(t, _)| *t == entity_type)
            .map(|(_, label)| *label)
            .ok_or_else(|| ExecError::InvalidProcedureCall {
                name: "drevo.memory.rememberEntity".to_string(),
                message: format!(
                    "`{raw_type}` is not a POLE+O entity type - use one of PERSON, \
                     OBJECT, LOCATION, EVENT, ORGANIZATION"
                ),
                span,
            })?;
        let (provenance, resolve) = self.memory_remember_options(PROC, args.get(4), span)?;
        let entity = self.memory_remember(
            PROC,
            session,
            name,
            entity_type,
            label,
            description,
            provenance,
            resolve,
            span,
        )?;
        Ok(vec![vec![Value::Node(entity)]])
    }

    /// Upsert the memory entity `(name, entity_type)` labelled
    /// `:Entity:<label>` (see [`Self::proc_memory_remember_entity`]), finding
    /// a known one as `resolve` says: link the newest message of `session` to
    /// it and, with `provenance`, the chunk it is mentioned in. Returns the
    /// entity.
    #[allow(clippy::too_many_arguments)]
    fn memory_remember(
        &mut self,
        proc_name: &str,
        session: Option<String>,
        name: String,
        entity_type: String,
        label: &str,
        description: Option<String>,
        provenance: Option<Provenance>,
        resolve: ResolveOptions,
        span: Span,
    ) -> ExecResultT<Arc<NodeValue>> {
        let mention = match provenance {
            Some(provenance) => {
                if provenance.chunk.is_none() {
                    return Err(memory_refusal(
                        proc_name,
                        "a mention needs a chunk: the entity is MENTIONED_IN a chunk".into(),
                        span,
                    ));
                }
                let explicit = provenance.surface.is_some() || provenance.quote.is_some();
                let surface = provenance
                    .surface
                    .clone()
                    .or_else(|| provenance.quote.clone())
                    .unwrap_or_else(|| name.clone());
                let plan = self.memory_plan_provenance(proc_name, provenance, span)?;
                let what = if plan.provenance.surface.is_some() {
                    "surface"
                } else {
                    "quote"
                };
                let located = match &plan.text {
                    Some(text) => match locate_quote(&surface, text) {
                        Some(found) => Some(found),
                        None if explicit => {
                            return Err(memory_refusal(
                                proc_name,
                                quote_not_found(
                                    what,
                                    &surface,
                                    plan.chunk_id.as_deref().unwrap_or_default(),
                                    text,
                                ),
                                span,
                            ))
                        }
                        None => None,
                    },
                    None => None,
                };
                if explicit {
                    Self::memory_check_quote_at(proc_name, what, &surface, &plan, span)?;
                }
                Some((plan, surface, located))
            }
            None => None,
        };

        let mut existing = self.memory_nodes_named("Entity", &name)?.into_iter().find(
            |e| matches!(e.properties.get("type"), Some(Value::String(t)) if *t == entity_type),
        );
        if existing.is_none() && Self::entity_resolves(resolve.resolve) {
            existing = self.entity_by_alias(&name, &entity_type)?;
        }
        let mut near_misses = Vec::new();
        if existing.is_none() && resolve.resolve == Resolve::Fuzzy {
            match self.entity_fuzzy_match(&name, &entity_type, resolve.threshold)? {
                entity_procs::FuzzyMatch::Reuse(entity) => existing = Some(entity),
                entity_procs::FuzzyMatch::NearMisses(found) => near_misses = found,
            }
        }
        let entity = match existing {
            Some(entity) => {
                let stale = description.as_ref().is_some_and(|d| {
                    !matches!(entity.properties.get("description"), Some(Value::String(old)) if old == d)
                });
                if let (true, Some(d)) = (stale, description) {
                    let mut row = Bindings::new();
                    let var = "__drevo_memory_entity";
                    self.write_node_property(
                        &entity,
                        "description",
                        Value::String(d),
                        &mut row,
                        var,
                    )?;
                    self.write_node_property(
                        &entity,
                        "updated_at",
                        Self::memory_now(span)?,
                        &mut row,
                        var,
                    )?;
                    self.stats.properties_set += 2;
                    match row.remove(var) {
                        Some(Value::Node(updated)) => updated,
                        _ => entity,
                    }
                } else {
                    entity
                }
            }
            None => self.memory_create_node(
                &["Entity", label],
                vec![
                    ("id", scalar_random_uuid(Vec::new(), span)?),
                    ("name", Value::String(name)),
                    ("type", Value::String(entity_type)),
                    (
                        "description",
                        description.map_or(Value::Null, Value::String),
                    ),
                    ("created_at", Self::memory_now(span)?),
                ],
                span,
            )?,
        };
        self.entity_record_near_misses(&entity, near_misses, span)?;

        if let Some(session) = session {
            if let Some((_, message)) = self.memory_latest_message(&session)? {
                let already = self
                    .engine()
                    .edges_of(message.id, ModelDirection::Outgoing)?
                    .iter()
                    .any(|e| e.kind == "MENTIONS" && e.to_id == entity.id);
                if !already {
                    self.memory_link(&message, "MENTIONS", &entity, Vec::new(), span)?;
                }
            }
        }

        if let Some((plan, surface, located)) = mention {
            let offset = plan.provenance.offset.or(located.map(|(o, _)| o));
            let length = plan
                .provenance
                .length
                .or(Some(located.map_or_else(|| char_len(&surface), |(_, l)| l)));
            let cited = self.memory_apply_provenance(proc_name, plan, span)?;
            if let Some(chunk) = cited.chunk {
                let offset_value = offset.map_or(Value::Null, Value::Integer);
                let already = self
                    .engine()
                    .edges_of(entity.id, ModelDirection::Outgoing)?
                    .iter()
                    .filter(|e| e.kind == "MENTIONED_IN" && e.to_id == chunk.id)
                    .any(|e| {
                        edge_to_value(e)
                            .properties
                            .get("offset")
                            .cloned()
                            .unwrap_or(Value::Null)
                            == offset_value
                    });
                if !already {
                    let mut props = vec![("surface", Value::String(surface))];
                    if let Some(offset) = offset {
                        props.push(("offset", Value::Integer(offset)));
                    }
                    if let Some(length) = length {
                        props.push(("length", Value::Integer(length)));
                    }
                    self.memory_link(&entity, "MENTIONED_IN", &chunk, props, span)?;
                }
            }
        }
        Ok(entity)
    }

    /// `CALL drevo.memory.assertFact(subject, relation, object, exclusive)
    /// YIELD rel` (issue #533) - long-term memory: a fact that holds from now.
    ///
    /// `subject` / `object` name existing memory entities. The fact is
    /// `(subject)-[:RELATED_TO { id, type: relation, valid_from, created_at }]->(object)`,
    /// neo4j-agent-memory's schema. Asserting a fact that currently holds is a
    /// no-op that yields it. With `exclusive = true` the subject's other
    /// currently-valid facts of the same `relation` are closed
    /// (`valid_until = now`) first - a supersession ("works at Globex" ends
    /// "works at Acme") that keeps the old fact as history for
    /// `drevo.memory.factsAt`.
    ///
    /// An optional fifth `provenance` map cites where the fact was read: the
    /// edge gets `source_id`, `chunk_id`, `quote`, `offset` and `length`
    /// (`offset` / `length` default to where the quote occurs in the chunk's
    /// text, which must contain it). A fact that already holds without a
    /// citation gains this one; one that already cites a passage keeps it
    /// and records this further citation as
    /// `(:Chunk)-[:EVIDENCES {fact_id, quote, offset, length, created_at}]->(subject)`
    /// (from the `:Source` when no chunk is cited), so
    /// `drevo.memory.evidence` lists every citing chunk.
    fn proc_memory_assert_fact(
        &mut self,
        args: &[Expression],
        span: Span,
    ) -> ExecResultT<Vec<Vec<Value>>> {
        const PROC: &str = "drevo.memory.assertFact";
        // Arity (4 or 5) is enforced by the upfront validation sweep.
        let empty = Bindings::new();
        let subject = self.eval(&args[0], &empty)?.as_string(span)?.to_string();
        let relation = self.eval(&args[1], &empty)?.as_string(span)?.to_string();
        let object = self.eval(&args[2], &empty)?.as_string(span)?.to_string();
        let exclusive = match self.eval(&args[3], &empty)? {
            Value::Bool(b) => b,
            Value::Null => false,
            other => {
                return Err(ExecError::TypeMismatch {
                    expected: "Boolean".into(),
                    got: other.type_name().into(),
                    span,
                });
            }
        };
        let subject = self.memory_entity(PROC, &subject, span)?;
        let object = self.memory_entity(PROC, &object, span)?;
        let provenance = self.memory_provenance_arg(PROC, args.get(4), span)?;
        let rel = self.memory_assert(
            PROC, &subject, relation, &object, exclusive, provenance, span,
        )?;
        Ok(vec![vec![Value::Relationship(rel)]])
    }

    /// Assert the fact `subject -relation-> object` (see
    /// [`Self::proc_memory_assert_fact`]), citing `provenance` when given.
    /// Returns the fact.
    #[allow(clippy::too_many_arguments)]
    fn memory_assert(
        &mut self,
        proc_name: &str,
        subject: &Arc<NodeValue>,
        relation: String,
        object: &Arc<NodeValue>,
        exclusive: bool,
        provenance: Option<Provenance>,
        span: Span,
    ) -> ExecResultT<Arc<RelationshipValue>> {
        // The node a further citation of an already-cited fact hangs its
        // `EVIDENCES` edge from: the cited chunk, else the cited source.
        let mut citing: Option<Arc<NodeValue>> = None;
        let citation = match provenance {
            Some(provenance) => {
                let plan = self.memory_plan_provenance(proc_name, provenance, span)?;
                let located = match (&plan.provenance.quote, &plan.text) {
                    (Some(quote), Some(text)) => {
                        Some(locate_quote(quote, text).ok_or_else(|| {
                            memory_refusal(
                                proc_name,
                                quote_not_found(
                                    "quote",
                                    quote,
                                    plan.chunk_id.as_deref().unwrap_or_default(),
                                    text,
                                ),
                                span,
                            )
                        })?)
                    }
                    _ => None,
                };
                if let Some(quote) = &plan.provenance.quote {
                    Self::memory_check_quote_at(proc_name, "quote", quote, &plan, span)?;
                }
                let quote = plan.provenance.quote.clone();
                let offset = plan.provenance.offset.or(located.map(|(o, _)| o));
                let length = plan
                    .provenance
                    .length
                    .or(located.map(|(_, l)| l))
                    .or_else(|| quote.as_deref().map(char_len));
                let cited = self.memory_apply_provenance(proc_name, plan, span)?;
                citing = cited.chunk.or(cited.source);
                let mut props: Vec<(&str, Value)> = Vec::new();
                let pairs = [
                    ("source_id", cited.source_id.map(Value::String)),
                    ("chunk_id", cited.chunk_id.map(Value::String)),
                    ("quote", quote.map(Value::String)),
                    ("offset", offset.map(Value::Integer)),
                    ("length", length.map(Value::Integer)),
                ];
                for (key, value) in pairs {
                    if let Some(value) = value {
                        props.push((key, value));
                    }
                }
                props
            }
            None => Vec::new(),
        };

        let now = Self::memory_now(span)?;
        let current = self.memory_current_facts(subject, &relation)?;
        if exclusive {
            for rel in current.iter().filter(|r| r.to_id != object.id) {
                self.memory_close_fact(rel, now.clone())?;
            }
        }
        if let Some(same) = current.into_iter().find(|r| r.to_id == object.id) {
            let uncited = ["source_id", "chunk_id", "quote"]
                .iter()
                .all(|key| matches!(same.properties.get(*key), None | Some(Value::Null)));
            if citation.is_empty() {
                return Ok(same);
            }
            if !uncited {
                if let Some(citing) = citing {
                    self.memory_add_citation(&same, &citing, citation, span)?;
                }
                return Ok(same);
            }
            let mut cited = same;
            for (key, value) in citation {
                let mut row = Bindings::new();
                let var = "__drevo_memory_rel";
                self.write_edge_property(&cited, key, value, &mut row, var)?;
                self.stats.properties_set += 1;
                if let Some(Value::Relationship(updated)) = row.remove(var) {
                    cited = updated;
                }
            }
            return Ok(cited);
        }
        let mut props = vec![
            ("id", scalar_random_uuid(Vec::new(), span)?),
            ("type", Value::String(relation)),
            ("valid_from", now.clone()),
            ("created_at", now),
        ];
        props.extend(citation);
        self.memory_link(subject, "RELATED_TO", object, props, span)
    }

    /// Keep a further citation of the already-cited `fact` as
    /// `(citing)-[:EVIDENCES {fact_id, quote, offset, length, created_at}]->(subject)`,
    /// `citing` being the cited chunk (else source) and `fact_id` the fact's
    /// `id`. The fact's own `source_id` / `chunk_id` / `quote` keep its first
    /// citation. Citing a chunk (or source) the fact already cites changes
    /// nothing.
    fn memory_add_citation(
        &mut self,
        fact: &Arc<RelationshipValue>,
        citing: &Arc<NodeValue>,
        citation: Vec<(&str, Value)>,
        span: Span,
    ) -> ExecResultT<()> {
        let own = |key: &str| match fact.properties.get(key) {
            Some(Value::String(s)) => Some(s.as_str()),
            _ => None,
        };
        let citing_id = match citing.properties.get("id") {
            Some(Value::String(id)) => Some(id.as_str()),
            _ => None,
        };
        let is_chunk = citation.iter().any(|(k, _)| *k == "chunk_id");
        let first = if is_chunk {
            own("chunk_id")
        } else {
            own("chunk_id").map_or(own("source_id"), |_| None)
        };
        if citing_id.is_some() && first == citing_id {
            return Ok(());
        }
        let fact_id = match fact.properties.get("id") {
            Some(Value::String(id)) => id.clone(),
            _ => {
                // A fact written elsewhere without an `id`: give it one.
                let Value::String(id) = scalar_random_uuid(Vec::new(), span)? else {
                    return Ok(());
                };
                let mut row = Bindings::new();
                self.write_edge_property(
                    fact,
                    "id",
                    Value::String(id.clone()),
                    &mut row,
                    "__drevo_memory_rel",
                )?;
                self.stats.properties_set += 1;
                id
            }
        };
        let known = self
            .engine()
            .edges_of(fact.from_id, ModelDirection::Incoming)?
            .into_iter()
            .any(|e| {
                e.kind == "EVIDENCES"
                    && e.from_id == citing.id
                    && e.properties
                        .get("fact_id")
                        .as_deref()
                        .and_then(|v| v.as_str())
                        == Some(fact_id.as_str())
            });
        if known {
            return Ok(());
        }
        let Some(subject) = self.engine().get_node(fact.from_id)? else {
            return Ok(());
        };
        let subject = node_to_value(&subject);
        let mut props = vec![("fact_id", Value::String(fact_id))];
        props.extend(
            citation
                .into_iter()
                .filter(|(k, _)| matches!(*k, "quote" | "offset" | "length")),
        );
        props.push(("created_at", Self::memory_now(span)?));
        self.memory_link(citing, "EVIDENCES", &subject, props, span)?;
        Ok(())
    }

    /// `CALL drevo.memory.retractFact(subject, relation, object) YIELD rel`
    /// (issue #533) - end a fact: every currently-valid `subject -relation->
    /// object` fact gets `valid_until = now`. Yields the closed facts (none if
    /// nothing held). The facts stay as history for `drevo.memory.factsAt`.
    fn proc_memory_retract_fact(
        &mut self,
        args: &[Expression],
        span: Span,
    ) -> ExecResultT<Vec<Vec<Value>>> {
        const PROC: &str = "drevo.memory.retractFact";
        // Arity (3) is enforced by the upfront validation sweep.
        let empty = Bindings::new();
        let subject = self.eval(&args[0], &empty)?.as_string(span)?.to_string();
        let relation = self.eval(&args[1], &empty)?.as_string(span)?.to_string();
        let object = self.eval(&args[2], &empty)?.as_string(span)?.to_string();
        let subject = self.memory_entity(PROC, &subject, span)?;
        let object = self.memory_entity(PROC, &object, span)?;

        let now = Self::memory_now(span)?;
        let mut rows = Vec::new();
        for rel in self.memory_current_facts(&subject, &relation)? {
            if rel.to_id == object.id {
                let closed = self.memory_close_fact(&rel, now.clone())?;
                rows.push(vec![Value::Relationship(closed)]);
            }
        }
        Ok(rows)
    }

    /// `CALL drevo.memory.factsAt(name, asOf) YIELD subject, relation, object,
    /// valid_from, valid_until, source, quote` (issue #533) - what long-term
    /// memory held about an entity at a point in time.
    ///
    /// Every `RELATED_TO` fact touching the entity `name` (either direction)
    /// valid at `asOf`: `valid_from <= asOf` and `valid_until` unset or
    /// `> asOf`. `asOf` is an RFC 3339 timestamp (any offset, normalised to
    /// UTC) or date; anything else is refused. `null` means now. Facts without `valid_from` count as always held.
    /// Ordered by `valid_from`. `source` is the `:Source` the fact cites and
    /// `quote` its quoted words (`null` when it cites none). Read-only.
    fn proc_memory_facts_at(
        &self,
        args: &[Expression],
        span: Span,
    ) -> ExecResultT<Vec<Vec<Value>>> {
        // Arity (2) is enforced by the upfront validation sweep.
        let empty = Bindings::new();
        let name = self.eval(&args[0], &empty)?.as_string(span)?.to_string();
        let as_of = match self.eval(&args[1], &empty)? {
            Value::Null => Self::memory_now(span)?.as_string(span)?.to_string(),
            v => crate::cypher::timestamp::normalise_as_of(v.as_string(span)?).map_err(
                |message| ExecError::InvalidProcedureCall {
                    name: "drevo.memory.factsAt".to_string(),
                    message,
                    span,
                },
            )?,
        };
        let entity = self.memory_entity("drevo.memory.factsAt", &name, span)?;

        let mut facts: Vec<Arc<RelationshipValue>> = Vec::new();
        for edge in self.engine().edges_of(entity.id, ModelDirection::Both)? {
            if edge.kind != "RELATED_TO" || facts.iter().any(|f| f.id == edge.id) {
                continue;
            }
            let rel = edge_to_value(&edge);
            let bound = |key: &str| match rel.properties.get(key) {
                Some(Value::String(s)) => Some(s.as_str()),
                _ => None,
            };
            if crate::cypher::timestamp::holds_at(bound("valid_from"), bound("valid_until"), &as_of)
            {
                facts.push(rel);
            }
        }
        let valid_from = |rel: &RelationshipValue| match rel.properties.get("valid_from") {
            Some(Value::String(s)) => s.clone(),
            _ => String::new(),
        };
        facts.sort_by(|a, b| valid_from(a).cmp(&valid_from(b)).then(a.id.cmp(&b.id)));

        let cited = facts
            .iter()
            .any(|f| matches!(f.properties.get("source_id"), Some(Value::String(_))));
        let sources = if cited {
            self.memory_nodes_by_id("Source")?
        } else {
            HashMap::new()
        };
        let mut rows = Vec::with_capacity(facts.len());
        for rel in facts {
            let (Some(subject), Some(object)) = (
                self.engine().get_node(rel.from_id)?,
                self.engine().get_node(rel.to_id)?,
            ) else {
                continue;
            };
            let relation = Self::memory_fact_relation(&rel)
                .map_or(Value::Null, |r| Value::String(r.to_string()));
            let prop = |key: &str| rel.properties.get(key).cloned().unwrap_or(Value::Null);
            rows.push(vec![
                Value::Node(node_to_value(&subject)),
                relation,
                Value::Node(node_to_value(&object)),
                prop("valid_from"),
                prop("valid_until"),
                match rel.properties.get("source_id") {
                    Some(Value::String(id)) => sources
                        .get(id)
                        .map_or(Value::Null, |s| Value::Node(s.clone())),
                    _ => Value::Null,
                },
                prop("quote"),
            ]);
        }
        Ok(rows)
    }

    /// Every node carrying `label` that has a string `id` property, keyed on
    /// that id (the first one wins when two share it).
    fn memory_nodes_by_id(&self, label: &str) -> ExecResultT<HashMap<String, Arc<NodeValue>>> {
        let mut out = HashMap::new();
        for node in self.engine().all_nodes()? {
            if !node_labels_from_storage(&node).iter().any(|l| l == label) {
                continue;
            }
            let nv = node_to_value(&node);
            if let Some(Value::String(id)) = nv.properties.get("id") {
                out.entry(id.clone()).or_insert_with(|| nv.clone());
            }
        }
        Ok(out)
    }

    /// The node carrying `label` whose `id` property is `id`.
    fn memory_node_by_id(&self, label: &str, id: &str) -> ExecResultT<Option<Arc<NodeValue>>> {
        for node in self.engine().all_nodes()? {
            if !node_labels_from_storage(&node).iter().any(|l| l == label) {
                continue;
            }
            let nv = node_to_value(&node);
            if matches!(nv.properties.get("id"), Some(Value::String(v)) if v == id) {
                return Ok(Some(nv));
            }
        }
        Ok(None)
    }

    /// The existing `:Source` with id `id`, or an error naming it.
    fn memory_source(&self, proc_name: &str, id: &str, span: Span) -> ExecResultT<Arc<NodeValue>> {
        self.memory_node_by_id("Source", id)?.ok_or_else(|| {
            memory_refusal(
                proc_name,
                format!(
                    "no source `{id}` - add it first with drevo.memory.addSource, or pass \
                     {{id, uri, title, kind}}"
                ),
                span,
            )
        })
    }

    /// The id of the source a chunk belongs to.
    fn memory_chunk_owner(chunk: &NodeValue) -> Option<&str> {
        match chunk.properties.get("source_id") {
            Some(Value::String(id)) => Some(id.as_str()),
            _ => None,
        }
    }

    /// Refuse a chunk id that already belongs to another source.
    fn memory_check_owner(
        proc_name: &str,
        chunk: &NodeValue,
        chunk_id: &str,
        source_id: &str,
        span: Span,
    ) -> ExecResultT<()> {
        match Self::memory_chunk_owner(chunk) {
            Some(owner) if owner != source_id => Err(memory_refusal(
                proc_name,
                format!("chunk `{chunk_id}` belongs to source `{owner}`, not `{source_id}`"),
                span,
            )),
            _ => Ok(()),
        }
    }

    /// Set each `(key, value)` on `node` that differs from what it holds,
    /// through the regular `SET` path. Returns the updated node.
    fn memory_set_props(
        &mut self,
        node: Arc<NodeValue>,
        props: Vec<(&str, Value)>,
    ) -> ExecResultT<Arc<NodeValue>> {
        let var = "__drevo_memory_upsert";
        let mut current = node;
        for (key, value) in props {
            if current.properties.get(key) == Some(&value) {
                continue;
            }
            let mut row = Bindings::new();
            self.write_node_property(&current, key, value, &mut row, var)?;
            self.stats.properties_set += 1;
            if let Some(Value::Node(updated)) = row.remove(var) {
                current = updated;
            }
        }
        Ok(current)
    }

    /// Upsert `:Source {id, uri, title, kind, created_at}` keyed on `id`: a
    /// known source keeps what `spec` leaves `None` and takes the rest.
    fn memory_upsert_source(
        &mut self,
        spec: SourceSpec,
        span: Span,
    ) -> ExecResultT<Arc<NodeValue>> {
        let given: Vec<(&str, Value)> = [
            ("uri", spec.uri),
            ("title", spec.title),
            ("kind", spec.kind),
        ]
        .into_iter()
        .filter_map(|(key, value)| value.map(|v| (key, Value::String(v))))
        .collect();
        match self.memory_node_by_id("Source", &spec.id)? {
            Some(source) => self.memory_set_props(source, given),
            None => {
                let mut props = vec![("id", Value::String(spec.id))];
                props.extend(given);
                props.push(("created_at", Self::memory_now(span)?));
                self.memory_create_node(&["Source"], props, span)
            }
        }
    }

    /// The chunks of source `source_id`, in reading order (`order`, then id).
    fn memory_chunks_of(&self, source_id: &str) -> ExecResultT<Vec<Arc<NodeValue>>> {
        let mut chunks = Vec::new();
        for node in self.engine().all_nodes()? {
            if !node_labels_from_storage(&node).iter().any(|l| l == "Chunk") {
                continue;
            }
            let nv = node_to_value(&node);
            if Self::memory_chunk_owner(&nv) == Some(source_id) {
                chunks.push(nv);
            }
        }
        let key = |c: &NodeValue| {
            let order = match c.properties.get("order") {
                Some(Value::Integer(o)) => *o,
                _ => i64::MAX,
            };
            let id = match c.properties.get("id") {
                Some(Value::String(id)) => id.clone(),
                _ => String::new(),
            };
            (order, id)
        };
        chunks.sort_by_key(|c| key(c));
        Ok(chunks)
    }

    /// Upsert the chunk `spec` (its `id` set) of `source`: a new chunk is
    /// created `-[:FROM]->` the source, appended after the source's last chunk
    /// when it has no `order`; a known one takes the fields `spec` gives.
    /// The caller relinks `:NEXT` ([`Self::memory_relink_chunks`]).
    fn memory_upsert_chunk(
        &mut self,
        source: &Arc<NodeValue>,
        source_id: &str,
        spec: ChunkSpec,
        span: Span,
    ) -> ExecResultT<Arc<NodeValue>> {
        let id = spec
            .id
            .clone()
            .unwrap_or_else(|| default_chunk_id(source_id, spec.order.unwrap_or_default()));
        let mut given: Vec<(&str, Value)> = [
            ("order", spec.order),
            ("offset", spec.offset),
            ("length", spec.length),
        ]
        .into_iter()
        .filter_map(|(key, value)| value.map(|v| (key, Value::Integer(v))))
        .collect();
        given.push(("text", Value::String(spec.text.clone())));
        given.push(("body", Value::String(spec.text)));
        if let Some(chunk) = self.memory_node_by_id("Chunk", &id)? {
            return self.memory_set_props(chunk, given);
        }
        if spec.order.is_none() {
            let next = self
                .memory_chunks_of(source_id)?
                .iter()
                .filter_map(|c| match c.properties.get("order") {
                    Some(Value::Integer(o)) => Some(*o + 1),
                    _ => None,
                })
                .max()
                .unwrap_or(0);
            given.insert(0, ("order", Value::Integer(next)));
        }
        let mut props = vec![
            ("id", Value::String(id)),
            ("source_id", Value::String(source_id.to_string())),
        ];
        props.extend(given);
        props.push(("created_at", Self::memory_now(span)?));
        let chunk = self.memory_create_node(&["Chunk"], props, span)?;
        self.memory_link(&chunk, "FROM", source, Vec::new(), span)?;
        Ok(chunk)
    }

    /// Make the `:NEXT` edges between the chunks of `source_id` one chain in
    /// reading order: missing links are created, stale ones (left by a chunk
    /// that has since been placed between two others) deleted.
    fn memory_relink_chunks(&mut self, source_id: &str, span: Span) -> ExecResultT<()> {
        let chunks = self.memory_chunks_of(source_id)?;
        let ids: HashSet<u64> = chunks.iter().map(|c| c.id).collect();
        let wanted: Vec<(u64, u64)> = chunks.windows(2).map(|w| (w[0].id, w[1].id)).collect();
        let mut present: HashSet<(u64, u64)> = HashSet::new();
        for chunk in &chunks {
            for edge in self.engine().edges_of(chunk.id, ModelDirection::Outgoing)? {
                if edge.kind != "NEXT" || !ids.contains(&edge.to_id) {
                    continue;
                }
                let pair = (chunk.id, edge.to_id);
                if wanted.contains(&pair) && present.insert(pair) {
                    continue;
                }
                self.guard_relationship(drevo_auth::privileges::Action::Delete, "NEXT", None)?;
                self.engine().delete_edge(edge.id)?;
                self.stats.relationships_deleted += 1;
            }
        }
        for (pos, pair) in wanted.iter().enumerate() {
            if !present.contains(pair) {
                self.memory_link(&chunks[pos], "NEXT", &chunks[pos + 1], Vec::new(), span)?;
            }
        }
        Ok(())
    }

    /// Parse an optional `provenance` argument; an absent, `null` or empty
    /// map is no provenance.
    fn memory_provenance_arg(
        &self,
        proc_name: &str,
        arg: Option<&Expression>,
        span: Span,
    ) -> ExecResultT<Option<Provenance>> {
        let Some(arg) = arg else {
            return Ok(None);
        };
        let value = self.eval(arg, &Bindings::new())?;
        let provenance =
            Provenance::from_value(&value).map_err(|m| memory_refusal(proc_name, m, span))?;
        Ok(provenance.filter(|p| *p != Provenance::default()))
    }

    /// Parse the optional options map of `rememberEntity`: its provenance
    /// (an absent, `null` or empty one is none) and how a known entity is
    /// found.
    fn memory_remember_options(
        &self,
        proc_name: &str,
        arg: Option<&Expression>,
        span: Span,
    ) -> ExecResultT<(Option<Provenance>, ResolveOptions)> {
        let Some(arg) = arg else {
            return Ok((None, ResolveOptions::default()));
        };
        let value = self.eval(arg, &Bindings::new())?;
        let (provenance, resolve) =
            remember_options(&value).map_err(|m| memory_refusal(proc_name, m, span))?;
        Ok((provenance.filter(|p| *p != Provenance::default()), resolve))
    }

    /// Resolve a provenance map without writing anything: ids that must exist
    /// are looked up, a chunk is checked against its source, and the chunk's
    /// text is fetched so the caller can check a quote before any write.
    fn memory_plan_provenance(
        &self,
        proc_name: &str,
        provenance: Provenance,
        span: Span,
    ) -> ExecResultT<ProvenancePlan> {
        let source_id = match &provenance.source {
            Some(SourceRef::Id(id)) => {
                self.memory_source(proc_name, id, span)?;
                Some(id.clone())
            }
            Some(SourceRef::Spec(spec)) => Some(spec.id.clone()),
            None => None,
        };
        let (chunk_id, text, owner) = match &provenance.chunk {
            Some(ChunkRef::Id(id)) => {
                let chunk = self.memory_node_by_id("Chunk", id)?.ok_or_else(|| {
                    memory_refusal(
                        proc_name,
                        format!(
                            "no chunk `{id}` - add it first with drevo.memory.addChunks, or \
                             pass {{id, order, offset, length, text}} with its source"
                        ),
                        span,
                    )
                })?;
                if let Some(source_id) = &source_id {
                    Self::memory_check_owner(proc_name, &chunk, id, source_id, span)?;
                }
                let text = match chunk.properties.get("text") {
                    Some(Value::String(t)) => Some(t.clone()),
                    _ => None,
                };
                (
                    Some(id.clone()),
                    text,
                    Self::memory_chunk_owner(&chunk).map(str::to_string),
                )
            }
            Some(ChunkRef::Spec(spec)) => {
                let id = spec.id.clone().unwrap_or_default();
                let Some(source_id) = &source_id else {
                    return Err(memory_refusal(
                        proc_name,
                        format!("chunk `{id}` is given as a map, so provenance needs its source"),
                        span,
                    ));
                };
                if let Some(chunk) = self.memory_node_by_id("Chunk", &id)? {
                    Self::memory_check_owner(proc_name, &chunk, &id, source_id, span)?;
                }
                (Some(id), Some(spec.text.clone()), None)
            }
            None => (None, None, None),
        };
        Ok(ProvenancePlan {
            source_id: source_id.or(owner),
            chunk_id,
            text,
            provenance,
        })
    }

    /// Refuse a `what` (`quote` / `surface`) given with an explicit `offset`
    /// that does not stand there in the cited chunk's text (when known).
    fn memory_check_quote_at(
        proc_name: &str,
        what: &str,
        quote: &str,
        plan: &ProvenancePlan,
        span: Span,
    ) -> ExecResultT<()> {
        let (Some(text), Some(offset)) = (&plan.text, plan.provenance.offset) else {
            return Ok(());
        };
        if quote_at(quote, text, offset, plan.provenance.length) {
            return Ok(());
        }
        Err(memory_refusal(
            proc_name,
            quote_not_at(
                what,
                quote,
                plan.chunk_id.as_deref().unwrap_or_default(),
                offset,
                text,
            ),
            span,
        ))
    }

    /// Write what a [`ProvenancePlan`] upserts (its source and chunk maps,
    /// relinking the source's chunks) and return the cited chunk node.
    fn memory_apply_provenance(
        &mut self,
        proc_name: &str,
        plan: ProvenancePlan,
        span: Span,
    ) -> ExecResultT<Cited> {
        let source = match plan.provenance.source {
            Some(SourceRef::Spec(spec)) => Some(self.memory_upsert_source(spec, span)?),
            Some(SourceRef::Id(id)) => Some(self.memory_source(proc_name, &id, span)?),
            None => None,
        };
        let chunk = match (plan.provenance.chunk, &source, &plan.source_id) {
            (Some(ChunkRef::Spec(spec)), Some(source), Some(source_id)) => {
                let chunk = self.memory_upsert_chunk(source, source_id, spec, span)?;
                self.memory_relink_chunks(source_id, span)?;
                Some(chunk)
            }
            (Some(ChunkRef::Id(id)), _, _) => self.memory_node_by_id("Chunk", &id)?,
            _ => None,
        };
        Ok(Cited {
            source_id: plan.source_id,
            chunk_id: plan.chunk_id,
            source,
            chunk,
        })
    }

    /// `CALL drevo.memory.addSource(id, uri, title, kind) YIELD node` - upsert
    /// the `:Source {id, uri, title, kind, created_at}` that chunks and facts
    /// cite, keyed on `id`. A known source keeps the fields given as `null`.
    fn proc_memory_add_source(
        &mut self,
        args: &[Expression],
        span: Span,
    ) -> ExecResultT<Vec<Vec<Value>>> {
        const PROC: &str = "drevo.memory.addSource";
        // Arity (4) is enforced by the upfront validation sweep.
        let empty = Bindings::new();
        let id = match self.eval(&args[0], &empty)? {
            Value::String(id) => id,
            other => {
                return Err(memory_refusal(
                    PROC,
                    format!("the source id must be a string, got {}", other.type_name()),
                    span,
                ))
            }
        };
        let mut fields = Vec::with_capacity(3);
        for (arg, key) in args[1..4].iter().zip(["uri", "title", "kind"]) {
            fields.push(match self.eval(arg, &empty)? {
                Value::Null => None,
                Value::String(s) => Some(s),
                other => {
                    return Err(memory_refusal(
                        PROC,
                        format!("{key} must be a string, got {}", other.type_name()),
                        span,
                    ))
                }
            });
        }
        let mut fields = fields.into_iter();
        let spec = SourceSpec {
            id,
            uri: fields.next().flatten(),
            title: fields.next().flatten(),
            kind: fields.next().flatten(),
        };
        let source = self.memory_upsert_source(spec, span)?;
        Ok(vec![vec![Value::Node(source)]])
    }

    /// `CALL drevo.memory.addChunks(sourceId, chunks) YIELD node` - upsert the
    /// passages of a source. Each entry `{id?, order, offset?, length?, text}`
    /// becomes `:Chunk {id, source_id, order, offset, length, text, body,
    /// created_at}` (`body = text`, so full-text search reaches it)
    /// `-[:FROM]->` the source; an entry without an id gets
    /// `<sourceId>#<order>`. The source's chunks are chained `-[:NEXT]->` in
    /// `order` (gaps allowed). Adding the same chunks again changes nothing.
    /// Yields the listed chunks in reading order.
    fn proc_memory_add_chunks(
        &mut self,
        args: &[Expression],
        span: Span,
    ) -> ExecResultT<Vec<Vec<Value>>> {
        const PROC: &str = "drevo.memory.addChunks";
        // Arity (2) is enforced by the upfront validation sweep.
        let empty = Bindings::new();
        let source_id = match self.eval(&args[0], &empty)? {
            Value::String(id) => id,
            other => {
                return Err(memory_refusal(
                    PROC,
                    format!("the source id must be a string, got {}", other.type_name()),
                    span,
                ))
            }
        };
        let mut specs = ChunkSpec::list_from_value(&source_id, &self.eval(&args[1], &empty)?)
            .map_err(|m| memory_refusal(PROC, m, span))?;
        let source = self.memory_source(PROC, &source_id, span)?;
        specs.sort_by(|a, b| (a.order, &a.id).cmp(&(b.order, &b.id)));
        let ids = self.memory_add_chunks_to(PROC, &source, &source_id, specs, span)?;
        let mut rows = Vec::with_capacity(ids.len());
        for id in ids {
            if let Some(node) = self.engine().get_node(id)? {
                rows.push(vec![Value::Node(node_to_value(&node))]);
            }
        }
        Ok(rows)
    }

    /// Upsert `specs` (ids set, in reading order) as chunks of `source`,
    /// refusing an id that belongs to another source, and relink the
    /// source's `:NEXT` chain. Returns the chunks' node ids in `specs` order.
    fn memory_add_chunks_to(
        &mut self,
        proc_name: &str,
        source: &Arc<NodeValue>,
        source_id: &str,
        specs: Vec<ChunkSpec>,
        span: Span,
    ) -> ExecResultT<Vec<u64>> {
        for spec in &specs {
            let id = spec.id.as_deref().unwrap_or_default();
            if let Some(chunk) = self.memory_node_by_id("Chunk", id)? {
                Self::memory_check_owner(proc_name, &chunk, id, source_id, span)?;
            }
        }
        let mut ids = Vec::with_capacity(specs.len());
        for spec in specs {
            ids.push(self.memory_upsert_chunk(source, source_id, spec, span)?.id);
        }
        self.memory_relink_chunks(source_id, span)?;
        Ok(ids)
    }

    /// `CALL drevo.memory.evidence(name, k) YIELD chunk, quote, offset, source,
    /// fact` - the passages behind a memory entity: the chunks it is
    /// `MENTIONED_IN` and the chunks its facts (either direction) cite.
    ///
    /// A cited fact gives one row with the fact's `quote` / `offset` and the
    /// `fact` relationship; a chunk that only mentions the entity gives one
    /// row with the mention's `surface` / `offset` (its first place) and a
    /// `null` fact. A chunk that backs a fact is not repeated as a mention.
    /// `source` is the chunk's `:Source`. Newest chunks first (then newest
    /// facts); at most `k` rows. Read-only.
    fn proc_memory_evidence(
        &self,
        args: &[Expression],
        span: Span,
    ) -> ExecResultT<Vec<Vec<Value>>> {
        const PROC: &str = "drevo.memory.evidence";
        // Arity (2) is enforced by the upfront validation sweep.
        let empty = Bindings::new();
        let name = self.eval(&args[0], &empty)?.as_string(span)?.to_string();
        let k = self.eval_usize(&args[1], &empty)?;
        let entity = self.memory_entity(PROC, &name, span)?;
        let edges = self.engine().edges_of(entity.id, ModelDirection::Both)?;
        if !edges
            .iter()
            .any(|e| e.kind == "MENTIONED_IN" || e.kind == "RELATED_TO")
        {
            return Ok(Vec::new());
        }
        let chunks = self.memory_nodes_by_id("Chunk")?;
        let sources = self.memory_nodes_by_id("Source")?;
        let prop = |props: &BTreeMap<String, Value>, key: &str| {
            props.get(key).cloned().unwrap_or(Value::Null)
        };

        let mut found: Vec<EvidenceRow> = Vec::new();
        let mut seen_facts: HashSet<u64> = HashSet::new();
        for edge in edges.iter().filter(|e| e.kind == "RELATED_TO") {
            if !seen_facts.insert(edge.id) {
                continue;
            }
            let fact = edge_to_value(edge);
            if let Some(Value::String(chunk_id)) = fact.properties.get("chunk_id") {
                if let Some(chunk) = chunks.get(chunk_id) {
                    found.push((
                        chunk.clone(),
                        prop(&fact.properties, "quote"),
                        prop(&fact.properties, "offset"),
                        Some(fact.clone()),
                    ));
                }
            }
            // Further citations: `(:Chunk)-[:EVIDENCES {fact_id}]->(subject)`.
            let Some(Value::String(fact_id)) = fact.properties.get("id") else {
                continue;
            };
            for cite in self
                .engine()
                .edges_of(fact.from_id, ModelDirection::Incoming)?
            {
                if cite.kind != "EVIDENCES"
                    || cite.properties.get_str("fact_id") != Some(fact_id.as_str())
                    || found.iter().any(|(c, _, _, f)| {
                        c.id == cite.from_id && f.as_ref().map(|f| f.id) == Some(fact.id)
                    })
                {
                    continue;
                }
                let Some(chunk) = self.engine().get_node(cite.from_id)? else {
                    continue;
                };
                let chunk = node_to_value(&chunk);
                if !chunk.labels.iter().any(|l| l == "Chunk") {
                    continue;
                }
                let cite = edge_to_value(&cite);
                found.push((
                    chunk,
                    prop(&cite.properties, "quote"),
                    prop(&cite.properties, "offset"),
                    Some(fact.clone()),
                ));
            }
        }
        let mut mentions: Vec<(Arc<NodeValue>, Value, Value)> = Vec::new();
        for edge in edges
            .iter()
            .filter(|e| e.kind == "MENTIONED_IN" && e.from_id == entity.id)
        {
            if found.iter().any(|(c, ..)| c.id == edge.to_id) {
                continue;
            }
            let Some(chunk) = self.engine().get_node(edge.to_id)? else {
                continue;
            };
            let mention = edge_to_value(edge);
            let offset = prop(&mention.properties, "offset");
            let surface = prop(&mention.properties, "surface");
            let first = |o: &Value| match o {
                Value::Integer(i) => *i,
                _ => i64::MAX,
            };
            match mentions.iter_mut().find(|(c, ..)| c.id == edge.to_id) {
                Some(slot) if first(&offset) < first(&slot.2) => {
                    slot.1 = surface;
                    slot.2 = offset;
                }
                Some(_) => {}
                None => mentions.push((node_to_value(&chunk), surface, offset)),
            }
        }
        found.extend(
            mentions
                .into_iter()
                .map(|(chunk, quote, offset)| (chunk, quote, offset, None)),
        );

        let created = |props: &BTreeMap<String, Value>| match props.get("created_at") {
            Some(Value::String(s)) => s.clone(),
            _ => String::new(),
        };
        found.sort_by(|a, b| {
            created(&b.0.properties)
                .cmp(&created(&a.0.properties))
                .then(b.0.id.cmp(&a.0.id))
                .then_with(|| {
                    let fact_key = |f: &Option<Arc<RelationshipValue>>| {
                        f.as_ref().map(|f| (created(&f.properties), f.id))
                    };
                    fact_key(&b.3).cmp(&fact_key(&a.3))
                })
        });
        found.truncate(k);
        Ok(found
            .into_iter()
            .map(|(chunk, quote, offset, fact)| {
                let source = match Self::memory_chunk_owner(&chunk) {
                    Some(id) => sources
                        .get(id)
                        .map_or(Value::Null, |s| Value::Node(s.clone())),
                    None => Value::Null,
                };
                vec![
                    Value::Node(chunk),
                    quote,
                    offset,
                    source,
                    fact.map_or(Value::Null, Value::Relationship),
                ]
            })
            .collect())
    }

    /// `CALL drevo.memory.getConversation(session, limit) YIELD node` (issue
    /// #533) - replay a session's short-term memory in chronological order.
    ///
    /// The most recent `limit` `:Message` nodes of `session`, oldest-first (by
    /// `seq`) - the running transcript to reload as context. Read-only.
    fn proc_memory_get_conversation(
        &self,
        args: &[Expression],
        span: Span,
    ) -> ExecResultT<Vec<Vec<Value>>> {
        // Arity (2) is enforced by the upfront validation sweep.
        let empty = Bindings::new();
        let session = self.eval(&args[0], &empty)?.as_string(span)?.to_string();
        let limit = self.eval_usize(&args[1], &empty)?;

        let mut messages: Vec<(i64, Arc<NodeValue>)> = Vec::new();
        for node in self.engine().all_nodes()? {
            if !node_labels_from_storage(&node)
                .iter()
                .any(|l| l == "Message")
            {
                continue;
            }
            let nv = node_to_value(&node);
            if !matches!(nv.properties.get("session"), Some(Value::String(s)) if *s == session) {
                continue;
            }
            let seq = match nv.properties.get("seq") {
                Some(Value::Integer(i)) => *i,
                _ => 0,
            };
            messages.push((seq, nv));
        }
        // Chronological (seq ascending); keep the most recent `limit`.
        messages.sort_by_key(|(seq, _)| *seq);
        if messages.len() > limit {
            messages = messages.split_off(messages.len() - limit);
        }
        Ok(messages
            .into_iter()
            .map(|(_, nv)| vec![Value::Node(nv)])
            .collect())
    }

    /// `CALL drevo.semantic.query(label, property, text, k) YIELD node, score`
    /// (#251 slice 3) - the top-`k` nodes of `label` ranked by cosine
    /// similarity between their `property` embedding and the **query text**,
    /// which is embedded **server-side** using the handle's configured
    /// embedder.
    ///
    /// This is `drevo.vector.query` with the client's "bring your own vector"
    /// step folded into the server: instead of a numeric list, the third
    /// argument is a plain string, so a Bolt/Cypher client can run semantic
    /// retrieval without hosting an embedder. The text is embedded via
    /// `Drevo::embed_text` (which blocks on the
    /// dedicated-thread embedder, never nesting tokio runtimes), then the same
    /// brute-force cosine scan as [`Self::proc_vector_query`] runs.
    ///
    /// Errors with a clear "not configured" message when the server was started
    /// without `DREVO_EMBEDDINGS_UPSTREAM` (no embedder installed), so a client
    /// can `CALL drevo.semantic.status()` / catch the failure and fall back to
    /// an external embedder + `drevo.vector.query`.
    #[cfg(feature = "http")]
    fn proc_semantic_query(&self, args: &[Expression], span: Span) -> ExecResultT<Vec<Vec<Value>>> {
        // Arity (4) is enforced by the upfront validation sweep.
        let empty = Bindings::new();
        let label = self.eval(&args[0], &empty)?.as_string(span)?.to_string();
        let property = self.eval(&args[1], &empty)?.as_string(span)?.to_string();
        let text = self.eval(&args[2], &empty)?.as_string(span)?.to_string();
        let k = self.eval_usize(&args[3], &empty)?;

        let query = self.embed_query_text("drevo.semantic.query", &text, span)?;

        self.vector_scan(&label, &property, &query, k, span)
    }

    /// `CALL drevo.semantic.embed(text) YIELD vector` (#272) - embed one string
    /// server-side and return the resulting vector as a Cypher list of floats.
    ///
    /// This exposes the same server-side embedding step as
    /// [`Self::proc_semantic_query`], but *without* the fused brute-force scan:
    /// the caller gets the query vector back and runs its **own** Cypher -
    /// crucially, its own **filtered** Cypher - e.g.
    /// `WITH vector MATCH (n:Entity) WHERE n.group_id IN $g AND n.embedding IS
    /// NOT NULL WITH n, cosine_similarity(n.embedding, vector) AS score ...`.
    /// `drevo.semantic.query` cannot serve that case because it drops all
    /// predicates; `embed` + `cosine_similarity` (#202) composes with any
    /// filter, so a Bolt/Cypher client can do scoped semantic retrieval without
    /// hosting an embedder of its own (downstream: graphiti#20).
    ///
    /// The vector is the same model/dimension as the index (see
    /// `drevo.semantic.info`, #267). Errors with the same clear "not configured"
    /// message as `semantic.query` when no embedder is installed, so a client
    /// can fall back to an external embedder + `/v1/embeddings`.
    #[cfg(feature = "http")]
    fn proc_semantic_embed(&self, args: &[Expression], span: Span) -> ExecResultT<Vec<Vec<Value>>> {
        // Arity (1) is enforced by the upfront validation sweep.
        let empty = Bindings::new();
        let text = self.eval(&args[0], &empty)?.as_string(span)?.to_string();

        let vector = self.embed_query_text("drevo.semantic.embed", &text, span)?;

        // One row, one `vector` column: the embedding as a Cypher list of floats
        // (widened f32 -> f64 to match every other numeric Value in the engine).
        let list = Value::List(
            vector
                .into_iter()
                .map(|f| Value::Float(f64::from(f)))
                .collect(),
        );
        Ok(vec![vec![list]])
    }

    /// `CALL drevo.semantic.register(label, text_property, embedding_property,
    /// mode) YIELD label, text_property, embedding_property, state, mode`
    /// (#251 Phase 21 control plane).
    ///
    /// Registers (or re-enables) a server-side auto-embedding target: for nodes
    /// of `label`, the text in `text_property` should be embedded into
    /// `embedding_property`. `mode` is `'auto'` or `'manual'`. Returns the
    /// target's current control-plane record. The actual embedding is produced
    /// by a follow-up slice; this call records the intent and lets a client see
    /// the target via [`Self::proc_semantic_status`].
    fn proc_semantic_register(
        &self,
        args: &[Expression],
        span: Span,
    ) -> ExecResultT<Vec<Vec<Value>>> {
        self.outside_transaction("drevo.semantic.register", span)?;
        // Arity (4) is enforced by the upfront validation sweep.
        let empty = Bindings::new();
        let label = self.eval(&args[0], &empty)?.as_string(span)?.to_string();
        let text_property = self.eval(&args[1], &empty)?.as_string(span)?.to_string();
        let embedding_property = self.eval(&args[2], &empty)?.as_string(span)?.to_string();
        let mode_str = self.eval(&args[3], &empty)?.as_string(span)?.to_string();
        let mode = IndexMode::parse(&mode_str).map_err(|e| ExecError::InvalidProcedureCall {
            name: "drevo.semantic.register".to_string(),
            message: e.to_string(),
            span,
        })?;
        // The durable-native serving layer manages its own registry; with no
        // native semantic service attached the procedure is unavailable.
        let svc = self
            .native_semantic
            .ok_or_else(|| Self::engine_capability("drevo.semantic.register"))?;
        let target = svc
            .semantic_register(&label, &text_property, &embedding_property, mode, None)
            .map_err(|e| match e {
                crate::semantic_index::IndexError::Save(e) => ExecError::Storage(e.into()),
                e => ExecError::InvalidProcedureCall {
                    name: "drevo.semantic.register".to_string(),
                    message: e.to_string(),
                    span,
                },
            })?;
        Ok(vec![semantic_index_row(&target)])
    }

    /// `CALL drevo.semantic.status() YIELD label, text_property,
    /// embedding_property, state, mode, pending_count, failed_count, last_error,
    /// target_kind` (#251 control plane; health columns added in #263;
    /// `target_kind` node/relationship added in #266).
    ///
    /// Lists both node targets and relationship targets (#266); `target_kind`
    /// distinguishes them and `label` holds the node label or relationship type.
    /// One row per registered semantic-index target, so a client can introspect
    /// the control plane - detect that server-side auto-embedding is available
    /// and branch (fall back to an external embedder when the procedure is
    /// absent).
    ///
    /// The health columns make the fail-open auto-embed path (#261) observable:
    /// `pending_count` is the live backlog of un-embedded nodes, `failed_count`
    /// / `last_error` surface swallowed embed failures, and `state` reads
    /// `"degraded"` while a backlog exists. So a client can tell "fully
    /// embedded" from "writes landed, embeddings missing" and repair via
    /// `drevo.semantic.reindex`.
    fn proc_semantic_status(
        &self,
        _args: &[Expression],
        _span: Span,
    ) -> ExecResultT<Vec<Vec<Value>>> {
        let svc = self
            .native_semantic
            .ok_or_else(|| Self::engine_capability("drevo.semantic.status"))?;
        let statuses = svc.semantic_status_detailed();
        Ok(statuses.iter().map(semantic_status_row).collect())
    }

    /// Refuse `procedure` inside an explicit transaction: it acts on the
    /// database outside the caller's transaction (see
    /// [`ExecError::ForbiddenInTransaction`]).
    fn outside_transaction(&self, procedure: &str, span: Span) -> ExecResultT<()> {
        if self.in_transaction {
            return Err(ExecError::ForbiddenInTransaction {
                procedure: procedure.to_string(),
                span,
            });
        }
        Ok(())
    }

    /// `apoc.trigger.*` (#643): install, list, stop, start and drop the
    /// database's triggers. Every procedure yields one row per affected
    /// trigger with the columns of [`TRIGGER_COLUMNS`]. The APOC 5 forms name
    /// the database first (`install(db, name, statement, selector, config)`,
    /// `drop(db, name)`, `dropAll(db)`, `stop(db, name)`, `start(db, name)`);
    /// the older `add`, `remove`, `removeAll`, `pause` and `resume` act on the
    /// current database. All but `list` are refused in an explicit
    /// transaction.
    fn proc_trigger(
        &self,
        name: &str,
        args: &[Expression],
        span: Span,
    ) -> ExecResultT<Vec<Vec<Value>>> {
        use crate::trigger::{Trigger, TriggerPhase};
        let svc = self
            .native_semantic
            .ok_or_else(|| Self::engine_capability(name))?;
        let invalid = |message: String| ExecError::InvalidProcedureCall {
            name: name.to_string(),
            message,
            span,
        };
        let string_at = |i: usize, what: &str| -> ExecResultT<String> {
            match self.eval(&args[i], &Bindings::new())? {
                Value::String(s) => Ok(s),
                other => Err(invalid(format!(
                    "the {what} must be a string, got {other:?}"
                ))),
            }
        };
        let map_at = |i: usize, what: &str| -> ExecResultT<BTreeMap<String, Value>> {
            match args
                .get(i)
                .map(|a| self.eval(a, &Bindings::new()))
                .transpose()?
            {
                None | Some(Value::Null) => Ok(BTreeMap::new()),
                Some(Value::Map(m)) => Ok(m),
                Some(other) => Err(invalid(format!("the {what} must be a map, got {other:?}"))),
            }
        };
        // The APOC 5 procedures name the database they act on; it must be
        // the one the statement runs against.
        let apoc5 = matches!(
            name,
            "apoc.trigger.install"
                | "apoc.trigger.drop"
                | "apoc.trigger.dropAll"
                | "apoc.trigger.stop"
                | "apoc.trigger.start"
        );
        let first = usize::from(apoc5);
        if apoc5 {
            let database = string_at(0, "database name")?;
            let current = svc.database_name();
            if !database.eq_ignore_ascii_case(&current) {
                return Err(invalid(format!(
                    "triggers of database `{database}` are managed on that database; \
                     this statement runs on `{current}`"
                )));
            }
        }
        if name != "apoc.trigger.list" {
            self.outside_transaction(name, span)?;
        }
        let rows = |triggers: Vec<Trigger>, installed: bool| -> Vec<Vec<Value>> {
            triggers
                .into_iter()
                .map(|t| trigger_row(&t, installed))
                .collect()
        };
        match name {
            "apoc.trigger.list" => Ok(rows(svc.trigger_list(), true)),
            "apoc.trigger.install" | "apoc.trigger.add" => {
                let trigger_name = string_at(first, "trigger name")?;
                let statement = string_at(first + 1, "statement")?;
                let mut phase = TriggerPhase::Before;
                for (key, value) in map_at(first + 2, "selector")? {
                    match (key.as_str(), value) {
                        ("phase", Value::String(p)) => {
                            phase = TriggerPhase::parse(&p).ok_or_else(|| {
                                invalid(format!(
                                    "unknown phase `{p}`; use before, after or afterAsync"
                                ))
                            })?;
                        }
                        (key, _) => {
                            return Err(invalid(format!(
                                "unsupported selector key `{key}`; the selector takes `phase`"
                            )))
                        }
                    }
                }
                let mut params = BTreeMap::new();
                for (key, value) in map_at(first + 3, "config")? {
                    match (key.as_str(), value) {
                        ("params", Value::Map(m)) => {
                            for (k, v) in m {
                                let json = value_to_json(&v).ok_or_else(|| {
                                    invalid(format!(
                                        "trigger parameter `{k}` must be a plain value, not a \
                                         node, relationship or path"
                                    ))
                                })?;
                                params.insert(k, json);
                            }
                        }
                        ("params", Value::Null) => {}
                        (key, _) => {
                            return Err(invalid(format!(
                                "unsupported config key `{key}`; the config takes `params`"
                            )))
                        }
                    }
                }
                let installed = svc
                    .trigger_install(Trigger {
                        name: trigger_name,
                        statement,
                        phase,
                        params,
                        paused: false,
                    })
                    .map_err(|e| match e {
                        DrevoError::InvalidArgument(m) => invalid(m),
                        other => ExecError::Storage(other),
                    })?;
                Ok(rows(vec![installed], true))
            }
            "apoc.trigger.drop" | "apoc.trigger.remove" => {
                let trigger_name = string_at(first, "trigger name")?;
                let dropped = svc
                    .trigger_drop(&trigger_name)
                    .map_err(ExecError::Storage)?;
                Ok(rows(dropped.into_iter().collect(), false))
            }
            "apoc.trigger.dropAll" | "apoc.trigger.removeAll" => Ok(rows(
                svc.trigger_drop_all().map_err(ExecError::Storage)?,
                false,
            )),
            "apoc.trigger.stop"
            | "apoc.trigger.pause"
            | "apoc.trigger.start"
            | "apoc.trigger.resume" => {
                let trigger_name = string_at(first, "trigger name")?;
                let paused = matches!(name, "apoc.trigger.stop" | "apoc.trigger.pause");
                let updated = svc
                    .trigger_set_paused(&trigger_name, paused)
                    .map_err(ExecError::Storage)?;
                Ok(rows(updated.into_iter().collect(), true))
            }
            _ => Err(invalid("no such procedure".to_string())),
        }
    }

    /// `drevo.sequence.create(name[, {start, step}])`, `drevo.sequence.drop(name)`
    /// and `drevo.sequence.list()` (#644). Each yields `name, start, step,
    /// current` for the sequences it touched (`drop` the removed one, nothing
    /// when there was none). `start` defaults to 1, `step` to 1. Creating and
    /// dropping are refused inside an explicit transaction.
    fn proc_sequence(
        &self,
        name: &str,
        args: &[Expression],
        span: Span,
    ) -> ExecResultT<Vec<Vec<Value>>> {
        let svc = self
            .native_semantic
            .ok_or_else(|| Self::engine_capability(name))?;
        let sequences = svc.graph().sequences();
        let invalid = |message: String| ExecError::InvalidProcedureCall {
            name: name.to_string(),
            message,
            span,
        };
        let row = |seq: &str, info: crate::sequence::SequenceInfo| {
            vec![
                Value::String(seq.to_string()),
                Value::Integer(info.start),
                Value::Integer(info.step),
                info.current.map_or(Value::Null, Value::Integer),
            ]
        };
        if name == "drevo.sequence.list" {
            return Ok(sequences
                .list()
                .into_iter()
                .map(|(seq, info)| row(&seq, info))
                .collect());
        }
        self.outside_transaction(name, span)?;
        let seq = match self.eval(&args[0], &Bindings::new())? {
            Value::String(s) => s,
            other => {
                return Err(invalid(format!(
                    "the sequence name must be a string, got {other:?}"
                )))
            }
        };
        if name == "drevo.sequence.drop" {
            let info = sequences.get(&seq);
            let dropped = sequences
                .drop_sequence(&seq)
                .map_err(|e| sequence_error(name, e, span))?;
            return Ok(match info {
                Some(info) if dropped => vec![row(&seq, info)],
                _ => Vec::new(),
            });
        }
        let (mut start, mut step) = (1_i64, 1_i64);
        match args
            .get(1)
            .map(|a| self.eval(a, &Bindings::new()))
            .transpose()?
        {
            None | Some(Value::Null) => {}
            Some(Value::Map(options)) => {
                for (key, value) in options {
                    match (key.as_str(), value) {
                        ("start", Value::Integer(v)) => start = v,
                        ("step", Value::Integer(v)) => step = v,
                        ("start" | "step", other) => {
                            return Err(invalid(format!(
                                "`{key}` must be an integer, got {other:?}"
                            )))
                        }
                        (other, _) => {
                            return Err(invalid(format!(
                                "unknown option `{other}`; a sequence takes `start` and `step`"
                            )))
                        }
                    }
                }
            }
            Some(other) => {
                return Err(invalid(format!("the options must be a map, got {other:?}")))
            }
        }
        sequences
            .create(&seq, start, step)
            .map_err(|e| sequence_error(name, e, span))?;
        let info = sequences
            .get(&seq)
            .ok_or_else(|| invalid(format!("sequence `{seq}` vanished after it was created")))?;
        Ok(vec![row(&seq, info)])
    }

    /// `CALL drevo.indexes.secondary() YIELD enabled` reports whether this
    /// database keeps its secondary indexes (property index, value cache,
    /// full-text); `CALL drevo.indexes.setSecondary(false)` drops them and
    /// frees their memory, `setSecondary(true)` rebuilds them. The setting
    /// survives a restart. Changing it is refused in an explicit
    /// transaction.
    fn proc_secondary_indexes(
        &self,
        name: &str,
        args: &[Expression],
        span: Span,
    ) -> ExecResultT<Vec<Vec<Value>>> {
        let svc = self
            .native_semantic
            .ok_or_else(|| Self::engine_capability(name))?;
        if name == "drevo.indexes.setSecondary" {
            self.outside_transaction(name, span)?;
            let on = match self.eval(&args[0], &Bindings::new())? {
                Value::Bool(b) => b,
                other => {
                    return Err(ExecError::InvalidProcedureCall {
                        name: name.to_string(),
                        message: format!("expected true or false, got {other:?}"),
                        span,
                    })
                }
            };
            svc.set_secondary_indexes(on)?;
        }
        Ok(vec![vec![Value::Bool(svc.secondary_indexes())]])
    }

    /// `CALL drevo.tx.listPrepared() YIELD gid, preparedAt, opCount` (#556) -
    /// the prepared, unresolved two-phase-commit transactions, by ascending
    /// gid; `preparedAt` is ISO-8601 UTC.
    fn proc_tx_list_prepared(&self, span: Span) -> ExecResultT<Vec<Vec<Value>>> {
        self.outside_transaction("drevo.tx.listPrepared", span)?;
        let svc = self
            .native_semantic
            .ok_or_else(|| Self::engine_capability("drevo.tx.listPrepared"))?;
        Ok(svc
            .list_prepared()
            .into_iter()
            .map(|p| {
                vec![
                    Value::String(p.gid),
                    Value::String(iso8601_utc(p.prepared_at_ms)),
                    Value::Integer(i64::try_from(p.op_count).unwrap_or(i64::MAX)),
                ]
            })
            .collect())
    }

    /// `CALL drevo.storage.vacuum() YIELD nodeIds, relationshipIds, epoch`:
    /// the ids of deleted records become reusable, lowest first, and the id
    /// epoch goes up by one (`NativeGraph::vacuum_ids`). Runs outside a
    /// transaction, and only while no other is open or prepared.
    fn proc_storage_vacuum(&self, span: Span) -> ExecResultT<Vec<Vec<Value>>> {
        const NAME: &str = "drevo.storage.vacuum";
        self.outside_transaction(NAME, span)?;
        let svc = self
            .native_semantic
            .ok_or_else(|| Self::engine_capability(NAME))?;
        match svc.graph().vacuum_ids() {
            Ok(freed) => {
                #[cfg(feature = "http")]
                tracing::warn!(
                    node_ids = freed.node_ids,
                    relationship_ids = freed.relationship_ids,
                    epoch = freed.epoch,
                    "ids of deleted records are reused from now on: an id kept from \
                     an earlier epoch may name another record"
                );
                Ok(vec![reusable_ids_row(
                    freed.node_ids,
                    freed.relationship_ids,
                    freed.epoch,
                )])
            }
            Err(crate::native::VacuumError::ReadOnly) => {
                Err(ExecError::Storage(DrevoError::ReadOnly))
            }
            Err(crate::native::VacuumError::Core(e)) => Err(ExecError::Storage(e.into())),
            Err(e) => Err(ExecError::InvalidProcedureCall {
                name: NAME.to_string(),
                message: e.to_string(),
                span,
            }),
        }
    }

    /// `CALL drevo.storage.ids() YIELD epoch, nodeIds, relationshipIds`: the
    /// id epoch and how many freed ids are left to hand out.
    fn proc_storage_ids(&self) -> ExecResultT<Vec<Vec<Value>>> {
        let svc = self
            .native_semantic
            .ok_or_else(|| Self::engine_capability("drevo.storage.ids"))?;
        let ids = svc.graph().reusable_ids();
        let mut row = reusable_ids_row(ids.node_ids, ids.relationship_ids, ids.epoch);
        // `drevo.storage.ids` puts the epoch first.
        row.rotate_right(1);
        Ok(vec![row])
    }

    /// `CALL drevo.tx.heuristicRollback($gid) YIELD gid` (#556) - an operator
    /// rolls back an abandoned prepared transaction *heuristically*: unlike
    /// `rollbackPrepared`, the outcome is remembered, so the coordinator's late
    /// `commitPrepared` is told its decision was overridden.
    fn proc_tx_heuristic_rollback(
        &self,
        name: &str,
        args: &[Expression],
        span: Span,
    ) -> ExecResultT<Vec<Vec<Value>>> {
        self.outside_transaction(name, span)?;
        let svc = self
            .native_semantic
            .ok_or_else(|| Self::engine_capability(name))?;
        let gid = self
            .eval(&args[0], &Bindings::new())?
            .as_string(span)?
            .to_string();
        match svc.heuristic_rollback_prepared(&gid) {
            Ok(()) => Ok(vec![vec![Value::String(gid)]]),
            Err(crate::native::ResolveError::Io(msg)) => Err(ExecError::Storage(DrevoError::Io(
                std::io::Error::other(msg),
            ))),
            Err(crate::native::ResolveError::ReadOnly) => {
                Err(ExecError::Storage(DrevoError::ReadOnly))
            }
            Err(e) => Err(unresolved_prepared(name, &e, span)),
        }
    }

    /// `CALL drevo.tx.commitPrepared($gid)` / `drevo.tx.rollbackPrepared($gid)
    /// YIELD gid` (#556) - resolve a prepared transaction from any session.
    fn proc_tx_resolve(
        &self,
        name: &str,
        args: &[Expression],
        span: Span,
        commit: bool,
    ) -> ExecResultT<Vec<Vec<Value>>> {
        self.outside_transaction(name, span)?;
        let svc = self
            .native_semantic
            .ok_or_else(|| Self::engine_capability(name))?;
        let gid = self
            .eval(&args[0], &Bindings::new())?
            .as_string(span)?
            .to_string();
        let resolved = if commit {
            svc.commit_prepared(&gid)
        } else {
            svc.rollback_prepared(&gid)
        };
        match resolved {
            Ok(()) => Ok(vec![vec![Value::String(gid)]]),
            Err(crate::native::ResolveError::Io(msg)) => Err(ExecError::Storage(DrevoError::Io(
                std::io::Error::other(msg),
            ))),
            Err(crate::native::ResolveError::ReadOnly) => {
                Err(ExecError::Storage(DrevoError::ReadOnly))
            }
            Err(e) => Err(unresolved_prepared(name, &e, span)),
        }
    }

    /// `CALL drevo.semantic.info() YIELD embedder_present, model, dimension,
    /// upstream, backend` (#267, #901) - capability introspection for the
    /// server-side embedder. `backend` is `upstream` (the proxy) or `local`
    /// (a model run inside the server).
    ///
    /// One row. `embedder_present` says whether an embedder is actually
    /// installed (not merely whether the procedures exist); `model` / `dimension`
    /// let a client verify a server-side embedder is compatible with vectors it
    /// may write itself (e.g. via an external fallback embedder), failing fast on
    /// a model/dimension mismatch. `upstream` is the configured endpoint - never
    /// the API key. All but `embedder_present` are `null` when no embedder is
    /// configured.
    fn proc_semantic_info(
        &self,
        _args: &[Expression],
        _span: Span,
    ) -> ExecResultT<Vec<Vec<Value>>> {
        // Report the native serving layer's embedder capability directly.
        #[cfg(feature = "http")]
        if let Some(embedder) = self.native_embedder {
            let dimension = embedder
                .dimension()
                .or_else(|| {
                    embedder
                        .embed_query("dimension probe")
                        .ok()
                        .map(|v| v.len())
                })
                .map(|n| Value::Integer(i64::try_from(n).unwrap_or(i64::MAX)))
                .unwrap_or(Value::Null);
            return Ok(vec![vec![
                Value::Bool(true),
                embedder.model().map_or(Value::Null, Value::String),
                dimension,
                embedder.upstream().map_or(Value::Null, Value::String),
                Value::String(embedder.backend().to_string()),
            ]]);
        }
        // With no server-side embedder attached, introspection reports "absent"
        // rather than erroring - `semantic.info` needs no embedder to answer, and
        // a client uses it precisely to learn that none is configured.
        Ok(vec![vec![
            Value::Bool(false),
            Value::Null,
            Value::Null,
            Value::Null,
            Value::Null,
        ]])
    }

    /// `CALL drevo.info() YIELD version, git_sha, build_date, protocol` (#303).
    ///
    /// One row of build/version metadata so a Bolt client can learn which drevo
    /// it is talking to and assert a minimum-compatible version. Read-only, no
    /// arguments, no auth, no side effects - safe to call on connect. `version`
    /// is the running build's semver (bare, e.g. `0.0.16`, no `v`); `git_sha`
    /// and `build_date` are `null` when the build did not capture them (see
    /// [`crate::GIT_SHA`] / [`crate::BUILD_DATE`]); `protocol` is a coarse
    /// capability integer ([`crate::INFO_PROTOCOL`]) clients can gate on without
    /// parsing semver. An associated fn - it reads only compile-time constants.
    fn proc_drevo_info() -> ExecResultT<Vec<Vec<Value>>> {
        // Treat an empty override as absent → null. A release image sets
        // `ENV DREVO_GIT_SHA=""` / `DREVO_BUILD_DATE=""` as the build-arg
        // default, which `option_env!` surfaces as `Some("")` when no real
        // value is passed.
        let opt = |s: Option<&str>| match s {
            Some(s) if !s.is_empty() => Value::String(s.to_string()),
            _ => Value::Null,
        };
        Ok(vec![vec![
            Value::String(crate::VERSION.to_string()),
            opt(crate::GIT_SHA),
            opt(crate::BUILD_DATE),
            Value::Integer(crate::INFO_PROTOCOL),
        ]])
    }

    /// `CALL drevo.pagerank([config]) YIELD node, score` (RFC #307 Phase 8) -
    /// PageRank centrality over the whole graph, returned most-central-first
    /// (ties by node id) as `(node, score)` rows; edge weights are read from
    /// `Edge::weight`. The optional config map (#781) is described at
    /// [`PageRankOptions`](crate::cypher::pagerank_config::PageRankOptions);
    /// without one the defaults of `PageRankConfig::default()` apply. The
    /// config is evaluated once, before any row, like `drevo.search.hybrid`'s.
    fn proc_pagerank(&self, args: &[Expression], span: Span) -> ExecResultT<Vec<Vec<Value>>> {
        use crate::cypher::pagerank_config::{PageRankOptions, PageRankProcedure};
        let options = match args.first() {
            Some(arg) => PageRankOptions::from_value(
                &self.eval(arg, &Bindings::new())?,
                PageRankProcedure::Global,
            )
            .map_err(|message| ExecError::InvalidProcedureCall {
                name: "drevo.pagerank".to_string(),
                message,
                span,
            })?,
            None => PageRankOptions::defaults(PageRankProcedure::Global),
        };
        let graph = self.pagerank_graph(&options)?;
        // Serial: the naive parallel version is measured slower (see
        // `algorithms::pagerank_native` / benches/pagerank_bench.rs).
        let result = crate::algorithms::pagerank(&graph, &options.algorithm_config(None));
        self.pagerank_rows(options.select(result.ranked()))
    }

    /// `CALL drevo.pagerank.personalized(sourceNodes[, config]) YIELD node,
    /// score` (#781) - Personalized PageRank: the walk teleports back to
    /// `sourceNodes` (a node, a node id, or a list mixing both) instead of to
    /// a random node, so scores measure closeness to the sources. Nodes the
    /// sources cannot reach score exactly `0` and get no row. Rows come
    /// best-first, ties by node id;
    /// once per input row, so the sources may come from the row
    /// (`WITH collect(n) AS seeds CALL drevo.pagerank.personalized(seeds)`).
    fn run_personalized_pagerank(&mut self, c: &CallClause, columns: &[&str]) -> ExecResultT<()> {
        use crate::cypher::pagerank_config::{source_ids, PageRankOptions, PageRankProcedure};
        let refuse = |message: String| ExecError::InvalidProcedureCall {
            name: PERSONALIZED_PAGERANK.to_string(),
            message,
            span: c.span,
        };
        self.run_per_row(c, columns, &mut |exec, row| {
            let sources = source_ids(&exec.eval(&c.args[0], row)?).map_err(refuse)?;
            let options = match c.args.get(1) {
                Some(arg) => PageRankOptions::from_value(
                    &exec.eval(arg, row)?,
                    PageRankProcedure::Personalized,
                )
                .map_err(refuse)?,
                None => PageRankOptions::defaults(PageRankProcedure::Personalized),
            };
            for &id in &sources {
                if exec.engine().get_node(id)?.is_none() {
                    return Err(refuse(format!("sourceNodes: {id} is not a node id")));
                }
            }
            let personalization = options.personalization(sources).map_err(refuse)?;
            let graph = exec.pagerank_graph(&options)?;
            let result = crate::algorithms::pagerank(
                &graph,
                &options.algorithm_config(Some(personalization)),
            );
            // Unreachable nodes (score exactly 0) are not ranked.
            let reached = result
                .ranked()
                .into_iter()
                .filter(|&(_, s)| s > 0.0)
                .collect();
            exec.pagerank_rows(options.select(reached))
        })
    }

    /// The adjacency snapshot a PageRank call walks: every node, and the
    /// edges of `options.rel_types` (every type when empty) oriented by
    /// `options.direction`.
    fn pagerank_graph(
        &self,
        options: &crate::cypher::pagerank_config::PageRankOptions,
    ) -> ExecResultT<crate::algorithms::AdjacencyList> {
        let node_ids: Vec<u64> = self.engine().all_nodes()?.iter().map(|n| n.id).collect();
        let edges = self
            .engine()
            .all_edges()?
            .into_iter()
            .filter(|e| options.rel_types.is_empty() || options.rel_types.contains(&e.kind))
            .map(|e| (e.from_id, e.to_id, e.weight));
        let edges = crate::algorithms::oriented_edges(edges, options.direction);
        Ok(crate::algorithms::AdjacencyList::from_parts(
            node_ids, edges,
        ))
    }

    /// `(node, score)` rows for ranked node ids, skipping ids whose node is
    /// gone.
    fn pagerank_rows(&self, ranked: Vec<(u64, f64)>) -> ExecResultT<Vec<Vec<Value>>> {
        let mut rows = Vec::with_capacity(ranked.len());
        for (id, score) in ranked {
            if let Some(node) = self.engine().get_node(id)? {
                rows.push(vec![Value::Node(node_to_value(&node)), Value::Float(score)]);
            }
        }
        Ok(rows)
    }

    /// `CALL drevo.louvain() YIELD node, community` (RFC #307 Phase 8) - Louvain
    /// community detection over the whole graph. Each node is returned with its
    /// contiguously-numbered community id (nodes sharing an id are one cluster),
    /// in ascending node order. Uses the default resolution/level config; edge
    /// weights are read from `Edge::weight`.
    fn proc_louvain(&self) -> ExecResultT<Vec<Vec<Value>>> {
        let node_ids: Vec<u64> = self.engine().all_nodes()?.iter().map(|n| n.id).collect();
        let edges: Vec<(u64, u64, f32)> = self
            .engine()
            .all_edges()?
            .into_iter()
            .map(|e| (e.from_id, e.to_id, e.weight))
            .collect();
        let graph = crate::algorithms::AdjacencyList::from_parts(node_ids, edges);
        let result =
            crate::algorithms::louvain(&graph, &crate::algorithms::LouvainConfig::default());

        let mut rows = Vec::with_capacity(result.communities.len());
        for (id, community) in result.communities {
            if let Some(node) = self.engine().get_node(id)? {
                rows.push(vec![
                    Value::Node(node_to_value(&node)),
                    Value::Integer(community as i64),
                ]);
            }
        }
        Ok(rows)
    }

    /// `CALL drevo.wcc() YIELD node, component` (RFC #307 Phase 8) - weakly
    /// connected components over the whole graph. Each node is returned with its
    /// component id (nodes sharing an id are reachable from one another once
    /// edges are treated as undirected), in ascending node order. Component ids
    /// are keyed by the minimum node id per component, so they are deterministic
    /// and independent of the engine's node-enumeration order.
    fn proc_wcc(&self) -> ExecResultT<Vec<Vec<Value>>> {
        let node_ids: Vec<u64> = self.engine().all_nodes()?.iter().map(|n| n.id).collect();
        let edges: Vec<(u64, u64, f32)> = self
            .engine()
            .all_edges()?
            .into_iter()
            .map(|e| (e.from_id, e.to_id, e.weight))
            .collect();
        let graph = crate::algorithms::AdjacencyList::from_parts(node_ids, edges);
        let result = crate::algorithms::wcc(&graph);

        let mut rows = Vec::with_capacity(result.components.len());
        for (id, component) in result.components {
            if let Some(node) = self.engine().get_node(id)? {
                rows.push(vec![
                    Value::Node(node_to_value(&node)),
                    Value::Integer(component as i64),
                ]);
            }
        }
        Ok(rows)
    }

    /// `CALL drevo.scc() YIELD node, component` (RFC #307 Phase 8) - strongly
    /// connected components over the whole graph. Unlike `drevo.wcc()`, edge
    /// direction matters: two nodes share a component only if each is reachable
    /// from the other along edge direction (they lie on a common directed
    /// cycle). Each node is returned with its component id, in ascending node
    /// order; component ids are keyed by the minimum node id per component, so
    /// they are deterministic and engine-independent.
    fn proc_scc(&self) -> ExecResultT<Vec<Vec<Value>>> {
        let node_ids: Vec<u64> = self.engine().all_nodes()?.iter().map(|n| n.id).collect();
        let edges: Vec<(u64, u64, f32)> = self
            .engine()
            .all_edges()?
            .into_iter()
            .map(|e| (e.from_id, e.to_id, e.weight))
            .collect();
        let graph = crate::algorithms::AdjacencyList::from_parts(node_ids, edges);
        let result = crate::algorithms::scc(&graph);

        let mut rows = Vec::with_capacity(result.components.len());
        for (id, component) in result.components {
            if let Some(node) = self.engine().get_node(id)? {
                rows.push(vec![
                    Value::Node(node_to_value(&node)),
                    Value::Integer(component as i64),
                ]);
            }
        }
        Ok(rows)
    }

    /// `CALL drevo.triangles() YIELD node, triangles, coefficient` (RFC #307
    /// Phase 8) - triangle count and local clustering coefficient per node over
    /// the whole graph, computed on the undirected projection (edge direction
    /// and weight do not affect the counts). Each node is returned with the
    /// number of triangles through it and its local clustering coefficient in
    /// `[0.0, 1.0]` (`0.0` for degree `< 2`), in ascending node order.
    fn proc_triangles(&self) -> ExecResultT<Vec<Vec<Value>>> {
        let node_ids: Vec<u64> = self.engine().all_nodes()?.iter().map(|n| n.id).collect();
        let edges: Vec<(u64, u64, f32)> = self
            .engine()
            .all_edges()?
            .into_iter()
            .map(|e| (e.from_id, e.to_id, e.weight))
            .collect();
        let graph = crate::algorithms::AdjacencyList::from_parts(node_ids, edges);
        let result = crate::algorithms::triangles(&graph);

        let mut rows = Vec::with_capacity(result.per_node.len());
        for (id, count, coefficient) in result.per_node {
            if let Some(node) = self.engine().get_node(id)? {
                rows.push(vec![
                    Value::Node(node_to_value(&node)),
                    Value::Integer(count as i64),
                    Value::Float(coefficient),
                ]);
            }
        }
        Ok(rows)
    }

    /// `CALL drevo.betweenness() YIELD node, score` (RFC #307 Phase 8) -
    /// betweenness centrality over the whole graph via Brandes' algorithm on the
    /// directed, unweighted graph (hop count; edge weights ignored). Each node
    /// is returned with the number of shortest paths through it, most-central
    /// first (ties by ascending node id).
    fn proc_betweenness(&self) -> ExecResultT<Vec<Vec<Value>>> {
        let node_ids: Vec<u64> = self.engine().all_nodes()?.iter().map(|n| n.id).collect();
        let edges: Vec<(u64, u64, f32)> = self
            .engine()
            .all_edges()?
            .into_iter()
            .map(|e| (e.from_id, e.to_id, e.weight))
            .collect();
        let graph = crate::algorithms::AdjacencyList::from_parts(node_ids, edges);
        let result = crate::algorithms::betweenness(&graph);

        let mut rows = Vec::with_capacity(result.scores.len());
        for (id, score) in result.scores {
            if let Some(node) = self.engine().get_node(id)? {
                rows.push(vec![Value::Node(node_to_value(&node)), Value::Float(score)]);
            }
        }
        Ok(rows)
    }

    /// `CALL drevo.closeness() YIELD node, score` (RFC #307 Phase 8) - harmonic
    /// closeness centrality over the whole graph: each node's `score` is the sum
    /// of reciprocal shortest-path distances to every node it can reach along
    /// edge direction (directed, unweighted). The harmonic form stays finite on
    /// a disconnected graph. Rows are most-central first (ties by ascending node
    /// id).
    fn proc_closeness(&self) -> ExecResultT<Vec<Vec<Value>>> {
        let node_ids: Vec<u64> = self.engine().all_nodes()?.iter().map(|n| n.id).collect();
        let edges: Vec<(u64, u64, f32)> = self
            .engine()
            .all_edges()?
            .into_iter()
            .map(|e| (e.from_id, e.to_id, e.weight))
            .collect();
        let graph = crate::algorithms::AdjacencyList::from_parts(node_ids, edges);
        let result = crate::algorithms::closeness(&graph);

        let mut rows = Vec::with_capacity(result.scores.len());
        for (id, score) in result.scores {
            if let Some(node) = self.engine().get_node(id)? {
                rows.push(vec![Value::Node(node_to_value(&node)), Value::Float(score)]);
            }
        }
        Ok(rows)
    }

    /// `CALL drevo.ricciCurvature() YIELD from, to, curvature` (issue #526) -
    /// Ollivier-Ricci curvature of every undirected edge. `curvature` is
    /// negative on bridge-like edges that lie between communities (good cut
    /// candidates) and positive on edges inside dense clusters. Computed over
    /// the undirected, unweighted projection (edge direction and weight are
    /// ignored, like betweenness / closeness); each edge is returned once with
    /// `from` the smaller-id endpoint node and `to` the larger, ascending by
    /// `(from, to)`. Uses the canonical idleness `alpha = 0.5`.
    fn proc_ricci_curvature(&self) -> ExecResultT<Vec<Vec<Value>>> {
        let node_ids: Vec<u64> = self.engine().all_nodes()?.iter().map(|n| n.id).collect();
        let edges: Vec<(u64, u64, f32)> = self
            .engine()
            .all_edges()?
            .into_iter()
            .map(|e| (e.from_id, e.to_id, e.weight))
            .collect();
        let graph = crate::algorithms::AdjacencyList::from_parts(node_ids, edges);
        let result =
            crate::algorithms::ricci_curvature(&graph, &crate::algorithms::RicciConfig::default());

        let mut rows = Vec::with_capacity(result.per_edge.len());
        for edge in result.per_edge {
            let (Some(from), Some(to)) = (
                self.engine().get_node(edge.from_id)?,
                self.engine().get_node(edge.to_id)?,
            ) else {
                continue;
            };
            rows.push(vec![
                Value::Node(node_to_value(&from)),
                Value::Node(node_to_value(&to)),
                Value::Float(edge.curvature),
            ]);
        }
        Ok(rows)
    }

    /// `CALL drevo.stableMatching(proposerLabel, acceptorLabel, relType,
    /// rankProperty) YIELD proposer, acceptor, proposerRank, acceptorRank`
    /// (issue #541) - Gale-Shapley stable matching over preferences stored as
    /// edges.
    ///
    /// Proposers are the `proposerLabel` nodes, acceptors the `acceptorLabel`
    /// nodes (primary or secondary label). Each ranks the other side through
    /// its outgoing `relType` edges: a lower numeric `rankProperty` is
    /// preferred; an edge without a numeric rank comes after every ranked one,
    /// ties by node id. Only mutually listed pairs can match (see
    /// [`crate::algorithms::stable_matching`]). Each row is a matched pair,
    /// proposer-optimal, with the rank each side gave the other as stored
    /// (`null` when absent). Read-only.
    fn proc_stable_matching(
        &self,
        args: &[Expression],
        span: Span,
    ) -> ExecResultT<Vec<Vec<Value>>> {
        // Arity (4) is enforced by the upfront validation sweep.
        let empty = Bindings::new();
        let proposer_label = self.eval(&args[0], &empty)?.as_string(span)?.to_string();
        let acceptor_label = self.eval(&args[1], &empty)?.as_string(span)?.to_string();
        let rel_type = self.eval(&args[2], &empty)?.as_string(span)?.to_string();
        let rank_property = self.eval(&args[3], &empty)?.as_string(span)?.to_string();

        let mut nodes: HashMap<u64, Arc<NodeValue>> = HashMap::new();
        let mut proposers: Vec<u64> = Vec::new();
        let mut acceptors: Vec<u64> = Vec::new();
        for node in self.engine().all_nodes()? {
            let labels = node_labels_from_storage(&node);
            let is_proposer = labels.contains(&proposer_label);
            let is_acceptor = labels.contains(&acceptor_label);
            if is_proposer {
                proposers.push(node.id);
            }
            if is_acceptor {
                acceptors.push(node.id);
            }
            if is_proposer || is_acceptor {
                nodes.insert(node.id, node_to_value(&node));
            }
        }

        // Preference lists over the other side, plus the stored rank of every
        // (from, to) preference for the output.
        let mut stored_rank: HashMap<(u64, u64), Value> = HashMap::new();
        let mut preferences =
            |side: &[u64], other: &[u64]| -> ExecResultT<Vec<crate::algorithms::Preferences>> {
                let other: std::collections::HashSet<u64> = other.iter().copied().collect();
                let mut out = Vec::with_capacity(side.len());
                for &id in side {
                    let mut ranked: Vec<(f64, u64)> = Vec::new();
                    for edge in self.engine().edges_of(id, ModelDirection::Outgoing)? {
                        if edge.kind != rel_type || !other.contains(&edge.to_id) {
                            continue;
                        }
                        let rank = edge_to_value(&edge)
                            .properties
                            .get(&rank_property)
                            .cloned()
                            .unwrap_or(Value::Null);
                        let key = match rank {
                            Value::Integer(i) => i as f64,
                            Value::Float(f) if !f.is_nan() => f,
                            _ => f64::INFINITY,
                        };
                        ranked.push((key, edge.to_id));
                        stored_rank.entry((id, edge.to_id)).or_insert(rank);
                    }
                    ranked.sort_by(|a, b| a.0.total_cmp(&b.0).then(a.1.cmp(&b.1)));
                    out.push((id, ranked.into_iter().map(|(_, to)| to).collect()));
                }
                Ok(out)
            };
        let proposer_prefs = preferences(&proposers, &acceptors)?;
        let acceptor_prefs = preferences(&acceptors, &proposers)?;

        let rank_of =
            |from: u64, to: u64| stored_rank.get(&(from, to)).cloned().unwrap_or(Value::Null);
        let mut rows = Vec::new();
        for (p, a) in crate::algorithms::stable_matching(&proposer_prefs, &acceptor_prefs) {
            let (Some(proposer), Some(acceptor)) = (nodes.get(&p), nodes.get(&a)) else {
                continue;
            };
            rows.push(vec![
                Value::Node(proposer.clone()),
                Value::Node(acceptor.clone()),
                rank_of(p, a),
                rank_of(a, p),
            ]);
        }
        Ok(rows)
    }

    /// `CALL drevo.engine.status() YIELD engine, mirror_fresh, native_hits,
    /// kv_fallbacks, kv_routed, rebuild_errors` - engine-flip observability
    /// (RFC #307): which engine serves this database's Cypher, and how the
    /// native read mirror has routed queries so far. The soak signal for
    /// flipping `DREVO_ENGINE` defaults.
    ///
    /// With no mirror attached (`DREVO_ENGINE=kv`, or an embedded `Drevo`),
    /// reports `engine = "kv"` with `NULL` statistics. Deliberately **not**
    /// on the mirror's own allowlist: the call routes to the KV path, where
    /// the attached mirror's live counters are readable.
    fn proc_engine_status(&self) -> ExecResultT<Vec<Vec<Value>>> {
        // `drevo.engine.status` reported the (now-removed) KV read mirror's
        // routing counters. With the KV executor entry retired, the native
        // engine is the only engine and there is nothing to report - the
        // procedure surfaces the engine-capability error, exactly as the other
        // KV-only secondary subsystems do.
        Err(Self::engine_capability("drevo.engine.status"))
    }

    /// `CALL drevo.semantic.reindex(label, embedding_property, batch_size)
    /// YIELD scanned, embedded, skipped, remaining` (#262) - backfill embeddings
    /// for nodes that already existed when an `Auto` target was registered.
    ///
    /// Auto-embedding (#251 slice 4) only fires on create/update, so a rule
    /// registered against a populated graph leaves the pre-existing rows
    /// un-embedded and invisible to `drevo.semantic.query`. This embeds up to
    /// `batch_size` of the still-un-embedded nodes and returns counts, so a
    /// client loops until `remaining == 0`. It is idempotent (already-embedded
    /// nodes are skipped) and resumable across calls.
    ///
    /// Errors if no target is registered for `(label, embedding_property)`. A
    /// `Manual` target is a no-op (all-zero counts): manual targets are
    /// client-managed, matching the write-path rule.
    #[cfg(feature = "http")]
    fn proc_semantic_reindex(
        &self,
        args: &[Expression],
        span: Span,
    ) -> ExecResultT<Vec<Vec<Value>>> {
        self.outside_transaction("drevo.semantic.reindex", span)?;
        // Arity (3) is enforced by the upfront validation sweep.
        let empty = Bindings::new();
        let label = self.eval(&args[0], &empty)?.as_string(span)?.to_string();
        let embedding_property = self.eval(&args[1], &empty)?.as_string(span)?.to_string();
        let batch_size = self.eval_usize(&args[2], &empty)?;

        // Resolve and validate the registered target (keeps db.rs registry-free
        // and maps a missing target to a clean procedure error).
        let svc = self
            .native_semantic
            .ok_or_else(|| Self::engine_capability("drevo.semantic.reindex"))?;
        let target = svc
            .semantic_status()
            .into_iter()
            .find(|t| t.label == label && t.embedding_property == embedding_property);
        let Some(target) = target else {
            return Err(ExecError::InvalidProcedureCall {
                name: "drevo.semantic.reindex".to_string(),
                message: format!(
                    "no semantic target registered for label `{label}` with embedding property \
                     `{embedding_property}` - call drevo.semantic.register first"
                ),
                span,
            });
        };

        let report = if matches!(target.mode, IndexMode::Auto) {
            svc.semantic_reindex(
                &target.label,
                &target.text_property,
                &target.embedding_property,
                batch_size,
            )
            .map_err(|e| ExecError::InvalidProcedureCall {
                name: "drevo.semantic.reindex".to_string(),
                message: e.to_string(),
                span,
            })?
        } else {
            // Manual target - never server-embedded; report zeros.
            crate::report::SemanticReindexReport::default()
        };

        let as_int = |n: usize| Value::Integer(i64::try_from(n).unwrap_or(i64::MAX));
        Ok(vec![vec![
            as_int(report.scanned),
            as_int(report.embedded),
            as_int(report.skipped),
            as_int(report.remaining),
        ]])
    }

    /// `CALL drevo.semantic.registerRel(rel_type, text_property,
    /// embedding_property, mode)` (#266) - the relationship mirror of
    /// [`Self::proc_semantic_register`]. Registers an auto-embedding rule
    /// against a relationship *type*; matching edges are embedded on write.
    fn proc_semantic_register_rel(
        &self,
        args: &[Expression],
        span: Span,
    ) -> ExecResultT<Vec<Vec<Value>>> {
        self.outside_transaction("drevo.semantic.registerRel", span)?;
        let empty = Bindings::new();
        let rel_type = self.eval(&args[0], &empty)?.as_string(span)?.to_string();
        let text_property = self.eval(&args[1], &empty)?.as_string(span)?.to_string();
        let embedding_property = self.eval(&args[2], &empty)?.as_string(span)?.to_string();
        let mode_str = self.eval(&args[3], &empty)?.as_string(span)?.to_string();
        let mode = IndexMode::parse(&mode_str).map_err(|e| ExecError::InvalidProcedureCall {
            name: "drevo.semantic.registerRel".to_string(),
            message: e.to_string(),
            span,
        })?;
        let svc = self
            .native_semantic
            .ok_or_else(|| Self::engine_capability("drevo.semantic.registerRel"))?;
        let target = svc
            .semantic_register_rel(&rel_type, &text_property, &embedding_property, mode, None)
            .map_err(|e| match e {
                crate::semantic_index::IndexError::Save(e) => ExecError::Storage(e.into()),
                e => ExecError::InvalidProcedureCall {
                    name: "drevo.semantic.registerRel".to_string(),
                    message: e.to_string(),
                    span,
                },
            })?;
        Ok(vec![semantic_index_row(&target)])
    }

    /// `CALL drevo.semantic.queryRel(rel_type, embedding_property, text, k)
    /// YIELD rel, score` (#266) - the relationship mirror of
    /// [`Self::proc_semantic_query`]: embed the query text server-side, then
    /// rank edges of `rel_type` by cosine similarity to their
    /// `embedding_property`.
    #[cfg(feature = "http")]
    fn proc_semantic_query_rel(
        &self,
        args: &[Expression],
        span: Span,
    ) -> ExecResultT<Vec<Vec<Value>>> {
        let empty = Bindings::new();
        let rel_type = self.eval(&args[0], &empty)?.as_string(span)?.to_string();
        let property = self.eval(&args[1], &empty)?.as_string(span)?.to_string();
        let text = self.eval(&args[2], &empty)?.as_string(span)?.to_string();
        let k = self.eval_usize(&args[3], &empty)?;

        let query = self.embed_query_text("drevo.semantic.queryRel", &text, span)?;

        self.rel_vector_scan(&rel_type, &property, &query, k, span)
    }

    /// Brute-force cosine scan over **edges** of `rel_type` (#266) - the edge
    /// analogue of [`Self::vector_scan`]. Emits `(rel, score)` rows. Serves
    /// `drevo.semantic.queryRel` and `db.index.vector.queryRelationships`.
    fn rel_vector_scan(
        &self,
        rel_type: &str,
        property: &str,
        query: &[f32],
        k: usize,
        span: Span,
    ) -> ExecResultT<Vec<Vec<Value>>> {
        let mut scored: Vec<(f32, Arc<RelationshipValue>)> = Vec::new();
        for edge in self.engine().all_edges()? {
            if edge.kind != rel_type {
                continue;
            }
            let rv = edge_to_value(&edge);
            let Some(embedding_val) = rv.properties.get(property) else {
                continue;
            };
            let Ok(embedding) =
                similar_operand(embedding_val, "drevo.semantic.queryRel", "embedding", span)
            else {
                continue;
            };
            let Ok(score) = cosine_similarity(&embedding, query) else {
                continue;
            };
            scored.push((score, rv));
        }
        scored.sort_by(|a, b| {
            b.0.partial_cmp(&a.0)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| a.1.id.cmp(&b.1.id))
        });
        scored.truncate(k);
        Ok(scored
            .into_iter()
            .map(|(score, rv)| vec![Value::Relationship(rv), Value::Float(f64::from(score))])
            .collect())
    }

    /// `CALL drevo.semantic.reindexRel(rel_type, embedding_property, batch_size)
    /// YIELD scanned, embedded, skipped, remaining` (#266) - the relationship
    /// mirror of [`Self::proc_semantic_reindex`]. Backfills existing edges.
    #[cfg(feature = "http")]
    fn proc_semantic_reindex_rel(
        &self,
        args: &[Expression],
        span: Span,
    ) -> ExecResultT<Vec<Vec<Value>>> {
        self.outside_transaction("drevo.semantic.reindexRel", span)?;
        let empty = Bindings::new();
        let rel_type = self.eval(&args[0], &empty)?.as_string(span)?.to_string();
        let embedding_property = self.eval(&args[1], &empty)?.as_string(span)?.to_string();
        let batch_size = self.eval_usize(&args[2], &empty)?;

        let svc = self
            .native_semantic
            .ok_or_else(|| Self::engine_capability("drevo.semantic.reindexRel"))?;
        let details = svc.semantic_status_detailed();
        let target = details.into_iter().find(|s| {
            s.target_kind == "relationship"
                && s.index.label == rel_type
                && s.index.embedding_property == embedding_property
        });
        let Some(status) = target else {
            return Err(ExecError::InvalidProcedureCall {
                name: "drevo.semantic.reindexRel".to_string(),
                message: format!(
                    "no semantic relationship target registered for type `{rel_type}` with \
                     embedding property `{embedding_property}` - call \
                     drevo.semantic.registerRel first"
                ),
                span,
            });
        };

        let report = if matches!(status.index.mode, IndexMode::Auto) {
            svc.semantic_reindex_rel(
                &status.index.label,
                &status.index.text_property,
                &status.index.embedding_property,
                batch_size,
            )
            .map_err(|e| ExecError::InvalidProcedureCall {
                name: "drevo.semantic.reindexRel".to_string(),
                message: e.to_string(),
                span,
            })?
        } else {
            crate::report::SemanticReindexReport::default()
        };

        let as_int = |n: usize| Value::Integer(i64::try_from(n).unwrap_or(i64::MAX));
        Ok(vec![vec![
            as_int(report.scanned),
            as_int(report.embedded),
            as_int(report.skipped),
            as_int(report.remaining),
        ]])
    }

    /// `CALL fts.search(query, k[, config]) YIELD node, score` (issue #208) - the top-`k`
    /// nodes matching `query` in the BM25 full-text index (task `00131`),
    /// ranked by relevance.
    ///
    /// Emits `(node, score)` rows so a Bolt/Cypher client gets scored
    /// full-text hits without client-side re-ranking, mirroring
    /// `drevo.vector.query` for the vector side:
    ///
    /// ```text
    /// CALL fts.search('anxious thoughts about work', 25) YIELD node, score
    /// WHERE node.group_id = $group_id
    /// RETURN node, score ORDER BY score DESC
    /// ```
    ///
    /// The score is the Okapi BM25 relevance already implemented in
    /// `search_fts`. As with `drevo.vector.query`, `k` is applied before any
    /// post-`YIELD WHERE`, and the arguments are evaluated with no row
    /// ([`Self::run_call`] hands over the ones that read the row).
    fn proc_fts_search(&self, args: &[Expression], span: Span) -> ExecResultT<Vec<Vec<Value>>> {
        // Arity (2) is already enforced by the upfront validation sweep.
        let empty = Bindings::new();
        let query = self.eval(&args[0], &empty)?;
        let query = query.as_string(span)?.to_string();
        let k = self.eval_usize(&args[1], &empty)?;

        // Answer from the change-feed-fed full-text index, nodes ranked by
        // descending BM25 score, completed with the transaction's own writes
        // (see `full_text_nodes`).
        let mode = self.full_text_config("fts.search", args.get(2), span)?;
        let hits = self.full_text_nodes("fts.search", &query, k, mode)?;
        let mut rows = Vec::new();
        for (id, score) in hits {
            if let Some(node) = self.engine().get_node(id)? {
                rows.push(vec![
                    Value::Node(node_to_value(&node)),
                    Value::Float(f64::from(score)),
                ]);
            }
        }
        Ok(rows)
    }

    /// `CALL drevo.text.fuzzy(indexName, query, maxEdits) YIELD node, distance`
    /// (issue #593): every node the text index `indexName` covers whose string
    /// is within `maxEdits` Levenshtein edits of `query`, nearest first (ties by
    /// node id). The index's trigrams pick the candidates and each is checked
    /// with the exact distance. Once this statement has written, the index may
    /// be stale, so the candidates come from a scan instead; the answer is the
    /// same either way.
    fn proc_text_fuzzy(&self, args: &[Expression], span: Span) -> ExecResultT<Vec<Vec<Value>>> {
        const PROC: &str = "drevo.text.fuzzy";
        let empty = Bindings::new();
        let name = self.eval(&args[0], &empty)?.as_string(span)?.to_string();
        let query = self.eval(&args[1], &empty)?.as_string(span)?.to_string();
        let max_edits = self.eval_usize(&args[2], &empty)?;
        let svc = self
            .native_semantic
            .ok_or_else(|| Self::engine_capability(PROC))?;
        let index = svc
            .path_index_list()
            .into_iter()
            .find(|i| i.name == name && i.kind == crate::path_index_registry::IndexKind::Text)
            .ok_or_else(|| ExecError::InvalidProcedureCall {
                name: PROC.to_string(),
                message: format!("no text index named `{name}`"),
                span,
            })?;
        let path: Vec<String> = index
            .paths
            .first()
            .map(|p| p.segments().to_vec())
            .unwrap_or_default();
        let label = index.label.as_deref();
        let indexed = self
            .native_texts
            .filter(|_| !self.statement_has_written())
            .and_then(|texts| texts.fuzzy_candidates(label, &path, &query, max_edits));
        let candidates: Vec<Arc<Node>> = match indexed {
            Some(ids) => {
                let mut nodes = Vec::with_capacity(ids.len());
                for id in ids {
                    if let Some(node) = self.engine().get_node(id)? {
                        nodes.push(node);
                    }
                }
                self.with_tx_written(nodes, false)?
            }
            None => self.engine().all_nodes()?,
        };
        let mut hits: Vec<(usize, Arc<Node>)> = Vec::new();
        for node in candidates {
            deadline::tick()?;
            if let Some(l) = label {
                if node.kind != l && !secondary_labels(&node).iter().any(|s| s == l) {
                    continue;
                }
            }
            let Some(text) = crate::native_text_index::text_at(&node, &path) else {
                continue;
            };
            if let Some(d) = crate::levenshtein::distance_within(text, &query, max_edits) {
                hits.push((d, node));
            }
        }
        hits.sort_by_key(|(d, node)| (*d, node.id));
        Ok(hits
            .into_iter()
            .map(|(d, node)| {
                vec![
                    Value::Node(node_to_value(&node)),
                    Value::Integer(i64::try_from(d).unwrap_or(i64::MAX)),
                ]
            })
            .collect())
    }

    /// `CALL fts.searchRelationships(query, k[, config]) YIELD rel, score` (#227-B) - the
    /// top-`k` relationships whose string properties best match `query`, ranked
    /// by BM25. The edge companion of [`Self::proc_fts_search`].
    fn proc_fts_search_relationships(
        &self,
        args: &[Expression],
        span: Span,
    ) -> ExecResultT<Vec<Vec<Value>>> {
        let empty = Bindings::new();
        let query = self.eval(&args[0], &empty)?;
        let query = query.as_string(span)?.to_string();
        let k = self.eval_usize(&args[1], &empty)?;

        // Answer from the relationship full-text index, edges ranked by
        // descending BM25 score, completed with the transaction's own writes
        // as for `fts.search`.
        let mode = self.full_text_config("fts.searchRelationships", args.get(2), span)?;
        let hits = self.full_text_relationships("fts.searchRelationships", &query, k, mode)?;
        let mut rows = Vec::new();
        for (id, score) in hits {
            if let Some(edge) = self.engine().get_edge(id)? {
                rows.push(vec![
                    Value::Relationship(edge_to_value(&edge)),
                    Value::Float(f64::from(score)),
                ]);
            }
        }
        Ok(rows)
    }

    /// `CALL drevo.search.hybrid(query, label, embeddingProperty, k[, config])
    /// YIELD node, score, ftsRank, vectorRank, mode, rerankScore` (issue #780) and its
    /// relationship twin `drevo.search.hybridRelationships(query, type, …)
    /// YIELD rel, …`: the BM25 ranking of `fts.search` and the cosine ranking
    /// of `drevo.semantic.query`, each `candidates` deep, fused with
    /// Reciprocal Rank Fusion ([`crate::cypher::hybrid::rrf_fuse`]); the
    /// top-`k` fused rows come back, `k` applied before any `YIELD … WHERE`.
    ///
    /// The `mode` column is the mode that ran: `'auto'` runs both legs when a
    /// label/type is given and an embedder is installed, else BM25 only - and
    /// also BM25 only, with a warning, when that embedder fails on the query.
    fn proc_search_hybrid(
        &self,
        name: &str,
        items: HybridItems,
        args: &[Expression],
        span: Span,
    ) -> ExecResultT<Vec<Vec<Value>>> {
        use crate::cypher::hybrid::{parse_k, HybridConfig};
        // Arity (4 or 5) is enforced by the upfront validation sweep.
        let refuse = |message: String| ExecError::InvalidProcedureCall {
            name: name.to_string(),
            message,
            span,
        };
        let empty = Bindings::new();
        let target_arg = items.target();
        let query = match self.eval(&args[0], &empty)? {
            Value::String(q) => q,
            other => {
                return Err(refuse(format!(
                    "query must be a string, got {}",
                    other.type_name()
                )))
            }
        };
        let target = match self.eval(&args[1], &empty)? {
            Value::Null => None,
            Value::String(t) => Some(t),
            other => {
                return Err(refuse(format!(
                    "{target_arg} must be a string or null, got {}",
                    other.type_name()
                )))
            }
        };
        let property = match self.eval(&args[2], &empty)? {
            Value::String(p) => p,
            other => {
                return Err(refuse(format!(
                    "embeddingProperty must be a string, got {}",
                    other.type_name()
                )))
            }
        };
        let k = parse_k(&self.eval(&args[3], &empty)?).map_err(refuse)?;
        let config = match args.get(4) {
            Some(arg) => HybridConfig::from_value(&self.eval(arg, &empty)?).map_err(refuse)?,
            None => HybridConfig::default(),
        };
        let (hits, mode) = self.hybrid_hits(
            name,
            items,
            &query,
            target.as_deref(),
            &property,
            k,
            &config,
            span,
        )?;
        let rank = |r: Option<usize>| {
            r.map_or(Value::Null, |r| {
                Value::Integer(i64::try_from(r).unwrap_or(i64::MAX))
            })
        };
        Ok(hits
            .into_iter()
            .map(|(item, f)| {
                vec![
                    item,
                    Value::Float(f.score),
                    rank(f.fts_rank),
                    rank(f.vector_rank),
                    Value::String(mode.as_str().to_string()),
                    f.rerank_score.map_or(Value::Null, Value::Float),
                ]
            })
            .collect())
    }

    /// The top-`k` fused hits of a hybrid search for `query` - each item
    /// (a node or relationship, as stored) with its fused ranks - and the
    /// mode that ran. `target` is the label / relationship type whose
    /// `property` embeddings the vector leg ranks; `name` is the procedure
    /// errors are reported for.
    #[allow(clippy::too_many_arguments)]
    fn hybrid_hits(
        &self,
        name: &str,
        items: HybridItems,
        query: &str,
        target: Option<&str>,
        property: &str,
        k: usize,
        config: &crate::cypher::hybrid::HybridConfig,
        span: Span,
    ) -> ExecResultT<(HybridHits, crate::cypher::hybrid::HybridMode)> {
        use crate::cypher::hybrid::{resolve_mode, rrf_fuse, HybridMode, Leg, ModeUnavailable};
        let target_arg = items.target();
        let has_embedder = self.native_embedder.is_some();
        let unavailable = |e: ModeUnavailable| {
            match e {
            ModeUnavailable::NoVectorTarget => ExecError::InvalidProcedureCall {
                name: name.to_string(),
                message: format!(
                    "mode '{}' needs a {target_arg} to rank by embedding; pass one or use mode 'fts'",
                    config.mode.as_str()
                ),
                span,
            },
            ModeUnavailable::NoEmbedder => Self::engine_capability(HYBRID_EMBEDDING),
        }
        };
        let mut mode =
            resolve_mode(config.mode, target.is_some(), has_embedder).map_err(unavailable)?;
        if config.mode == HybridMode::Auto && !has_embedder {
            log_hybrid_without_embedder();
        }

        // Embed first: in mode 'auto' an embedder that fails leaves BM25 alone.
        let query_vector = match mode {
            HybridMode::Hybrid | HybridMode::Vector => {
                match self.hybrid_query_vector(name, query, span) {
                    Ok(vector) => Some(vector),
                    Err(e) if config.mode == HybridMode::Auto => {
                        log_hybrid_embedder_failure(&e);
                        mode = HybridMode::Fts;
                        None
                    }
                    Err(e) => return Err(e),
                }
            }
            HybridMode::Auto | HybridMode::Fts => None,
        };

        let depth = config.depth(k);
        let mut found: HashMap<u64, Value> = HashMap::new();
        let fts_ids = if mode == HybridMode::Vector {
            Vec::new()
        } else {
            self.hybrid_fts_leg(
                items,
                query,
                depth,
                config.fts_match,
                config.fts_filter.as_deref(),
                &mut found,
            )?
        };
        let vector_ids = match (target, &query_vector) {
            (Some(target), Some(vector)) => {
                let rows = match items {
                    HybridItems::Nodes => {
                        self.vector_scan(target, property, vector, depth, span)?
                    }
                    HybridItems::Relationships => {
                        self.rel_vector_scan(target, property, vector, depth, span)?
                    }
                };
                let mut ids = Vec::with_capacity(rows.len());
                for row in rows {
                    let Some(item) = row.into_iter().next() else {
                        continue;
                    };
                    let id = match &item {
                        Value::Node(n) => n.id,
                        Value::Relationship(r) => r.id,
                        _ => continue,
                    };
                    ids.push(id);
                    found.entry(id).or_insert(item);
                }
                ids
            }
            _ => Vec::new(),
        };

        let mut fused = rrf_fuse(
            &[(Leg::Fts, &fts_ids[..]), (Leg::Vector, &vector_ids[..])],
            config.rrf_k,
            config.weights,
        );
        if let Some(rerank) = &config.rerank {
            fused = self.hybrid_rerank(
                name,
                items,
                query,
                (target, property),
                fused,
                &found,
                rerank,
                k,
                span,
            )?;
        }
        let hits = fused
            .into_iter()
            .filter_map(|f| Some((found.remove(&f.id)?, f)))
            .take(k)
            .collect();
        Ok((hits, mode))
    }

    /// The fused candidates of a hybrid search reordered by the server's
    /// reranker (#900): the question and the text of each of the top
    /// `rerank.top(k)` candidates are scored, and
    /// [`crate::rerank::rerank_fused`] reorders them. The text is the
    /// `rerank.property` of the item when named, else the text property of
    /// the semantic target whose vectors the search ranks (`target`,
    /// `property`), else - for a node - its title and body. A candidate
    /// without text is not sent.
    #[allow(clippy::too_many_arguments)]
    fn hybrid_rerank(
        &self,
        name: &str,
        items: HybridItems,
        query: &str,
        (target, property): (Option<&str>, &str),
        fused: Vec<crate::cypher::hybrid::Fused<u64>>,
        found: &HashMap<u64, Value>,
        rerank: &crate::cypher::hybrid::RerankConfig,
        k: usize,
        span: Span,
    ) -> ExecResultT<Vec<crate::cypher::hybrid::Fused<u64>>> {
        let refuse = |message: String| ExecError::InvalidProcedureCall {
            name: name.to_string(),
            message,
            span,
        };
        let Some(reranker) = self.native_reranker else {
            return Err(refuse(format!(
                "rerank needs a reranker model, and this server has no reranker: {}; or leave \
                 rerank out",
                crate::rerank::RERANK_SETUP
            )));
        };
        let text_property = rerank
            .property
            .clone()
            .or_else(|| self.semantic_text_property(items, target?, property));
        let top = rerank.top(k).min(fused.len());
        let texts: Vec<Option<String>> = fused[..top]
            .iter()
            .map(|f| {
                let properties = match found.get(&f.id)? {
                    Value::Node(n) => &n.properties,
                    Value::Relationship(r) => &r.properties,
                    _ => return None,
                };
                rerank_text(properties, text_property.as_deref(), items)
            })
            .collect();
        let sent: Vec<&str> = texts.iter().flatten().map(String::as_str).collect();
        let scores = if sent.is_empty() {
            Vec::new()
        } else {
            let scores = reranker
                .rerank(query, &sent)
                .map_err(|e| refuse(e.to_string()))?;
            if scores.len() != sent.len() {
                return Err(refuse(
                    crate::rerank::RerankError(format!(
                        "it returned {} scores for {} texts",
                        scores.len(),
                        sent.len()
                    ))
                    .to_string(),
                ));
            }
            scores
        };
        deadline::check()?;
        let mut scores = scores.into_iter();
        let per_candidate: Vec<Option<f32>> = texts
            .iter()
            .map(|text| text.as_ref().and_then(|_| scores.next()))
            .collect();
        Ok(crate::rerank::rerank_fused(fused, &per_candidate))
    }

    /// The text property of the semantic target registered for `target`
    /// (a label, or a relationship type) with vectors in `property`.
    fn semantic_text_property(
        &self,
        items: HybridItems,
        target: &str,
        property: &str,
    ) -> Option<String> {
        let svc = self.native_semantic?;
        let targets = match items {
            HybridItems::Nodes => svc.semantic_status(),
            HybridItems::Relationships => svc.semantic_status_rel(),
        };
        targets
            .into_iter()
            .find(|t| t.label == target && t.embedding_property == property)
            .map(|t| t.text_property)
    }

    /// The BM25 leg of a hybrid search: the ids of the best `depth` matches
    /// of `query`, best first, restricted to `filter` (a label, or a
    /// relationship type) when given. Each matched item is recorded in
    /// `found`.
    fn hybrid_fts_leg(
        &self,
        items: HybridItems,
        query: &str,
        depth: usize,
        mode: FtsMatch,
        filter: Option<&str>,
        found: &mut HashMap<u64, Value>,
    ) -> ExecResultT<Vec<u64>> {
        // A filtered leg ranks every match, then keeps the first `depth` that
        // pass the filter.
        let limit = if filter.is_some() { usize::MAX } else { depth };
        let mut ids = Vec::new();
        match items {
            HybridItems::Nodes => {
                for (id, _) in self.full_text_nodes("fts.search", query, limit, mode)? {
                    if ids.len() == depth {
                        break;
                    }
                    let Some(node) = self.engine().get_node(id)? else {
                        continue;
                    };
                    if let Some(label) = filter {
                        if !node_labels_from_storage(&node).iter().any(|l| l == label) {
                            continue;
                        }
                    }
                    ids.push(id);
                    found.insert(id, Value::Node(node_to_value(&node)));
                }
            }
            HybridItems::Relationships => {
                for (id, _) in
                    self.full_text_relationships("fts.searchRelationships", query, limit, mode)?
                {
                    if ids.len() == depth {
                        break;
                    }
                    let Some(edge) = self.engine().get_edge(id)? else {
                        continue;
                    };
                    if filter.is_some_and(|kind| edge.kind != kind) {
                        continue;
                    }
                    ids.push(id);
                    found.insert(id, Value::Relationship(edge_to_value(&edge)));
                }
            }
        }
        Ok(ids)
    }

    /// The query text embedded server-side for a hybrid search's vector leg;
    /// the vector of the question last embedded is reused.
    #[cfg(feature = "http")]
    fn hybrid_query_vector(&self, name: &str, text: &str, span: Span) -> ExecResultT<Vec<f32>> {
        if let Some((question, vector)) = self.rag_question_vector.borrow().as_ref() {
            if question == text {
                return Ok(vector.clone());
            }
        }
        let vector = self.embed_query_text(name, text, span)?;
        *self.rag_question_vector.borrow_mut() = Some((text.to_string(), vector.clone()));
        Ok(vector)
    }

    /// Without the `http` feature there is no embedder, so no vector leg.
    #[cfg(not(feature = "http"))]
    fn hybrid_query_vector(&self, _name: &str, _text: &str, _span: Span) -> ExecResultT<Vec<f32>> {
        Err(Self::engine_capability(HYBRID_EMBEDDING))
    }

    /// `CALL drevo.rag.retrieve(query[, config]) YIELD node, seedScore,
    /// distance, pprScore, rank, via, truncated, scope, decider` - the nodes that
    /// answer `query`, best first: the seeds of a hybrid search, then the
    /// nodes within `hops` of them in the config's `rank` order
    /// ([`crate::rag`]); or, in the global scope, the best-matching
    /// communities and then their members ([`Self::rag_scoped`]).
    /// `seedScore` is set on seeds, `pprScore` when ranked by `'ppr'` (a
    /// member's in-community rank in the global scope), `rank` counts from
    /// 1, `scope` is the scope that ran and `decider` what picked it under
    /// `scope: 'auto'` (`null` for a named scope). No seeds give no rows.
    fn proc_rag_retrieve(&self, args: &[Expression], span: Span) -> ExecResultT<Vec<Vec<Value>>> {
        let (query, config) = self.rag_args(RAG_RETRIEVE, args, span)?;
        let RagScoped {
            subgraph,
            scope,
            decider,
            ..
        } = self.rag_scoped(RAG_RETRIEVE, &query, &config, span)?;
        let int = |n: usize| Value::Integer(i64::try_from(n).unwrap_or(i64::MAX));
        let truncated = Value::Bool(subgraph.truncated);
        let scope = Value::String(scope.as_str().to_string());
        let decider = decider_value(decider);
        Ok(subgraph
            .nodes
            .into_iter()
            .enumerate()
            .map(|(i, n)| {
                vec![
                    Value::Node(n.node),
                    n.seed_score.map_or(Value::Null, Value::Float),
                    int(n.distance),
                    n.ppr_score.map_or(Value::Null, Value::Float),
                    int(i + 1),
                    n.via.as_ref().map_or(Value::Null, via_value),
                    truncated.clone(),
                    scope.clone(),
                    decider.clone(),
                ]
            })
            .collect())
    }

    /// `CALL drevo.rag.context(query[, config]) YIELD text, tokens, format,
    /// nodeIds, relIds, truncated, mode, traceId, scope` - the nodes of
    /// `drevo.rag.retrieve` and the relationships between them written as
    /// one text within the config's `tokenBudget`
    /// ([`crate::rag::serialize::render`]). Always one row: no seeds give an
    /// empty text. `truncated` is set when the expansion hit its node cap or
    /// a node did not fit the budget; `mode` is the search mode that ran.
    /// With a `session` or `trace: true` the call records a `:ContextTrace`
    /// ([`Self::rag_record_trace`]) and `traceId` is its id; else `null`.
    fn proc_rag_context(
        &mut self,
        args: &[Expression],
        span: Span,
    ) -> ExecResultT<Vec<Vec<Value>>> {
        let (query, config) = self.rag_args(RAG_CONTEXT, args, span)?;
        let started = std::time::Instant::now();
        let built = self.rag_build(RAG_CONTEXT, &query, &config, span)?;
        let duration = started.elapsed();
        let trace_id = if config.session.is_some() || config.trace {
            Value::String(self.rag_record_trace(&query, &config, &built, duration, span)?)
        } else {
            Value::Null
        };
        let int = |n: u64| Value::Integer(i64::try_from(n).unwrap_or(i64::MAX));
        let ids = |ids: &[u64]| Value::List(ids.iter().copied().map(int).collect());
        let rendered = &built.rendered;
        Ok(vec![vec![
            Value::String(rendered.text.clone()),
            Value::Integer(i64::try_from(rendered.tokens).unwrap_or(i64::MAX)),
            Value::String(config.render.format.as_str().to_string()),
            ids(&rendered.node_ids),
            ids(&rendered.rel_ids),
            Value::Bool(built.truncated()),
            Value::String(built.mode.as_str().to_string()),
            trace_id,
            Value::String(built.scope.as_str().to_string()),
            decider_value(built.decider),
        ]])
    }

    /// The graph-RAG pipeline and the text it writes: stages 1-5 of
    /// [`crate::rag`].
    fn rag_build(
        &self,
        name: &str,
        query: &str,
        config: &crate::rag::config::RagConfig,
        span: Span,
    ) -> ExecResultT<RagBuilt> {
        let RagScoped {
            subgraph,
            mode,
            cut,
            scope,
            decider,
        } = self.rag_scoped(name, query, config, span)?;
        let rendered = if scope == crate::rag::config::Scope::Global {
            let view = crate::community::display_subgraph(&subgraph);
            crate::rag::serialize::render(&view, &config.render)
        } else {
            crate::rag::serialize::render(&subgraph, &config.render)
        };
        deadline::check()?;
        Ok(RagBuilt {
            subgraph,
            mode,
            rendered,
            cut,
            scope,
            decider,
        })
    }

    /// Record a `:ContextTrace` of `built` through the regular `CREATE` path
    /// (privileges, triggers, auto-embed and the log apply): the call's
    /// question, settings, counts and text; `INCLUDED` edges to the nodes
    /// written, `SKIPPED` edges to those left out, and `INITIATED_BY` to the
    /// session's newest `:Message`. Returns the trace's `id`.
    fn rag_record_trace(
        &mut self,
        query: &str,
        config: &crate::rag::config::RagConfig,
        built: &RagBuilt,
        duration: std::time::Duration,
        span: Span,
    ) -> ExecResultT<String> {
        use crate::rag::trace;
        let int = |n: usize| Value::Integer(i64::try_from(n).unwrap_or(i64::MAX));
        let text = |s: &str| Value::String(s.to_string());
        let float = |f: Option<f64>| f.map_or(Value::Null, Value::Float);
        let anchor = match &config.session {
            Some(session) => self.memory_latest_message(session)?,
            None => None,
        };
        let id = uuid::Uuid::new_v4().to_string();
        let rendered = &built.rendered;
        let seeds = built
            .subgraph
            .nodes
            .iter()
            .filter(|n| n.seed_score.is_some())
            .count();
        let node = self.memory_create_node(
            &[trace::TRACE_LABEL],
            vec![
                ("id", text(&id)),
                (
                    "session",
                    config.session.as_deref().map_or(Value::Null, text),
                ),
                ("query", text(query)),
                ("created_at", now_text()),
                ("format", text(config.render.format.as_str())),
                ("tokenizer", text(config.render.tokenizer.as_str())),
                ("tokens", int(rendered.tokens)),
                ("tokenBudget", int(config.render.token_budget)),
                ("truncated", Value::Bool(built.truncated())),
                ("mode", text(built.mode.as_str())),
                ("scope", text(built.scope.as_str())),
                ("decider", decider_value(built.decider)),
                ("hops", int(config.expand.hops)),
                ("rank", text(config.rank.as_str())),
                ("seedCount", int(seeds)),
                ("nodeCount", int(rendered.node_ids.len())),
                ("relCount", int(rendered.rel_ids.len())),
                (
                    "durationMs",
                    Value::Integer(i64::try_from(duration.as_millis()).unwrap_or(i64::MAX)),
                ),
                ("config", Value::String(config.to_json())),
                ("text", text(&rendered.text)),
            ],
            span,
        )?;
        for entry in trace::entries(&built.subgraph, rendered, built.cut.as_ref()) {
            let (rel_type, props) = match entry.skipped {
                None => (
                    trace::INCLUDED,
                    vec![
                        ("rank", int(entry.rank)),
                        ("distance", int(entry.distance)),
                        ("seedScore", float(entry.seed_score)),
                        ("pprScore", float(entry.ppr_score)),
                        ("tokens", int(entry.tokens)),
                    ],
                ),
                Some(reason) => (
                    trace::SKIPPED,
                    vec![("rank", int(entry.rank)), ("reason", text(reason.as_str()))],
                ),
            };
            self.memory_link(&node, rel_type, &entry.node, props, span)?;
        }
        if let Some((_, message)) = anchor {
            self.memory_link(&node, "INITIATED_BY", &message, Vec::new(), span)?;
        }
        Ok(id)
    }

    /// Every `:ContextTrace` the signed-in user may see.
    fn rag_trace_nodes(&self) -> ExecResultT<Vec<Arc<NodeValue>>> {
        let label = crate::rag::trace::TRACE_LABEL;
        let mut out = Vec::new();
        for node in self.engine().all_nodes()? {
            if !node_labels_from_storage(&node).iter().any(|l| l == label) {
                continue;
            }
            if let Some(nv) = self.seen_node(&node) {
                out.push(nv);
            }
        }
        Ok(out)
    }

    /// The trace named by the one `traceId` argument of `name`.
    fn rag_trace(
        &self,
        name: &str,
        args: &[Expression],
        span: Span,
    ) -> ExecResultT<(String, Arc<NodeValue>)> {
        let refuse = |message: String| ExecError::InvalidProcedureCall {
            name: name.to_string(),
            message,
            span,
        };
        // Arity (1) is enforced by the upfront validation sweep.
        let id = match self.eval(&args[0], &Bindings::new())? {
            Value::String(id) => id,
            other => {
                return Err(refuse(format!(
                    "traceId must be a string, got {}",
                    other.type_name()
                )))
            }
        };
        let found = self
            .rag_trace_nodes()?
            .into_iter()
            .find(|t| matches!(t.properties.get("id"), Some(Value::String(tid)) if *tid == id));
        match found {
            Some(trace) => Ok((id, trace)),
            None => Err(refuse(format!("no context trace with id `{id}`"))),
        }
    }

    /// `CALL drevo.rag.traces(session, limit) YIELD trace` - the newest
    /// `limit` context traces of `session` (`null`: of every session),
    /// newest first.
    fn proc_rag_traces(&self, args: &[Expression], span: Span) -> ExecResultT<Vec<Vec<Value>>> {
        let refuse = |message: String| ExecError::InvalidProcedureCall {
            name: RAG_TRACES.to_string(),
            message,
            span,
        };
        // Arity (2) is enforced by the upfront validation sweep.
        let empty = Bindings::new();
        let session = match self.eval(&args[0], &empty)? {
            Value::Null => None,
            Value::String(s) => Some(s),
            other => {
                return Err(refuse(format!(
                    "session must be a string or null, got {}",
                    other.type_name()
                )))
            }
        };
        let limit = match self.eval(&args[1], &empty)? {
            Value::Integer(n) if n >= 0 => usize::try_from(n).unwrap_or(usize::MAX),
            Value::Integer(n) => {
                return Err(refuse(format!("limit must be an integer ≥ 0, got {n}")))
            }
            other => {
                return Err(refuse(format!(
                    "limit must be an integer ≥ 0, got {}",
                    other.type_name()
                )))
            }
        };
        let mut traces = self.rag_trace_nodes()?;
        if let Some(session) = &session {
            traces.retain(
                |t| matches!(t.properties.get("session"), Some(Value::String(s)) if s == session),
            );
        }
        let created = |t: &NodeValue| match t.properties.get("created_at") {
            Some(Value::String(s)) => s.clone(),
            _ => String::new(),
        };
        traces.sort_by(|a, b| created(b).cmp(&created(a)).then(b.id.cmp(&a.id)));
        traces.truncate(limit);
        Ok(traces.into_iter().map(|t| vec![Value::Node(t)]).collect())
    }

    /// `CALL drevo.rag.explain(traceId) YIELD node, status, rank, distance,
    /// seedScore, pprScore, tokens, reason` - the nodes of a context trace by
    /// rank: `status` `'included'` with what ranked the node and its tokens,
    /// or `'skipped'` with the `reason`.
    fn proc_rag_explain(&self, args: &[Expression], span: Span) -> ExecResultT<Vec<Vec<Value>>> {
        let (_, trace) = self.rag_trace(RAG_EXPLAIN, args, span)?;
        let get = |props: &BTreeMap<String, Value>, key: &str| {
            props.get(key).cloned().unwrap_or(Value::Null)
        };
        let mut rows: Vec<(i64, u64, Vec<Value>)> = Vec::new();
        for edge in self
            .engine()
            .edges_of(trace.id, ModelDirection::Outgoing)?
            .iter()
        {
            let included = edge.kind == crate::rag::trace::INCLUDED;
            if !(included || edge.kind == crate::rag::trace::SKIPPED)
                || !self.edge_traversable(edge)
            {
                continue;
            }
            let Some(node) = self.engine().get_node(edge.to_id)? else {
                continue;
            };
            let Some(node) = self.seen_node(&node) else {
                continue;
            };
            let rel = edge_to_value(edge);
            let props = &rel.properties;
            let rank = get(props, "rank");
            let order = match rank {
                Value::Integer(r) => r,
                _ => i64::MAX,
            };
            let row = if included {
                vec![
                    Value::Node(Arc::clone(&node)),
                    Value::String("included".to_string()),
                    rank,
                    get(props, "distance"),
                    get(props, "seedScore"),
                    get(props, "pprScore"),
                    get(props, "tokens"),
                    Value::Null,
                ]
            } else {
                vec![
                    Value::Node(Arc::clone(&node)),
                    Value::String("skipped".to_string()),
                    rank,
                    Value::Null,
                    Value::Null,
                    Value::Null,
                    Value::Null,
                    get(props, "reason"),
                ]
            };
            rows.push((order, edge.id, row));
        }
        rows.sort_by_key(|(order, id, _)| (*order, *id));
        Ok(rows.into_iter().map(|(_, _, row)| row).collect())
    }

    /// `CALL drevo.rag.replay(traceId) YIELD text, tokens, changed` - the
    /// trace's question run again with its stored config on the graph as it
    /// is now; `changed` when the text differs from the recorded one. It
    /// records no trace.
    fn proc_rag_replay(&self, args: &[Expression], span: Span) -> ExecResultT<Vec<Vec<Value>>> {
        let (id, trace) = self.rag_trace(RAG_REPLAY, args, span)?;
        let refuse = |message: String| ExecError::InvalidProcedureCall {
            name: RAG_REPLAY.to_string(),
            message,
            span,
        };
        let Some(Value::String(query)) = trace.properties.get("query") else {
            return Err(refuse(format!("trace `{id}` has no query")));
        };
        let config = match trace.properties.get("config") {
            Some(Value::String(json)) => serde_json::from_str::<serde_json::Value>(json)
                .map_err(|e| e.to_string())
                .and_then(|mut json| {
                    // A trace recorded before `ftsMode` existed was
                    // retrieved with every word required.
                    if let Some(config) = json.as_object_mut() {
                        config
                            .entry("ftsMode")
                            .or_insert_with(|| serde_json::Value::from("all"));
                    }
                    crate::rag::config::RagConfig::from_value(
                        &json_to_value(&json),
                        crate::cypher::expand::ceilings(),
                    )
                }),
            _ => Err("it has no config".to_string()),
        }
        .map_err(|e| refuse(format!("trace `{id}` has an unreadable config: {e}")))?;
        let config = crate::rag::config::RagConfig {
            session: None,
            trace: false,
            ..config
        };
        let built = self.rag_build(RAG_REPLAY, query, &config, span)?;
        let changed = !matches!(
            trace.properties.get("text"),
            Some(Value::String(was)) if *was == built.rendered.text
        );
        let tokens = Value::Integer(i64::try_from(built.rendered.tokens).unwrap_or(i64::MAX));
        Ok(vec![vec![
            Value::String(built.rendered.text),
            tokens,
            Value::Bool(changed),
        ]])
    }

    /// `CALL drevo.rag.pruneTraces(olderThan) YIELD deleted` - delete the
    /// context traces created before `olderThan` (a UTC date or timestamp)
    /// with their relationships; the nodes they point at stay.
    fn proc_rag_prune(&mut self, args: &[Expression], span: Span) -> ExecResultT<Vec<Vec<Value>>> {
        // Arity (1) is enforced by the upfront validation sweep.
        let cutoff = crate::rag::trace::parse_cutoff(&self.eval(&args[0], &Bindings::new())?)
            .map_err(|message| ExecError::InvalidProcedureCall {
                name: RAG_PRUNE.to_string(),
                message,
                span,
            })?;
        let old: Vec<Arc<NodeValue>> = self
            .rag_trace_nodes()?
            .into_iter()
            .filter(|t| {
                matches!(t.properties.get("created_at"),
                    Some(Value::String(at)) if crate::rag::trace::is_older(at, &cutoff))
            })
            .collect();
        let mut deleted = 0_i64;
        for trace in old {
            self.guard_node(drevo_auth::privileges::Action::Delete, &trace.labels, None)?;
            let edges = self
                .engine()
                .edges_of(trace.id, ModelDirection::Both)?
                .len();
            self.engine().delete_node(trace.id)?;
            self.stats.nodes_deleted += 1;
            self.stats.relationships_deleted += edges;
            deleted += 1;
        }
        Ok(vec![vec![Value::Integer(deleted)]])
    }

    /// The `query` and parsed config of a `drevo.rag.*` call.
    fn rag_args(
        &self,
        name: &str,
        args: &[Expression],
        span: Span,
    ) -> ExecResultT<(String, crate::rag::config::RagConfig)> {
        // Arity (1 or 2) is enforced by the upfront validation sweep.
        let refuse = |message: String| ExecError::InvalidProcedureCall {
            name: name.to_string(),
            message,
            span,
        };
        let empty = Bindings::new();
        let query = match self.eval(&args[0], &empty)? {
            Value::String(q) => q,
            other => {
                return Err(refuse(format!(
                    "query must be a string, got {}",
                    other.type_name()
                )))
            }
        };
        let config = match args.get(1) {
            Some(arg) => self.eval(arg, &empty)?,
            None => Value::Null,
        };
        let config =
            crate::rag::config::RagConfig::from_value(&config, crate::cypher::expand::ceilings())
                .map_err(refuse)?;
        Ok((query, config))
    }

    /// Stage 1 of the graph-RAG pipeline: the first `k` hits of the config's
    /// hybrid search that the caller may see, without the excluded labels
    /// and other sources, with their fused scores; and the search mode that
    /// ran. The whole fused candidate list is read, so hidden and excluded
    /// hits (a pile of traces of the same question, say) do not take the
    /// seeds' places.
    fn rag_seeds(
        &self,
        name: &str,
        query: &str,
        config: &crate::rag::config::RagConfig,
        span: Span,
    ) -> ExecResultT<RagSeeds> {
        let (hits, mode) = self.hybrid_hits(
            name,
            HybridItems::Nodes,
            query,
            config.label.as_deref(),
            &config.embedding_property,
            config.hybrid.depth(config.k),
            &config.hybrid,
            span,
        )?;
        deadline::check()?;
        let seeds = hits
            .into_iter()
            .filter_map(|(item, fused)| Some((self.rag_admit(item, config)?, fused.score)))
            .take(config.k)
            .collect();
        Ok((seeds, mode))
    }

    /// A search hit as a pipeline seed: the node as the caller may see it,
    /// unless it is not a node, is hidden, carries an excluded label or
    /// comes from another source.
    fn rag_admit(
        &self,
        item: Value,
        config: &crate::rag::config::RagConfig,
    ) -> Option<Arc<NodeValue>> {
        let Value::Node(stored) = item else {
            return None;
        };
        let node = self.visible_node(stored)?;
        let excluded = node
            .labels
            .iter()
            .any(|l| config.expand.exclude_labels.contains(l));
        (!excluded && crate::rag::source_admits(&node.properties, config.sources.as_deref()))
            .then_some(node)
    }

    /// Stage 3 of the graph-RAG pipeline: the relationships between the
    /// nodes `ids` that the config's walk follows and the caller may see,
    /// by id, with their `(from, to, weight)` for the ranking.
    #[allow(clippy::type_complexity)]
    fn rag_edges(
        &self,
        ids: &HashSet<u64>,
        config: &crate::rag::config::RagConfig,
    ) -> ExecResultT<(Vec<Arc<RelationshipValue>>, Vec<(u64, u64, f32)>)> {
        let mut sorted_ids: Vec<u64> = ids.iter().copied().collect();
        sorted_ids.sort_unstable();
        let mut edges: Vec<Edge> = Vec::new();
        for &id in &sorted_ids {
            self.engine()
                .for_each_edge_of(id, crate::model::Direction::Outgoing, &mut |edge| {
                    if ids.contains(&edge.to_id)
                        && crate::traversal::expand_walks(edge, &config.expand)
                        && self.edge_traversable(edge)
                    {
                        edges.push(edge.clone());
                    }
                })?;
        }
        edges.sort_unstable_by_key(|e| e.id);
        edges.dedup_by_key(|e| e.id);
        let mut rels = Vec::with_capacity(edges.len());
        let mut weighted = Vec::with_capacity(edges.len());
        for edge in &edges {
            let rel = self.redact_relationship(edge_to_value(edge));
            if crate::rag::source_admits(&rel.properties, config.sources.as_deref()) {
                weighted.push((edge.from_id, edge.to_id, edge.weight));
                rels.push(rel);
            }
        }
        Ok((rels, weighted))
    }

    /// The graph-RAG pipeline over the statement's view of the graph, as the
    /// signed-in user may see it: hybrid-search seeds, the expansion from
    /// them, the relationships between the nodes found, and their ranking.
    /// Returns the ranked subgraph, the search mode that ran, and the node
    /// the expansion stopped at when it hit `maxNodes`. The
    /// statement's deadline is checked between stages.
    fn rag_subgraph(
        &self,
        name: &str,
        query: &str,
        config: &crate::rag::config::RagConfig,
        span: Span,
    ) -> ExecResultT<(
        crate::rag::Subgraph,
        crate::cypher::hybrid::HybridMode,
        Option<Arc<NodeValue>>,
    )> {
        use crate::rag::{order, personalized_scores, source_admits, RankedNode, Subgraph};
        let refuse = |message: String| ExecError::InvalidProcedureCall {
            name: name.to_string(),
            message,
            span,
        };
        let sources = config.sources.as_deref();

        // 1. Seeds.
        let (found_seeds, mode) = self.rag_seeds(name, query, config, span)?;
        if found_seeds.is_empty() {
            return Ok((Subgraph::default(), mode, None));
        }
        let seed_scores: HashMap<u64, f64> = found_seeds
            .iter()
            .map(|(n, score)| (n.id, *score))
            .collect();
        let seeds: Vec<u64> = found_seeds.iter().map(|(n, _)| n.id).collect();

        // 2. Expand.
        let (found, mut seen) = self
            .expand_walk(&seeds, &config.expand)
            .map_err(|e| match e {
                ExecError::Storage(DrevoError::InvalidArgument(message)) => refuse(message),
                other => other,
            })?;
        deadline::check()?;
        let mut nodes = Vec::with_capacity(found.nodes.len());
        for reached in found.nodes {
            let Some(node) = seen.remove(&reached.id) else {
                continue;
            };
            if !source_admits(&node.properties, sources) {
                continue;
            }
            nodes.push(RankedNode {
                seed_score: seed_scores.get(&reached.id).copied(),
                node,
                distance: reached.distance,
                ppr_score: None,
                via: reached.via,
            });
        }
        // The node the walk stopped at when it hit `maxNodes`.
        let cut = found
            .stopped_at
            .and_then(|id| seen.remove(&id))
            .filter(|node| source_admits(&node.properties, sources));

        // 3. The relationships between the nodes found.
        let ids: HashSet<u64> = nodes.iter().map(|n| n.node.id).collect();
        let (rels, weighted) = self.rag_edges(&ids, config)?;
        deadline::check()?;

        // 4. Rank.
        if config.rank == crate::rag::config::RankMode::Ppr {
            let options = crate::cypher::pagerank_config::PageRankOptions {
                direction: config.expand.direction,
                ..crate::cypher::pagerank_config::PageRankOptions::defaults(
                    crate::cypher::pagerank_config::PageRankProcedure::Personalized,
                )
            };
            let node_ids: Vec<u64> = nodes.iter().map(|n| n.node.id).collect();
            let seeds: Vec<(u64, f64)> = nodes
                .iter()
                .filter_map(|n| Some((n.node.id, n.seed_score?)))
                .collect();
            if !seeds.is_empty() {
                let scores =
                    personalized_scores(&node_ids, &weighted, &seeds, &options).map_err(refuse)?;
                for n in &mut nodes {
                    n.ppr_score = Some(scores.get(&n.node.id).copied().unwrap_or(0.0));
                }
            }
        }
        let nodes = order(nodes, config.rank);
        deadline::check()?;
        Ok((
            Subgraph {
                nodes,
                rel_weights: crate::rag::rel_weights(&rels, &weighted),
                rels,
                truncated: found.truncated,
            },
            mode,
            cut,
        ))
    }

    /// Run a built-in procedure and return its output rows, each a
    /// positional vector aligned with [`procedure_columns`].
    fn invoke_procedure(
        &self,
        name: &str,
        args: &[Expression],
        span: Span,
    ) -> ExecResultT<Vec<Vec<Value>>> {
        match name {
            "drevo.vector.query" => self.proc_vector_query(args, span),
            #[cfg(feature = "http")]
            "drevo.semantic.query" => self.proc_semantic_query(args, span),
            #[cfg(feature = "http")]
            "drevo.semantic.embed" => self.proc_semantic_embed(args, span),
            #[cfg(feature = "http")]
            "drevo.semantic.reindex" => self.proc_semantic_reindex(args, span),
            "drevo.semantic.register" => self.proc_semantic_register(args, span),
            "drevo.semantic.info" => self.proc_semantic_info(args, span),
            "drevo.semantic.registerRel" => self.proc_semantic_register_rel(args, span),
            #[cfg(feature = "http")]
            "drevo.semantic.queryRel" => self.proc_semantic_query_rel(args, span),
            #[cfg(feature = "http")]
            "drevo.semantic.reindexRel" => self.proc_semantic_reindex_rel(args, span),
            "drevo.semantic.status" => self.proc_semantic_status(args, span),
            "drevo.tx.listPrepared" => self.proc_tx_list_prepared(span),
            "drevo.storage.vacuum" => self.proc_storage_vacuum(span),
            "drevo.storage.ids" => self.proc_storage_ids(),
            name if name.starts_with("apoc.trigger.") => self.proc_trigger(name, args, span),
            "drevo.sequence.create" | "drevo.sequence.drop" | "drevo.sequence.list" => {
                self.proc_sequence(name, args, span)
            }
            "drevo.indexes.secondary" | "drevo.indexes.setSecondary" => {
                self.proc_secondary_indexes(name, args, span)
            }
            "drevo.tx.commitPrepared" => self.proc_tx_resolve(name, args, span, true),
            "drevo.tx.rollbackPrepared" => self.proc_tx_resolve(name, args, span, false),
            "drevo.tx.heuristicRollback" => self.proc_tx_heuristic_rollback(name, args, span),
            "drevo.tx.prepare" => Err(ExecError::InvalidProcedureCall {
                name: name.to_string(),
                message: "drevo.tx.prepare runs inside an explicit transaction (a Bolt \
                          BEGIN … COMMIT, or drevo-py Transaction.prepare); there is no open \
                          transaction here"
                    .to_string(),
                span,
            }),
            "drevo.info" => Self::proc_drevo_info(),
            "drevo.pagerank" => self.proc_pagerank(args, span),
            "drevo.louvain" => self.proc_louvain(),
            "drevo.wcc" => self.proc_wcc(),
            "drevo.scc" => self.proc_scc(),
            "drevo.triangles" => self.proc_triangles(),
            "drevo.betweenness" => self.proc_betweenness(),
            "drevo.closeness" => self.proc_closeness(),
            "drevo.ricciCurvature" => self.proc_ricci_curvature(),
            "drevo.stableMatching" => self.proc_stable_matching(args, span),
            "drevo.text.fuzzy" => self.proc_text_fuzzy(args, span),
            "drevo.engine.status" => self.proc_engine_status(),
            "fts.search" => self.proc_fts_search(args, span),
            "fts.searchRelationships" => self.proc_fts_search_relationships(args, span),
            RAG_RETRIEVE => self.proc_rag_retrieve(args, span),
            RAG_TRACES => self.proc_rag_traces(args, span),
            RAG_EXPLAIN => self.proc_rag_explain(args, span),
            RAG_REPLAY => self.proc_rag_replay(args, span),
            rag_eval_procs::EVALUATE => self.proc_rag_evaluate(args, span),
            rag_eval_procs::EVALUATE_SUMMARY => self.proc_rag_evaluate_summary(args, span),
            HYBRID => self.proc_search_hybrid(HYBRID, HybridItems::Nodes, args, span),
            HYBRID_RELS => {
                self.proc_search_hybrid(HYBRID_RELS, HybridItems::Relationships, args, span)
            }
            "db.index.vector.queryNodes" => self.proc_db_index_vector_query_nodes(args, span),
            "db.index.vector.queryRelationships" => {
                self.proc_db_index_vector_query_relationships(args, span)
            }
            "db.showIndexes" => self.proc_show_indexes(args, span),
            "dbms.showTransactions" => self.proc_show_transactions(args, span),
            "dbms.terminateTransactions" => self.proc_terminate_transactions(args, span),
            "dbms.listConnections" => Ok(self.proc_list_connections()),
            "dbms.killConnections" => self.proc_kill_connections(args, span),
            "db.showConstraints" => self.proc_show_constraints(args, span),
            "db.index.fulltext.queryNodes" => self.proc_db_index_fulltext_query_nodes(args, span),
            "drevo.memory.recall" => self.proc_memory_recall(args, span),
            "drevo.memory.recallVector" => self.proc_memory_recall_vector(args, span),
            #[cfg(feature = "http")]
            "drevo.memory.recallSemantic" => self.proc_memory_recall_semantic(args, span),
            "drevo.memory.getConversation" => self.proc_memory_get_conversation(args, span),
            "drevo.memory.factsAt" => self.proc_memory_facts_at(args, span),
            "drevo.memory.evidence" => self.proc_memory_evidence(args, span),
            #[cfg(feature = "http")]
            "drevo.cypher.fromText" => self.proc_cypher_from_text(args, span),
            "db.schema.nodeTypeProperties" => self.proc_schema_node_type_properties(),
            "db.schema.relTypeProperties" => self.proc_schema_rel_type_properties(),
            "db.schema.visualization" => self.proc_schema_visualization(),
            "dbms.components" => Ok(Self::proc_components()),
            "dbms.showProcedures" => Ok(Self::proc_show_procedures()),
            "dbms.showFunctions" => Ok(Self::proc_show_functions()),
            "db.labels" => {
                let mut labels: Vec<String> = Vec::new();
                for node in self.engine().all_nodes()? {
                    for label in node_labels_from_storage(&node) {
                        if !labels.contains(&label) {
                            labels.push(label);
                        }
                    }
                }
                labels.sort();
                Ok(labels.into_iter().map(|l| vec![Value::String(l)]).collect())
            }
            "db.relationshipTypes" => {
                let mut kinds: Vec<String> = Vec::new();
                for edge in self.engine().all_edges()? {
                    if !kinds.contains(&edge.kind) {
                        kinds.push(edge.kind);
                    }
                }
                kinds.sort();
                Ok(kinds.into_iter().map(|k| vec![Value::String(k)]).collect())
            }
            "db.propertyKeys" => {
                let mut keys: Vec<String> = Vec::new();
                for node in self.engine().all_nodes()? {
                    for key in node_to_value(&node).properties.keys() {
                        if !keys.contains(key) {
                            keys.push(key.clone());
                        }
                    }
                }
                for edge in self.engine().all_edges()? {
                    for key in edge_to_value(&edge).properties.keys() {
                        if !keys.contains(key) {
                            keys.push(key.clone());
                        }
                    }
                }
                keys.sort();
                Ok(keys.into_iter().map(|k| vec![Value::String(k)]).collect())
            }
            // Unreachable for a procedure that passed the upfront sweep,
            // but keep a deterministic error rather than a panic.
            _ => Err(ExecError::InvalidProcedureCall {
                name: name.to_string(),
                message: "no such procedure".into(),
                span,
            }),
        }
    }

    /// `FOREACH (var IN list | update_clause …)` - for every current
    /// binding row, evaluate `list` and run the body update clauses once
    /// per element with `var` bound to it.
    ///
    /// `FOREACH` is a pure side-effecting clause: it never changes the
    /// outer cardinality. Each outer row passes through unchanged, and any
    /// variables the body introduces (e.g. `CREATE (n …)`) are scoped to
    /// the iteration and discarded afterwards - only the graph mutations
    /// persist. A `null` list is a no-op (zero iterations), mirroring
    /// `UNWIND null`; any other non-list value is a type error.
    fn run_foreach(&mut self, f: &ForeachClause) -> ExecResultT<()> {
        let outer = std::mem::take(&mut self.bindings);
        let mut result = Vec::with_capacity(outer.len());
        for row in outer {
            let value = self.eval(&f.list, &row)?;
            let items = match value {
                Value::List(items) => items,
                // `FOREACH (x IN null | …)` iterates zero times.
                Value::Null => Vec::new(),
                other => {
                    return Err(ExecError::TypeMismatch {
                        expected: "List".into(),
                        got: other.type_name().into(),
                        span: f.list.span(),
                    });
                }
            };
            for item in items {
                // Build a single-row context for this element: the outer
                // bindings plus the loop variable. Body clauses run
                // against it; whatever they leave in `self.bindings` is
                // thrown away (variable scoping), graph writes persist.
                let mut sub_row = row.clone();
                sub_row.insert(f.variable.clone(), item);
                self.bindings = vec![sub_row];
                for inner in &f.clauses {
                    self.run_clause(inner)?;
                }
            }
            result.push(row);
        }
        self.bindings = result;
        Ok(())
    }

    /// Expand `RETURN *` into the bound variable names; return
    /// (column_names, expression_per_column).
    fn resolve_projections(
        &self,
        items: &[ProjectionItem],
    ) -> ExecResultT<(Vec<String>, Vec<Expression>)> {
        let mut columns = Vec::new();
        let mut projections = Vec::new();
        for item in items {
            match item {
                ProjectionItem::Star => {
                    if let Some(row) = self.bindings.first() {
                        let mut names: Vec<&String> = row.keys().collect();
                        names.sort();
                        for name in names {
                            columns.push(name.clone());
                            projections.push(Expression::Variable(
                                name.clone(),
                                Span {
                                    start: 0,
                                    end: 0,
                                    line: 0,
                                    column: 0,
                                },
                            ));
                        }
                    }
                }
                ProjectionItem::Expression { expr, alias, text } => {
                    let column = match alias {
                        Some(a) => a.clone(),
                        None => column_name(expr, text),
                    };
                    columns.push(column);
                    projections.push(expr.clone());
                }
            }
        }
        Ok((columns, projections))
    }

    /// Sort the rows of a `RETURN` / `WITH` by its `ORDER BY`.
    ///
    /// After an aggregation the sort reads the projected columns: see
    /// [`order_by_over_projection`]. A variable that is neither a column nor
    /// part of a projected expression is refused by the rule, not as an
    /// unknown name - it exists, the grouping folded it away.
    fn sort_projected(
        &self,
        keyed: &mut KeyedRows,
        order_by: &[OrderItem],
        columns: &[String],
        projections: &[Expression],
    ) -> ExecResultT<()> {
        if !projections.iter().any(contains_aggregation) {
            return self.sort_keyed(keyed, order_by, columns);
        }
        let mut over_columns = Vec::with_capacity(order_by.len());
        for item in order_by {
            over_columns.push(OrderItem {
                expression: order_by_over_projection(&item.expression, projections)?,
                ..item.clone()
            });
        }
        self.sort_keyed(keyed, &over_columns, columns)
            .map_err(|e| match e {
                ExecError::UnboundVariable { name, span } => ExecError::Unsupported {
                    feature: format!(
                        "ORDER BY `{name}` after an aggregation (only the columns, the \
                         grouping expressions and the aggregates of the same RETURN or WITH \
                         can be sorted by)"
                    ),
                    span,
                },
                other => other,
            })
    }

    fn sort_keyed(
        &self,
        keyed: &mut KeyedRows,
        order_by: &[OrderItem],
        columns: &[String],
    ) -> ExecResultT<()> {
        // Pre-compute sort keys so the comparator doesn't re-evaluate
        // expressions on every swap. The order-by expression can reach
        // either the original pattern binding (`n.name`) or the
        // projected column (`name AS x ORDER BY x`); compose a single
        // scope that has both.
        let mut sortable: SortableRows = Vec::with_capacity(keyed.len());
        let take = std::mem::take(keyed);
        for (row, binding) in take.into_iter() {
            let mut scope = binding.clone();
            for (col, val) in columns.iter().zip(row.iter()) {
                scope.entry(col.clone()).or_insert_with(|| val.clone());
            }
            let mut key = Vec::with_capacity(order_by.len());
            for item in order_by {
                let value = self.eval(&item.expression, &scope)?;
                key.push((value, item.direction));
            }
            sortable.push((key, (row, binding)));
        }
        sortable.sort_by(|a, b| compare_keys(&a.0, &b.0));
        *keyed = sortable.into_iter().map(|(_, pair)| pair).collect();
        Ok(())
    }

    // ----- Aggregations (00066) -------------------------------------------

    /// Build the result rows for a `RETURN` clause that contains at
    /// least one aggregation function call.
    ///
    /// Grouping is implicit: each projection that does *not* contain an
    /// aggregation forms a group key. Rows with equal group keys are
    /// folded into one output row whose aggregation columns are the
    /// fold of the corresponding values across the group.
    ///
    /// Special case - pure aggregation with no group keys and zero
    /// input bindings still emits exactly one row (matching Neo4j),
    /// so e.g. `MATCH (n) RETURN count(*)` on an empty database
    /// returns `[0]`, not `[]`.
    fn aggregate_rows(
        &self,
        columns: &[String],
        projections: &[Expression],
    ) -> ExecResultT<KeyedRows> {
        let mut group_indices: Vec<usize> = Vec::new();
        let mut agg_indices: Vec<usize> = Vec::new();
        for (i, p) in projections.iter().enumerate() {
            if contains_aggregation(p) {
                agg_indices.push(i);
            } else {
                group_indices.push(i);
            }
        }

        // Group buckets, kept in input order so the result is
        // deterministic before any explicit ORDER BY. The group of a key
        // is found through a hash index, not by comparing with every group.
        let mut groups: Vec<(Vec<Value>, Vec<Bindings>)> = Vec::new();
        let mut index = distinct::KeyIndex::new();
        for binding in &self.bindings {
            let mut key = Vec::with_capacity(group_indices.len());
            for &gi in &group_indices {
                key.push(self.eval(&projections[gi], binding)?);
            }
            match index.find_or_add(&key, |number| groups[number].0.as_slice()) {
                Some(pos) => groups[pos].1.push(binding.clone()),
                None => groups.push((key, vec![binding.clone()])),
            }
        }

        if group_indices.is_empty() && groups.is_empty() {
            // Pure aggregation over zero input rows - still emit one
            // synthetic group so e.g. `count(*)` returns 0.
            groups.push((Vec::new(), Vec::new()));
        }

        let mut out: KeyedRows = Vec::with_capacity(groups.len());
        for (key_values, rows_in_group) in groups {
            let mut row = vec![Value::Null; projections.len()];
            for (slot_idx, &gi) in group_indices.iter().enumerate() {
                row[gi] = key_values[slot_idx].clone();
            }
            for &ai in &agg_indices {
                row[ai] = self.eval_with_agg(&projections[ai], &rows_in_group)?;
            }
            // The scope the subsequent ORDER BY runs in: every column by
            // its name, and by position for an ORDER BY expression that
            // repeats a projected one (`order_by_over_projection`). Raw
            // pattern variables (`n`, `r`) are *not* in scope after
            // aggregation.
            let mut scope: Bindings = HashMap::new();
            for (index, (col, val)) in columns.iter().zip(row.iter()).enumerate() {
                scope.insert(col.clone(), val.clone());
                scope.insert(projected_column_binding(index), val.clone());
            }
            out.push((row, scope));
        }
        Ok(out)
    }

    /// Evaluate a projection expression that contains an aggregation.
    ///
    /// Aggregation function calls fold across `group_rows`; everything
    /// else falls back to ordinary [`Self::eval`] against the first
    /// binding in the group (any binding works - non-aggregation
    /// variable references must be invariant across the group, which
    /// is guaranteed by treating non-aggregation projections as group
    /// keys).
    fn eval_with_agg(&self, expr: &Expression, group_rows: &[Bindings]) -> ExecResultT<Value> {
        match expr {
            Expression::FunctionCall {
                name,
                distinct,
                args,
                span,
            } if is_aggregation_name(name) => {
                self.eval_aggregate(name, *distinct, args, group_rows, *span)
            }
            Expression::Binary { op, lhs, rhs, span } => {
                let l = self.eval_with_agg(lhs, group_rows)?;
                let r = self.eval_with_agg(rhs, group_rows)?;
                eval_binary(*op, l, r, *span)
            }
            Expression::Unary { op, expr, span } => {
                let v = self.eval_with_agg(expr, group_rows)?;
                eval_unary(*op, v, *span)
            }
            Expression::IsNull { expr, negated, .. } => {
                let v = self.eval_with_agg(expr, group_rows)?;
                let is_null = matches!(v, Value::Null);
                Ok(Value::Bool(if *negated { !is_null } else { is_null }))
            }
            Expression::HasLabels { expr, labels, span } => {
                let v = self.eval_with_agg(expr, group_rows)?;
                eval_has_labels(v, labels, *span)
            }
            Expression::In { expr, list, span } => {
                let needle = self.eval_with_agg(expr, group_rows)?;
                let haystack = self.eval_with_agg(list, group_rows)?;
                eval_in(needle, haystack, *span)
            }
            Expression::Property { base, name, span } => {
                let base_value = self.eval_with_agg(base, group_rows)?;
                Ok(get_property(&base_value, name, *span))
            }
            Expression::List { items, .. } => {
                let mut out = Vec::with_capacity(items.len());
                for item in items {
                    out.push(self.eval_with_agg(item, group_rows)?);
                }
                Ok(Value::List(out))
            }
            // A `CASE` whose arms contain an aggregation (`00142`). Each
            // sub-expression is folded over the group via `eval_with_agg`,
            // so `CASE WHEN count(*) > 1 THEN 'many' ELSE 'one' END`
            // chooses on the aggregated count. A `CASE` with no aggregation
            // anywhere is a group key and never reaches this path (it is
            // evaluated by `eval` instead).
            Expression::Case {
                scrutinee,
                arms,
                else_branch,
                ..
            } => self.eval_case_with_agg(
                scrutinee.as_deref(),
                arms,
                else_branch.as_deref(),
                group_rows,
            ),
            // A function call, index, slice, map or list expression around
            // an aggregation (`size(collect(x))`, `collect(x)[0]`).
            _ if contains_aggregation(expr) => self.eval_around_aggregations(expr, group_rows),
            // Leaf / non-aggregation forms - fall back to a
            // representative binding. We pick the first one in the
            // group; for pure-aggregation queries the group may be
            // empty, in which case bare variable references will
            // simply raise UnboundVariable, matching ordinary
            // ordering of error reporting.
            _ => {
                let empty: Bindings = HashMap::new();
                let scope = group_rows.first().unwrap_or(&empty);
                self.eval(expr, scope)
            }
        }
    }

    /// Evaluate an expression whose operands hold aggregations - a scalar
    /// function call, an index or slice, a map literal, or the list of a
    /// comprehension, list predicate or `reduce`.
    ///
    /// Each operand that holds an aggregation is folded over the group first
    /// (as Neo4j computes aggregations before the projection around them),
    /// bound to a name no query can write, and the expression is evaluated
    /// around those values on the group's first row.
    fn eval_around_aggregations(
        &self,
        expr: &Expression,
        group_rows: &[Bindings],
    ) -> ExecResultT<Value> {
        let mut scope: Bindings = group_rows.first().cloned().unwrap_or_default();
        let mut fold = |operand: &Expression| -> ExecResultT<Expression> {
            if !contains_aggregation(operand) {
                return Ok(operand.clone());
            }
            let value = self.eval_with_agg(operand, group_rows)?;
            let name = format!("\u{0}aggregation{}", scope.len());
            scope.insert(name.clone(), value);
            Ok(Expression::Variable(name, operand.span()))
        };
        let rewritten = match expr {
            Expression::FunctionCall {
                name,
                distinct,
                args,
                span,
            } => Expression::FunctionCall {
                name: name.clone(),
                distinct: *distinct,
                args: args.iter().map(&mut fold).collect::<ExecResultT<_>>()?,
                span: *span,
            },
            Expression::Index { base, index, span } => Expression::Index {
                base: Box::new(fold(base)?),
                index: Box::new(fold(index)?),
                span: *span,
            },
            Expression::Slice {
                base,
                from,
                to,
                span,
            } => Expression::Slice {
                base: Box::new(fold(base)?),
                from: from.as_deref().map(&mut fold).transpose()?.map(Box::new),
                to: to.as_deref().map(&mut fold).transpose()?.map(Box::new),
                span: *span,
            },
            Expression::Map(m) => Expression::Map(MapLiteral {
                entries: m
                    .entries
                    .iter()
                    .map(|(k, v)| Ok((k.clone(), fold(v)?)))
                    .collect::<ExecResultT<_>>()?,
                span: m.span,
            }),
            Expression::ListComprehension {
                variable,
                list,
                predicate,
                projection,
                span,
            } => Expression::ListComprehension {
                variable: variable.clone(),
                list: Box::new(fold(list)?),
                predicate: predicate.clone(),
                projection: projection.clone(),
                span: *span,
            },
            Expression::ListPredicate {
                kind,
                variable,
                list,
                predicate,
                span,
            } => Expression::ListPredicate {
                kind: *kind,
                variable: variable.clone(),
                list: Box::new(fold(list)?),
                predicate: predicate.clone(),
                span: *span,
            },
            Expression::Reduce {
                accumulator,
                init,
                variable,
                list,
                expr,
                span,
            } => Expression::Reduce {
                accumulator: accumulator.clone(),
                init: Box::new(fold(init)?),
                variable: variable.clone(),
                list: Box::new(fold(list)?),
                expr: expr.clone(),
                span: *span,
            },
            other => other.clone(),
        };
        self.eval(&rewritten, &scope)
    }

    /// Fold one aggregation function over the bindings of one group.
    fn eval_aggregate(
        &self,
        name: &[String],
        distinct: bool,
        args: &[Expression],
        group_rows: &[Bindings],
        span: Span,
    ) -> ExecResultT<Value> {
        let func = name[0].to_ascii_lowercase();
        // `count(*)` short-circuits: count rows, ignore values.
        if func == "count" && args.len() == 1 && matches!(args[0], Expression::Star(_)) {
            return Ok(Value::Integer(group_rows.len() as i64));
        }
        // Every other aggregation takes exactly one argument and
        // null-skips. Collect the non-null per-row values up front.
        let arg = &args[0];
        let mut values: Vec<Value> = Vec::with_capacity(group_rows.len());
        for binding in group_rows {
            let v = self.eval(arg, binding)?;
            if !matches!(v, Value::Null) {
                values.push(v);
            }
        }
        if distinct {
            dedup_values(&mut values);
        }
        match func.as_str() {
            "percentilecont" | "percentiledisc" => {
                let fraction = self.eval_percentile_fraction(&func, args, group_rows, span)?;
                // Sort the (numeric) values ascending; an empty group is `null`.
                let mut sorted = values;
                for v in &sorted {
                    if v.as_number().is_none() {
                        return Err(ExecError::TypeMismatch {
                            expected: "Integer or Float".into(),
                            got: v.type_name().into(),
                            span,
                        });
                    }
                }
                if sorted.is_empty() {
                    return Ok(Value::Null);
                }
                sorted.sort_by(|a, b| {
                    a.as_number()
                        .partial_cmp(&b.as_number())
                        .unwrap_or(std::cmp::Ordering::Equal)
                });
                if func == "percentiledisc" {
                    // Pick the actual stored value, preserving its type.
                    Ok(sorted[percentile_disc_index(fraction, sorted.len())].clone())
                } else {
                    let nums: Vec<f64> = sorted
                        .iter()
                        .map(|v| v.as_number().unwrap_or(0.0))
                        .collect();
                    Ok(Value::Float(percentile_cont(&nums, fraction)))
                }
            }
            _ => fold_values(&func, values, span),
        }
    }

    /// Evaluate and validate the percentile fraction (`args[1]`) of a
    /// `percentileCont` / `percentileDisc` call. It is a per-aggregation
    /// constant evaluated once (against any group row - it is row-invariant in
    /// practice, a literal or `$param`), and must be a number in `[0.0, 1.0]`;
    /// anything else is a recoverable [`ExecError::InvalidFunctionCall`].
    fn eval_percentile_fraction(
        &self,
        func: &str,
        args: &[Expression],
        group_rows: &[Bindings],
        span: Span,
    ) -> ExecResultT<f64> {
        if args.len() != 2 {
            return Err(ExecError::InvalidFunctionCall {
                name: func.to_string(),
                message: format!("`{func}` takes exactly two arguments (value, fraction)"),
                span,
            });
        }
        let empty: Bindings = HashMap::new();
        let scope = group_rows.first().unwrap_or(&empty);
        let raw = self.eval(&args[1], scope)?;
        let fraction = raw
            .as_number()
            .ok_or_else(|| ExecError::InvalidFunctionCall {
                name: func.to_string(),
                message: format!(
                    "percentile fraction must be a number between 0.0 and 1.0, got {}",
                    raw.type_name()
                ),
                span,
            })?;
        if !(0.0..=1.0).contains(&fraction) {
            return Err(ExecError::InvalidFunctionCall {
                name: func.to_string(),
                message: format!("percentile fraction must be between 0.0 and 1.0, got {fraction}"),
                span,
            });
        }
        Ok(fraction)
    }

    // ----- Expression evaluation ------------------------------------------

    fn eval(&self, expr: &Expression, row: &Bindings) -> ExecResultT<Value> {
        if !self.in_procedure.get() {
            return self.eval_expression(expr, row);
        }
        // For a procedure: temporal values stay values inside the
        // expression (`datetime() - duration('P7D')`), and the result of
        // the whole expression is handed over as text.
        let depth = self.eval_depth.get();
        self.eval_depth.set(depth + 1);
        let value = self.eval_expression(expr, row);
        self.eval_depth.set(depth);
        if depth == 0 {
            value.map(temporal_as_text_deep)
        } else {
            value
        }
    }

    fn eval_expression(&self, expr: &Expression, row: &Bindings) -> ExecResultT<Value> {
        deadline::tick()?;
        match expr {
            Expression::Integer(i, _) => Ok(Value::Integer(*i)),
            Expression::Float(f, _) => Ok(Value::Float(*f)),
            Expression::String(s, _) => Ok(Value::String(s.clone())),
            Expression::True(_) => Ok(Value::Bool(true)),
            Expression::False(_) => Ok(Value::Bool(false)),
            Expression::Null(_) => Ok(Value::Null),
            Expression::Variable(name, span) => {
                row.get(name)
                    .cloned()
                    .ok_or_else(|| ExecError::UnboundVariable {
                        name: name.clone(),
                        span: *span,
                    })
            }
            Expression::Parameter(name, _) => self
                .params
                .get(name)
                .cloned()
                .ok_or_else(|| ExecError::MissingParameter(name.clone())),
            Expression::Property { base, name, span } => {
                let base_value = self.eval(base, row)?;
                Ok(get_property(&base_value, name, *span))
            }
            Expression::List { items, span } => {
                let mut out = Vec::with_capacity(items.len());
                for item in items {
                    out.push(self.eval(item, row)?);
                }
                within_nesting_limit(out.iter(), "list", *span)?;
                Ok(Value::List(out))
            }
            Expression::Map(map) => {
                let mut out = BTreeMap::new();
                for (k, v) in &map.entries {
                    out.insert(k.clone(), self.eval(v, row)?);
                }
                within_nesting_limit(out.values(), "map", map.span)?;
                Ok(Value::Map(out))
            }
            Expression::Unary { op, expr, span } => {
                let inner = self.eval(expr, row)?;
                eval_unary(*op, inner, *span)
            }
            Expression::Binary { op, lhs, rhs, span } => {
                let l = self.eval(lhs, row)?;
                let r = self.eval(rhs, row)?;
                eval_binary(*op, l, r, *span)
            }
            Expression::IsNull { expr, negated, .. } => {
                let inner = self.eval(expr, row)?;
                let is_null = matches!(inner, Value::Null);
                Ok(Value::Bool(if *negated { !is_null } else { is_null }))
            }
            Expression::HasLabels { expr, labels, span } => {
                let inner = self.eval(expr, row)?;
                eval_has_labels(inner, labels, *span)
            }
            Expression::In { expr, list, span } => {
                let needle = self.eval(expr, row)?;
                let haystack = self.eval(list, row)?;
                eval_in(needle, haystack, *span)
            }
            Expression::FunctionCall {
                name, args, span, ..
            } => self.eval_scalar_function(name, args, row, *span),
            Expression::Case {
                scrutinee,
                arms,
                else_branch,
                ..
            } => self.eval_case(scrutinee.as_deref(), arms, else_branch.as_deref(), row),
            Expression::Star(span) => Err(ExecError::Unsupported {
                feature: "`*` outside `count(*)`".into(),
                span: *span,
            }),
            Expression::Index { base, index, span } => {
                let base_value = self.eval(base, row)?;
                let index_value = self.eval(index, row)?;
                eval_index(base_value, index_value, *span)
            }
            Expression::Slice {
                base,
                from,
                to,
                span,
            } => {
                let base_value = self.eval(base, row)?;
                let from_value = from.as_deref().map(|e| self.eval(e, row)).transpose()?;
                let to_value = to.as_deref().map(|e| self.eval(e, row)).transpose()?;
                eval_slice(base_value, from_value, to_value, *span)
            }
            Expression::ListComprehension {
                variable,
                list,
                predicate,
                projection,
                span,
            } => self.eval_list_comprehension(
                variable,
                list,
                predicate.as_deref(),
                projection.as_deref(),
                row,
                *span,
            ),
            Expression::ListPredicate {
                kind,
                variable,
                list,
                predicate,
                span,
            } => self.eval_list_predicate(*kind, variable, list, predicate, row, *span),
            Expression::Reduce {
                accumulator,
                init,
                variable,
                list,
                expr,
                span,
            } => self.eval_reduce(accumulator, init, variable, list, expr, row, *span),
            Expression::MapProjection {
                base,
                selectors,
                span,
            } => self.eval_map_projection(base, selectors, row, *span),
            Expression::PatternComprehension {
                pattern,
                predicate,
                projection,
                span,
            } => self.eval_pattern_comprehension(
                pattern,
                predicate.as_deref(),
                projection,
                row,
                *span,
            ),
            Expression::PatternPredicate { pattern, .. } => {
                self.eval_pattern_predicate(pattern, row)
            }
            Expression::ExistsSubquery {
                pattern,
                predicate,
                span,
            } => self.eval_exists_subquery(pattern, predicate.as_deref(), row, *span),
            Expression::CountSubquery {
                pattern,
                predicate,
                span,
            } => self.eval_count_subquery(pattern, predicate.as_deref(), row, *span),
        }
    }

    /// Evaluate a map projection `base { .key, .*, key: expr, var }`.
    ///
    /// `base` is evaluated in the current `row`. A `Null` base propagates to
    /// `Null` (so projecting an unmatched `OPTIONAL MATCH` variable yields
    /// `null`, not an error); a non-map / non-entity base is a recoverable
    /// [`ExecError::TypeMismatch`]. Selectors are applied in source order into
    /// a [`BTreeMap`], so a later selector overwrites an earlier key:
    ///
    /// * `.key` copies property `key` off the base (absent → `Null`),
    /// * `.*` copies every property of the base,
    /// * `key: expr` adds a computed entry (`expr` evaluated in `row`),
    /// * `var` is shorthand for `var: var` - the in-scope variable `var`
    ///   (unbound → [`ExecError::UnboundVariable`]).
    fn eval_map_projection(
        &self,
        base: &Expression,
        selectors: &[MapProjectionSelector],
        row: &Bindings,
        span: Span,
    ) -> ExecResultT<Value> {
        let base_value = self.eval(base, row)?;
        // A `Null` base projects to `Null` (mirrors property access on null).
        if matches!(base_value, Value::Null) {
            return Ok(Value::Null);
        }
        let mut out: BTreeMap<String, Value> = BTreeMap::new();
        for selector in selectors {
            match selector {
                MapProjectionSelector::Property(key) => {
                    out.insert(key.clone(), get_property(&base_value, key, span));
                }
                MapProjectionSelector::AllProperties => {
                    let props =
                        base_properties(&base_value).ok_or_else(|| ExecError::TypeMismatch {
                            expected: "Node, Relationship, or Map".into(),
                            got: base_value.type_name().into(),
                            span,
                        })?;
                    for (k, v) in props {
                        out.insert(k.clone(), v.clone());
                    }
                }
                MapProjectionSelector::Literal(key, expr) => {
                    out.insert(key.clone(), self.eval(expr, row)?);
                }
                MapProjectionSelector::Variable(name) => {
                    let value =
                        row.get(name)
                            .cloned()
                            .ok_or_else(|| ExecError::UnboundVariable {
                                name: name.clone(),
                                span,
                            })?;
                    out.insert(name.clone(), value);
                }
            }
        }
        // A `.key` / `key: expr` / `var` projection does not require the base to
        // be a map (`var` ignores it entirely); only `.*` does, and it has been
        // type-checked above. But a scalar base with *only* such selectors is
        // still a misuse - Neo4j requires a map-like base - so reject it.
        if !matches!(
            base_value,
            Value::Map(_) | Value::Node(_) | Value::Relationship(_)
        ) {
            return Err(ExecError::TypeMismatch {
                expected: "Node, Relationship, or Map".into(),
                got: base_value.type_name().into(),
                span,
            });
        }
        Ok(Value::Map(out))
    }

    /// Evaluate a pattern comprehension `[ pattern WHERE pred | proj ]`.
    ///
    /// The `pattern` is matched relative to the current `row` via the same
    /// [`match_path`](Self::match_path) primitive that drives `MATCH`, so it is
    /// anchored on any variables already bound in `row` (the typical use:
    /// `(p)-[:WROTE]->(c)` where `p` comes from the surrounding query). Each
    /// match extends `row` with the pattern's freshly bound variables; the
    /// optional `predicate` filters those binding rows under `WHERE`'s
    /// three-valued logic (`true` keeps, `false`/`null` drops, a non-boolean is
    /// a recoverable [`ExecError::TypeMismatch`]) and `projection` is collected
    /// over each survivor into the result list. No match yields an empty list,
    /// and a head variable already bound to `null` - an unmatched
    /// `OPTIONAL MATCH` node - also yields an empty list rather than the
    /// `TypeMismatch` that anchoring a `MATCH` on a non-node would raise.
    fn eval_pattern_comprehension(
        &self,
        pattern: &PathPattern,
        predicate: Option<&Expression>,
        projection: &Expression,
        row: &Bindings,
        span: Span,
    ) -> ExecResultT<Value> {
        // A `null` anchor (e.g. an unmatched OPTIONAL MATCH head) → empty list,
        // matching Neo4j, instead of letting `match_head` raise a TypeMismatch.
        if let Some(name) = &pattern.head.variable {
            if matches!(row.get(name), Some(Value::Null)) {
                return Ok(Value::List(Vec::new()));
            }
        }
        let mut out = Vec::new();
        for binding in self.match_own_path(pattern, row)? {
            if let Some(pred) = predicate {
                match self.eval(pred, &binding)? {
                    Value::Bool(true) => {}
                    Value::Bool(false) | Value::Null => continue,
                    other => {
                        return Err(ExecError::TypeMismatch {
                            expected: "Bool".into(),
                            got: other.type_name().into(),
                            span,
                        })
                    }
                }
            }
            out.push(self.eval(projection, &binding)?);
        }
        Ok(Value::List(out))
    }

    /// Evaluate a pattern predicate `(a)-[:R]->(b)` - `true` iff at least one
    /// match of the path pattern exists relative to `row`.
    ///
    /// Existence is decided with the same [`match_path`](Self::match_path)
    /// primitive that drives `MATCH` and pattern comprehensions: the pattern is
    /// anchored on already-bound variables, extended into the graph, and the
    /// predicate is `true` as soon as one extended binding row survives (the
    /// matches themselves are discarded - only their existence matters, and the
    /// variables the pattern introduces stay scoped to the predicate). A head
    /// variable already bound to `null` - an unmatched `OPTIONAL MATCH` node -
    /// yields `null` under three-valued logic (matching Neo4j) rather than the
    /// `TypeMismatch` that anchoring a `MATCH` on a non-node would raise.
    fn eval_pattern_predicate(&self, pattern: &PathPattern, row: &Bindings) -> ExecResultT<Value> {
        if let Some(name) = &pattern.head.variable {
            if matches!(row.get(name), Some(Value::Null)) {
                return Ok(Value::Null);
            }
        }
        let exists = !self.match_own_path(pattern, row)?.is_empty();
        Ok(Value::Bool(exists))
    }

    /// Evaluate an existential subquery `EXISTS { [MATCH] pattern [WHERE pred] }` -
    /// `true` iff at least one match of `pattern` survives the optional inner
    /// `predicate`, relative to `row`.
    ///
    /// Like [`eval_pattern_predicate`](Self::eval_pattern_predicate), existence
    /// is decided with the same [`match_path`](Self::match_path) primitive that
    /// drives `MATCH`: the pattern is anchored on already-bound variables and
    /// extended into the graph, with the variables it introduces staying scoped
    /// to the subquery. The richer surface over a bare pattern predicate is the
    /// optional inner `WHERE`, applied per match in that match's binding scope
    /// under `WHERE`'s three-valued logic (`true` keeps, `false`/`null` drops, a
    /// non-boolean is a recoverable [`ExecError::TypeMismatch`]); the subquery is
    /// `true` as soon as one extended binding row survives it. A head variable
    /// already bound to `null` - an unmatched `OPTIONAL MATCH` node - yields
    /// `null` (matching Neo4j) rather than the `TypeMismatch` that anchoring a
    /// `MATCH` on a non-node would raise.
    fn eval_exists_subquery(
        &self,
        pattern: &PathPattern,
        predicate: Option<&Expression>,
        row: &Bindings,
        span: Span,
    ) -> ExecResultT<Value> {
        if let Some(name) = &pattern.head.variable {
            if matches!(row.get(name), Some(Value::Null)) {
                return Ok(Value::Null);
            }
        }
        for binding in self.match_own_path(pattern, row)? {
            match predicate {
                None => return Ok(Value::Bool(true)),
                Some(pred) => match self.eval(pred, &binding)? {
                    Value::Bool(true) => return Ok(Value::Bool(true)),
                    Value::Bool(false) | Value::Null => continue,
                    other => {
                        return Err(ExecError::TypeMismatch {
                            expected: "Bool".into(),
                            got: other.type_name().into(),
                            span,
                        })
                    }
                },
            }
        }
        Ok(Value::Bool(false))
    }

    /// Evaluate a counting subquery `COUNT { [MATCH] pattern [WHERE pred] }` -
    /// the **number** of matches of `pattern` that survive the optional inner
    /// `predicate`, relative to `row`.
    ///
    /// The integer-valued sibling of
    /// [`eval_exists_subquery`](Self::eval_exists_subquery): it uses the same
    /// [`match_path`](Self::match_path) primitive that drives `MATCH`, anchoring
    /// the pattern on already-bound variables, with the variables it introduces
    /// scoped to the subquery. Rather than short-circuiting on the first match,
    /// it counts every extended binding row for which the optional inner `WHERE`
    /// holds (three-valued logic: `true` counts, `false`/`null` does not, a
    /// non-boolean is a recoverable [`ExecError::TypeMismatch`]) and returns the
    /// total as an [`Value::Integer`]. A head variable already bound to `null` -
    /// an unmatched `OPTIONAL MATCH` node - yields `null` (matching Neo4j) rather
    /// than the `TypeMismatch` that anchoring a `MATCH` on a non-node would
    /// raise; no match yields `0`.
    fn eval_count_subquery(
        &self,
        pattern: &PathPattern,
        predicate: Option<&Expression>,
        row: &Bindings,
        span: Span,
    ) -> ExecResultT<Value> {
        if let Some(name) = &pattern.head.variable {
            if matches!(row.get(name), Some(Value::Null)) {
                return Ok(Value::Null);
            }
        }
        let mut count: i64 = 0;
        for binding in self.match_own_path(pattern, row)? {
            match predicate {
                None => count += 1,
                Some(pred) => match self.eval(pred, &binding)? {
                    Value::Bool(true) => count += 1,
                    Value::Bool(false) | Value::Null => continue,
                    other => {
                        return Err(ExecError::TypeMismatch {
                            expected: "Bool".into(),
                            got: other.type_name().into(),
                            span,
                        })
                    }
                },
            }
        }
        Ok(Value::Integer(count))
    }

    /// Evaluate a list comprehension `[var IN list WHERE pred | proj]`.
    ///
    /// The `list` expression is evaluated in the current `row`; a `Null` list
    /// propagates to `Null` (matching `UNWIND` / `IN` null handling) and a
    /// non-list is a recoverable [`ExecError::TypeMismatch`]. Each element is
    /// bound to `variable` in a *child* scope (a clone of `row` with the loop
    /// variable inserted, so it shadows any outer binding only for the duration
    /// of the comprehension), the optional `predicate` filters elements under
    /// `WHERE`'s three-valued logic (`true` keeps, `false`/`null` drops, a
    /// non-boolean is a type error), and `projection` (or the element itself
    /// when absent) is collected into the result list.
    #[allow(clippy::too_many_arguments)]
    fn eval_list_comprehension(
        &self,
        variable: &str,
        list: &Expression,
        predicate: Option<&Expression>,
        projection: Option<&Expression>,
        row: &Bindings,
        span: Span,
    ) -> ExecResultT<Value> {
        let items = match self.eval(list, row)? {
            Value::List(items) => items,
            Value::Null => return Ok(Value::Null),
            other => {
                return Err(ExecError::TypeMismatch {
                    expected: "List".into(),
                    got: other.type_name().into(),
                    span,
                })
            }
        };
        let mut out = Vec::new();
        for item in items {
            let mut scope = row.clone();
            scope.insert(variable.to_string(), item.clone());
            if let Some(pred) = predicate {
                match self.eval(pred, &scope)? {
                    Value::Bool(true) => {}
                    Value::Bool(false) | Value::Null => continue,
                    other => {
                        return Err(ExecError::TypeMismatch {
                            expected: "Bool".into(),
                            got: other.type_name().into(),
                            span,
                        })
                    }
                }
            }
            match projection {
                Some(proj) => out.push(self.eval(proj, &scope)?),
                None => out.push(item),
            }
        }
        Ok(Value::List(out))
    }

    /// Evaluate a list predicate `kind(var IN list WHERE pred)`
    /// (`all` / `any` / `none` / `single`).
    ///
    /// The `list` is evaluated in the current `row`; a `Null` list propagates
    /// to `Null` (mirroring `UNWIND` / `IN` / the list comprehension) and a
    /// non-list is a recoverable [`ExecError::TypeMismatch`]. Each element is
    /// bound to `variable` in a child scope and `pred` is evaluated under
    /// `WHERE`'s three-valued logic - `true`, `false`, or `Null` (unknown);
    /// a non-boolean is a type error. The per-element results are folded with
    /// three-valued quantifier semantics so an unknown can make the whole
    /// predicate `Null`:
    ///
    /// * `all`    - `false` if any element is `false`, else `Null` if any is
    ///   unknown, else `true` (empty list → `true`).
    /// * `any`    - `true` if any element is `true`, else `Null` if any is
    ///   unknown, else `false` (empty list → `false`).
    /// * `none`   - the negation of `any` (empty list → `true`).
    /// * `single` - `true` iff exactly one element is `true` *and* no element
    ///   is unknown; more than one `true` is `false`; an unknown that could
    ///   tip the count yields `Null` (empty list → `false`).
    fn eval_list_predicate(
        &self,
        kind: ListPredicateKind,
        variable: &str,
        list: &Expression,
        predicate: &Expression,
        row: &Bindings,
        span: Span,
    ) -> ExecResultT<Value> {
        let items = match self.eval(list, row)? {
            Value::List(items) => items,
            Value::Null => return Ok(Value::Null),
            other => {
                return Err(ExecError::TypeMismatch {
                    expected: "List".into(),
                    got: other.type_name().into(),
                    span,
                })
            }
        };
        let mut trues = 0usize;
        let mut falses = 0usize;
        let mut nulls = 0usize;
        for item in items {
            let mut scope = row.clone();
            scope.insert(variable.to_string(), item);
            match self.eval(predicate, &scope)? {
                Value::Bool(true) => trues += 1,
                Value::Bool(false) => falses += 1,
                Value::Null => nulls += 1,
                other => {
                    return Err(ExecError::TypeMismatch {
                        expected: "Bool".into(),
                        got: other.type_name().into(),
                        span,
                    })
                }
            }
        }
        let result = match kind {
            ListPredicateKind::All => {
                if falses > 0 {
                    Value::Bool(false)
                } else if nulls > 0 {
                    Value::Null
                } else {
                    Value::Bool(true)
                }
            }
            ListPredicateKind::Any => {
                if trues > 0 {
                    Value::Bool(true)
                } else if nulls > 0 {
                    Value::Null
                } else {
                    Value::Bool(false)
                }
            }
            ListPredicateKind::None => {
                if trues > 0 {
                    Value::Bool(false)
                } else if nulls > 0 {
                    Value::Null
                } else {
                    Value::Bool(true)
                }
            }
            ListPredicateKind::Single => {
                if trues > 1 {
                    Value::Bool(false)
                } else if nulls > 0 {
                    // An unknown could change the true-count, so the exact-one
                    // verdict is itself unknown.
                    Value::Null
                } else {
                    Value::Bool(trues == 1)
                }
            }
        };
        Ok(result)
    }

    /// Evaluate a `reduce(acc = init, var IN list | expr)` left fold.
    ///
    /// The seed `init` is evaluated once in the current `row` to prime the
    /// accumulator. The `list` is then evaluated in `row`; a `Null` list
    /// propagates to `Null` (mirroring `UNWIND` / `IN` / the comprehension and
    /// predicate forms) and a non-list is a recoverable
    /// [`ExecError::TypeMismatch`]. Each element is bound to `variable` and the
    /// running accumulator to `accumulator` in a *child* scope (a clone of
    /// `row`, so both names shadow any outer binding only for the duration of
    /// the fold), and `expr` computes the next accumulator value. The final
    /// accumulator is returned; an empty list yields the seed unchanged.
    #[allow(clippy::too_many_arguments)]
    fn eval_reduce(
        &self,
        accumulator: &str,
        init: &Expression,
        variable: &str,
        list: &Expression,
        expr: &Expression,
        row: &Bindings,
        span: Span,
    ) -> ExecResultT<Value> {
        let mut acc = self.eval(init, row)?;
        let items = match self.eval(list, row)? {
            Value::List(items) => items,
            Value::Null => return Ok(Value::Null),
            other => {
                return Err(ExecError::TypeMismatch {
                    expected: "List".into(),
                    got: other.type_name().into(),
                    span,
                })
            }
        };
        for item in items {
            let mut scope = row.clone();
            scope.insert(accumulator.to_string(), acc);
            scope.insert(variable.to_string(), item);
            acc = self.eval(expr, &scope)?;
        }
        Ok(acc)
    }

    /// Evaluate a `CASE` expression against a single binding row.
    ///
    /// * **Generic** form (`scrutinee` is `None`) - each `WHEN` condition is
    ///   a boolean predicate; the first arm whose condition is `true` wins.
    ///   `NULL` / `false` conditions are skipped, and a non-boolean condition
    ///   is an [`ExecError::TypeMismatch`] (matching `WHERE` semantics).
    /// * **Simple** form (`scrutinee` is `Some`) - the scrutinee is compared
    ///   for equality against each `WHEN` value; the first equal arm wins.
    ///   Equality uses Cypher three-valued logic ([`compare`]), so a `NULL`
    ///   scrutinee (or `NULL` arm value) never matches and falls through.
    ///
    /// If no arm matches, the `ELSE` value is returned, or `NULL` when there
    /// is no `ELSE`.
    fn eval_case(
        &self,
        scrutinee: Option<&Expression>,
        arms: &[(Expression, Expression)],
        else_branch: Option<&Expression>,
        row: &Bindings,
    ) -> ExecResultT<Value> {
        match scrutinee {
            Some(scrut_expr) => {
                let scrut = self.eval(scrut_expr, row)?;
                for (when, then) in arms {
                    let when_val = self.eval(when, row)?;
                    if matches!(
                        compare(BinaryOp::Eq, scrut.clone(), when_val, when.span())?,
                        Value::Bool(true)
                    ) {
                        return self.eval(then, row);
                    }
                }
            }
            None => {
                for (when, then) in arms {
                    match self.eval(when, row)? {
                        Value::Bool(true) => return self.eval(then, row),
                        Value::Bool(false) | Value::Null => {}
                        other => {
                            return Err(ExecError::TypeMismatch {
                                expected: "Boolean".into(),
                                got: other.type_name().into(),
                                span: when.span(),
                            });
                        }
                    }
                }
            }
        }
        match else_branch {
            Some(e) => self.eval(e, row),
            None => Ok(Value::Null),
        }
    }

    /// Evaluate a `CASE` expression whose arms may contain aggregations
    /// (`00142`), folding every sub-expression over the bindings of one
    /// group via [`eval_with_agg`](Self::eval_with_agg).
    ///
    /// Semantics are identical to [`eval_case`](Self::eval_case) - generic
    /// (boolean `WHEN`) and simple (scrutinee-equality) forms, three-valued
    /// `WHEN` handling, `NULL` on no-match-without-`ELSE` - the only
    /// difference is that each scrutinee / `WHEN` / `THEN` / `ELSE` is
    /// reduced across the group rather than read from a single row, so a
    /// nested `count(*)` / `sum(x)` / … contributes its aggregated value.
    fn eval_case_with_agg(
        &self,
        scrutinee: Option<&Expression>,
        arms: &[(Expression, Expression)],
        else_branch: Option<&Expression>,
        group_rows: &[Bindings],
    ) -> ExecResultT<Value> {
        match scrutinee {
            Some(scrut_expr) => {
                let scrut = self.eval_with_agg(scrut_expr, group_rows)?;
                for (when, then) in arms {
                    let when_val = self.eval_with_agg(when, group_rows)?;
                    if matches!(
                        compare(BinaryOp::Eq, scrut.clone(), when_val, when.span())?,
                        Value::Bool(true)
                    ) {
                        return self.eval_with_agg(then, group_rows);
                    }
                }
            }
            None => {
                for (when, then) in arms {
                    match self.eval_with_agg(when, group_rows)? {
                        Value::Bool(true) => return self.eval_with_agg(then, group_rows),
                        Value::Bool(false) | Value::Null => {}
                        other => {
                            return Err(ExecError::TypeMismatch {
                                expected: "Boolean".into(),
                                got: other.type_name().into(),
                                span: when.span(),
                            });
                        }
                    }
                }
            }
        }
        match else_branch {
            Some(e) => self.eval_with_agg(e, group_rows),
            None => Ok(Value::Null),
        }
    }

    /// Dispatch a non-aggregation (scalar) function call.
    ///
    /// Recognises `similar(...)` - drevo's joint graph+vector predicate
    /// (`00077`) - `keywords(...)` - BM25-IDF keyword extraction (`00132`) -
    /// and the built-in string / numeric / list library ([`call_scalar`],
    /// `00138`). Every other name stays [`ExecError::Unsupported`] so callers
    /// get a deterministic "not yet" rather than a silent wrong answer.
    fn eval_scalar_function(
        &self,
        name: &[String],
        args: &[Expression],
        row: &Bindings,
        span: Span,
    ) -> ExecResultT<Value> {
        self.guard_function(name)?;
        if name.len() == 1 && name[0].eq_ignore_ascii_case("similar") {
            return self.eval_similar(args, row, span);
        }
        if name.len() == 1 && name[0].eq_ignore_ascii_case("keywords") {
            return self.eval_keywords(args, row, span);
        }
        if name.len() == 1 && name[0].eq_ignore_ascii_case("startNode") {
            return self.eval_endpoint_node("startNode", Endpoint::Start, args, row, span);
        }
        if name.len() == 1 && name[0].eq_ignore_ascii_case("endNode") {
            return self.eval_endpoint_node("endNode", Endpoint::End, args, row, span);
        }
        let lower = name.join(".").to_ascii_lowercase();
        if is_sequence_function(&lower) {
            return self.eval_sequence_function(&lower, args, row, span);
        }
        if is_builtin_scalar_function(&lower) {
            let mut values = Vec::with_capacity(args.len());
            for arg in args {
                values.push(self.eval(arg, row)?);
            }
            return call_scalar(&lower, values, span);
        }
        if is_aggregation_name(name) {
            return Err(misplaced_aggregate(name, span));
        }
        Err(ExecError::Unsupported {
            feature: format!("function call `{}`", name.join(".")),
            span,
        })
    }

    /// `drevo.sequence.next(name)` hands out the sequence's next value;
    /// `drevo.sequence.current(name)` is the last one handed out, or `null`
    /// before the first (#644). Values are outside transactions: a rolled
    /// back statement leaves a gap.
    fn eval_sequence_function(
        &self,
        lower: &str,
        args: &[Expression],
        row: &Bindings,
        span: Span,
    ) -> ExecResultT<Value> {
        let shown = if lower.ends_with("next") {
            "drevo.sequence.next"
        } else {
            "drevo.sequence.current"
        };
        let [arg] = args else {
            return Err(ExecError::InvalidFunctionCall {
                name: shown.to_string(),
                message: format!(
                    "expected 1 argument (the sequence name), got {}",
                    args.len()
                ),
                span,
            });
        };
        let name = match self.eval(arg, row)? {
            Value::String(s) => s,
            Value::Null => return Ok(Value::Null),
            other => {
                return Err(ExecError::InvalidFunctionCall {
                    name: shown.to_string(),
                    message: format!("the sequence name must be a string, got {other:?}"),
                    span,
                })
            }
        };
        let svc = self
            .native_semantic
            .ok_or_else(|| Self::engine_capability(shown))?;
        let sequences = svc.graph().sequences();
        if shown == "drevo.sequence.next" {
            sequences
                .next(&name)
                .map(Value::Integer)
                .map_err(|e| sequence_error(shown, e, span))
        } else {
            match sequences.get(&name) {
                Some(info) => Ok(info.current.map_or(Value::Null, Value::Integer)),
                None => Err(sequence_error(
                    shown,
                    crate::sequence::SequenceError::NotFound(name),
                    span,
                )),
            }
        }
    }

    /// Evaluate `startNode(rel)` / `endNode(rel)` (issue #232) - the source /
    /// target node of a relationship.
    ///
    /// A [`RelationshipValue`] carries only the endpoint *ids*, so the node is
    /// resolved through the graph (`Drevo::get_node`); this is why
    /// the two functions live here (DB access) rather than in the pure
    /// [`call_scalar`] library. Semantics mirror Neo4j:
    ///
    /// * `NULL` argument → `NULL` (so it composes with `OPTIONAL MATCH`);
    /// * a non-relationship argument is a recoverable
    ///   [`ExecError::InvalidFunctionCall`];
    /// * a dangling endpoint (the node was deleted out from under the edge)
    ///   yields `NULL` rather than erroring.
    fn eval_endpoint_node(
        &self,
        fn_name: &str,
        which: Endpoint,
        args: &[Expression],
        row: &Bindings,
        span: Span,
    ) -> ExecResultT<Value> {
        if args.len() != 1 {
            return Err(ExecError::InvalidFunctionCall {
                name: fn_name.into(),
                message: format!("expected 1 argument (relationship), got {}", args.len()),
                span,
            });
        }
        match self.eval(&args[0], row)? {
            Value::Null => Ok(Value::Null),
            Value::Relationship(rv) => {
                let node_id = match which {
                    Endpoint::Start => rv.from_id,
                    Endpoint::End => rv.to_id,
                };
                match self.engine().get_node(node_id)? {
                    // A node the signed-in user may not see is null (#636).
                    Some(node) => Ok(self
                        .visible_node(node_to_value(&node))
                        .map_or(Value::Null, Value::Node)),
                    None => Ok(Value::Null),
                }
            }
            other => Err(ExecError::InvalidFunctionCall {
                name: fn_name.into(),
                message: format!("argument must be a Relationship, got {}", other.type_name()),
                span,
            }),
        }
    }

    /// Evaluate `keywords(text, k [, stem])` - the top-`k` salient terms of
    /// `text`, ranked by term-frequency × BM25 IDF over the indexed corpus.
    ///
    /// Returns a `Value::List` of `Value::String`. An optional third boolean
    /// argument enables Porter stemming (collapsing morphological variants);
    /// it defaults to `false`.
    ///
    /// `NULL` propagation mirrors `similar(...)`: a `NULL` `text` (most
    /// commonly a node that lacks the property) or a `NULL`/zero `k` yields
    /// an **empty list**, not an error - so scanning a heterogeneous label
    /// quietly skips rows with no text instead of aborting. This is also what
    /// lets the intended faceted idiom
    /// `MATCH (n) UNWIND keywords(n.body, 5) AS kw RETURN kw, count(*)`
    /// behave well once the `UNWIND` clause is implemented (a separate
    /// executor feature; `UNWIND` parses but is not yet executable). Wrong
    /// argument *types* (non-string text, non-integer `k`, non-boolean stem
    /// flag) are genuine errors ([`ExecError::InvalidFunctionCall`]).
    fn eval_keywords(&self, args: &[Expression], row: &Bindings, span: Span) -> ExecResultT<Value> {
        if args.len() != 2 && args.len() != 3 {
            return Err(ExecError::InvalidFunctionCall {
                name: "keywords".into(),
                message: format!(
                    "expected 2 or 3 arguments (text, k[, stem]), got {}",
                    args.len()
                ),
                span,
            });
        }

        let text = self.eval(&args[0], row)?;
        let k = self.eval(&args[1], row)?;

        // NULL text / k => no keywords (never an error).
        let text = match text {
            Value::Null => return Ok(Value::List(Vec::new())),
            Value::String(s) => s,
            other => {
                return Err(ExecError::InvalidFunctionCall {
                    name: "keywords".into(),
                    message: format!("text argument must be a String, got {}", other.type_name()),
                    span,
                })
            }
        };
        let k = match k {
            Value::Null => 0,
            // A negative count is meaningless; treat it as zero (empty list).
            Value::Integer(i) => i.max(0) as usize,
            other => {
                return Err(ExecError::InvalidFunctionCall {
                    name: "keywords".into(),
                    message: format!("k argument must be an Integer, got {}", other.type_name()),
                    span,
                })
            }
        };

        let stem = match args.get(2) {
            None => false,
            Some(expr) => match self.eval(expr, row)? {
                Value::Null => false,
                Value::Bool(b) => b,
                other => {
                    return Err(ExecError::InvalidFunctionCall {
                        name: "keywords".into(),
                        message: format!(
                            "stem argument must be a Boolean, got {}",
                            other.type_name()
                        ),
                        span,
                    })
                }
            },
        };

        // Compute the corpus statistics from the native FTS index; without one
        // attached the procedure is unavailable (no KV secondary fallback).
        let Some(fts) = self.native_fts else {
            return Err(Self::engine_capability("keywords()"));
        };
        let terms = crate::fts::keywords::extract_keywords_scored(
            &text,
            k,
            stem,
            fts.doc_count(),
            &|term_trigrams| Ok(fts.trigram_df(term_trigrams)),
        )?;
        Ok(Value::List(terms.into_iter().map(Value::String).collect()))
    }

    /// Evaluate `similar(vector, query, threshold)` - `true` when the
    /// cosine similarity between the first two embeddings is at least
    /// `threshold`.
    ///
    /// Embeddings reach the executor as `Value::List` of numbers (a JSON
    /// array node property). A `NULL` in any argument - most commonly a
    /// node that simply lacks the embedding property - propagates to
    /// `NULL`, which `WHERE` treats as falsy; this lets a similarity
    /// filter scan a heterogeneous label without erroring on the nodes
    /// that have no vector. Genuine data errors (a non-list argument, a
    /// non-numeric element, a dimension mismatch, a zero-magnitude
    /// operand) surface as [`ExecError::InvalidFunctionCall`].
    fn eval_similar(&self, args: &[Expression], row: &Bindings, span: Span) -> ExecResultT<Value> {
        if args.len() != 3 {
            return Err(ExecError::InvalidFunctionCall {
                name: "similar".into(),
                message: format!(
                    "expected 3 arguments (vector, query, threshold), got {}",
                    args.len()
                ),
                span,
            });
        }
        let lhs = self.eval(&args[0], row)?;
        let rhs = self.eval(&args[1], row)?;
        let threshold = self.eval(&args[2], row)?;

        // NULL propagation: a missing embedding / query / threshold makes
        // the whole predicate NULL (falsy under WHERE), never an error.
        if matches!(lhs, Value::Null)
            || matches!(rhs, Value::Null)
            || matches!(threshold, Value::Null)
        {
            return Ok(Value::Null);
        }

        let a = similar_operand(&lhs, "similar", "vector", span)?;
        let b = similar_operand(&rhs, "similar", "query", span)?;
        let threshold = threshold
            .as_number()
            .ok_or_else(|| ExecError::InvalidFunctionCall {
                name: "similar".into(),
                message: format!("threshold must be a number, got {}", threshold.type_name()),
                span,
            })?;

        let score = cosine_similarity(&a, &b).map_err(|e| ExecError::InvalidFunctionCall {
            name: "similar".into(),
            message: e.to_string(),
            span,
        })?;
        Ok(Value::Bool(f64::from(score) >= threshold))
    }

    fn eval_usize(&self, expr: &Expression, row: &Bindings) -> ExecResultT<usize> {
        let value = self.eval(expr, row)?;
        match value {
            Value::Integer(i) if i >= 0 => Ok(i as usize),
            Value::Integer(_) => Err(ExecError::TypeMismatch {
                expected: "non-negative Integer".into(),
                got: "negative Integer".into(),
                span: expr.span(),
            }),
            other => Err(ExecError::TypeMismatch {
                expected: "Integer".into(),
                got: other.type_name().into(),
                span: expr.span(),
            }),
        }
    }

    fn eval_map(
        &self,
        map: &Option<MapLiteral>,
        row: &Bindings,
    ) -> ExecResultT<BTreeMap<String, Value>> {
        let mut out = BTreeMap::new();
        if let Some(map) = map {
            for (k, expr) in &map.entries {
                out.insert(k.clone(), self.eval(expr, row)?);
            }
        }
        Ok(out)
    }
}

// ===== Pure helpers =========================================================

/// `YIELD` items for every output column of a procedure - what `YIELD *` / a
/// bare `SHOW … WHERE` means.
fn yield_all(columns: &[&str], span: Span) -> Vec<YieldItem> {
    columns
        .iter()
        .map(|col| YieldItem {
            name: (*col).to_string(),
            alias: None,
            span,
        })
        .collect()
}

/// The POLE+O long-term memory entity types (issue #533) - neo4j-agent-memory's
/// `type` values - each with the PascalCase label an entity carries next to
/// `:Entity`.
/// A provenance map resolved against the graph before anything is written.
struct ProvenancePlan {
    /// The source cited: given, or the cited chunk's.
    source_id: Option<String>,
    /// The chunk cited.
    chunk_id: Option<String>,
    /// The cited chunk's text, to check a quote against.
    text: Option<String>,
    /// The parsed map.
    provenance: Provenance,
}

/// What a provenance map cites, after its source / chunk maps are written.
struct Cited {
    source_id: Option<String>,
    chunk_id: Option<String>,
    source: Option<Arc<NodeValue>>,
    chunk: Option<Arc<NodeValue>>,
}

/// One `drevo.memory.evidence` row before its source is looked up:
/// `(chunk, quote, offset, fact)`.
type EvidenceRow = (Arc<NodeValue>, Value, Value, Option<Arc<RelationshipValue>>);

/// An `InvalidProcedureCall` of `proc_name` saying `message`.
fn memory_refusal(proc_name: &str, message: String, span: Span) -> ExecError {
    ExecError::InvalidProcedureCall {
        name: proc_name.to_string(),
        message,
        span,
    }
}

/// The length of `s` in characters, as Cypher's `size()` counts it.
fn char_len(s: &str) -> i64 {
    i64::try_from(s.chars().count()).unwrap_or(i64::MAX)
}

const MEMORY_ENTITY_TYPES: [(&str, &str); 5] = [
    ("PERSON", "Person"),
    ("OBJECT", "Object"),
    ("LOCATION", "Location"),
    ("EVENT", "Event"),
    ("ORGANIZATION", "Organization"),
];

/// The output column signature of a built-in `CALL` procedure, or `None`
/// if `name` is not a known procedure.
///
/// drevo ships only read-only schema-introspection procedures. Each
/// returns a single column; the slice order defines the positional layout
/// [`Executor::invoke_procedure`] produces and the standalone (`YIELD`-less)
/// result columns.
/// The weighted path procedure, `drevo.path.weighted`.
const WEIGHTED_PATH: &str = "drevo.path.weighted";

/// The public-transport routing procedure, `drevo.path.timetable`.
const TIMETABLE: &str = "drevo.path.timetable";

/// The `drevo.path.reachable` procedure: every node within a cost budget.
const REACHABLE: &str = "drevo.path.reachable";

/// The `drevo.spatial.nearest` procedure: the nodes nearest to a point.
const NEAREST: &str = "drevo.spatial.nearest";

/// The `drevo.pagerank.personalized` procedure: PageRank teleporting to
/// source nodes (#781).
const PERSONALIZED_PAGERANK: &str = "drevo.pagerank.personalized";

/// The `drevo.search.hybrid` procedure: BM25 and vector retrieval over nodes,
/// fused with Reciprocal Rank Fusion.
const HYBRID: &str = "drevo.search.hybrid";

/// The `drevo.graph.expand` procedure: the nodes within k hops of seed nodes.
const EXPAND: &str = "drevo.graph.expand";

/// The `via` column of `drevo.graph.expand` / `drevo.rag.retrieve`: the
/// relationship that first reached a node, as a map.
fn via_value(via: &crate::traversal::ExpandVia) -> Value {
    let int = |n: u64| Value::Integer(i64::try_from(n).unwrap_or(i64::MAX));
    Value::Map(BTreeMap::from([
        ("fromId".to_string(), int(via.from_id)),
        ("relId".to_string(), int(via.rel_id)),
        ("relType".to_string(), Value::String(via.rel_type.clone())),
        (
            "direction".to_string(),
            Value::String(if via.outgoing { "out" } else { "in" }.to_string()),
        ),
    ]))
}

/// The `drevo.rag.retrieve` procedure: the ranked nodes that answer a
/// question.
const RAG_RETRIEVE: &str = "drevo.rag.retrieve";

/// The `drevo.rag.context` procedure: those nodes as LLM-ready text within
/// a token budget.
const RAG_CONTEXT: &str = "drevo.rag.context";

/// The seeds of a graph-RAG retrieval with their search scores, best first,
/// and the search mode that ran.
type RagSeeds = (
    Vec<(Arc<NodeValue>, f64)>,
    crate::cypher::hybrid::HybridMode,
);

/// What the graph-RAG pipeline retrieved in the scope that ran.
struct RagScoped {
    /// The ranked nodes and the relationships between them.
    subgraph: crate::rag::Subgraph,
    /// The search mode that ran.
    mode: crate::cypher::hybrid::HybridMode,
    /// The node the expansion stopped at when it hit `maxNodes`.
    cut: Option<Arc<NodeValue>>,
    /// The scope that ran.
    scope: crate::rag::config::Scope,
    /// What picked the scope under `scope: 'auto'`; `None` for a named scope.
    decider: Option<crate::rag::config::Decider>,
}

/// What the graph-RAG pipeline built for one `drevo.rag.context` call.
struct RagBuilt {
    /// The ranked nodes and the relationships between them.
    subgraph: crate::rag::Subgraph,
    /// The search mode that ran.
    mode: crate::cypher::hybrid::HybridMode,
    /// The text written within the budget.
    rendered: crate::rag::serialize::Rendered,
    /// The node the expansion stopped at when it hit `maxNodes`.
    cut: Option<Arc<NodeValue>>,
    /// Whether the nodes came from the seeds' neighbourhood or from
    /// community summaries.
    scope: crate::rag::config::Scope,
    /// What picked the scope under `scope: 'auto'`; `None` for a named scope.
    decider: Option<crate::rag::config::Decider>,
}

/// A decider as a row value: its name, or `null` for a named scope.
fn decider_value(decider: Option<crate::rag::config::Decider>) -> Value {
    decider.map_or(Value::Null, |d| Value::String(d.as_str().to_string()))
}

impl RagBuilt {
    /// Whether the expansion hit its node cap or a node did not fit.
    fn truncated(&self) -> bool {
        self.subgraph.truncated || self.rendered.skipped > 0
    }
}

/// The `drevo.rag.traces` procedure: the newest context traces.
const RAG_TRACES: &str = "drevo.rag.traces";

/// The `drevo.rag.explain` procedure: what one context was made of.
const RAG_EXPLAIN: &str = "drevo.rag.explain";

/// The `drevo.rag.replay` procedure: a traced context re-run now.
const RAG_REPLAY: &str = "drevo.rag.replay";

/// The `drevo.rag.pruneTraces` procedure: delete older context traces.
const RAG_PRUNE: &str = "drevo.rag.pruneTraces";

/// The `drevo.search.hybridRelationships` procedure: the relationship twin of
/// [`HYBRID`].
const HYBRID_RELS: &str = "drevo.search.hybridRelationships";

/// The capability a `drevo.search.hybrid` vector leg needs and lacks when no
/// text embedder is installed.
const HYBRID_EMBEDDING: &str = "semantic embedding (see drevo.semantic.status())";

/// Note, once per process at DEBUG, that `drevo.search.hybrid` in mode
/// `'auto'` ran BM25 only because no text embedder is installed - the
/// documented degradation, so not a warning.
fn log_hybrid_without_embedder() {
    #[cfg(feature = "http")]
    {
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| {
            tracing::debug!(
                "drevo.search.hybrid: no text embedder installed; mode 'auto' runs BM25 only"
            );
        });
    }
}

/// Warn that `drevo.search.hybrid` in mode `'auto'` ranked by BM25 only
/// because the installed embedder failed on the query text.
fn log_hybrid_embedder_failure(error: &ExecError) {
    #[cfg(feature = "http")]
    tracing::warn!(
        error = %error,
        "drevo.search.hybrid: embedding the query failed; mode 'auto' ranks by BM25 only"
    );
    #[cfg(not(feature = "http"))]
    let _ = error;
}

/// The fused hits of a hybrid search: each item with its fused ranks.
type HybridHits = Vec<(Value, crate::cypher::hybrid::Fused<u64>)>;

/// The text of a hybrid-search candidate a reranker reads: its `property`
/// when one is named, else - for a node - its title and body, one per line.
/// `None` when that text is missing or empty.
fn rerank_text(
    properties: &BTreeMap<String, Value>,
    property: Option<&str>,
    items: HybridItems,
) -> Option<String> {
    let text = |key: &str| match properties.get(key) {
        Some(Value::String(s)) if !s.is_empty() => Some(s.as_str()),
        _ => None,
    };
    match (property, items) {
        (Some(key), _) => text(key).map(str::to_string),
        (None, HybridItems::Nodes) => {
            let parts: Vec<&str> = ["title", "body"].into_iter().filter_map(text).collect();
            (!parts.is_empty()).then(|| parts.join("\n"))
        }
        (None, HybridItems::Relationships) => None,
    }
}

/// What a hybrid search ranks: nodes of a label or relationships of a type.
#[derive(Clone, Copy)]
enum HybridItems {
    Nodes,
    Relationships,
}

impl HybridItems {
    /// The name of the argument that picks the vector target.
    fn target(self) -> &'static str {
        match self {
            Self::Nodes => "label",
            Self::Relationships => "type",
        }
    }
}

/// A `drevo.spatial.nearest` argument error.
fn nearest_refusal(message: String, span: Span) -> ExecError {
    ExecError::InvalidProcedureCall {
        name: NEAREST.into(),
        message,
        span,
    }
}

/// The `{lat, lon}` point of `drevo.spatial.nearest`, in degrees; `None` for
/// `null`.
fn nearest_point(value: &Value, span: Span) -> ExecResultT<Option<(f64, f64)>> {
    let refuse = || {
        nearest_refusal(
            format!(
                "the point must be a map {{lat: …, lon: …}} of two numbers, got {}",
                match value {
                    Value::Map(_) => "a map without them".to_string(),
                    other => other.type_name().to_string(),
                }
            ),
            span,
        )
    };
    match value {
        Value::Null => Ok(None),
        Value::Map(map) => {
            let number = |key: &str| map.get(key).and_then(option_number);
            match (number("lat"), number("lon")) {
                (Some(lat), Some(lon)) => Ok(Some((lat, lon))),
                _ => Err(refuse()),
            }
        }
        _ => Err(refuse()),
    }
}

/// The options map of `drevo.spatial.nearest`:
///
/// * `lat`, `lon` - the position properties, in degrees (default `lat` and
///   `lon`);
/// * `k` - how many nodes, a non-negative integer (default 1);
/// * `maxMeters` - only nodes at most this far away;
/// * `where` - a map: only nodes whose properties equal its values.
///
/// `null` options, and `null` values, mean the defaults.
fn nearest_options(value: &Value, span: Span) -> ExecResultT<crate::spatial::NearestOptions> {
    let mut options = crate::spatial::NearestOptions::default();
    let map = match value {
        Value::Null => return Ok(options),
        Value::Map(map) => map,
        other => {
            return Err(nearest_refusal(
                format!("options must be a map, got {}", other.type_name()),
                span,
            ));
        }
    };
    for (key, v) in map {
        if matches!(v, Value::Null) {
            continue;
        }
        match key.as_str() {
            "lat" | "lon" => {
                let Value::String(name) = v else {
                    return Err(nearest_refusal(
                        format!("{key} must be a property name, got {}", v.type_name()),
                        span,
                    ));
                };
                if key == "lat" {
                    options.lat = name.clone();
                } else {
                    options.lon = name.clone();
                }
            }
            "k" => {
                options.k = match v {
                    Value::Integer(k) => usize::try_from(*k).ok(),
                    _ => None,
                }
                .ok_or_else(|| {
                    nearest_refusal(format!("k must be a non-negative integer, got {v:?}"), span)
                })?;
            }
            "maxMeters" => {
                options.max_meters =
                    Some(option_number(v).filter(|m| *m >= 0.0).ok_or_else(|| {
                        nearest_refusal(
                            format!("maxMeters must be a non-negative number of metres, got {v:?}"),
                            span,
                        )
                    })?);
            }
            "where" => {
                let Value::Map(wanted) = v else {
                    return Err(nearest_refusal(
                        format!(
                            "where must be a map of property values, got {}",
                            v.type_name()
                        ),
                        span,
                    ));
                };
                for (property, want) in wanted {
                    let want = value_to_json(want).ok_or_else(|| {
                        nearest_refusal(format!("where.{property} must be a property value"), span)
                    })?;
                    options.filter.push((property.clone(), want));
                }
            }
            other => {
                return Err(nearest_refusal(
                    format!("unknown option `{other}`; expected lat, lon, k, maxMeters or where"),
                    span,
                ));
            }
        }
    }
    Ok(options)
}

/// A start or end node of a path procedure: a node's id, or `None` for
/// `null`.
fn path_endpoint(value: &Value, procedure: &str, span: Span) -> ExecResultT<Option<u64>> {
    match value {
        Value::Node(n) => Ok(Some(n.id)),
        Value::Null => Ok(None),
        other => Err(ExecError::InvalidProcedureCall {
            name: procedure.into(),
            message: if procedure == WEIGHTED_PATH {
                format!("the start and end must be nodes, got {}", other.type_name())
            } else {
                format!("the start must be a node, got {}", other.type_name())
            },
            span,
        }),
    }
}

/// The `starts` / `ends` of `drevo.path.timetable`: a list of `{node, cost}`
/// maps; `null` entries, and entries whose node is `null`, are skipped.
fn timetable_endpoints(
    value: &Value,
    what: &str,
    span: Span,
) -> ExecResultT<Vec<crate::timetable::Endpoint>> {
    let refuse = |message: String| ExecError::InvalidProcedureCall {
        name: TIMETABLE.into(),
        message,
        span,
    };
    let items = match value {
        Value::List(items) => items,
        Value::Null => return Ok(Vec::new()),
        other => {
            return Err(refuse(format!(
                "the {what}s must be a list of {{node, cost}} maps, got {}",
                other.type_name()
            )));
        }
    };
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        let (node, cost) = match item {
            Value::Null => continue,
            Value::Map(m) => {
                if let Some(unknown) = m.keys().find(|k| !matches!(k.as_str(), "node" | "cost")) {
                    return Err(refuse(format!(
                        "unknown key `{unknown}` in a {what}; expected node and cost"
                    )));
                }
                let node = match m.get("node") {
                    None | Some(Value::Null) => continue,
                    Some(Value::Node(n)) => n.id,
                    Some(other) => {
                        return Err(refuse(format!(
                            "a {what}'s node must be a node, got {}",
                            other.type_name()
                        )));
                    }
                };
                let cost = match m.get("cost") {
                    None | Some(Value::Null) => 0,
                    Some(v) => timetable_seconds(v).filter(|c| *c >= 0).ok_or_else(|| {
                        refuse(format!(
                            "a {what}'s cost must be a non-negative number of seconds, got {}",
                            v.type_name()
                        ))
                    })?,
                };
                (node, cost)
            }
            other => {
                return Err(refuse(format!(
                    "each {what} must be a {{node, cost}} map, got {}",
                    other.type_name()
                )));
            }
        };
        out.push(crate::timetable::Endpoint { node, cost });
    }
    Ok(out)
}

/// A whole number of seconds: an integer, or a float without a fraction.
fn timetable_seconds(v: &Value) -> Option<i64> {
    match v {
        Value::Integer(i) => Some(*i),
        Value::Float(f) if f.is_finite() && f.fract() == 0.0 => Some(*f as i64),
        _ => None,
    }
}

/// The options map of `drevo.path.timetable`:
///
/// - `departAt` - when the journey starts, in seconds after midnight of the
///   query date;
/// - `arriveBy` - when to be at the destination at the latest, on the same
///   clock; exactly one of `departAt` and `arriveBy` is required, and
///   `arriveBy` comes back as the second value;
/// - `days` - the service days whose trips may run, each `{offset, services}`:
///   seconds added to its trips' times (`0` today, `-86400` yesterday) and
///   the service ids running that day (required);
/// - `hops` - `{relType, dep, arr, trip, service}`: the hop relationship type
///   and its list properties (default `'HOP'`, `'dep'`, `'arr'`, `'trip'`,
///   `'svc'`);
/// - `walk` - `{relTypes, cost}`: footpath relationship types and their
///   seconds property; no walking between stops when absent;
/// - `minTransfer` - seconds a change of vehicles takes at least, at one stop
///   or over footpaths (default 0);
/// - `maxTransfers` - the most vehicle changes (default 4);
/// - `maxDuration` - journeys arriving later than `departAt` plus this, or
///   leaving earlier than `arriveBy` minus this, are not returned;
/// - `maxWalk` - the most seconds of footpaths in a row, between rides or
///   after the start (no bound when absent).
fn timetable_options(
    value: &Value,
    span: Span,
) -> ExecResultT<(crate::timetable::TimetableOptions, Option<i64>)> {
    use crate::timetable::{HopFields, ServiceDay, TimetableOptions, WalkFields};
    let refuse = |message: String| ExecError::InvalidProcedureCall {
        name: TIMETABLE.into(),
        message,
        span,
    };
    let seconds = |key: &str, v: &Value| {
        timetable_seconds(v).ok_or_else(|| {
            refuse(format!(
                "{key} must be a whole number of seconds, got {}",
                v.type_name()
            ))
        })
    };
    let Value::Map(map) = value else {
        return Err(refuse(format!(
            "the options must be a map, got {}",
            value.type_name()
        )));
    };
    let mut options = TimetableOptions::default();
    let mut depart_at = None;
    let mut arrive_by = None;
    let mut days = None;
    for (key, v) in map {
        match (key.as_str(), v) {
            (_, Value::Null) => {}
            ("departAt", v) => depart_at = Some(seconds("departAt", v)?),
            ("arriveBy", v) => arrive_by = Some(seconds("arriveBy", v)?),
            ("days", Value::List(items)) => {
                let mut list = Vec::with_capacity(items.len());
                for item in items {
                    let Value::Map(day) = item else {
                        return Err(refuse(format!(
                            "each day must be a map {{offset, services}}, got {}",
                            item.type_name()
                        )));
                    };
                    if let Some(unknown) = day
                        .keys()
                        .find(|k| !matches!(k.as_str(), "offset" | "services"))
                    {
                        return Err(refuse(format!(
                            "unknown day key `{unknown}`; expected offset and services"
                        )));
                    }
                    let offset = match day.get("offset") {
                        None | Some(Value::Null) => 0,
                        Some(v) => seconds("a day's offset", v)?,
                    };
                    let services = match day.get("services") {
                        Some(Value::List(ids)) => ids
                            .iter()
                            .map(|id| match id {
                                Value::Integer(i) => Ok(*i),
                                other => Err(refuse(format!(
                                    "a day's services must be integer service ids, got {}",
                                    other.type_name()
                                ))),
                            })
                            .collect::<ExecResultT<Vec<i64>>>()?,
                        _ => {
                            return Err(refuse(
                                "each day needs services, the list of service ids running that day"
                                    .into(),
                            ));
                        }
                    };
                    list.push(ServiceDay { offset, services });
                }
                days = Some(list);
            }
            ("days", other) => {
                return Err(refuse(format!(
                    "days must be a list of {{offset, services}} maps, got {}",
                    other.type_name()
                )));
            }
            ("hops", Value::Map(h)) => {
                let mut fields = HopFields::default();
                for (k, v) in h {
                    let Value::String(name) = v else {
                        return Err(refuse(format!(
                            "hops {k} must be a name, got {}",
                            v.type_name()
                        )));
                    };
                    let slot = match k.as_str() {
                        "relType" => &mut fields.kind,
                        "dep" => &mut fields.dep,
                        "arr" => &mut fields.arr,
                        "trip" => &mut fields.trip,
                        "service" => &mut fields.service,
                        _ => {
                            return Err(refuse(format!(
                                "unknown hops option `{k}`; expected relType, dep, arr, trip or service"
                            )));
                        }
                    };
                    *slot = name.clone();
                }
                options.hops = fields;
            }
            ("walk", Value::Map(w)) => {
                if let Some(unknown) = w
                    .keys()
                    .find(|k| !matches!(k.as_str(), "relTypes" | "cost"))
                {
                    return Err(refuse(format!(
                        "unknown walk option `{unknown}`; expected relTypes and cost"
                    )));
                }
                let kinds = match w.get("relTypes") {
                    Some(Value::List(items)) => items
                        .iter()
                        .map(|i| match i {
                            Value::String(s) => Ok(s.clone()),
                            other => Err(refuse(format!(
                                "walk relTypes must list relationship types as strings, got {}",
                                other.type_name()
                            ))),
                        })
                        .collect::<ExecResultT<Vec<String>>>()?,
                    _ => {
                        return Err(refuse(
                            "walk needs relTypes, the list of footpath relationship types".into(),
                        ));
                    }
                };
                let Some(Value::String(cost)) = w.get("cost") else {
                    return Err(refuse(
                        "walk needs cost, the footpath property holding seconds".into(),
                    ));
                };
                options.walk = Some(WalkFields {
                    kinds,
                    cost: cost.clone(),
                });
            }
            ("minTransfer", v) => options.min_transfer = seconds("minTransfer", v)?,
            ("maxTransfers", Value::Integer(n)) if *n >= 0 => {
                options.max_transfers = usize::try_from(*n).unwrap_or(usize::MAX);
            }
            ("maxTransfers", other) => {
                return Err(refuse(format!(
                    "maxTransfers must be a non-negative integer, got {}",
                    match other {
                        Value::Integer(n) => n.to_string(),
                        other => other.type_name().to_string(),
                    }
                )));
            }
            ("maxDuration", v) => options.max_duration = Some(seconds("maxDuration", v)?),
            ("maxWalk", v) => options.max_walk = Some(seconds("maxWalk", v)?),
            ("hops" | "walk", other) => {
                return Err(refuse(format!(
                    "{key} must be a map, got {}",
                    other.type_name()
                )));
            }
            (unknown, _) => {
                return Err(refuse(format!(
                    "unknown option `{unknown}`; expected departAt, arriveBy, days, hops, \
                     walk, minTransfer, maxTransfers, maxDuration or maxWalk"
                )));
            }
        }
    }
    match (depart_at, arrive_by) {
        (Some(t), None) => options.depart_at = t,
        (None, Some(_)) => {}
        (Some(_), Some(_)) => {
            return Err(refuse(
                "departAt and arriveBy exclude each other: give the time to leave or the time \
                 to be there, not both"
                    .into(),
            ));
        }
        (None, None) => {
            return Err(refuse(
                "departAt or arriveBy is required: seconds after midnight of the query date".into(),
            ));
        }
    }
    options.days = days
        .ok_or_else(|| refuse("days is required: the service days whose trips may run".into()))?;
    Ok((options, arrive_by))
}

/// The options map of `drevo.path.weighted`:
///
/// - `relTypes` - list of relationship types to follow; all when absent;
/// - `direction` - `'OUTGOING'` (default), `'INCOMING'` or `'BOTH'`;
/// - `cost` - numeric relationship property holding the cost; a relationship
///   without it is not used; the built-in weight when absent;
/// - `heuristic` - `{lat, lon, maxSpeedMps}` for A*: node position properties
///   (default `'lat'` / `'lon'`) and the fastest speed in metres per second;
/// - `maxCost` - paths costing more are not returned.
fn weighted_path_options(
    value: &Value,
    span: Span,
) -> ExecResultT<crate::weighted_path::WeightedPathOptions> {
    use crate::weighted_path::GeoHeuristic;
    let refuse = |message: String| ExecError::InvalidProcedureCall {
        name: WEIGHTED_PATH.into(),
        message,
        span,
    };
    path_search_options(
        value,
        WEIGHTED_PATH,
        "relTypes, direction, cost, heuristic or maxCost",
        span,
        &mut |key, v, options| {
            if key != "heuristic" {
                return Ok(false);
            }
            let Value::Map(h) = v else {
                return Err(refuse(format!(
                    "heuristic must be a map, got {}",
                    v.type_name()
                )));
            };
            let name = |key: &str, default: &str| match h.get(key) {
                None | Some(Value::Null) => Ok(default.to_string()),
                Some(Value::String(s)) => Ok(s.clone()),
                Some(other) => Err(refuse(format!(
                    "heuristic {key} must be a property name, got {}",
                    other.type_name()
                ))),
            };
            if let Some(unknown) = h
                .keys()
                .find(|k| !matches!(k.as_str(), "lat" | "lon" | "maxSpeedMps"))
            {
                return Err(refuse(format!(
                    "unknown heuristic option `{unknown}`; expected lat, lon or maxSpeedMps"
                )));
            }
            let max_speed_mps = h
                .get("maxSpeedMps")
                .and_then(option_number)
                .ok_or_else(|| {
                    refuse(
                        "heuristic needs maxSpeedMps, the fastest speed in metres per second"
                            .into(),
                    )
                })?;
            options.heuristic = Some(GeoHeuristic {
                lat: name("lat", "lat")?,
                lon: name("lon", "lon")?,
                max_speed_mps,
            });
            Ok(true)
        },
    )
}

/// What `drevo.path.reachable` searches over: the shared path options, what
/// to return, and the label a node needs to be returned.
struct ReachableCall {
    options: crate::weighted_path::WeightedPathOptions,
    reach: crate::weighted_path::ReachableOptions,
    label: Option<String>,
}

/// The options map of `drevo.path.reachable`: `relTypes`, `direction` and
/// `cost` as for [`weighted_path_options`], and
///
/// - `maxCost` - required: the budget; nodes costing more are not reached;
/// - `targets` - `{label}`: only nodes with this label are returned, though
///   the search goes through every node;
/// - `limit` - stop after this many nodes;
/// - `path` - `true` to also return the path to each node.
fn reachable_options(value: &Value, span: Span) -> ExecResultT<ReachableCall> {
    let refuse = |message: String| ExecError::InvalidProcedureCall {
        name: REACHABLE.into(),
        message,
        span,
    };
    let mut reach = crate::weighted_path::ReachableOptions::default();
    let mut label = None;
    let options = path_search_options(
        value,
        REACHABLE,
        "relTypes, direction, cost, maxCost, targets, limit or path",
        span,
        &mut |key, v, _| {
            match (key, v) {
                ("targets", Value::Map(t)) => {
                    if let Some(unknown) = t.keys().find(|k| k.as_str() != "label") {
                        return Err(refuse(format!(
                            "unknown targets option `{unknown}`; expected label"
                        )));
                    }
                    label = match t.get("label") {
                        None | Some(Value::Null) => None,
                        Some(Value::String(l)) => Some(l.clone()),
                        Some(other) => {
                            return Err(refuse(format!(
                                "targets label must be a label name, got {}",
                                other.type_name()
                            )));
                        }
                    };
                }
                ("targets", other) => {
                    return Err(refuse(format!(
                        "targets must be a map like {{label: 'Stop'}}, got {}",
                        other.type_name()
                    )));
                }
                ("limit", Value::Integer(n)) if *n >= 0 => {
                    reach.limit = Some(usize::try_from(*n).unwrap_or(usize::MAX));
                }
                ("limit", other) => {
                    let got = match other {
                        Value::Integer(n) => n.to_string(),
                        other => other.type_name().to_string(),
                    };
                    return Err(refuse(format!(
                        "limit must be a non-negative integer, got {got}"
                    )));
                }
                ("path", Value::Bool(paths)) => reach.paths = *paths,
                ("path", other) => {
                    return Err(refuse(format!(
                        "path must be true or false, got {}",
                        other.type_name()
                    )));
                }
                _ => return Ok(false),
            }
            Ok(true)
        },
    )?;
    if options.max_cost.is_none() {
        return Err(refuse(
            "maxCost is required: the budget of the search, in the units of the cost".into(),
        ));
    }
    Ok(ReachableCall {
        options,
        reach,
        label,
    })
}

/// A number option as a float.
fn option_number(v: &Value) -> Option<f64> {
    match v {
        Value::Integer(i) => Some(*i as f64),
        Value::Float(f) => Some(*f),
        _ => None,
    }
}

/// The options the path procedures share - `relTypes`, `direction`, `cost`
/// and `maxCost` - read from `value` for `procedure`. `null` values are
/// ignored. Every other key goes to `extra`, which applies it and returns
/// `true`, or returns `false` for a key it does not know; `expected` lists
/// every key for that error.
fn path_search_options(
    value: &Value,
    procedure: &str,
    expected: &str,
    span: Span,
    extra: &mut dyn FnMut(
        &str,
        &Value,
        &mut crate::weighted_path::WeightedPathOptions,
    ) -> ExecResultT<bool>,
) -> ExecResultT<crate::weighted_path::WeightedPathOptions> {
    use crate::weighted_path::{EdgeCost, WeightedPathOptions};
    let refuse = |message: String| ExecError::InvalidProcedureCall {
        name: procedure.into(),
        message,
        span,
    };
    let Value::Map(map) = value else {
        return Err(refuse(format!(
            "the options must be a map, got {}",
            value.type_name()
        )));
    };
    let mut options = WeightedPathOptions::default();
    for (key, v) in map {
        match (key.as_str(), v) {
            (_, Value::Null) => {}
            ("relTypes", Value::List(items)) => {
                for item in items {
                    match item {
                        Value::String(kind) => options.kinds.push(kind.clone()),
                        other => {
                            return Err(refuse(format!(
                                "relTypes must list relationship types as strings, got {}",
                                other.type_name()
                            )));
                        }
                    }
                }
            }
            ("relTypes", other) => {
                return Err(refuse(format!(
                    "relTypes must be a list of relationship types, got {}",
                    other.type_name()
                )));
            }
            ("direction", Value::String(d)) => {
                options.direction = match d.to_ascii_uppercase().as_str() {
                    "OUTGOING" => ModelDirection::Outgoing,
                    "INCOMING" => ModelDirection::Incoming,
                    "BOTH" => ModelDirection::Both,
                    _ => {
                        return Err(refuse(format!(
                            "direction must be 'OUTGOING', 'INCOMING' or 'BOTH', got '{d}'"
                        )));
                    }
                };
            }
            ("cost", Value::String(name)) => options.cost = EdgeCost::Property(name.clone()),
            ("maxCost", v) if option_number(v).is_some() => options.max_cost = option_number(v),
            (key @ ("direction" | "cost" | "maxCost"), other) => {
                let expected = match key {
                    "direction" => "a string",
                    "cost" => "the name of a numeric relationship property",
                    _ => "a number",
                };
                return Err(refuse(format!(
                    "{key} must be {expected}, got {}",
                    other.type_name()
                )));
            }
            (other, v) => {
                if !extra(other, v, &mut options)? {
                    return Err(refuse(format!(
                        "unknown option `{other}`; expected {expected}"
                    )));
                }
            }
        }
    }
    Ok(options)
}

/// Whether the procedure `name` writes the graph when called through
/// [`Executor::call_procedure`]: it runs once per input row whatever its
/// arguments are, like a `CREATE`.
fn writes_graph(name: &str) -> bool {
    matches!(
        name,
        "drevo.memory.addMessage"
            | "drevo.memory.recordReasoning"
            | "drevo.memory.rememberEntity"
            | "drevo.memory.assertFact"
            | "drevo.memory.retractFact"
            | "drevo.memory.addSource"
            | "drevo.memory.addChunks"
            | RAG_CONTEXT
            | RAG_PRUNE
    )
}

/// The parameter a procedure reads argument `index` from when that argument
/// uses the row's variables. No statement can name it: `$` is followed by an
/// identifier or a number.
fn row_argument_key(index: usize) -> String {
    format!(" row argument {index}")
}

/// `args` with every argument listed in `row_args` replaced by its
/// [`row_argument_key`] parameter.
fn row_arguments(args: &[Expression], row_args: &[usize]) -> Vec<Expression> {
    args.iter()
        .enumerate()
        .map(|(i, arg)| {
            if row_args.contains(&i) {
                Expression::Parameter(row_argument_key(i), arg.span())
            } else {
                arg.clone()
            }
        })
        .collect()
}

/// Whether `expr` may read a variable of the row. An expression that binds
/// variables of its own (a comprehension, a subquery, a map projection)
/// counts as reading one.
fn mentions_variable(expr: &Expression) -> bool {
    match expr {
        Expression::Integer(..)
        | Expression::Float(..)
        | Expression::String(..)
        | Expression::True(_)
        | Expression::False(_)
        | Expression::Null(_)
        | Expression::Parameter(..) => false,
        Expression::List { items, .. } => items.iter().any(mentions_variable),
        Expression::Map(m) => m.entries.iter().any(|(_, e)| mentions_variable(e)),
        Expression::FunctionCall { args, .. } => args.iter().any(mentions_variable),
        Expression::Unary { expr, .. } => mentions_variable(expr),
        Expression::Binary { lhs, rhs, .. } => mentions_variable(lhs) || mentions_variable(rhs),
        Expression::Property { base, .. } => mentions_variable(base),
        Expression::Index { base, index, .. } => {
            mentions_variable(base) || mentions_variable(index)
        }
        _ => true,
    }
}

/// The names of the procedures, for `SHOW PROCEDURES`. A test reads the
/// executor's sources and fails when a name [`procedure_columns`] knows is
/// missing here; a name of another build (a feature that is off) is left
/// out of the listing by `procedure_columns` itself.
const PROCEDURE_NAMES: &[&str] = &[
    "apoc.trigger.add",
    "apoc.trigger.drop",
    "apoc.trigger.dropAll",
    "apoc.trigger.install",
    "apoc.trigger.list",
    "apoc.trigger.pause",
    "apoc.trigger.remove",
    "apoc.trigger.removeAll",
    "apoc.trigger.resume",
    "apoc.trigger.start",
    "apoc.trigger.stop",
    "db.index.fulltext.queryNodes",
    "db.index.vector.queryNodes",
    "db.index.vector.queryRelationships",
    "db.labels",
    "db.propertyKeys",
    "db.relationshipTypes",
    "db.schema.nodeTypeProperties",
    "db.schema.relTypeProperties",
    "db.schema.visualization",
    "db.showConstraints",
    "db.showIndexes",
    "dbms.components",
    "dbms.killConnections",
    "dbms.listConnections",
    "dbms.showFunctions",
    "dbms.showProcedures",
    "dbms.showTransactions",
    "dbms.terminateTransactions",
    "drevo.betweenness",
    "drevo.closeness",
    "drevo.community.of",
    "drevo.community.query",
    "drevo.community.stale",
    "drevo.community.summarize",
    "drevo.cypher.fromText",
    "drevo.embed.fastrp",
    "drevo.embed.fastrp.write",
    "drevo.engine.status",
    "drevo.entity.aliases",
    "drevo.entity.candidates",
    "drevo.entity.fit",
    "drevo.entity.merge",
    "drevo.entity.reject",
    "drevo.events.post",
    "drevo.extract.chunks",
    "drevo.extract.entities",
    "drevo.extract.facts",
    "drevo.extract.ingest",
    "drevo.extract.status",
    "drevo.graph.expand",
    "drevo.indexes.secondary",
    "drevo.indexes.setSecondary",
    "drevo.info",
    "drevo.ingest.cancel",
    "drevo.ingest.errors",
    "drevo.ingest.list",
    "drevo.ingest.pause",
    "drevo.ingest.purge",
    "drevo.ingest.resume",
    "drevo.ingest.retryFailed",
    "drevo.ingest.status",
    "drevo.ingest.submit",
    "drevo.linkprediction.score",
    "drevo.linkprediction.top",
    "drevo.louvain",
    "drevo.memory.addChunks",
    "drevo.memory.addMessage",
    "drevo.memory.addSource",
    "drevo.memory.assertFact",
    "drevo.memory.evidence",
    "drevo.memory.factsAt",
    "drevo.memory.getConversation",
    "drevo.memory.recall",
    "drevo.memory.recallSemantic",
    "drevo.memory.recallVector",
    "drevo.memory.recordReasoning",
    "drevo.memory.rememberEntity",
    "drevo.memory.retractFact",
    "drevo.pagerank",
    "drevo.pagerank.personalized",
    "drevo.path.reachable",
    "drevo.path.timetable",
    "drevo.path.weighted",
    "drevo.rag.context",
    "drevo.rag.evaluate",
    "drevo.rag.evaluateSummary",
    "drevo.rag.explain",
    "drevo.rag.fitScope",
    "drevo.rag.pruneTraces",
    "drevo.rag.replay",
    "drevo.rag.retrieve",
    "drevo.rag.traces",
    "drevo.ricciCurvature",
    "drevo.scc",
    "drevo.search.hybrid",
    "drevo.search.hybridRelationships",
    "drevo.semantic.embed",
    "drevo.semantic.info",
    "drevo.semantic.query",
    "drevo.semantic.queryRel",
    "drevo.semantic.register",
    "drevo.semantic.registerRel",
    "drevo.semantic.reindex",
    "drevo.semantic.reindexRel",
    "drevo.semantic.status",
    "drevo.sequence.create",
    "drevo.sequence.drop",
    "drevo.sequence.list",
    "drevo.similarity.neighbours",
    "drevo.spatial.nearest",
    "drevo.stableMatching",
    "drevo.storage.ids",
    "drevo.storage.vacuum",
    "drevo.text.fuzzy",
    "drevo.triangles",
    "drevo.tx.commitPrepared",
    "drevo.tx.heuristicRollback",
    "drevo.tx.listPrepared",
    "drevo.tx.prepare",
    "drevo.tx.rollbackPrepared",
    "drevo.vector.query",
    "drevo.wcc",
    "fts.search",
    "fts.searchRelationships",
];

fn procedure_columns(name: &str) -> Option<&'static [&'static str]> {
    match name {
        "db.labels" => Some(&["label"]),
        "db.relationshipTypes" => Some(&["relationshipType"]),
        "db.propertyKeys" => Some(&["propertyKey"]),
        // The shape of the graph and of the server (issue #869).
        "db.schema.nodeTypeProperties" => Some(&[
            "nodeType",
            "nodeLabels",
            "propertyName",
            "propertyTypes",
            "mandatory",
        ]),
        "db.schema.relTypeProperties" => {
            Some(&["relType", "propertyName", "propertyTypes", "mandatory"])
        }
        "db.schema.visualization" => Some(&["nodes", "relationships"]),
        "dbms.components" => Some(&["name", "versions", "edition"]),
        // SHOW PROCEDURES / SHOW FUNCTIONS.
        "dbms.showProcedures" => Some(&["name", "mode", "outputs"]),
        "dbms.showFunctions" => Some(&["name", "category"]),
        // Vector search (issue #202): top-k nodes by cosine similarity.
        "drevo.vector.query" => Some(&["node", "score"]),
        // Semantic text search (#251 slice 3): top-k nodes by cosine
        // similarity to a server-side embedding of the query text.
        #[cfg(feature = "http")]
        "drevo.semantic.query" => Some(&["node", "score"]),
        // Standalone server-side embed (#272): text -> vector, for filtered
        // client-side cosine_similarity Cypher.
        #[cfg(feature = "http")]
        "drevo.semantic.embed" => Some(&["vector"]),
        // Backfill reindex (#262): counts from one resumable batch.
        #[cfg(feature = "http")]
        "drevo.semantic.reindex" => Some(&["scanned", "embedded", "skipped", "remaining"]),
        // #266 relationship mirrors.
        #[cfg(feature = "http")]
        "drevo.semantic.queryRel" => Some(&["rel", "score"]),
        #[cfg(feature = "http")]
        "drevo.semantic.reindexRel" => Some(&["scanned", "embedded", "skipped", "remaining"]),
        // Semantic-index control plane (#251 Phase 21): register / introspect
        // auto-embedding targets. Same column layout for both.
        "drevo.semantic.register" | "drevo.semantic.registerRel" => Some(&[
            "label",
            "text_property",
            "embedding_property",
            "state",
            "mode",
        ]),
        // #263 - status adds live health columns so a client can tell "fully
        // embedded" from "writes landed, embeddings missing". #266 adds
        // `target_kind` (node|relationship) so rel targets are distinguishable.
        "drevo.tx.listPrepared" => Some(&["gid", "preparedAt", "opCount"]),
        "drevo.storage.vacuum" => Some(&["nodeIds", "relationshipIds", "epoch"]),
        "drevo.storage.ids" => Some(&["epoch", "nodeIds", "relationshipIds"]),
        "drevo.indexes.secondary" | "drevo.indexes.setSecondary" => Some(&["enabled"]),
        "drevo.sequence.create" | "drevo.sequence.drop" | "drevo.sequence.list" => {
            Some(&["name", "start", "step", "current"])
        }
        "apoc.trigger.install"
        | "apoc.trigger.add"
        | "apoc.trigger.list"
        | "apoc.trigger.drop"
        | "apoc.trigger.remove"
        | "apoc.trigger.dropAll"
        | "apoc.trigger.removeAll"
        | "apoc.trigger.stop"
        | "apoc.trigger.pause"
        | "apoc.trigger.start"
        | "apoc.trigger.resume" => Some(TRIGGER_COLUMNS),
        // A named application event, published on commit (issue #640).
        "drevo.events.post" => Some(&["name"]),
        "drevo.tx.commitPrepared"
        | "drevo.tx.rollbackPrepared"
        | "drevo.tx.heuristicRollback"
        | "drevo.tx.prepare" => Some(&["gid"]),
        "drevo.semantic.status" => Some(&[
            "label",
            "text_property",
            "embedding_property",
            "state",
            "mode",
            "pending_count",
            "failed_count",
            "last_error",
            "target_kind",
        ]),
        // #267 embedder capability introspection.
        "drevo.semantic.info" => Some(&[
            "embedder_present",
            "model",
            "dimension",
            "upstream",
            "backend",
        ]),
        // #303 - build/version introspection so a Bolt client can assert a
        // minimum-compatible drevo. Read-only, no auth; stable YIELD contract.
        "drevo.info" => Some(&["version", "git_sha", "build_date", "protocol"]),
        "drevo.pagerank" | PERSONALIZED_PAGERANK => Some(&["node", "score"]),
        "drevo.louvain" => Some(&["node", "community"]),
        "drevo.wcc" => Some(&["node", "component"]),
        "drevo.scc" => Some(&["node", "component"]),
        "drevo.triangles" => Some(&["node", "triangles", "coefficient"]),
        "drevo.betweenness" => Some(&["node", "score"]),
        "drevo.closeness" => Some(&["node", "score"]),
        // Ollivier-Ricci edge curvature (issue #526): endpoints + curvature.
        "drevo.ricciCurvature" => Some(&["from", "to", "curvature"]),
        // Gale-Shapley stable matching (issue #541): matched pairs + mutual ranks.
        "drevo.stableMatching" => Some(&["proposer", "acceptor", "proposerRank", "acceptorRank"]),
        // drevo.path.weighted(start, end, options): the lowest-cost path.
        WEIGHTED_PATH => Some(&["path", "cost"]),
        // drevo.path.timetable(starts, ends, options): earliest arrivals.
        TIMETABLE => Some(&["arriveAt", "departAt", "transfers", "legs"]),
        // drevo.path.reachable(start, options): every node within a budget.
        REACHABLE => Some(&["node", "cost", "path"]),
        // drevo.spatial.nearest(label, point, options): the nearest nodes.
        NEAREST => Some(&["node", "meters"]),
        // Fuzzy lookup through a text index (issue #593): node + edit distance.
        "drevo.text.fuzzy" => Some(&["node", "distance"]),
        // Engine-flip observability: engine mode + mirror routing counters.
        "drevo.engine.status" => Some(&[
            "engine",
            "mirror_fresh",
            "native_hits",
            "kv_fallbacks",
            "kv_routed",
            "rebuild_errors",
        ]),
        // Full-text search (issue #208): BM25-ranked matching nodes.
        "fts.search" => Some(&["node", "score"]),
        // Relationship full-text search (issue #227-B): BM25-ranked edges.
        "fts.searchRelationships" => Some(&["rel", "score"]),
        // Hybrid search (issue #780): BM25 + vector fused with RRF.
        HYBRID => Some(&[
            "node",
            "score",
            "ftsRank",
            "vectorRank",
            "mode",
            "rerankScore",
        ]),
        HYBRID_RELS => Some(&[
            "rel",
            "score",
            "ftsRank",
            "vectorRank",
            "mode",
            "rerankScore",
        ]),
        // Seed → k-hop expansion.
        EXPAND => Some(&["node", "distance", "via", "truncated"]),
        // Graph-RAG retrieval: ranked rows, or the context text.
        RAG_RETRIEVE => Some(&[
            "node",
            "seedScore",
            "distance",
            "pprScore",
            "rank",
            "via",
            "truncated",
            "scope",
            "decider",
        ]),
        RAG_CONTEXT => Some(&[
            "text",
            "tokens",
            "format",
            "nodeIds",
            "relIds",
            "truncated",
            "mode",
            "traceId",
            "scope",
            "decider",
        ]),
        // Context traces.
        RAG_TRACES => Some(&["trace"]),
        RAG_EXPLAIN => Some(&[
            "node",
            "status",
            "rank",
            "distance",
            "seedScore",
            "pprScore",
            "tokens",
            "reason",
        ]),
        RAG_REPLAY => Some(&["text", "tokens", "changed"]),
        RAG_PRUNE => Some(&["deleted"]),
        // Retrieval strategies scored against a gold set.
        rag_eval_procs::EVALUATE => Some(rag_eval_procs::EVALUATE_COLUMNS),
        rag_eval_procs::EVALUATE_SUMMARY => Some(rag_eval_procs::SUMMARY_COLUMNS),
        // Neo4j-compatible index procedures (issue #532): same (node, score)
        // contract as their drevo-native counterparts.
        "db.index.vector.queryNodes" | "db.index.fulltext.queryNodes" => Some(&["node", "score"]),
        "db.index.vector.queryRelationships" => Some(&["relationship", "score"]),
        // `SHOW INDEXES` / `SHOW CONSTRAINTS` (issue #532), in Neo4j's layout.
        // `SHOW TRANSACTIONS` (issue #639), Neo4j's columns plus `protocol`,
        // `isExplicit` and `elapsedTimeMillis`.
        "dbms.showTransactions" => Some(&[
            "database",
            "transactionId",
            "currentQueryId",
            "connectionId",
            "clientAddress",
            "username",
            "currentQuery",
            "startTime",
            "status",
            "elapsedTime",
            "protocol",
            "isExplicit",
            "elapsedTimeMillis",
            "currentQueryElapsedTimeMillis",
            "bufferedWrites",
        ]),
        "dbms.terminateTransactions" => Some(&["transactionId", "username", "message"]),
        // `SHOW CONNECTIONS` / `TERMINATE CONNECTIONS` (issue #669), after
        // Neo4j's `dbms.listConnections()` / `dbms.killConnections()`.
        "dbms.listConnections" => Some(&[
            "connectionId",
            "connectTime",
            "connector",
            "username",
            "userAgent",
            "clientAddress",
        ]),
        "dbms.killConnections" => Some(&["connectionId", "username", "message"]),
        "db.showIndexes" => Some(&[
            "id",
            "name",
            "state",
            "populationPercent",
            "type",
            "entityType",
            "labelsOrTypes",
            "properties",
            "indexProvider",
            "owningConstraint",
            "options",
        ]),
        "db.showConstraints" => Some(&[
            "id",
            "name",
            "type",
            "entityType",
            "labelsOrTypes",
            "properties",
            "ownedIndex",
            "propertyType",
        ]),
        // Agent-memory recall (issue #533): session-scoped BM25 over :Message.
        "drevo.memory.recall" => Some(&["node", "score"]),
        // Agent-memory recall by meaning (issue #533): session-scoped cosine
        // over :Message, with a caller vector or server-embedded text.
        "drevo.memory.recallVector" => Some(&["node", "score"]),
        #[cfg(feature = "http")]
        "drevo.memory.recallSemantic" => Some(&["node", "score"]),
        // Agent-memory transcript replay (issue #533).
        "drevo.memory.getConversation" => Some(&["node"]),
        // Agent-memory writes (issue #533): the created message / trace node.
        "drevo.memory.addMessage" | "drevo.memory.recordReasoning" => Some(&["node"]),
        // Long-term memory (issue #533): POLE+O entities and temporal facts.
        "drevo.memory.rememberEntity" => Some(&["node"]),
        "drevo.memory.assertFact" | "drevo.memory.retractFact" => Some(&["rel"]),
        "drevo.memory.factsAt" => Some(&[
            "subject",
            "relation",
            "object",
            "valid_from",
            "valid_until",
            "source",
            "quote",
        ]),
        // Provenance of long-term memory: sources, their chunks, and the
        // passages behind an entity.
        "drevo.memory.addSource" | "drevo.memory.addChunks" => Some(&["node"]),
        "drevo.memory.evidence" => Some(&["chunk", "quote", "offset", "source", "fact"]),
        // Entity resolution: candidate pairs, merges and aliases.
        entity_procs::CANDIDATES => {
            Some(&["a", "b", "nameScore", "vectorScore", "score", "reasons"])
        }
        entity_procs::MERGE => Some(&["kept", "merged", "relationshipsMoved", "propertiesMerged"]),
        entity_procs::ALIASES => Some(&["entity", "aliases"]),
        entity_procs::REJECT => Some(&["a", "b", "created"]),
        rag_scope_procs::FIT_SCOPE => {
            Some(&["local", "global", "dimension", "embedder", "accuracy"])
        }
        similarity_procs::NEIGHBOURS => Some(&["node1", "node2", "similarity"]),
        similarity_procs::SCORE => Some(&["score"]),
        similarity_procs::TOP => Some(&["node1", "node2", "score"]),
        fastrp_procs::STREAM => Some(&["node", "embedding"]),
        fastrp_procs::WRITE => Some(&["nodesWritten", "dimension", "writeProperty"]),
        entity_procs::FIT => Some(&[
            "positives",
            "negatives",
            "accuracy",
            "features",
            "coefficients",
            "intercept",
        ]),
        // Community summaries.
        community_procs::SUMMARIZE => {
            Some(&["community", "size", "summary", "keywords", "mode", "jobId"])
        }
        community_procs::QUERY => Some(&["community", "score", "summary"]),
        community_procs::OF => Some(&["community", "level"]),
        community_procs::STALE => Some(&["community", "size", "changed"]),
        // Text-to-Cypher LLM proxy (issue #429): NL prompt -> Cypher string.
        #[cfg(feature = "http")]
        "drevo.cypher.fromText" => Some(&["cypher"]),
        // LLM extraction of entities and facts.
        EXTRACT_ENTITIES => Some(&[
            "name",
            "type",
            "description",
            "offset",
            "length",
            "surface",
            "confidence",
        ]),
        EXTRACT_FACTS => Some(&[
            "subject",
            "subjectType",
            "relation",
            "object",
            "objectType",
            "quote",
            "offset",
            "length",
            "confidence",
        ]),
        EXTRACT_INGEST => Some(&["source", "chunks", "entities", "facts", "skipped"]),
        EXTRACT_CHUNKS => Some(&["position", "offset", "length", "text"]),
        EXTRACT_STATUS => Some(&[
            "configured",
            "model",
            "upstream",
            "lastError",
            "lastSkipped",
            "engines",
            "nerModel",
        ]),
        // Durable ingest jobs.
        name if ingest_procs::is_ingest_procedure(name) => ingest_procs::columns(name),
        _ => None,
    }
}

/// Number of positional arguments each built-in procedure takes. Used by
/// the upfront validation sweep to reject a mis-arity `CALL` before any
/// side effects run.
/// How many of a procedure's trailing arguments ([`procedure_arity`] counts
/// them) may be left out.
fn procedure_optional_args(name: &str) -> usize {
    match name {
        "apoc.trigger.install"
        | "apoc.trigger.add"
        | "drevo.sequence.create"
        | "fts.search"
        | "fts.searchRelationships"
        | NEAREST
        | HYBRID
        | HYBRID_RELS
        | "drevo.pagerank"
        | PERSONALIZED_PAGERANK
        | EXPAND
        | "drevo.memory.rememberEntity"
        | "drevo.memory.assertFact"
        | RAG_RETRIEVE
        | RAG_CONTEXT
        | rag_eval_procs::EVALUATE
        | rag_eval_procs::EVALUATE_SUMMARY
        | entity_procs::CANDIDATES
        | entity_procs::MERGE
        | entity_procs::FIT
        | rag_scope_procs::FIT_SCOPE
        | similarity_procs::SCORE
        | similarity_procs::NEIGHBOURS
        | similarity_procs::TOP
        | fastrp_procs::STREAM
        | EXTRACT_ENTITIES
        | EXTRACT_FACTS
        | EXTRACT_CHUNKS
        | community_procs::SUMMARIZE
        | community_procs::QUERY => 1,
        _ => 0,
    }
}

/// The columns every `apoc.trigger.*` procedure yields, as in APOC.
const TRIGGER_COLUMNS: &[&str] = &["name", "query", "selector", "params", "installed", "paused"];

/// One `apoc.trigger.*` row for `trigger`.
fn trigger_row(trigger: &crate::trigger::Trigger, installed: bool) -> Vec<Value> {
    vec![
        Value::String(trigger.name.clone()),
        Value::String(trigger.statement.clone()),
        Value::Map(BTreeMap::from([(
            "phase".to_string(),
            Value::String(trigger.phase.name().to_string()),
        )])),
        Value::Map(
            trigger
                .params
                .iter()
                .map(|(k, v)| (k.clone(), json_to_value(v)))
                .collect(),
        ),
        Value::Bool(installed),
        Value::Bool(trigger.paused),
    ]
}

/// `[nodeIds, relationshipIds, epoch]` of the id vacuum's procedures.
fn reusable_ids_row(nodes: u64, relationships: u64, epoch: u64) -> Vec<Value> {
    let int = |n: u64| Value::Integer(i64::try_from(n).unwrap_or(i64::MAX));
    vec![int(nodes), int(relationships), int(epoch)]
}

fn procedure_arity(name: &str) -> usize {
    match name {
        // db.vector.query(label, property, query, k)
        "drevo.vector.query" => 4,
        // drevo.semantic.query(label, property, text, k)
        #[cfg(feature = "http")]
        "drevo.semantic.query" => 4,
        // drevo.semantic.embed(text)
        #[cfg(feature = "http")]
        "drevo.semantic.embed" => 1,
        // drevo.semantic.reindex(label, embedding_property, batch_size)
        #[cfg(feature = "http")]
        "drevo.semantic.reindex" => 3,
        // #267: info() takes no arguments (explicit for clarity; the `_ => 0`
        // default would cover it).
        "drevo.semantic.info" => 0,
        // #266: registerRel(rel_type, text, emb, mode); queryRel(rel_type, emb,
        // text, k); reindexRel(rel_type, emb, batch_size).
        "drevo.semantic.registerRel" => 4,
        #[cfg(feature = "http")]
        "drevo.semantic.queryRel" => 4,
        #[cfg(feature = "http")]
        "drevo.semantic.reindexRel" => 3,
        // drevo.semantic.register(label, text_property, embedding_property, mode)
        "drevo.semantic.register" => 4,
        // drevo.semantic.status() - no arguments.
        "drevo.semantic.status" => 0,
        // Two-phase commit (#556): listPrepared(); the others take the gid.
        "drevo.tx.listPrepared" => 0,
        // The id vacuum (page store RFC, section 4.8): no arguments.
        "drevo.storage.vacuum" | "drevo.storage.ids" => 0,
        "drevo.indexes.secondary" => 0,
        "drevo.indexes.setSecondary" => 1,
        // install(db, name, statement, selector[, config]) / add(name,
        // statement, selector[, config]): the config is optional.
        "apoc.trigger.install" => 5,
        "apoc.trigger.add" => 4,
        "apoc.trigger.drop" | "apoc.trigger.stop" | "apoc.trigger.start" => 2,
        "apoc.trigger.dropAll"
        | "apoc.trigger.remove"
        | "apoc.trigger.pause"
        | "apoc.trigger.resume" => 1,
        "apoc.trigger.list" | "apoc.trigger.removeAll" => 0,
        // create(name[, {start, step}]): the options are optional.
        "drevo.sequence.create" => 2,
        "drevo.sequence.drop" => 1,
        "drevo.sequence.list" => 0,
        // drevo.events.post(name, payload) (issue #640).
        "drevo.events.post" => 2,
        "drevo.tx.commitPrepared"
        | "drevo.tx.rollbackPrepared"
        | "drevo.tx.heuristicRollback"
        | "drevo.tx.prepare" => 1,
        // #303: drevo.info() - no arguments (explicit; the `_ => 0` default
        // would also cover it).
        "drevo.info" => 0,
        // drevo.pagerank([config]) - the config map is optional (#781).
        "drevo.pagerank" => 1,
        // drevo.pagerank.personalized(sourceNodes[, config]) (#781).
        PERSONALIZED_PAGERANK => 2,
        // drevo.louvain() - no arguments (default config).
        "drevo.louvain" => 0,
        // drevo.wcc() - no arguments.
        "drevo.wcc" => 0,
        // drevo.scc() - no arguments.
        "drevo.scc" => 0,
        // drevo.triangles() - no arguments.
        "drevo.triangles" => 0,
        // drevo.betweenness() - no arguments.
        "drevo.betweenness" => 0,
        // drevo.closeness() - no arguments.
        "drevo.closeness" => 0,
        // drevo.ricciCurvature() - no arguments (default idleness alpha = 0.5).
        "drevo.ricciCurvature" => 0,
        // drevo.stableMatching(proposerLabel, acceptorLabel, relType, rankProperty).
        "drevo.stableMatching" => 4,
        // drevo.path.weighted(start, end, options).
        WEIGHTED_PATH => 3,
        // drevo.path.timetable(starts, ends, options).
        TIMETABLE => 3,
        // drevo.path.reachable(start, options).
        REACHABLE => 2,
        // drevo.spatial.nearest(label, point[, options]).
        NEAREST => 3,
        // drevo.text.fuzzy(indexName, query, maxEdits) (issue #593).
        "drevo.text.fuzzy" => 3,
        // drevo.engine.status() - no arguments.
        "drevo.engine.status" => 0,
        // fts.search(query, k[, config]) / fts.searchRelationships(query, k[, config])
        "fts.search" | "fts.searchRelationships" => 3,
        // drevo.search.hybrid(query, label, embeddingProperty, k[, config]) and
        // drevo.search.hybridRelationships(query, type, …) (issue #780).
        HYBRID | HYBRID_RELS => 5,
        // drevo.graph.expand(seeds[, config]).
        EXPAND => 2,
        // drevo.rag.retrieve(query[, config]) / drevo.rag.context(query[, config]).
        RAG_RETRIEVE | RAG_CONTEXT => 2,
        // drevo.rag.traces(session, limit).
        RAG_TRACES => 2,
        // drevo.rag.explain(traceId) / replay(traceId) / pruneTraces(olderThan).
        RAG_EXPLAIN | RAG_REPLAY | RAG_PRUNE => 1,
        // drevo.rag.evaluate(questions[, config]) / evaluateSummary(questions[, config]).
        rag_eval_procs::EVALUATE | rag_eval_procs::EVALUATE_SUMMARY => 2,
        // db.index.vector.queryNodes(indexName, k, queryVector) (issue #532).
        "db.index.vector.queryNodes" => 3,
        // db.index.fulltext.queryNodes(indexName, queryString) (issue #532).
        "db.index.fulltext.queryNodes" => 2,
        // db.index.vector.queryRelationships(indexName, k, queryVector) (issue #532).
        "db.index.vector.queryRelationships" => 3,
        // SHOW [type] INDEXES / CONSTRAINTS → db.showIndexes(type) (issue #532).
        "db.showIndexes" | "db.showConstraints" => 1,
        // SHOW / TERMINATE TRANSACTIONS [ids] → a list of ids (issue #639).
        "dbms.showTransactions" | "dbms.terminateTransactions" => 1,
        // SHOW CONNECTIONS → no arguments; TERMINATE CONNECTIONS ids (issue #669).
        "dbms.listConnections" => 0,
        "dbms.killConnections" => 1,
        // The schema procedures and SHOW PROCEDURES / FUNCTIONS (issue #869).
        "db.schema.nodeTypeProperties"
        | "db.schema.relTypeProperties"
        | "db.schema.visualization"
        | "dbms.components"
        | "dbms.showProcedures"
        | "dbms.showFunctions" => 0,
        // drevo.memory.recall(session, query, k) (issue #533).
        "drevo.memory.recall" => 3,
        // drevo.memory.recallVector(session, vector, k) (issue #533).
        "drevo.memory.recallVector" => 3,
        // drevo.memory.recallSemantic(session, text, k) (issue #533).
        #[cfg(feature = "http")]
        "drevo.memory.recallSemantic" => 3,
        // drevo.memory.getConversation(session, limit) (issue #533).
        "drevo.memory.getConversation" => 2,
        // drevo.memory.addMessage(session, role, text) (issue #533).
        "drevo.memory.addMessage" => 3,
        // drevo.memory.recordReasoning(session, step, tool, outcome) (issue #533).
        "drevo.memory.recordReasoning" => 4,
        // drevo.memory.rememberEntity(session, name, type, description[, provenance]).
        "drevo.memory.rememberEntity" => 5,
        // drevo.memory.assertFact(subject, relation, object, exclusive[, provenance]).
        "drevo.memory.assertFact" => 5,
        // drevo.memory.addSource(id, uri, title, kind).
        "drevo.memory.addSource" => 4,
        // drevo.memory.addChunks(sourceId, chunks).
        "drevo.memory.addChunks" => 2,
        // drevo.memory.evidence(name, k).
        "drevo.memory.evidence" => 2,
        // drevo.entity.candidates(label[, config]).
        entity_procs::CANDIDATES => 2,
        // drevo.entity.merge(keepId, dropIds[, config]).
        entity_procs::MERGE => 3,
        // drevo.entity.aliases(name).
        entity_procs::ALIASES => 1,
        // drevo.entity.reject(a, b).
        entity_procs::REJECT => 2,
        // drevo.entity.fit(label[, config]).
        entity_procs::FIT => 2,
        // drevo.rag.fitScope(examples[, config]).
        rag_scope_procs::FIT_SCOPE => 2,
        // drevo.similarity.neighbours([config]) / drevo.linkprediction.top([config])
        // / drevo.linkprediction.score(a, b[, config]).
        similarity_procs::NEIGHBOURS | similarity_procs::TOP => 1,
        similarity_procs::SCORE => 3,
        // drevo.embed.fastrp([config]) / drevo.embed.fastrp.write(config).
        fastrp_procs::STREAM | fastrp_procs::WRITE => 1,
        // drevo.community.summarize([config]) / query(query, k[, config]) /
        // of(node); drevo.community.stale() takes none.
        community_procs::SUMMARIZE => 1,
        community_procs::QUERY => 3,
        community_procs::OF => 1,
        // drevo.memory.retractFact(subject, relation, object) (issue #533).
        "drevo.memory.retractFact" => 3,
        // drevo.memory.factsAt(name, asOf) (issue #533).
        "drevo.memory.factsAt" => 2,
        // drevo.cypher.fromText(prompt) - one NL prompt.
        #[cfg(feature = "http")]
        "drevo.cypher.fromText" => 1,
        // drevo.extract.{entities,facts,chunks}(text[, config]), ingest(text, config).
        EXTRACT_ENTITIES | EXTRACT_FACTS | EXTRACT_CHUNKS | EXTRACT_INGEST => 2,
        // drevo.ingest.submit(items, config), list(state, limit), errors(jobId,
        // limit); the others take the job id.
        name if ingest_procs::is_ingest_procedure(name) => ingest_procs::arity(name).unwrap_or(0),
        // The db.* introspection procedures take no arguments.
        _ => 0,
    }
}

/// Render one [`SemanticIndex`] target as a `drevo.semantic.*` output row,
/// matching the `["label","text_property","embedding_property","state","mode"]`
/// column layout in [`procedure_columns`].
fn semantic_index_row(target: &SemanticIndex) -> Vec<Value> {
    vec![
        Value::String(target.label.clone()),
        Value::String(target.text_property.clone()),
        Value::String(target.embedding_property.clone()),
        Value::String(target.state.as_str().to_string()),
        Value::String(target.mode.as_str().to_string()),
    ]
}

/// Render one [`SemanticTargetStatus`] as a `drevo.semantic.status` row (#263),
/// matching the eight-column layout in [`procedure_columns`]:
/// `["label","text_property","embedding_property","state","mode",
///   "pending_count","failed_count","last_error"]`.
///
/// The `state` column shows `"degraded"` when the target has a pending backlog
/// (writes landed with embeddings missing); otherwise the control-plane state.
fn semantic_status_row(status: &crate::report::SemanticTargetStatus) -> Vec<Value> {
    let target = &status.index;
    let state = if status.degraded {
        "degraded".to_string()
    } else {
        target.state.as_str().to_string()
    };
    vec![
        Value::String(target.label.clone()),
        Value::String(target.text_property.clone()),
        Value::String(target.embedding_property.clone()),
        Value::String(state),
        Value::String(target.mode.as_str().to_string()),
        Value::Integer(i64::try_from(status.pending).unwrap_or(i64::MAX)),
        Value::Integer(i64::try_from(status.failed).unwrap_or(i64::MAX)),
        status.last_error.clone().map_or(Value::Null, Value::String),
        Value::String(status.target_kind.to_string()),
    ]
}

/// A stored node's labels: its kind, then its secondary labels.
pub(crate) fn node_labels_from_storage(node: &Node) -> Vec<String> {
    let mut labels = vec![node.kind.clone()];
    if let Some(serde_json::Value::Array(arr)) =
        node.properties.get(SECONDARY_LABELS_KEY).as_deref()
    {
        for item in arr {
            if let serde_json::Value::String(s) = item {
                if !labels.iter().any(|l| l == s) {
                    labels.push(s.clone());
                }
            }
        }
    }
    labels
}

fn value_as_string_for_alias(value: &Value, alias: &str) -> ExecResultT<String> {
    match value {
        Value::String(s) => Ok(s.clone()),
        Value::Null => Ok(String::new()),
        other => Err(ExecError::InvalidMutation(format!(
            "alias `{}` must be a String, got {}",
            alias,
            other.type_name()
        ))),
    }
}

/// A single equality / membership constraint on a node variable's property,
/// lifted from a `MATCH`'s `WHERE` clause for pushdown into the native property
/// index. The value/list expression is stored verbatim and evaluated later
/// against the row, so `$param` and already-bound references work.
///
/// `path` is the property path below the variable: one segment for a
/// top-level property (`n.key`, served by the always-on property index), more
/// for a nested one (`n.meta.author`, served by a declared path index, #578).
enum PushConstraint {
    /// `variable.path = value`.
    Eq {
        path: Vec<String>,
        value: Expression,
    },
    /// `variable.path IN list` - the property equals one of the list's elements.
    In { path: Vec<String>, list: Expression },
    /// `variable.path <op> bound` - an inequality against a numeric bound
    /// (`>`, `>=`, `<`, `<=`), resolved through the ordered numeric index.
    Range {
        path: Vec<String>,
        op: crate::native_property_index::RangeOp,
        bound: Expression,
    },
    /// `variable.path CONTAINS / STARTS WITH / ENDS WITH needle`, resolved
    /// through a declared trigram text index (issue #589).
    Text {
        path: Vec<String>,
        op: crate::native_text_index::TextMatch,
        needle: Expression,
    },
    /// `id(variable) = value` - a storage-id point seek, resolved through
    /// [`GraphEngine::get_node`] on *any* engine (no index needed).
    IdEq { value: Expression },
    /// `id(variable) IN list` - a batch of storage-id point seeks.
    IdIn { list: Expression },
}

impl PushConstraint {
    /// The dotted property path this constraint applies to (used by tests);
    /// the id-seek constraints report the pseudo-key `"id()"`.
    #[cfg(test)]
    fn key(&self) -> String {
        match self {
            PushConstraint::Eq { path, .. }
            | PushConstraint::In { path, .. }
            | PushConstraint::Range { path, .. }
            | PushConstraint::Text { path, .. } => path.join("."),
            PushConstraint::IdEq { .. } | PushConstraint::IdIn { .. } => "id()".to_string(),
        }
    }
}

/// Lift conjunctive `variable.key = value`, `variable.key IN list`, range and
/// substring (`CONTAINS` / `STARTS WITH` / `ENDS WITH`) constraints out of a
/// `WHERE` predicate into `out` (`variable → [constraint]`).
///
/// Only top-level `AND` conjuncts are traversed, so a constraint sitting under
/// an `OR` / `NOT` / any other operator is never treated as required - pushing
/// one of those down would drop real matches. An `=` term matches when a bare
/// `variable.key` property access sits on either side; an `IN` term matches when
/// its left operand is such a property access. A constraint whose value cannot
/// be pre-evaluated (or is non-indexable) simply fails to narrow, while the exact
/// `WHERE` still runs.
fn extract_pushdown_constraints(expr: &Expression, out: &mut HashMap<String, Vec<PushConstraint>>) {
    match expr {
        Expression::Binary {
            op: BinaryOp::And,
            lhs,
            rhs,
            ..
        } => {
            extract_pushdown_constraints(lhs, out);
            extract_pushdown_constraints(rhs, out);
        }
        Expression::Binary {
            op: BinaryOp::Eq,
            lhs,
            rhs,
            ..
        } => {
            if let Some(var) = id_call_var(lhs) {
                out.entry(var).or_default().push(PushConstraint::IdEq {
                    value: (**rhs).clone(),
                });
            } else if let Some(var) = id_call_var(rhs) {
                out.entry(var).or_default().push(PushConstraint::IdEq {
                    value: (**lhs).clone(),
                });
            } else if let Some((var, path)) = property_var_path(lhs) {
                out.entry(var).or_default().push(PushConstraint::Eq {
                    path,
                    value: (**rhs).clone(),
                });
            } else if let Some((var, path)) = property_var_path(rhs) {
                out.entry(var).or_default().push(PushConstraint::Eq {
                    path,
                    value: (**lhs).clone(),
                });
            }
        }
        Expression::In { expr, list, .. } => {
            if let Some(var) = id_call_var(expr) {
                out.entry(var).or_default().push(PushConstraint::IdIn {
                    list: (**list).clone(),
                });
            } else if let Some((var, path)) = property_var_path(expr) {
                out.entry(var).or_default().push(PushConstraint::In {
                    path,
                    list: (**list).clone(),
                });
            }
        }
        Expression::Binary {
            op: op @ (BinaryOp::Contains | BinaryOp::StartsWith | BinaryOp::EndsWith),
            lhs,
            rhs,
            ..
        } => {
            // Only `prop <op> needle`: with the property on the right it is
            // the needle, and no index over haystacks can serve that.
            if let Some((var, path)) = property_var_path(lhs) {
                use crate::native_text_index::TextMatch;
                let op = match op {
                    BinaryOp::Contains => TextMatch::Contains,
                    BinaryOp::StartsWith => TextMatch::StartsWith,
                    _ => TextMatch::EndsWith,
                };
                out.entry(var).or_default().push(PushConstraint::Text {
                    path,
                    op,
                    needle: (**rhs).clone(),
                });
            }
        }
        Expression::Binary {
            op: op @ (BinaryOp::Gt | BinaryOp::Ge | BinaryOp::Lt | BinaryOp::Le),
            lhs,
            rhs,
            ..
        } => {
            // `prop <op> bound`, or `bound <op> prop` (operator flipped so it
            // always reads relative to the property).
            if let Some((var, path)) = property_var_path(lhs) {
                if let Some(range_op) = binary_to_range_op(*op) {
                    out.entry(var).or_default().push(PushConstraint::Range {
                        path,
                        op: range_op,
                        bound: (**rhs).clone(),
                    });
                }
            } else if let Some((var, path)) = property_var_path(rhs) {
                if let Some(range_op) = binary_to_range_op(*op).map(flip_range_op) {
                    out.entry(var).or_default().push(PushConstraint::Range {
                        path,
                        op: range_op,
                        bound: (**lhs).clone(),
                    });
                }
            }
        }
        _ => {}
    }
}

/// Map a comparison [`BinaryOp`] to a [`RangeOp`](crate::native_property_index::RangeOp);
/// `None` for a non-comparison operator.
fn binary_to_range_op(op: BinaryOp) -> Option<crate::native_property_index::RangeOp> {
    use crate::native_property_index::RangeOp;
    match op {
        BinaryOp::Gt => Some(RangeOp::Gt),
        BinaryOp::Ge => Some(RangeOp::Ge),
        BinaryOp::Lt => Some(RangeOp::Lt),
        BinaryOp::Le => Some(RangeOp::Le),
        _ => None,
    }
}

/// Flip a range operator so `bound <op> prop` becomes `prop <flipped> bound`.
fn flip_range_op(
    op: crate::native_property_index::RangeOp,
) -> crate::native_property_index::RangeOp {
    use crate::native_property_index::RangeOp;
    match op {
        RangeOp::Gt => RangeOp::Lt,
        RangeOp::Ge => RangeOp::Le,
        RangeOp::Lt => RangeOp::Gt,
        RangeOp::Le => RangeOp::Ge,
    }
}

/// The id an element id names (`"42"` → 42), or `None` for one that names no
/// node or relationship. A superset for narrowing: the exact filter still
/// compares the value with `elementId`/`id` itself.
fn element_id_number(element_id: &str) -> Option<u64> {
    element_id.parse().ok()
}

/// `id(variable)` / `elementId(variable)` → `variable` when `expr` is exactly
/// one of them applied to a bare variable; `None` otherwise. Function names
/// are compared case-insensitively (`ID(n)` parses with its source casing).
fn id_call_var(expr: &Expression) -> Option<String> {
    if let Expression::FunctionCall {
        name,
        distinct: false,
        args,
        ..
    } = expr
    {
        if name.len() == 1
            && (name[0].eq_ignore_ascii_case("id") || name[0].eq_ignore_ascii_case("elementId"))
            && args.len() == 1
        {
            if let Expression::Variable(var, _) = &args[0] {
                return Some(var.clone());
            }
        }
    }
    None
}

/// `variable.a.b…` → `(variable, [a, b, …])` when `expr` is a chain of
/// property accesses rooted at a bare variable; `None` otherwise.
fn property_var_path(expr: &Expression) -> Option<(String, Vec<String>)> {
    let mut path = Vec::new();
    let mut cur = expr;
    while let Expression::Property { base, name, .. } = cur {
        path.push(name.clone());
        cur = base.as_ref();
    }
    let Expression::Variable(var, _) = cur else {
        return None;
    };
    if path.is_empty() {
        return None;
    }
    path.reverse();
    Some((var.clone(), path))
}

/// The id set a `key = value` equality allows through the property index, or
/// `None` when `value` is not an indexable type (so it cannot narrow and must be
/// left to the exact filter).
fn eq_allowed(
    idx: &crate::native_property_index::NativePropertyIndex,
    key: &str,
    value: &Value,
) -> Option<std::collections::BTreeSet<u64>> {
    // A temporal value equals every text that reads as it (`10:00Z` and
    // `12:00+02:00`), which one index key cannot find: the exact filter does.
    if matches!(value, Value::Temporal(_)) {
        return None;
    }
    let json = value_to_json(value)?;
    if !crate::native_property_index::is_indexable(&json) {
        return None;
    }
    Some(idx.node_ids(key, &json).into_iter().collect())
}

/// The id set a `key IN list` membership allows through the property index - the
/// **union** of the elements' postings - or `None` when `list` is not a list or
/// **any** element is non-indexable.
///
/// The all-or-nothing rule is a correctness guard: the elements are OR-ed within
/// the one constraint, so if even one element cannot be looked up (e.g. a float),
/// the index-derived union would omit that element's matches - a false negative.
/// In that case we do not narrow at all and leave the whole `IN` to the exact
/// filter.
fn in_allowed(
    idx: &crate::native_property_index::NativePropertyIndex,
    key: &str,
    list: &Value,
) -> Option<std::collections::BTreeSet<u64>> {
    let Value::List(items) = list else {
        return None;
    };
    let mut union = std::collections::BTreeSet::new();
    for item in items {
        if matches!(item, Value::Temporal(_)) {
            return None;
        }
        let json = value_to_json(item)?;
        if !crate::native_property_index::is_indexable(&json) {
            return None;
        }
        union.extend(idx.node_ids(key, &json));
    }
    Some(union)
}

/// The id set a `key <op> bound` inequality allows through the ordered numeric
/// index, or `None` when `bound` is not numeric (a numeric range never matches a
/// non-numeric property, and a non-numeric bound is not served - leave it to the
/// exact filter). The result is a superset; the exact `WHERE` trims it.
/// The `(lower, upper)` positions in `constraints` of range constraints on
/// one path that bound it from below (`>` / `>=`) and from above (`<` /
/// `<=`), each constraint in at most one pair.
fn range_partners(constraints: &[PushConstraint]) -> Vec<(usize, usize)> {
    use crate::native_property_index::RangeOp;
    let mut pairs: Vec<(usize, usize)> = Vec::new();
    for (lower, c) in constraints.iter().enumerate() {
        let PushConstraint::Range {
            path,
            op: RangeOp::Gt | RangeOp::Ge,
            ..
        } = c
        else {
            continue;
        };
        let upper = constraints.iter().enumerate().position(|(at, other)| {
            matches!(other, PushConstraint::Range { path: p, op: RangeOp::Lt | RangeOp::Le, .. } if p == path)
                && !pairs.iter().any(|pair| pair.1 == at)
        });
        if let Some(upper) = upper {
            pairs.push((lower, upper));
        }
    }
    pairs
}

/// [`range_allowed`] for a lower and an upper bound at once, in one scan.
fn range_between_allowed(
    idx: &crate::native_property_index::NativePropertyIndex,
    key: &str,
    lower: (crate::native_property_index::RangeOp, &Value),
    upper: (crate::native_property_index::RangeOp, &Value),
) -> Option<std::collections::BTreeSet<u64>> {
    if matches!(lower.1, Value::Temporal(_)) || matches!(upper.1, Value::Temporal(_)) {
        return None;
    }
    let lo = value_to_json(lower.1)?;
    let hi = value_to_json(upper.1)?;
    idx.range_ids_between(key, (lower.0, &lo), (upper.0, &hi))
}

fn range_allowed(
    idx: &crate::native_property_index::NativePropertyIndex,
    key: &str,
    op: crate::native_property_index::RangeOp,
    bound: &Value,
) -> Option<std::collections::BTreeSet<u64>> {
    if matches!(bound, Value::Temporal(_)) {
        return None;
    }
    let json = value_to_json(bound)?;
    idx.range_ids(key, op, &json)
}

fn node_matches_pattern(
    nv: &Arc<NodeValue>,
    pattern: &NodePattern,
    row: &Bindings,
    executor: &Executor<'_>,
) -> ExecResultT<bool> {
    // All requested labels must be present (Cypher MATCH semantics).
    for label in &pattern.labels {
        if !nv.labels.iter().any(|l| l == label) {
            return Ok(false);
        }
    }
    // The full label expression (`:A|B`, `:!A`, … - #572), when present.
    if let Some(expr) = &pattern.label_expr {
        if !expr.matches(&nv.labels) {
            return Ok(false);
        }
    }
    if let Some(map) = &pattern.properties {
        for (k, expr) in &map.entries {
            // Property filters evaluate against the current binding row so a
            // filter may reference an already-bound variable (e.g. a FOREACH
            // loop variable in `MERGE (l:Label {title: lbl})`, or an outer
            // node in `MATCH (b {ref: a.id})`). Literals and `$params` are
            // row-independent, so this is a strict superset of the prior
            // empty-row behaviour.
            let expected = executor.eval(expr, row)?;
            let actual = nv.properties.get(k).cloned().unwrap_or(Value::Null);
            if actual != expected {
                return Ok(false);
            }
        }
    }
    // `(p:Person WHERE p.age > 28)`: the predicate sees the node under its
    // variable, next to what the row already holds.
    if let Some(predicate) = &pattern.predicate {
        let mut scope = row.clone();
        if let Some(variable) = &pattern.variable {
            scope.insert(variable.clone(), Value::Node(Arc::clone(nv)));
        }
        return Ok(matches!(
            executor.eval(predicate, &scope)?,
            Value::Bool(true)
        ));
    }
    Ok(true)
}

fn edge_matches_pattern(
    edge: &Edge,
    pattern: &RelationshipPattern,
    row: &Bindings,
    executor: &Executor<'_>,
) -> ExecResultT<bool> {
    if !pattern.types.is_empty() && !pattern.types.iter().any(|t| t == &edge.kind) {
        return Ok(false);
    }
    if let Some(map) = &pattern.properties {
        // A property the signed-in user may not read compares as null (#636).
        let rv = executor.seen_edge(edge);
        for (k, expr) in &map.entries {
            // See `node_matches_pattern`: evaluate against the binding row so
            // a relationship-property filter can reference bound variables.
            let expected = executor.eval(expr, row)?;
            let actual = rv.properties.get(k).cloned().unwrap_or(Value::Null);
            if actual != expected {
                return Ok(false);
            }
        }
    }
    // `-[r:KNOWS WHERE r.since > 2020]->`: as for a node.
    if let Some(predicate) = &pattern.predicate {
        let mut scope = row.clone();
        if let Some(variable) = &pattern.variable {
            scope.insert(
                variable.clone(),
                Value::Relationship(executor.seen_edge(edge)),
            );
        }
        return Ok(matches!(
            executor.eval(predicate, &scope)?,
            Value::Bool(true)
        ));
    }
    Ok(true)
}

/// Convert a `similar(...)` operand into a dense `Vec<f32>`.
///
/// The operand must be a `Value::List` whose every element is a number;
/// integer and float elements are both accepted (a JSON embedding array
/// may carry either). `which` names the argument (`"vector"` / `"query"`)
/// for the error message.
fn similar_operand(value: &Value, func: &str, which: &str, span: Span) -> ExecResultT<Vec<f32>> {
    let Value::List(items) = value else {
        return Err(ExecError::InvalidFunctionCall {
            name: func.into(),
            message: format!(
                "{which} argument must be a list of numbers, got {}",
                value.type_name()
            ),
            span,
        });
    };
    let mut out = Vec::with_capacity(items.len());
    for (index, item) in items.iter().enumerate() {
        let n = item
            .as_number()
            .ok_or_else(|| ExecError::InvalidFunctionCall {
                name: func.into(),
                message: format!(
                    "{which} argument element at index {index} is not a number (got {})",
                    item.type_name()
                ),
                span,
            })?;
        out.push(n as f32);
    }
    Ok(out)
}

fn get_property(base: &Value, name: &str, _span: Span) -> Value {
    match base {
        Value::Null => Value::Null,
        Value::Node(nv) => nv.properties.get(name).cloned().unwrap_or(Value::Null),
        Value::Relationship(rv) => rv.properties.get(name).cloned().unwrap_or(Value::Null),
        Value::Map(map) => map.get(name).cloned().unwrap_or(Value::Null),
        Value::Temporal(t) => temporal_fns::component(t, name),
        _ => Value::Null,
    }
}

/// The full property map of a map-like value - a node, relationship, or map.
///
/// Returns `None` for any other value, which the `.*` map-projection selector
/// turns into a [`ExecError::TypeMismatch`].
fn base_properties(base: &Value) -> Option<&BTreeMap<String, Value>> {
    match base {
        Value::Node(nv) => Some(&nv.properties),
        Value::Relationship(rv) => Some(&rv.properties),
        Value::Map(map) => Some(map),
        _ => None,
    }
}

// ===== List / map indexing & slicing (`00139`) ==============================
//
// `expr[index]` and `expr[from..to]` mirror Neo4j's element-access semantics:
//
// * **List index** - zero-based; a **negative** index counts from the end
//   (`xs[-1]` is the last element). An index **out of range** yields `NULL`
//   (never an error), so a speculative `xs[10]` over a short list is quietly
//   absent rather than fatal. The index must be an `Integer`.
// * **Map / node / relationship index** - `m[key]` with a `String` key is
//   exactly property access (it reuses [`get_property`]), returning `NULL` for
//   an absent key.
// * **Slice** - `xs[from..to]` is `from`-inclusive / `to`-exclusive,
//   zero-based, with negative bounds counting from the end and every bound
//   **clamped** into range (so `xs[-100..100]` is the whole list and
//   `from >= to` is the empty list). Either bound may be omitted
//   (`xs[..n]` / `xs[n..]` / `xs[..]`).
//
// `NULL` propagates: a `NULL` base, a `NULL` index, or a `NULL` slice bound all
// make the whole expression `NULL`. Genuine misuse - a non-integer list index,
// a non-string map key, or indexing/slicing a scalar - is a recoverable
// [`ExecError::TypeMismatch`].

/// `needle IN haystack` under three-valued logic.
///
/// `true` when an item equals the needle. Otherwise `null` when the answer
/// is not known: the needle is `null` and the list has items, or the list
/// holds a `null` (which might be the needle). Otherwise `false`; nothing is
/// in an empty list, a `null` needle included. A `null` list gives `null`.
fn eval_in(needle: Value, haystack: Value, span: Span) -> ExecResultT<Value> {
    let items = match haystack {
        Value::List(items) => items,
        Value::Null => return Ok(Value::Null),
        other => {
            return Err(ExecError::TypeMismatch {
                expected: "List".into(),
                got: other.type_name().into(),
                span,
            })
        }
    };
    if matches!(needle, Value::Null) {
        return Ok(if items.is_empty() {
            Value::Bool(false)
        } else {
            Value::Null
        });
    }
    let mut saw_null = false;
    for item in items {
        if matches!(item, Value::Null) {
            saw_null = true;
        } else if needle == item {
            return Ok(Value::Bool(true));
        }
    }
    Ok(if saw_null {
        Value::Null
    } else {
        Value::Bool(false)
    })
}

/// Evaluate `base[index]` - a single list element or a map/entity field.
fn eval_index(base: Value, index: Value, span: Span) -> ExecResultT<Value> {
    // NULL on either side propagates (matches arithmetic / comparison).
    if matches!(base, Value::Null) || matches!(index, Value::Null) {
        return Ok(Value::Null);
    }
    match base {
        Value::List(items) => {
            let Value::Integer(i) = index else {
                return Err(ExecError::TypeMismatch {
                    expected: "Integer (list index)".into(),
                    got: index.type_name().into(),
                    span,
                });
            };
            Ok(list_element(&items, i))
        }
        Value::Map(_) | Value::Node(_) | Value::Relationship(_) => {
            let Value::String(key) = index else {
                return Err(ExecError::TypeMismatch {
                    expected: "String (map key)".into(),
                    got: index.type_name().into(),
                    span,
                });
            };
            Ok(get_property(&base, &key, span))
        }
        other => Err(ExecError::TypeMismatch {
            expected: "List or Map".into(),
            got: other.type_name().into(),
            span,
        }),
    }
}

/// Resolve a possibly-negative list index to an element, yielding `NULL` when
/// the (normalised) index falls outside the list.
fn list_element(items: &[Value], i: i64) -> Value {
    let len = items.len() as i64;
    let idx = if i < 0 { i + len } else { i };
    if idx < 0 || idx >= len {
        Value::Null
    } else {
        items[idx as usize].clone()
    }
}

/// Evaluate `base[from..to]`. `from` / `to` are already-evaluated bound values
/// (or `None` for an omitted bound).
fn eval_slice(
    base: Value,
    from: Option<Value>,
    to: Option<Value>,
    span: Span,
) -> ExecResultT<Value> {
    if matches!(base, Value::Null) {
        return Ok(Value::Null);
    }
    // A NULL bound makes the whole slice NULL (Neo4j semantics).
    if matches!(from, Some(Value::Null)) || matches!(to, Some(Value::Null)) {
        return Ok(Value::Null);
    }
    let Value::List(items) = base else {
        return Err(ExecError::TypeMismatch {
            expected: "List".into(),
            got: base.type_name().into(),
            span,
        });
    };
    let len = items.len() as i64;
    let lo = match from {
        Some(v) => clamp_slice_bound(slice_bound(v, span)?, len),
        None => 0,
    };
    let hi = match to {
        Some(v) => clamp_slice_bound(slice_bound(v, span)?, len),
        None => len,
    };
    if lo >= hi {
        return Ok(Value::List(Vec::new()));
    }
    Ok(Value::List(items[lo as usize..hi as usize].to_vec()))
}

/// Extract an integer slice bound, rejecting any non-integer value.
fn slice_bound(v: Value, span: Span) -> ExecResultT<i64> {
    match v {
        Value::Integer(i) => Ok(i),
        other => Err(ExecError::TypeMismatch {
            expected: "Integer (slice bound)".into(),
            got: other.type_name().into(),
            span,
        }),
    }
}

/// Normalise a (possibly negative) slice bound and clamp it into `[0, len]`.
fn clamp_slice_bound(i: i64, len: i64) -> i64 {
    let idx = if i < 0 { i + len } else { i };
    idx.clamp(0, len)
}

// ===== Built-in scalar functions (`00138`) ==================================

/// Maximum number of elements [`scalar_range`] will materialise. `range` is
/// the one built-in that can request an unbounded allocation from small
/// inputs (`range(0, 1e18)`); the cap turns that into a recoverable error
/// instead of an out-of-memory abort.
const RANGE_MAX_ELEMENTS: i64 = 10_000_000;

/// Dispatch a built-in scalar function by its already-lowercased `name`.
///
/// `args` are the fully-evaluated argument [`Value`]s. With the sole
/// exception of `coalesce` (whose whole purpose is to skip `NULL`s), every
/// built-in is **NULL-propagating**: if any argument is `NULL` the result is
/// `NULL`, never an error - so a function applied across a heterogeneous scan
/// quietly yields `NULL` for the rows whose property is absent rather than
/// aborting the query. Genuine misuse (wrong arity, an argument of a type the
/// function cannot accept) is a recoverable [`ExecError::InvalidFunctionCall`].
fn call_scalar(name: &str, args: Vec<Value>, span: Span) -> ExecResultT<Value> {
    // `coalesce` is the one non-propagating built-in: it returns its first
    // non-NULL argument, so it must see the raw NULLs.
    if name == "coalesce" {
        return scalar_coalesce(args, span);
    }
    // These two also see a `null`: `nullIf(1, null)` is `1`, and
    // `valueType(null)` is `'NULL'`.
    if name == "nullif" {
        let [value, other] = <[Value; 2]>::try_from(args).map_err(|args| {
            fn_err(
                "nullIf",
                format!("expected 2 argument(s), got {}", args.len()),
                span,
            )
        })?;
        return Ok(if value == other { Value::Null } else { value });
    }
    if name == "valuetype" {
        let value = take_one("valueType", args, span)?;
        return Ok(Value::String(value_type(&value, true)));
    }
    if args.iter().any(|v| matches!(v, Value::Null)) {
        return Ok(Value::Null);
    }
    // Only the temporal functions take a temporal value as one; any other
    // function takes it as its ISO 8601 text (`left(datetime(), 10)`),
    // which is also what it is stored as.
    let args = if takes_temporal(name) {
        args
    } else {
        args.into_iter().map(temporal_as_text).collect()
    };
    match name {
        // ---- String ----
        "tolower" => str_map(name, args, span, |s| s.to_lowercase()),
        "toupper" => str_map(name, args, span, |s| s.to_uppercase()),
        "trim" => str_map(name, args, span, |s| s.trim().to_string()),
        "ltrim" => str_map(name, args, span, |s| s.trim_start().to_string()),
        "rtrim" => str_map(name, args, span, |s| s.trim_end().to_string()),
        "reverse" => scalar_reverse(args, span),
        "cosine_similarity" => scalar_cosine_similarity(args, span),
        "substring" => scalar_substring(args, span),
        "replace" => scalar_replace(args, span),
        "split" => scalar_split(args, span),
        "left" => scalar_left_right(name, args, span, true),
        "right" => scalar_left_right(name, args, span, false),
        "tostring" => scalar_tostring(args, span),
        "char_length" | "character_length" => {
            let text = take_one(name, args, span)?;
            let text = string_arg(name, &text, "the", span)?;
            Ok(Value::Integer(
                i64::try_from(text.chars().count()).unwrap_or(i64::MAX),
            ))
        }
        "btrim" => scalar_btrim(args, span),
        "normalize" => scalar_normalize(args, span),
        "apoc.text.levenshteindistance" => {
            let (a, b) = two_strings("apoc.text.levenshteinDistance", &args, span)?;
            Ok(Value::Integer(
                i64::try_from(crate::levenshtein::distance(a, b)).unwrap_or(i64::MAX),
            ))
        }
        "apoc.text.levenshteinsimilarity" => {
            let (a, b) = two_strings("apoc.text.levenshteinSimilarity", &args, span)?;
            Ok(Value::Float(crate::levenshtein::similarity(a, b)))
        }
        "drevo.entity.normalise" => str_map("drevo.entity.normalise", args, span, |s| {
            crate::cypher::entity_resolution::normalise::normalise(s)
        }),
        // ---- Numeric ----
        "abs" => scalar_abs(args, span),
        "ceil" => float_map(name, args, span, f64::ceil),
        "floor" => float_map(name, args, span, f64::floor),
        "round" => scalar_round(args, span),
        "sqrt" => float_map(name, args, span, f64::sqrt),
        "sign" => scalar_sign(args, span),
        "tointeger" => scalar_to_integer(args, span),
        "tofloat" => scalar_to_float(args, span),
        "toboolean" => scalar_to_boolean(args, span),
        // ---- List value-conversion (task `00157`) ----
        "tointegerlist" => scalar_to_list(name, args, span, convert_to_integer_value),
        "tofloatlist" => scalar_to_list(name, args, span, convert_to_float_value),
        "tobooleanlist" => scalar_to_list(name, args, span, convert_to_boolean_value),
        "tostringlist" => scalar_to_list(name, args, span, convert_to_string_value),
        // ---- Fully-lenient scalar conversions (`*OrNull`, task `00158`) ----
        // Each applies the same lenient per-value conversion the list variants
        // use, returning `NULL` for any value it cannot convert. `toStringOrNull`
        // is the one with behaviour distinct from its strict sibling: scalar
        // `toString` errors on a non-stringifiable type, this yields `NULL`.
        "tointegerornull" => {
            scalar_or_null("toIntegerOrNull", args, span, convert_to_integer_value)
        }
        "tofloatornull" => scalar_or_null("toFloatOrNull", args, span, convert_to_float_value),
        "tobooleanornull" => {
            scalar_or_null("toBooleanOrNull", args, span, convert_to_boolean_value)
        }
        "tostringornull" => scalar_or_null("toStringOrNull", args, span, convert_to_string_value),
        // ---- Trigonometric / logarithmic (task `00156`) ----
        // Each folds a number to a `Float`; integer arguments widen and domain
        // edges (`log(-1)`, `asin(2)`, …) follow IEEE-754 (`NaN` / ±`Infinity`),
        // matching Neo4j, which returns the float rather than erroring.
        "e" => scalar_const("e", args, span, std::f64::consts::E),
        "pi" => scalar_const("pi", args, span, std::f64::consts::PI),
        "exp" => float_map(name, args, span, f64::exp),
        "log" => float_map(name, args, span, f64::ln),
        "log10" => float_map(name, args, span, f64::log10),
        "sin" => float_map(name, args, span, f64::sin),
        "cos" => float_map(name, args, span, f64::cos),
        "tan" => float_map(name, args, span, f64::tan),
        "cot" => float_map(name, args, span, |x| 1.0 / x.tan()),
        "asin" => float_map(name, args, span, f64::asin),
        "acos" => float_map(name, args, span, f64::acos),
        "atan" => float_map(name, args, span, f64::atan),
        "atan2" => scalar_atan2(args, span),
        "degrees" => float_map(name, args, span, f64::to_degrees),
        "radians" => float_map(name, args, span, f64::to_radians),
        "haversin" => float_map(name, args, span, |x| (1.0 - x.cos()) / 2.0),
        // ---- List / scalar ----
        "size" | "length" => scalar_size(name, args, span),
        "head" => scalar_head(args, span),
        "last" => scalar_last(args, span),
        "tail" => scalar_tail(args, span),
        "range" => scalar_range(args, span),
        "keys" => scalar_keys(args, span),
        "labels" => scalar_labels(args, span),
        "type" => scalar_type(args, span),
        "id" => scalar_id(args, span),
        "elementid" => scalar_element_id(args, span),
        "properties" => scalar_properties(args, span),
        "isempty" => scalar_is_empty(args, span),
        "isnan" => scalar_is_nan(args, span),
        "nodes" => scalar_nodes(args, span),
        "relationships" => scalar_relationships(args, span),
        // ---- Non-deterministic value functions (task `00161`) ----
        // Both take zero arguments (so the NULL-propagation guard above is a
        // no-op) and re-draw on every evaluation, matching Neo4j's per-row
        // semantics.
        "rand" => scalar_rand(args, span),
        "randomuuid" => scalar_random_uuid(args, span),
        "timestamp" => scalar_timestamp(args, span),
        "datetime" => temporal_fns::scalar_datetime(args, span),
        "date" => temporal_fns::scalar_date(args, span),
        "duration" => temporal_fns::scalar_duration(args, span),
        "duration.between" => {
            temporal_fns::scalar_duration_between("duration.between", Duration::between, args, span)
        }
        "duration.inmonths" => temporal_fns::scalar_duration_between(
            "duration.inMonths",
            Duration::in_months,
            args,
            span,
        ),
        "duration.indays" => {
            temporal_fns::scalar_duration_between("duration.inDays", Duration::in_days, args, span)
        }
        "duration.inseconds" => temporal_fns::scalar_duration_between(
            "duration.inSeconds",
            Duration::in_seconds,
            args,
            span,
        ),
        // Unreachable: `is_builtin_scalar_function` gates entry, so any name
        // reaching here is a missing arm rather than user input.
        other => Err(ExecError::Unsupported {
            feature: format!("function call `{other}`"),
            span,
        }),
    }
}

/// Build an `invalid call` error for a built-in scalar function.
/// How deeply lists and maps may nest in one value: Bolt's limit, and below
/// the 128 levels a stored property can be read back with. Cloning,
/// serialising and dropping a value recurse once per level, so a list built
/// a hundred thousand levels deep (`reduce(acc = [], i IN range(1, 100000) |
/// [acc])`) would overflow a worker's stack and abort the server.
pub const MAX_VALUE_NESTING: usize = 100;

/// Fail when a list or map holding `items` would nest deeper than
/// [`MAX_VALUE_NESTING`]. Walks no deeper than the limit, so the check costs
/// at most the part of the items within it.
fn within_nesting_limit<'a>(
    mut items: impl Iterator<Item = &'a Value>,
    what: &str,
    span: Span,
) -> ExecResultT<()> {
    fn deeper_than(value: &Value, levels: usize) -> bool {
        match value {
            Value::List(items) => levels == 0 || items.iter().any(|v| deeper_than(v, levels - 1)),
            Value::Map(map) => levels == 0 || map.values().any(|v| deeper_than(v, levels - 1)),
            _ => false,
        }
    }
    if items.any(|v| deeper_than(v, MAX_VALUE_NESTING - 1)) {
        return Err(fn_err(
            what,
            format!("lists and maps may nest at most {MAX_VALUE_NESTING} levels deep"),
            span,
        ));
    }
    Ok(())
}

fn fn_err(name: &str, message: impl Into<String>, span: Span) -> ExecError {
    ExecError::InvalidFunctionCall {
        name: name.into(),
        message: message.into(),
        span,
    }
}

/// The scalar functions that take a date, a datetime or a duration as a
/// value.
fn takes_temporal(name: &str) -> bool {
    matches!(
        name,
        "date" | "datetime" | "duration" | "nullif" | "valuetype"
    ) || name.starts_with("duration.")
}

/// The type of `value` as `valueType()` names it (Neo4j 5): `INTEGER NOT
/// NULL`, `LIST<STRING NOT NULL> NOT NULL`, `NULL`. `outer` is `false` for
/// the element type inside a list of mixed nullability.
fn value_type(value: &Value, not_null: bool) -> String {
    use crate::cypher::temporal::Temporal;
    let name = match value {
        Value::Null => return "NULL".into(),
        Value::Bool(_) => "BOOLEAN".to_string(),
        Value::Integer(_) => "INTEGER".to_string(),
        Value::Float(_) => "FLOAT".to_string(),
        Value::String(_) => "STRING".to_string(),
        Value::Map(_) => "MAP".to_string(),
        Value::Node(_) => "NODE".to_string(),
        Value::Relationship(_) => "RELATIONSHIP".to_string(),
        Value::Path(_) => "PATH".to_string(),
        Value::Temporal(Temporal::Date(_)) => "DATE".to_string(),
        Value::Temporal(Temporal::DateTime(_)) => "ZONED DATETIME".to_string(),
        Value::Temporal(Temporal::Duration(_)) => "DURATION".to_string(),
        Value::List(items) => {
            let has_null = items.iter().any(|item| matches!(item, Value::Null));
            let mut inner: Vec<String> = items
                .iter()
                .filter(|item| !matches!(item, Value::Null))
                .map(|item| value_type(item, false))
                .collect();
            inner.sort();
            inner.dedup();
            let element = match inner.as_slice() {
                [] if has_null => "NULL".to_string(),
                [] => "NOTHING".to_string(),
                [one] if has_null => one.clone(),
                [one] => format!("{one} NOT NULL"),
                _ => "ANY".to_string(),
            };
            format!("LIST<{element}>")
        }
    };
    if not_null {
        format!("{name} NOT NULL")
    } else {
        name
    }
}

/// `btrim(text)` trims white space from both ends; `btrim(text, chars)`
/// trims the characters of `chars`.
fn scalar_btrim(args: Vec<Value>, span: Span) -> ExecResultT<Value> {
    match args.as_slice() {
        [text] => Ok(Value::String(
            string_arg("btrim", text, "first", span)?.trim().to_string(),
        )),
        [text, chars] => {
            let chars: Vec<char> = string_arg("btrim", chars, "second", span)?
                .chars()
                .collect();
            Ok(Value::String(
                string_arg("btrim", text, "first", span)?
                    .trim_matches(chars.as_slice())
                    .to_string(),
            ))
        }
        _ => Err(fn_err(
            "btrim",
            format!("expected 1 or 2 argument(s), got {}", args.len()),
            span,
        )),
    }
}

/// `normalize(text)` gives the Unicode normal form NFC of `text`;
/// `normalize(text, form)` the form named: `'NFC'`, `'NFD'`, `'NFKC'` or
/// `'NFKD'`.
fn scalar_normalize(args: Vec<Value>, span: Span) -> ExecResultT<Value> {
    use unicode_normalization::UnicodeNormalization;
    let (text, form) = match args.as_slice() {
        [text] => (text, "NFC".to_string()),
        [text, form] => (
            text,
            string_arg("normalize", form, "second", span)?.to_ascii_uppercase(),
        ),
        _ => {
            return Err(fn_err(
                "normalize",
                format!("expected 1 or 2 argument(s), got {}", args.len()),
                span,
            ))
        }
    };
    let text = string_arg("normalize", text, "first", span)?;
    Ok(Value::String(match form.as_str() {
        "NFC" => text.nfc().collect(),
        "NFD" => text.nfd().collect(),
        "NFKC" => text.nfkc().collect(),
        "NFKD" => text.nfkd().collect(),
        other => {
            return Err(fn_err(
                "normalize",
                format!("the form must be NFC, NFD, NFKC or NFKD, got `{other}`"),
                span,
            ))
        }
    }))
}

/// A temporal value as its ISO 8601 text; any other value as it is.
fn temporal_as_text(value: Value) -> Value {
    match value {
        Value::Temporal(t) => Value::String(t.to_string()),
        other => other,
    }
}

/// [`temporal_as_text`] for a value and everything a list or a map holds.
fn temporal_as_text_deep(value: Value) -> Value {
    match value {
        Value::List(items) => Value::List(items.into_iter().map(temporal_as_text_deep).collect()),
        Value::Map(map) => Value::Map(
            map.into_iter()
                .map(|(key, value)| (key, temporal_as_text_deep(value)))
                .collect(),
        ),
        other => temporal_as_text(other),
    }
}

/// Assert a built-in received exactly `want` arguments.
fn expect_arity(name: &str, args: &[Value], want: usize, span: Span) -> ExecResultT<()> {
    if args.len() != want {
        return Err(fn_err(
            name,
            format!("expected {want} argument(s), got {}", args.len()),
            span,
        ));
    }
    Ok(())
}

/// Validate arity == 1 and return the single owned argument. Avoids the
/// `unwrap`/`expect` the crosscut audit forbids in library code while still
/// surfacing a recoverable arity error.
fn take_one(name: &str, args: Vec<Value>, span: Span) -> ExecResultT<Value> {
    let mut iter = args.into_iter();
    match (iter.next(), iter.next()) {
        (Some(v), None) => Ok(v),
        (None, _) => Err(fn_err(name, "expected 1 argument, got 0", span)),
        (Some(_), Some(_)) => Err(fn_err(name, "expected 1 argument, got 2 or more", span)),
    }
}

/// Pull the single string argument of a one-arg string function.
fn one_string(name: &str, args: Vec<Value>, span: Span) -> ExecResultT<String> {
    match take_one(name, args, span)? {
        Value::String(s) => Ok(s),
        other => Err(fn_err(
            name,
            format!("argument must be a String, got {}", other.type_name()),
            span,
        )),
    }
}

/// The two string arguments of a two-string function (`levenshteinDistance`).
fn two_strings<'a>(name: &str, args: &'a [Value], span: Span) -> ExecResultT<(&'a str, &'a str)> {
    expect_arity(name, args, 2, span)?;
    Ok((
        string_arg(name, &args[0], "first", span)?,
        string_arg(name, &args[1], "second", span)?,
    ))
}

/// One-argument `String -> String` mapping (`toLower`, `trim`, …).
fn str_map(
    name: &str,
    args: Vec<Value>,
    span: Span,
    f: impl Fn(&str) -> String,
) -> ExecResultT<Value> {
    let s = one_string(name, args, span)?;
    Ok(Value::String(f(&s)))
}

/// One-argument `Number -> Float` mapping (`ceil`, `floor`, `round`, `sqrt`).
fn float_map(
    name: &str,
    args: Vec<Value>,
    span: Span,
    f: impl Fn(f64) -> f64,
) -> ExecResultT<Value> {
    expect_arity(name, &args, 1, span)?;
    let n = args[0].as_number().ok_or_else(|| {
        fn_err(
            name,
            format!("argument must be a number, got {}", args[0].type_name()),
            span,
        )
    })?;
    Ok(Value::Float(f(n)))
}

/// Zero-argument numeric constant (`pi()`, `e()`). Validates the empty arity
/// and returns the constant as a `Float`.
fn scalar_const(name: &str, args: Vec<Value>, span: Span, value: f64) -> ExecResultT<Value> {
    expect_arity(name, &args, 0, span)?;
    Ok(Value::Float(value))
}

thread_local! {
    /// Per-thread PRNG state for `rand()`. Seeded lazily from the wall clock on
    /// first use, then advanced by [`next_rand_u64`] on every draw so successive
    /// `rand()` evaluations within one query yield independent values. A
    /// per-thread, non-cryptographic generator mirrors Neo4j's `rand()`, which
    /// is backed by `ThreadLocalRandom` rather than a secure source.
    static RAND_STATE: std::cell::Cell<u64> = std::cell::Cell::new(rand_seed());
}

/// Derive an initial PRNG seed from the wall clock, OR-ing in `1` so the state
/// is never zero (splitmix64 tolerates any seed, but a non-zero start avoids a
/// trivially-predictable first run). Falls back to the splitmix64 golden-ratio
/// constant if the clock predates the Unix epoch.
fn rand_seed() -> u64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0x9E37_79B9_7F4A_7C15);
    nanos | 1
}

/// Advance the thread-local [splitmix64](https://prng.di.unimi.it/splitmix64.c)
/// state and return the next 64-bit draw. The same well-distributed mixer the
/// HNSW index uses for level sampling.
fn next_rand_u64() -> u64 {
    RAND_STATE.with(|state| {
        let z = state.get().wrapping_add(0x9E37_79B9_7F4A_7C15);
        state.set(z);
        let mut z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    })
}

/// `rand()` - a uniformly-distributed random `Float` in the half-open interval
/// `[0.0, 1.0)`. Takes no arguments and re-draws on every evaluation (per row).
fn scalar_rand(args: Vec<Value>, span: Span) -> ExecResultT<Value> {
    expect_arity("rand", &args, 0, span)?;
    // Use the top 53 bits - the f64 mantissa width - so every representable
    // double in `[0,1)` is reachable and the quotient never rounds up to `1.0`.
    let bits = next_rand_u64() >> 11;
    Ok(Value::Float(bits as f64 / (1u64 << 53) as f64))
}

/// `randomUUID()` - a randomly-generated version-4 UUID rendered as the
/// canonical 36-character `8-4-4-4-12` lowercase-hex string. Takes no arguments
/// and mints a fresh, practically-unique value on every evaluation. Backed by
/// the OS CSPRNG (via the `uuid` crate's `getrandom` source), mirroring Neo4j's
/// `randomUUID()`, which draws from `SecureRandom`.
fn scalar_random_uuid(args: Vec<Value>, span: Span) -> ExecResultT<Value> {
    expect_arity("randomUUID", &args, 0, span)?;
    Ok(Value::String(uuid::Uuid::new_v4().to_string()))
}

/// `timestamp()` - the current wall-clock time as milliseconds since the Unix
/// epoch (an `Integer`). Zero-argument and non-deterministic (re-read on every
/// evaluation), mirroring Neo4j's `timestamp()`.
fn scalar_timestamp(args: Vec<Value>, span: Span) -> ExecResultT<Value> {
    expect_arity("timestamp", &args, 0, span)?;
    Ok(Value::Integer(unix_millis_now()))
}

/// `datetime()` - the current UTC instant as an ISO-8601 string
/// (`YYYY-MM-DDThh:mm:ss.sssZ`). drevo's Cypher has no dedicated temporal value
/// type, so the zero-argument `datetime()` constructor returns the canonical
/// ISO-8601 *string*: storable, Bolt-serialisable, and lexicographically
/// ordering like the instant itself - enough for the common "stamp
/// `created_at` / `updated_at`" use. Non-deterministic, like `timestamp()`.
/// The current moment as the ISO 8601 UTC text `datetime()` is stored as
/// (`2026-11-27T10:00:00.000Z`): texts of this fixed form sort in time.
fn now_text() -> Value {
    Value::String(iso8601_utc(unix_millis_now()))
}

/// Current wall-clock time in milliseconds since the Unix epoch. A clock set
/// before 1970 clamps to `0` rather than panicking.
fn unix_millis_now() -> i64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// Format a Unix-epoch millisecond instant as an ISO-8601 UTC string
/// (`YYYY-MM-DDThh:mm:ss.sssZ`) with no external date dependency - Howard
/// Hinnant's `civil_from_days` algorithm over the proleptic Gregorian calendar.
/// One `SHOW TRANSACTIONS` row, in the column order of
/// [`procedure_columns`].
#[cfg(not(target_arch = "wasm32"))]
fn transaction_row(t: &crate::transactions::TransactionInfo) -> Vec<Value> {
    let millis = |d: std::time::Duration| i64::try_from(d.as_millis()).unwrap_or(i64::MAX);
    let elapsed = millis(t.elapsed);
    let opt = |s: &Option<String>| s.clone().map_or(Value::Null, Value::String);
    let query_id = t
        .query
        .as_ref()
        .map_or(Value::Null, |_| Value::String(format!("{}-query", t.id)));
    vec![
        Value::String(t.database.clone()),
        Value::String(t.id.clone()),
        query_id,
        Value::String(
            t.connection
                .clone()
                .unwrap_or_else(|| format!("{}-connection", t.id)),
        ),
        opt(&t.client),
        opt(&t.user),
        opt(&t.query),
        Value::String(iso8601_utc(t.started_ms)),
        Value::String(
            if t.terminated {
                "Terminated"
            } else if t.query.is_some() {
                "Running"
            } else {
                "Idle"
            }
            .into(),
        ),
        Value::String(format!("PT{}.{:03}S", elapsed / 1000, elapsed % 1000)),
        Value::String(t.surface.to_string()),
        Value::Bool(t.explicit),
        Value::Integer(elapsed),
        t.query_elapsed
            .map_or(Value::Null, |d| Value::Integer(millis(d))),
        t.buffered_writes.map_or(Value::Null, |n| {
            Value::Integer(i64::try_from(n).unwrap_or(i64::MAX))
        }),
    ]
}

pub(crate) fn iso8601_utc(epoch_ms: i64) -> String {
    let secs = epoch_ms.div_euclid(1000);
    let millis = epoch_ms.rem_euclid(1000);
    let days = secs.div_euclid(86_400);
    let tod = secs.rem_euclid(86_400);
    let (hh, mm, ss) = (tod / 3600, (tod % 3600) / 60, tod % 60);

    // civil_from_days: days since 1970-01-01 -> (year, month, day).
    let z = days + 719_468;
    let era = (if z >= 0 { z } else { z - 146_096 }) / 146_097;
    let doe = z - era * 146_097; // day-of-era, [0, 146096]
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365; // [0, 399]
    let year = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100); // day-of-year, [0, 365]
    let mp = (5 * doy + 2) / 153; // [0, 11]
    let day = doy - (153 * mp + 2) / 5 + 1; // [1, 31]
    let month = if mp < 10 { mp + 3 } else { mp - 9 }; // [1, 12]
    let year = if month <= 2 { year + 1 } else { year };

    format!("{year:04}-{month:02}-{day:02}T{hh:02}:{mm:02}:{ss:02}.{millis:03}Z")
}

/// `atan2(y, x)` - the two-argument arctangent, returning the angle (in
/// radians) of the point `(x, y)` from the positive x-axis. Both arguments
/// must be numbers; the result is always a `Float`.
fn scalar_atan2(args: Vec<Value>, span: Span) -> ExecResultT<Value> {
    expect_arity("atan2", &args, 2, span)?;
    let y = args[0].as_number().ok_or_else(|| {
        fn_err(
            "atan2",
            format!("argument must be a number, got {}", args[0].type_name()),
            span,
        )
    })?;
    let x = args[1].as_number().ok_or_else(|| {
        fn_err(
            "atan2",
            format!("argument must be a number, got {}", args[1].type_name()),
            span,
        )
    })?;
    Ok(Value::Float(y.atan2(x)))
}

/// The rounding strategy of the three-argument [`scalar_round`] - the Cypher /
/// Java `RoundingMode` set. The `HALF_*` variants differ only in how an exact
/// halfway value is broken; the others ignore the magnitude of the dropped
/// remainder entirely.
#[derive(Clone, Copy)]
enum RoundingMode {
    /// Away from zero whenever any digit is dropped.
    Up,
    /// Toward zero - truncate the dropped digits.
    Down,
    /// Toward positive infinity.
    Ceiling,
    /// Toward negative infinity.
    Floor,
    /// Nearest neighbour; ties away from zero (the default).
    HalfUp,
    /// Nearest neighbour; ties toward zero.
    HalfDown,
    /// Nearest neighbour; ties to the even digit (banker's rounding).
    HalfEven,
}

impl RoundingMode {
    /// Parse the Cypher mode keyword, case-insensitively. Returns `None` for an
    /// unrecognised mode so the caller can raise a precise error.
    fn from_name(s: &str) -> Option<Self> {
        match s.to_ascii_uppercase().as_str() {
            "UP" => Some(Self::Up),
            "DOWN" => Some(Self::Down),
            "CEILING" => Some(Self::Ceiling),
            "FLOOR" => Some(Self::Floor),
            "HALF_UP" => Some(Self::HalfUp),
            "HALF_DOWN" => Some(Self::HalfDown),
            "HALF_EVEN" => Some(Self::HalfEven),
            _ => None,
        }
    }

    /// Decide whether the retained digits must be incremented, given the first
    /// dropped digit (`round_digit`), whether any non-zero digit follows it
    /// (`any_after`), the sign of the value (`neg`), and the parity of the last
    /// retained digit (`last_kept_odd`, for `HALF_EVEN`).
    fn should_increment(
        self,
        neg: bool,
        round_digit: u8,
        any_after: bool,
        last_kept_odd: bool,
    ) -> bool {
        let any_dropped = round_digit != 0 || any_after;
        match self {
            Self::Up => any_dropped,
            Self::Down => false,
            Self::Ceiling => !neg && any_dropped,
            Self::Floor => neg && any_dropped,
            Self::HalfUp => round_digit >= 5,
            Self::HalfDown => round_digit > 5 || (round_digit == 5 && any_after),
            Self::HalfEven => round_digit > 5 || (round_digit == 5 && (any_after || last_kept_odd)),
        }
    }
}

/// `round(value [, precision [, mode]])` - round a number to a chosen number of
/// decimal places using a selectable rounding mode (task `00160`).
///
/// * `round(value)` rounds to the nearest integer, ties away from zero
///   (`HALF_UP`) - the long-standing one-argument behaviour.
/// * `round(value, precision)` rounds to `precision` decimal places, still
///   `HALF_UP`. A negative `precision` rounds to the left of the decimal point
///   (`round(1234.5, -2) = 1200.0`).
/// * `round(value, precision, mode)` selects the rounding mode - one of `UP`,
///   `DOWN`, `CEILING`, `FLOOR`, `HALF_UP`, `HALF_DOWN`, `HALF_EVEN`
///   (case-insensitive), matching Java's `RoundingMode` / Neo4j.
///
/// The result is always a `Float`. A non-finite `value` (`NaN` / ±`Infinity`)
/// is returned unchanged. NULL propagation is handled by [`call_scalar`].
fn scalar_round(args: Vec<Value>, span: Span) -> ExecResultT<Value> {
    if args.is_empty() || args.len() > 3 {
        return Err(fn_err(
            "round",
            format!("expected 1 to 3 arguments, got {}", args.len()),
            span,
        ));
    }
    let value = args[0].as_number().ok_or_else(|| {
        fn_err(
            "round",
            format!("argument must be a number, got {}", args[0].type_name()),
            span,
        )
    })?;
    let precision = match args.get(1) {
        None => 0,
        Some(v) => int_arg("round", v, "precision", span)?,
    };
    let mode = match args.get(2) {
        None => RoundingMode::HalfUp,
        Some(v) => {
            let name = string_arg("round", v, "mode", span)?;
            RoundingMode::from_name(name).ok_or_else(|| {
                fn_err(
                    "round",
                    format!(
                        "unknown rounding mode `{name}` (expected one of UP, DOWN, \
                         CEILING, FLOOR, HALF_UP, HALF_DOWN, HALF_EVEN)"
                    ),
                    span,
                )
            })?
        }
    };
    Ok(Value::Float(round_decimal(value, precision, mode)))
}

/// Round `value` to `precision` decimal places under `mode`, operating on the
/// *decimal* digits of the number rather than scaling the binary float.
///
/// Scaling by `10^precision` and rounding the product is the obvious approach,
/// but it inherits binary representation error: `1.255` is stored as the double
/// `1.2549999…`, so `(1.255 * 100).round() / 100` yields `1.25`, not the `1.26`
/// a user (and Neo4j's `BigDecimal`) expects. Instead we take the shortest
/// decimal string that round-trips to this double (Rust's `Display`, which is
/// always plain - never scientific - notation), round those digits exactly, and
/// reparse - recovering the intended decimal result.
fn round_decimal(value: f64, precision: i64, mode: RoundingMode) -> f64 {
    if !value.is_finite() {
        return value;
    }
    // A double has at most 309 digits before the point and about 1,100 after
    // it, so a precision past these bounds rounds the same as the bound: every
    // digit is kept above, and below the result is 0 or a power of ten past
    // `f64::MAX` (infinity). Clamping keeps the arithmetic below in range and
    // the padding small for a caller-supplied precision like `i64::MIN`.
    let precision = precision.clamp(-400, 1_100);
    let neg = value.is_sign_negative();
    // Magnitude as a plain decimal string, e.g. "1.255" or "1250".
    let s = format!("{}", value.abs());
    let (int_str, frac_str) = match s.split_once('.') {
        Some((i, f)) => (i, f),
        None => (s.as_str(), ""),
    };
    let mut digits: Vec<u8> = int_str
        .bytes()
        .chain(frac_str.bytes())
        .map(|b| b - b'0')
        .collect();
    let int_len = int_str.len() as i64;

    // Number of leading digits to retain: the digit at the `precision`-th place
    // after the point is the last kept one, so we keep `int_len + precision`.
    let keep = int_len + precision;
    // Left-pad with zeros so the cut index is always at least 1 (gives carry a
    // digit to land in when rounding e.g. 0.6 up at the units place).
    let pad = if keep < 1 { (1 - keep) as usize } else { 0 };
    if pad > 0 {
        let mut padded = vec![0u8; pad];
        padded.append(&mut digits);
        digits = padded;
    }
    let cut = (keep + pad as i64) as usize;
    if cut >= digits.len() {
        // The value has no digit finer than `precision`; nothing to round off.
        return value;
    }

    let round_digit = digits[cut];
    let any_after = digits[cut + 1..].iter().any(|&d| d != 0);
    let mut kept = digits[..cut].to_vec();
    let last_kept_odd = kept[cut - 1] % 2 == 1;
    if mode.should_increment(neg, round_digit, any_after, last_kept_odd) {
        increment_digits(&mut kept);
    }

    // value = sign * kept * 10^(-precision); build that as an exponent string and
    // let the float parser do the (correctly-rounded) decimal→binary conversion.
    let mut out = String::with_capacity(kept.len() + 6);
    if neg {
        out.push('-');
    }
    for &d in &kept {
        out.push((b'0' + d) as char);
    }
    out.push('e');
    out.push_str(&(-precision).to_string());
    out.parse::<f64>().unwrap_or(value)
}

/// Add one to a big-endian decimal digit string in place, propagating the carry
/// and prepending a new leading `1` if the most-significant digit overflows
/// (`[9, 9] → [1, 0, 0]`).
fn increment_digits(digits: &mut Vec<u8>) {
    for d in digits.iter_mut().rev() {
        if *d == 9 {
            *d = 0;
        } else {
            *d += 1;
            return;
        }
    }
    digits.insert(0, 1);
}

/// `coalesce(a, b, …)` - the first non-`NULL` argument, or `NULL` if every
/// argument (and there must be at least one) is `NULL`.
fn scalar_coalesce(args: Vec<Value>, span: Span) -> ExecResultT<Value> {
    if args.is_empty() {
        return Err(fn_err("coalesce", "expected at least one argument", span));
    }
    Ok(args
        .into_iter()
        .find(|v| !matches!(v, Value::Null))
        .unwrap_or(Value::Null))
}

/// `reverse(x)` - reverses a String (by Unicode scalar value) or a List.
fn scalar_reverse(args: Vec<Value>, span: Span) -> ExecResultT<Value> {
    match take_one("reverse", args, span)? {
        Value::String(s) => Ok(Value::String(s.chars().rev().collect())),
        Value::List(mut items) => {
            items.reverse();
            Ok(Value::List(items))
        }
        other => Err(fn_err(
            "reverse",
            format!(
                "argument must be a String or List, got {}",
                other.type_name()
            ),
            span,
        )),
    }
}

/// `substring(original, start[, length])` - a 0-based, codepoint-indexed
/// slice. A `start` past the end yields the empty string; an omitted `length`
/// runs to the end. Negative `start` / `length` are rejected (Neo4j parity).
fn scalar_substring(args: Vec<Value>, span: Span) -> ExecResultT<Value> {
    if args.len() != 2 && args.len() != 3 {
        return Err(fn_err(
            "substring",
            format!("expected 2 or 3 arguments, got {}", args.len()),
            span,
        ));
    }
    let s = match &args[0] {
        Value::String(s) => s,
        other => {
            return Err(fn_err(
                "substring",
                format!("first argument must be a String, got {}", other.type_name()),
                span,
            ))
        }
    };
    let start = int_arg("substring", &args[1], "start", span)?;
    if start < 0 {
        return Err(fn_err("substring", "start must be non-negative", span));
    }
    let chars: Vec<char> = s.chars().collect();
    let start = (start as usize).min(chars.len());
    let end = match args.get(2) {
        None => chars.len(),
        Some(len_val) => {
            let len = int_arg("substring", len_val, "length", span)?;
            if len < 0 {
                return Err(fn_err("substring", "length must be non-negative", span));
            }
            start.saturating_add(len as usize).min(chars.len())
        }
    };
    Ok(Value::String(chars[start..end].iter().collect()))
}

/// `replace(original, search, replacement)` - replaces every non-overlapping
/// occurrence of `search`. An empty `search` leaves the string unchanged
/// (Neo4j parity), avoiding the surprising insert-between-every-char outcome.
fn scalar_replace(args: Vec<Value>, span: Span) -> ExecResultT<Value> {
    expect_arity("replace", &args, 3, span)?;
    let original = string_arg("replace", &args[0], "original", span)?;
    let search = string_arg("replace", &args[1], "search", span)?;
    let replacement = string_arg("replace", &args[2], "replacement", span)?;
    if search.is_empty() {
        return Ok(Value::String(original.to_string()));
    }
    Ok(Value::String(original.replace(search, replacement)))
}

/// `split(original, delimiter)` - splits into a List of String. An empty
/// delimiter splits into individual characters (Neo4j parity).
fn scalar_split(args: Vec<Value>, span: Span) -> ExecResultT<Value> {
    expect_arity("split", &args, 2, span)?;
    let original = string_arg("split", &args[0], "original", span)?;
    let delimiter = string_arg("split", &args[1], "delimiter", span)?;
    let parts: Vec<Value> = if delimiter.is_empty() {
        original
            .chars()
            .map(|c| Value::String(c.to_string()))
            .collect()
    } else {
        original
            .split(delimiter)
            .map(|p| Value::String(p.to_string()))
            .collect()
    };
    Ok(Value::List(parts))
}

/// `left(s, n)` / `right(s, n)` - the first / last `n` codepoints, clamped to
/// the string length. Negative `n` is rejected (Neo4j parity).
fn scalar_left_right(
    name: &str,
    args: Vec<Value>,
    span: Span,
    from_left: bool,
) -> ExecResultT<Value> {
    expect_arity(name, &args, 2, span)?;
    let s = string_arg(name, &args[0], "string", span)?;
    let n = int_arg(name, &args[1], "length", span)?;
    if n < 0 {
        return Err(fn_err(name, "length must be non-negative", span));
    }
    let chars: Vec<char> = s.chars().collect();
    let n = (n as usize).min(chars.len());
    let slice = if from_left {
        &chars[..n]
    } else {
        &chars[chars.len() - n..]
    };
    Ok(Value::String(slice.iter().collect()))
}

/// `toString(x)` - the string form of a Boolean, Integer, Float, or String.
/// Integral floats render with a trailing `.0` (Neo4j parity: `1.0`, not `1`).
fn scalar_tostring(args: Vec<Value>, span: Span) -> ExecResultT<Value> {
    let out = match take_one("toString", args, span)? {
        Value::Bool(b) => b.to_string(),
        Value::Integer(i) => i.to_string(),
        Value::Float(f) => format_float(f),
        Value::String(s) => s,
        other => {
            return Err(fn_err(
                "toString",
                format!("cannot convert {} to a String", other.type_name()),
                span,
            ))
        }
    };
    Ok(Value::String(out))
}

/// `abs(n)` - preserves Integer vs Float. `abs(i64::MIN)` overflows and is a
/// recoverable error rather than a panic.
/// `cosine_similarity(a, b)` - cosine similarity of two numeric-list vectors,
/// as a Float in `[-1, 1]` (issue #202). Complements the `similar()` threshold
/// predicate by returning the SCORE, so scored retrieval can
/// `RETURN cosine_similarity(c.embedding, $q) AS score ORDER BY score DESC`.
/// NULL propagation is handled by the guard in [`call_scalar`]; a non-list
/// argument, dimension mismatch, or zero vector is a recoverable
/// [`ExecError::InvalidFunctionCall`].
fn scalar_cosine_similarity(args: Vec<Value>, span: Span) -> ExecResultT<Value> {
    expect_arity("cosine_similarity", &args, 2, span)?;
    let a = similar_operand(&args[0], "cosine_similarity", "first", span)?;
    let b = similar_operand(&args[1], "cosine_similarity", "second", span)?;
    let score = cosine_similarity(&a, &b).map_err(|e| ExecError::InvalidFunctionCall {
        name: "cosine_similarity".into(),
        message: e.to_string(),
        span,
    })?;
    Ok(Value::Float(f64::from(score)))
}

fn scalar_abs(args: Vec<Value>, span: Span) -> ExecResultT<Value> {
    expect_arity("abs", &args, 1, span)?;
    match &args[0] {
        Value::Integer(i) => i
            .checked_abs()
            .map(Value::Integer)
            .ok_or_else(|| fn_err("abs", "integer overflow", span)),
        Value::Float(f) => Ok(Value::Float(f.abs())),
        other => Err(fn_err(
            "abs",
            format!("argument must be a number, got {}", other.type_name()),
            span,
        )),
    }
}

/// `sign(n)` - `-1`, `0`, or `1` as an Integer.
fn scalar_sign(args: Vec<Value>, span: Span) -> ExecResultT<Value> {
    expect_arity("sign", &args, 1, span)?;
    let n = args[0].as_number().ok_or_else(|| {
        fn_err(
            "sign",
            format!("argument must be a number, got {}", args[0].type_name()),
            span,
        )
    })?;
    let sign = if n > 0.0 {
        1
    } else if n < 0.0 {
        -1
    } else {
        0
    };
    Ok(Value::Integer(sign))
}

/// `isNaN(n)` - `true` when `n` is the IEEE-754 NaN value, `false` for any
/// other number. An `Integer` is never NaN, and `±Infinity` are numbers (not
/// NaN), so both yield `false`. A non-numeric argument is a recoverable error.
///
/// This is the only way to test for NaN in Cypher: per IEEE-754 `NaN = NaN`
/// is *false*, so an equality comparison can never catch it. It pairs with the
/// trigonometric / logarithmic library (task `00156`), whose domain edges
/// (`sqrt(-1)`, `log(-1)`, `asin(2)`, …) and float division (`0.0/0.0`)
/// produce exactly the NaN this detects. `NULL` propagates in `call_scalar`.
fn scalar_is_nan(args: Vec<Value>, span: Span) -> ExecResultT<Value> {
    expect_arity("isNaN", &args, 1, span)?;
    match &args[0] {
        Value::Integer(_) => Ok(Value::Bool(false)),
        Value::Float(f) => Ok(Value::Bool(f.is_nan())),
        other => Err(fn_err(
            "isNaN",
            format!("argument must be a number, got {}", other.type_name()),
            span,
        )),
    }
}

/// `toInteger(x)` - converts a number or numeric string to an Integer.
/// A Float truncates toward zero; an unparseable String or a Boolean yields
/// `NULL` (Neo4j parity - conversion is lenient, not an error).
fn scalar_to_integer(args: Vec<Value>, span: Span) -> ExecResultT<Value> {
    Ok(convert_to_integer_value(&take_one(
        "toInteger",
        args,
        span,
    )?))
}

/// Lenient single-value Integer conversion shared by `toInteger` and
/// `toIntegerList`: a Float truncates toward zero, a numeric String parses,
/// and anything else (Boolean, List, Map, `NULL`, …) yields `NULL`.
fn convert_to_integer_value(v: &Value) -> Value {
    match v {
        Value::Integer(i) => Value::Integer(*i),
        Value::Float(f) if f.is_finite() => Value::Integer(f.trunc() as i64),
        Value::Float(_) => Value::Null,
        Value::String(s) => parse_integer(s),
        _ => Value::Null,
    }
}

/// Parse a string into an Integer `Value`, falling back to truncating a
/// float-formatted string. Unparseable input yields `NULL`.
fn parse_integer(s: &str) -> Value {
    let trimmed = s.trim();
    if let Ok(i) = trimmed.parse::<i64>() {
        return Value::Integer(i);
    }
    match trimmed.parse::<f64>() {
        Ok(f) if f.is_finite() => Value::Integer(f.trunc() as i64),
        _ => Value::Null,
    }
}

/// `toFloat(x)` - converts a number or numeric string to a Float. An
/// unparseable String or a Boolean yields `NULL` (Neo4j parity).
fn scalar_to_float(args: Vec<Value>, span: Span) -> ExecResultT<Value> {
    Ok(convert_to_float_value(&take_one("toFloat", args, span)?))
}

/// Lenient single-value Float conversion shared by `toFloat` and `toFloatList`.
fn convert_to_float_value(v: &Value) -> Value {
    match v {
        Value::Integer(i) => Value::Float(*i as f64),
        Value::Float(f) => Value::Float(*f),
        Value::String(s) => match s.trim().parse::<f64>() {
            Ok(f) => Value::Float(f),
            Err(_) => Value::Null,
        },
        _ => Value::Null,
    }
}

/// `toBoolean(x)` - Boolean passthrough; `"true"`/`"false"` (case-insensitive,
/// trimmed) from a String; `0`/`1` from an Integer; anything else yields
/// `NULL` (Neo4j parity).
fn scalar_to_boolean(args: Vec<Value>, span: Span) -> ExecResultT<Value> {
    Ok(convert_to_boolean_value(&take_one(
        "toBoolean",
        args,
        span,
    )?))
}

/// Lenient single-value Boolean conversion shared by `toBoolean` and
/// `toBooleanList`.
fn convert_to_boolean_value(v: &Value) -> Value {
    match v {
        Value::Bool(b) => Value::Bool(*b),
        Value::Integer(0) => Value::Bool(false),
        Value::Integer(1) => Value::Bool(true),
        Value::String(s) => match s.trim().to_ascii_lowercase().as_str() {
            "true" => Value::Bool(true),
            "false" => Value::Bool(false),
            _ => Value::Null,
        },
        _ => Value::Null,
    }
}

/// Lenient single-value String conversion used by `toStringList`. Unlike the
/// scalar `toString` (which *errors* on a non-stringifiable type), the list
/// variant follows Neo4j and yields `NULL` for an unconvertible element so the
/// returned list keeps its length.
fn convert_to_string_value(v: &Value) -> Value {
    match v {
        Value::Bool(b) => Value::String(b.to_string()),
        Value::Integer(i) => Value::String(i.to_string()),
        Value::Float(f) => Value::String(format_float(*f)),
        Value::String(s) => Value::String(s.clone()),
        _ => Value::Null,
    }
}

/// `toIntegerList` / `toFloatList` / `toBooleanList` / `toStringList` - apply a
/// lenient single-value conversion to every element of a List. An element that
/// cannot be converted (including a `NULL` element) becomes `NULL`, so the
/// result always has the same length as the input. A non-`List` argument is a
/// recoverable error (a `NULL` argument is already short-circuited to `NULL`
/// by [`call_scalar`]).
fn scalar_to_list(
    name: &str,
    args: Vec<Value>,
    span: Span,
    convert: fn(&Value) -> Value,
) -> ExecResultT<Value> {
    match take_one(name, args, span)? {
        Value::List(items) => Ok(Value::List(items.iter().map(convert).collect())),
        other => Err(fn_err(
            name,
            format!("argument must be a List, got {}", other.type_name()),
            span,
        )),
    }
}

/// `toIntegerOrNull` / `toFloatOrNull` / `toBooleanOrNull` / `toStringOrNull`
/// (task `00158`) - the fully-lenient Neo4j 5 siblings of the scalar
/// conversions. Each applies the same per-value converter the list-conversion
/// functions use, so any value that cannot be converted yields `NULL` rather
/// than an error. A `NULL` argument is already short-circuited to `NULL` by
/// [`call_scalar`]; only the arity check remains here.
fn scalar_or_null(
    name: &str,
    args: Vec<Value>,
    span: Span,
    convert: fn(&Value) -> Value,
) -> ExecResultT<Value> {
    Ok(convert(&take_one(name, args, span)?))
}

/// `size(x)` / `length(x)` - the element count of a List or the codepoint
/// count of a String, as an Integer.
fn scalar_size(name: &str, args: Vec<Value>, span: Span) -> ExecResultT<Value> {
    expect_arity(name, &args, 1, span)?;
    match &args[0] {
        Value::List(items) => Ok(Value::Integer(items.len() as i64)),
        Value::String(s) => Ok(Value::Integer(s.chars().count() as i64)),
        // `length(path)` is the number of relationships (hops) - Neo4j's
        // canonical use of `length`. `size(path)` resolves the same way here.
        Value::Path(p) => Ok(Value::Integer(p.length() as i64)),
        other => Err(fn_err(
            name,
            format!(
                "argument must be a List, String, or Path, got {}",
                other.type_name()
            ),
            span,
        )),
    }
}

/// `isEmpty(x)` - `true` when the container `x` holds no elements, for the
/// three Neo4j container types: a String (no characters), a List (no items),
/// or a Map (no entries). A `NULL` argument propagates to `NULL` before this
/// helper is reached (see [`call_scalar`]); any non-container value is a
/// recoverable `InvalidFunctionCall`. This fills the gap left by [`scalar_size`],
/// which rejects a Map and so cannot express `size(m) = 0`.
fn scalar_is_empty(args: Vec<Value>, span: Span) -> ExecResultT<Value> {
    match take_one("isEmpty", args, span)? {
        Value::String(s) => Ok(Value::Bool(s.is_empty())),
        Value::List(items) => Ok(Value::Bool(items.is_empty())),
        Value::Map(entries) => Ok(Value::Bool(entries.is_empty())),
        other => Err(fn_err(
            "isEmpty",
            format!(
                "argument must be a String, List, or Map, got {}",
                other.type_name()
            ),
            span,
        )),
    }
}

/// `nodes(path)` - the nodes of a path as a List, in traversal order.
fn scalar_nodes(args: Vec<Value>, span: Span) -> ExecResultT<Value> {
    match take_one("nodes", args, span)? {
        Value::Path(p) => Ok(Value::List(
            p.nodes.iter().cloned().map(Value::Node).collect(),
        )),
        other => Err(fn_err(
            "nodes",
            format!("argument must be a Path, got {}", other.type_name()),
            span,
        )),
    }
}

/// `relationships(path)` - the relationships of a path as a List, in
/// traversal order.
fn scalar_relationships(args: Vec<Value>, span: Span) -> ExecResultT<Value> {
    match take_one("relationships", args, span)? {
        Value::Path(p) => Ok(Value::List(
            p.relationships
                .iter()
                .cloned()
                .map(Value::Relationship)
                .collect(),
        )),
        other => Err(fn_err(
            "relationships",
            format!("argument must be a Path, got {}", other.type_name()),
            span,
        )),
    }
}

/// `head(list)` - the first element, or `NULL` for an empty list.
fn scalar_head(args: Vec<Value>, span: Span) -> ExecResultT<Value> {
    match take_one("head", args, span)? {
        Value::List(items) => Ok(items.into_iter().next().unwrap_or(Value::Null)),
        other => Err(fn_err(
            "head",
            format!("argument must be a List, got {}", other.type_name()),
            span,
        )),
    }
}

/// `last(list)` - the final element, or `NULL` for an empty list.
fn scalar_last(args: Vec<Value>, span: Span) -> ExecResultT<Value> {
    match take_one("last", args, span)? {
        Value::List(items) => Ok(items.into_iter().last().unwrap_or(Value::Null)),
        other => Err(fn_err(
            "last",
            format!("argument must be a List, got {}", other.type_name()),
            span,
        )),
    }
}

/// `tail(list)` - every element except the first (empty list for a 0/1-element
/// input).
fn scalar_tail(args: Vec<Value>, span: Span) -> ExecResultT<Value> {
    match take_one("tail", args, span)? {
        Value::List(mut items) => {
            if !items.is_empty() {
                items.remove(0);
            }
            Ok(Value::List(items))
        }
        other => Err(fn_err(
            "tail",
            format!("argument must be a List, got {}", other.type_name()),
            span,
        )),
    }
}

/// `range(start, end[, step])` - an inclusive arithmetic sequence of Integers.
/// `step` defaults to `1` and may not be `0`. The element count is capped at
/// [`RANGE_MAX_ELEMENTS`] to bound memory.
fn scalar_range(args: Vec<Value>, span: Span) -> ExecResultT<Value> {
    if args.len() != 2 && args.len() != 3 {
        return Err(fn_err(
            "range",
            format!("expected 2 or 3 arguments, got {}", args.len()),
            span,
        ));
    }
    let start = int_arg("range", &args[0], "start", span)?;
    let end = int_arg("range", &args[1], "end", span)?;
    let step = match args.get(2) {
        None => 1,
        Some(v) => int_arg("range", v, "step", span)?,
    };
    if step == 0 {
        return Err(fn_err("range", "step must not be zero", span));
    }
    let count = range_len(start, end, step);
    if count > RANGE_MAX_ELEMENTS {
        return Err(fn_err(
            "range",
            format!("range of {count} elements exceeds the {RANGE_MAX_ELEMENTS} limit"),
            span,
        ));
    }
    let mut out = Vec::with_capacity(count as usize);
    let mut current = start;
    for _ in 0..count {
        out.push(Value::Integer(current));
        current = current.saturating_add(step);
    }
    Ok(Value::List(out))
}

/// Number of elements `range(start, end, step)` produces (inclusive of `end`
/// when it lands on a step boundary), or `0` when the step points away from
/// `end`. Counted in `i128`, so bounds near the ends of `i64` cannot wrap; a
/// count past `i64::MAX` saturates there and fails the element limit.
fn range_len(start: i64, end: i64, step: i64) -> i64 {
    if (step > 0 && start > end) || (step < 0 && start < end) {
        return 0;
    }
    let span = i128::from(end) - i128::from(start);
    let count = span / i128::from(step) + 1;
    i64::try_from(count).unwrap_or(i64::MAX)
}

/// `keys(x)` - the property names of a Node, Relationship, or Map, as a List
/// of String in sorted order (the property maps are themselves sorted).
fn scalar_keys(args: Vec<Value>, span: Span) -> ExecResultT<Value> {
    expect_arity("keys", &args, 1, span)?;
    let keys: Vec<Value> = match &args[0] {
        Value::Node(nv) => nv.properties.keys().cloned().map(Value::String).collect(),
        Value::Relationship(rv) => rv.properties.keys().cloned().map(Value::String).collect(),
        Value::Map(m) => m.keys().cloned().map(Value::String).collect(),
        other => {
            return Err(fn_err(
                "keys",
                format!(
                    "argument must be a Node, Relationship, or Map, got {}",
                    other.type_name()
                ),
                span,
            ))
        }
    };
    Ok(Value::List(keys))
}

/// `labels(node)` - the node's labels as a List of String.
fn scalar_labels(args: Vec<Value>, span: Span) -> ExecResultT<Value> {
    expect_arity("labels", &args, 1, span)?;
    match &args[0] {
        Value::Node(nv) => Ok(Value::List(
            nv.labels.iter().cloned().map(Value::String).collect(),
        )),
        other => Err(fn_err(
            "labels",
            format!("argument must be a Node, got {}", other.type_name()),
            span,
        )),
    }
}

/// `expr:<label expression>` (#568, #572) - tested against a node's labels or
/// a relationship's single type (Neo4j 5 semantics); `null` propagates.
fn eval_has_labels(v: Value, labels: &LabelExpr, span: Span) -> ExecResultT<Value> {
    match v {
        Value::Null => Ok(Value::Null),
        Value::Node(nv) => Ok(Value::Bool(labels.matches(&nv.labels))),
        Value::Relationship(rv) => Ok(Value::Bool(labels.matches(std::slice::from_ref(&rv.kind)))),
        other => Err(ExecError::TypeMismatch {
            expected: format!("Node or Relationship for `:{labels}`"),
            got: other.type_name().to_string(),
            span,
        }),
    }
}

/// `type(rel)` - the relationship's type as a String.
fn scalar_type(args: Vec<Value>, span: Span) -> ExecResultT<Value> {
    expect_arity("type", &args, 1, span)?;
    match &args[0] {
        Value::Relationship(rv) => Ok(Value::String(rv.kind.clone())),
        other => Err(fn_err(
            "type",
            format!("argument must be a Relationship, got {}", other.type_name()),
            span,
        )),
    }
}

/// `id(x)` - the internal storage id of a Node or Relationship, as an Integer.
fn scalar_id(args: Vec<Value>, span: Span) -> ExecResultT<Value> {
    expect_arity("id", &args, 1, span)?;
    match &args[0] {
        Value::Node(nv) => Ok(Value::Integer(nv.id as i64)),
        Value::Relationship(rv) => Ok(Value::Integer(rv.id as i64)),
        other => Err(fn_err(
            "id",
            format!(
                "argument must be a Node or Relationship, got {}",
                other.type_name()
            ),
            span,
        )),
    }
}

/// `elementId(x)` - the element id of a Node or Relationship: its id as a
/// string, the `element_id` Bolt 5 drivers see. `null` for `null`.
fn scalar_element_id(args: Vec<Value>, span: Span) -> ExecResultT<Value> {
    match take_one("elementId", args, span)? {
        Value::Node(nv) => Ok(Value::String(nv.id.to_string())),
        Value::Relationship(rv) => Ok(Value::String(rv.id.to_string())),
        Value::Null => Ok(Value::Null),
        other => Err(fn_err(
            "elementId",
            format!(
                "argument must be a Node or Relationship, got {}",
                other.type_name()
            ),
            span,
        )),
    }
}

/// `properties(x)` - the property Map of a Node or Relationship (a Map argument
/// is returned unchanged).
fn scalar_properties(args: Vec<Value>, span: Span) -> ExecResultT<Value> {
    match take_one("properties", args, span)? {
        Value::Node(nv) => Ok(Value::Map(nv.properties.clone())),
        Value::Relationship(rv) => Ok(Value::Map(rv.properties.clone())),
        Value::Map(m) => Ok(Value::Map(m)),
        other => Err(fn_err(
            "properties",
            format!(
                "argument must be a Node, Relationship, or Map, got {}",
                other.type_name()
            ),
            span,
        )),
    }
}

/// Coerce a [`Value`] to a borrowed `&str` for a named function argument, or a
/// recoverable error naming the offending position.
fn string_arg<'a>(func: &str, value: &'a Value, which: &str, span: Span) -> ExecResultT<&'a str> {
    match value {
        Value::String(s) => Ok(s.as_str()),
        other => Err(fn_err(
            func,
            format!(
                "{which} argument must be a String, got {}",
                other.type_name()
            ),
            span,
        )),
    }
}

/// Coerce a [`Value`] to an `i64` for a named function argument, or a
/// recoverable error naming the offending position.
fn int_arg(func: &str, value: &Value, which: &str, span: Span) -> ExecResultT<i64> {
    match value {
        Value::Integer(i) => Ok(*i),
        other => Err(fn_err(
            func,
            format!(
                "{which} argument must be an Integer, got {}",
                other.type_name()
            ),
            span,
        )),
    }
}

/// Render a Float the way Cypher's `toString` does: an integral value keeps a
/// trailing `.0` (`1.0`, not `1`); non-finite values use Rust's `inf`/`NaN`.
fn format_float(f: f64) -> String {
    if f.is_finite() && f == f.trunc() {
        format!("{f:.1}")
    } else {
        format!("{f}")
    }
}

/// The name of a projected column that has no alias.
///
/// A variable, a property or a parameter is named in its plain form
/// (`p`, `p.name`, `$limit`); any other expression by its `text`, as it is
/// written in the query (`count(*)`, `toUpper(p.name)`, `1 + 1`), so two
/// columns of one `RETURN` get the same name only when they are written
/// the same.
fn column_name(expr: &Expression, text: &str) -> String {
    let plain = matches!(
        expr,
        Expression::Variable(..) | Expression::Property { .. } | Expression::Parameter(..)
    );
    if plain || text.is_empty() {
        default_column_name(expr)
    } else {
        text.to_string()
    }
}

fn default_column_name(expr: &Expression) -> String {
    match expr {
        Expression::Variable(name, _) => name.clone(),
        Expression::Property { base, name, .. } => match base.as_ref() {
            Expression::Variable(var, _) => format!("{}.{}", var, name),
            _ => format!("{}.{}", default_column_name(base), name),
        },
        Expression::Parameter(name, _) => format!("${}", name),
        Expression::Integer(i, _) => i.to_string(),
        Expression::Float(f, _) => f.to_string(),
        Expression::String(s, _) => format!("\"{}\"", s),
        Expression::True(_) => "true".into(),
        Expression::False(_) => "false".into(),
        Expression::Null(_) => "NULL".into(),
        _ => "expr".into(),
    }
}

fn compare_keys(
    a: &[(Value, OrderDirection)],
    b: &[(Value, OrderDirection)],
) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    for ((av, dir), (bv, _)) in a.iter().zip(b.iter()) {
        let ord = compare_values(av, bv);
        if ord != Ordering::Equal {
            return if matches!(dir, OrderDirection::Asc) {
                ord
            } else {
                ord.reverse()
            };
        }
    }
    Ordering::Equal
}

fn compare_values(a: &Value, b: &Value) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    match (a, b) {
        (Value::Null, Value::Null) => Ordering::Equal,
        (Value::Null, _) => Ordering::Greater,
        (_, Value::Null) => Ordering::Less,
        (Value::Bool(a), Value::Bool(b)) => a.cmp(b),
        (Value::Integer(a), Value::Integer(b)) => a.cmp(b),
        (Value::Float(a), Value::Float(b)) => a.partial_cmp(b).unwrap_or(Ordering::Equal),
        (Value::Integer(a), Value::Float(b)) => {
            (*a as f64).partial_cmp(b).unwrap_or(Ordering::Equal)
        }
        (Value::Float(a), Value::Integer(b)) => {
            a.partial_cmp(&(*b as f64)).unwrap_or(Ordering::Equal)
        }
        (Value::String(a), Value::String(b)) => a.cmp(b),
        (Value::List(a), Value::List(b)) => {
            for (x, y) in a.iter().zip(b.iter()) {
                let ord = compare_values(x, y);
                if ord != Ordering::Equal {
                    return ord;
                }
            }
            a.len().cmp(&b.len())
        }
        (Value::Node(a), Value::Node(b)) => a.id.cmp(&b.id),
        (Value::Relationship(a), Value::Relationship(b)) => a.id.cmp(&b.id),
        _ => temporal_fns::compare(a, b).unwrap_or(Ordering::Equal),
    }
}

/// Keep the first of every group of equal rows, in the order they came.
fn dedup_rows(rows: &mut Vec<Vec<Value>>) {
    let mut index = distinct::KeyIndex::new();
    let mut out: Vec<Vec<Value>> = Vec::with_capacity(rows.len());
    for row in rows.drain(..) {
        if index
            .find_or_add(&row, |number| out[number].as_slice())
            .is_none()
        {
            out.push(row);
        }
    }
    *rows = out;
}

/// Keep the first of every group of equal values, in the order they came.
fn dedup_values(values: &mut Vec<Value>) {
    let mut index = distinct::KeyIndex::new();
    let mut out: Vec<Value> = Vec::with_capacity(values.len());
    for value in values.drain(..) {
        if index
            .find_or_add(std::slice::from_ref(&value), |number| {
                std::slice::from_ref(&out[number])
            })
            .is_none()
        {
            out.push(value);
        }
    }
    *values = out;
}

/// Coerce a folded aggregation group's values to `f64`, rejecting any
/// non-numeric element with a recoverable [`ExecError::TypeMismatch`] (the
/// same discipline `avg` / `sum` apply).
fn numeric_fold_values(values: &[Value], span: Span) -> ExecResultT<Vec<f64>> {
    values
        .iter()
        .map(|v| {
            v.as_number().ok_or_else(|| ExecError::TypeMismatch {
                expected: "Integer or Float".into(),
                got: v.type_name().into(),
                span,
            })
        })
        .collect()
}

/// The index into an ascending-sorted, non-empty group for a discrete
/// percentile at `fraction ∈ [0, 1]`. Mirrors Neo4j's `percentileDisc`: at an
/// exact rank boundary the lower value wins (subtract one unless the index is
/// already zero), and `fraction == 1.0` selects the last element.
fn percentile_disc_index(fraction: f64, count: usize) -> usize {
    debug_assert!(count > 0);
    if fraction >= 1.0 {
        return count - 1;
    }
    let float_idx = fraction * count as f64;
    let mut idx = float_idx as usize;
    // On an exact integer boundary (and not the first slot) the lower value
    // is the percentile, so step back one.
    if float_idx == idx as f64 && idx != 0 {
        idx -= 1;
    }
    idx.min(count - 1)
}

/// The continuous percentile at `fraction ∈ [0, 1]` over an ascending-sorted,
/// non-empty slice, linearly interpolating between the two nearest ranks.
/// Mirrors Neo4j's `percentileCont`.
fn percentile_cont(sorted: &[f64], fraction: f64) -> f64 {
    let count = sorted.len();
    debug_assert!(count > 0);
    if fraction >= 1.0 {
        return sorted[count - 1];
    }
    let float_idx = fraction * (count - 1) as f64;
    let lo = float_idx.floor() as usize;
    let lo_val = sorted[lo];
    let hi = lo + 1;
    if hi < count {
        let frac = float_idx - lo as f64;
        lo_val * (1.0 - frac) + sorted[hi] * frac
    } else {
        lo_val
    }
}

fn eval_unary(op: UnaryOp, value: Value, span: Span) -> ExecResultT<Value> {
    match op {
        UnaryOp::Neg => match value {
            Value::Integer(i) => i
                .checked_neg()
                .map(Value::Integer)
                .ok_or_else(|| fn_err("-", "integer overflow", span)),
            Value::Float(f) => Ok(Value::Float(-f)),
            Value::Null => Ok(Value::Null),
            other => Err(ExecError::TypeMismatch {
                expected: "Integer or Float".into(),
                got: other.type_name().into(),
                span,
            }),
        },
        UnaryOp::Plus => match value {
            v @ Value::Integer(_) | v @ Value::Float(_) | v @ Value::Null => Ok(v),
            other => Err(ExecError::TypeMismatch {
                expected: "Integer or Float".into(),
                got: other.type_name().into(),
                span,
            }),
        },
        UnaryOp::Not => match value {
            Value::Bool(b) => Ok(Value::Bool(!b)),
            Value::Null => Ok(Value::Null),
            other => Err(ExecError::TypeMismatch {
                expected: "Boolean".into(),
                got: other.type_name().into(),
                span,
            }),
        },
    }
}

fn eval_binary(op: BinaryOp, lhs: Value, rhs: Value, span: Span) -> ExecResultT<Value> {
    // Three-valued logic: NULL propagates through every operator except
    // equality (where NULL = anything yields NULL, not FALSE) and the
    // boolean short-circuits AND/OR/XOR which have explicit truth tables.
    use BinaryOp::*;
    match op {
        Add | Sub | Mul | Div | Mod | Pow => arith(op, lhs, rhs, span),
        Eq | Ne | Lt | Le | Gt | Ge => compare(op, lhs, rhs, span),
        And | Or | Xor => boolean(op, lhs, rhs, span),
        StartsWith | EndsWith | Contains => string_test(op, lhs, rhs, span),
        RegexMatch => regex_match(lhs, rhs, span),
        Concat => concat(lhs, rhs, span),
    }
}

/// `a || b`: two strings joined, or two lists joined; `null` when either
/// side is `null`. Unlike `+` it takes nothing else: `1 || 2` is an error,
/// not a sum.
fn concat(lhs: Value, rhs: Value, span: Span) -> ExecResultT<Value> {
    match (lhs, rhs) {
        (Value::Null, _) | (_, Value::Null) => Ok(Value::Null),
        (Value::String(a), Value::String(b)) => Ok(Value::String(a + &b)),
        (Value::List(mut a), Value::List(b)) => {
            a.extend(b);
            Ok(Value::List(a))
        }
        (lhs, rhs) => Err(ExecError::TypeMismatch {
            expected: "String || String or List || List".into(),
            got: format!("{} || {}", lhs.type_name(), rhs.type_name()),
            span,
        }),
    }
}

/// Evaluate the Cypher `=~` regex-match operator.
///
/// Semantics mirror Neo4j: `NULL =~ x` and `x =~ NULL` yield `NULL`
/// (three-valued logic); both operands must otherwise be strings; the
/// right-hand side is compiled as a regular expression and the **entire**
/// left-hand string must match (Java `Matcher::matches` semantics). An
/// invalid pattern or a pathological match raises [`ExecError::InvalidRegex`].
fn regex_match(lhs: Value, rhs: Value, span: Span) -> ExecResultT<Value> {
    if matches!(lhs, Value::Null) || matches!(rhs, Value::Null) {
        return Ok(Value::Null);
    }
    let lhs = temporal_as_text(lhs);
    let (Value::String(text), Value::String(pattern)) = (&lhs, &rhs) else {
        return Err(ExecError::TypeMismatch {
            expected: "String =~ String".into(),
            got: format!("{} =~ {}", lhs.type_name(), rhs.type_name()),
            span,
        });
    };
    match crate::cypher::regex::full_match(pattern, text) {
        Ok(matched) => Ok(Value::Bool(matched)),
        Err(e) => Err(ExecError::InvalidRegex {
            message: e.to_string(),
            span,
        }),
    }
}

fn arith(op: BinaryOp, lhs: Value, rhs: Value, span: Span) -> ExecResultT<Value> {
    if matches!(lhs, Value::Null) || matches!(rhs, Value::Null) {
        return Ok(Value::Null);
    }
    if op == BinaryOp::Add {
        // `+` on lists: list + list joins them, list + value appends the
        // value, value + list prepends it (a string included).
        match (lhs, rhs) {
            (Value::List(mut a), Value::List(b)) => {
                a.extend(b);
                return Ok(Value::List(a));
            }
            (Value::List(mut a), b) => {
                a.push(b);
                return Ok(Value::List(a));
            }
            (a, Value::List(mut b)) => {
                b.insert(0, a);
                return Ok(Value::List(b));
            }
            (lhs, rhs) => {
                // A string with a number or a boolean: the other side goes
                // in as toString() writes it.
                if matches!(lhs, Value::String(_)) || matches!(rhs, Value::String(_)) {
                    if let (Some(a), Some(b)) = (concat_text(&lhs), concat_text(&rhs)) {
                        return Ok(Value::String(a + &b));
                    }
                }
                return arith_scalars(op, lhs, rhs, span);
            }
        }
    }
    arith_scalars(op, lhs, rhs, span)
}

/// Arithmetic on two values that are not lists or texts: on dates and
/// durations when either is one, on numbers otherwise.
fn arith_scalars(op: BinaryOp, lhs: Value, rhs: Value, span: Span) -> ExecResultT<Value> {
    match temporal_fns::arith(op, &lhs, &rhs, span) {
        Some(result) => result,
        None => arith_numbers(op, lhs, rhs, span),
    }
}

/// The text a value adds to a string under `+`: what `toString()` gives
/// for a string, a number or a boolean; `None` for anything else.
fn concat_text(value: &Value) -> Option<String> {
    match value {
        Value::String(s) => Some(s.clone()),
        Value::Integer(i) => Some(i.to_string()),
        Value::Float(f) => Some(format_float(*f)),
        Value::Bool(b) => Some(b.to_string()),
        Value::Temporal(t) => Some(t.to_string()),
        _ => None,
    }
}

fn arith_numbers(op: BinaryOp, lhs: Value, rhs: Value, span: Span) -> ExecResultT<Value> {
    // Two integers: exact 64-bit arithmetic. A float holds 53 bits, so the
    // float path below would lose the low digits of a large integer.
    if let (Value::Integer(a), Value::Integer(b)) = (&lhs, &rhs) {
        if op != BinaryOp::Pow {
            return arith_integers(op, *a, *b, span);
        }
    }
    let a = lhs.as_number();
    let b = rhs.as_number();
    let (Some(a), Some(b)) = (a, b) else {
        return Err(ExecError::TypeMismatch {
            expected: "numeric operands".into(),
            got: format!("{} {}", lhs.type_name(), rhs.type_name()),
            span,
        });
    };
    Ok(Value::Float(match op {
        BinaryOp::Add => a + b,
        BinaryOp::Sub => a - b,
        BinaryOp::Mul => a * b,
        BinaryOp::Div => a / b,
        BinaryOp::Mod => a.rem_euclid(b),
        BinaryOp::Pow => a.powf(b),
        _ => unreachable!(),
    }))
}

/// `+`, `-`, `*`, `/`, `%` on two integers, exactly. A result that does not
/// fit 64 bits and a zero divisor are errors: there is no integer to return.
fn arith_integers(op: BinaryOp, a: i64, b: i64, span: Span) -> ExecResultT<Value> {
    let (sign, result) = match op {
        BinaryOp::Add => ("+", a.checked_add(b)),
        BinaryOp::Sub => ("-", a.checked_sub(b)),
        BinaryOp::Mul => ("*", a.checked_mul(b)),
        BinaryOp::Div | BinaryOp::Mod if b == 0 => {
            return Err(ExecError::TypeMismatch {
                expected: "non-zero divisor".into(),
                got: "zero".into(),
                span,
            });
        }
        // Integer division, as in Neo4j. The one quotient out of range is
        // the smallest integer divided by -1.
        BinaryOp::Div => ("/", a.checked_div(b)),
        // The smallest integer `% -1` is 0, though the division behind it
        // does not fit.
        BinaryOp::Mod => ("%", Some(a.wrapping_rem_euclid(b))),
        _ => unreachable!("the caller sends only + - * / %"),
    };
    result
        .map(Value::Integer)
        .ok_or_else(|| fn_err(sign, "integer overflow", span))
}

fn compare(op: BinaryOp, lhs: Value, rhs: Value, span: Span) -> ExecResultT<Value> {
    if matches!(lhs, Value::Null) || matches!(rhs, Value::Null) {
        return Ok(Value::Null);
    }
    if op == BinaryOp::Eq {
        return Ok(Value::Bool(lhs == rhs));
    }
    if op == BinaryOp::Ne {
        return Ok(Value::Bool(lhs != rhs));
    }
    use std::cmp::Ordering::*;
    let ord = match order_of(&lhs, &rhs) {
        Order::Is(ord) => ord,
        Order::Unknown => return Ok(Value::Null),
        // Neither less, nor greater, nor equal: every ordering test fails.
        Order::Unordered => return Ok(Value::Bool(false)),
        Order::Incomparable => {
            return Err(ExecError::TypeMismatch {
                expected: "comparable types".into(),
                got: format!("{} vs {}", lhs.type_name(), rhs.type_name()),
                span,
            });
        }
    };
    let result = match op {
        BinaryOp::Lt => ord == Less,
        BinaryOp::Le => ord != Greater,
        BinaryOp::Gt => ord == Greater,
        BinaryOp::Ge => ord != Less,
        _ => unreachable!(),
    };
    Ok(Value::Bool(result))
}

/// How two values stand to each other under `<`, `<=`, `>`, `>=`.
enum Order {
    /// One is less than, equal to or greater than the other.
    Is(std::cmp::Ordering),
    /// A `null` is involved: the test is `null`.
    Unknown,
    /// A NaN is involved: every test is `false`.
    Unordered,
    /// Two kinds of value that have no order between them: an error.
    Incomparable,
}

/// The order of two values for the ordering operators.
///
/// Numbers compare by value (an integer with a float too), strings and
/// booleans by their own order, nodes and relationships by id, temporal
/// values as [`temporal_fns::compare`] reads them. Two lists compare item
/// by item, as `ORDER BY` sorts them: the first pair that differs decides,
/// and a list that is the start of the other comes first. Inside a list a
/// `null`, a NaN or a pair of two kinds decides the same way it would by
/// itself, unless an earlier pair has decided already.
fn order_of(lhs: &Value, rhs: &Value) -> Order {
    let numbers = |a: f64, b: f64| a.partial_cmp(&b).map_or(Order::Unordered, Order::Is);
    match (lhs, rhs) {
        (Value::Null, _) | (_, Value::Null) => Order::Unknown,
        (Value::Integer(a), Value::Integer(b)) => Order::Is(a.cmp(b)),
        (Value::Float(a), Value::Float(b)) => numbers(*a, *b),
        (Value::Integer(a), Value::Float(b)) => numbers(*a as f64, *b),
        (Value::Float(a), Value::Integer(b)) => numbers(*a, *b as f64),
        (Value::String(a), Value::String(b)) => Order::Is(a.cmp(b)),
        (Value::Bool(a), Value::Bool(b)) => Order::Is(a.cmp(b)),
        (Value::Node(a), Value::Node(b)) => Order::Is(a.id.cmp(&b.id)),
        (Value::Relationship(a), Value::Relationship(b)) => Order::Is(a.id.cmp(&b.id)),
        (Value::List(a), Value::List(b)) => {
            for (x, y) in a.iter().zip(b.iter()) {
                match order_of(x, y) {
                    Order::Is(std::cmp::Ordering::Equal) => {}
                    decided => return decided,
                }
            }
            Order::Is(a.len().cmp(&b.len()))
        }
        // Two temporal values, or one and a text that is read as one.
        _ => temporal_fns::compare(lhs, rhs).map_or(Order::Incomparable, Order::Is),
    }
}

fn boolean(op: BinaryOp, lhs: Value, rhs: Value, span: Span) -> ExecResultT<Value> {
    let l = match lhs {
        Value::Bool(b) => Some(b),
        Value::Null => None,
        other => {
            return Err(ExecError::TypeMismatch {
                expected: "Boolean".into(),
                got: other.type_name().into(),
                span,
            })
        }
    };
    let r = match rhs {
        Value::Bool(b) => Some(b),
        Value::Null => None,
        other => {
            return Err(ExecError::TypeMismatch {
                expected: "Boolean".into(),
                got: other.type_name().into(),
                span,
            })
        }
    };
    Ok(match op {
        BinaryOp::And => match (l, r) {
            (Some(true), Some(true)) => Value::Bool(true),
            (Some(false), _) | (_, Some(false)) => Value::Bool(false),
            _ => Value::Null,
        },
        BinaryOp::Or => match (l, r) {
            (Some(true), _) | (_, Some(true)) => Value::Bool(true),
            (Some(false), Some(false)) => Value::Bool(false),
            _ => Value::Null,
        },
        BinaryOp::Xor => match (l, r) {
            (Some(a), Some(b)) => Value::Bool(a != b),
            _ => Value::Null,
        },
        _ => unreachable!(),
    })
}

/// The error for a `drevo.tx.*` resolve call the engine refused (#590). `Io`
/// and `ReadOnly` are handled by the caller as storage errors.
fn unresolved_prepared(name: &str, e: &crate::native::ResolveError, span: Span) -> ExecError {
    let reason = match e {
        crate::native::ResolveError::HeuristicRollback(_) => UnresolvedPrepared::HeuristicRollback,
        crate::native::ResolveError::UnknownGid(_)
        | crate::native::ResolveError::Io(_)
        | crate::native::ResolveError::ReadOnly => UnresolvedPrepared::UnknownGid,
    };
    ExecError::PreparedTransactionUnresolved {
        name: name.to_string(),
        reason,
        message: e.to_string(),
        span,
    }
}

fn string_test(op: BinaryOp, lhs: Value, rhs: Value, span: Span) -> ExecResultT<Value> {
    if matches!(lhs, Value::Null) || matches!(rhs, Value::Null) {
        return Ok(Value::Null);
    }
    // A temporal value is tested as its ISO 8601 text.
    let (lhs, rhs) = (temporal_as_text(lhs), temporal_as_text(rhs));
    let needle = rhs.as_string(span)?.to_string();
    let haystack = lhs.as_string(span)?.to_string();
    Ok(Value::Bool(match op {
        BinaryOp::StartsWith => haystack.starts_with(&needle),
        BinaryOp::EndsWith => haystack.ends_with(&needle),
        BinaryOp::Contains => haystack.contains(&needle),
        _ => unreachable!(),
    }))
}

// ===== Unit tests ===========================================================

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cypher::parser::parse;
    use crate::native_service::NativeService;

    // These executor tests run over a *bare* engine - a `NativeService`'s
    // underlying `NativeGraph` reached via `db.graph()`, with no FTS / vector
    // / semantic index or embedder attached - which is exactly what exercises
    // the `EngineCapability` deterministic-error paths for the secondary
    // subsystems. `NativeService::in_memory()` also gives the inherent
    // `list_nodes_by_kind` used as a read-side assertion helper (it returns a
    // `Vec`, not a `Result`, on the native engine).
    fn drevo() -> NativeService {
        NativeService::in_memory()
    }

    fn run(source: &str, db: &NativeService) -> ExecResult {
        run_with_params(source, db, HashMap::new())
    }

    fn run_with_params(
        source: &str,
        db: &NativeService,
        params: HashMap<String, Value>,
    ) -> ExecResult {
        let query = parse(source).expect("parse");
        execute_on_engine(&query, db.graph(), params).expect("execute")
    }

    fn err(source: &str, db: &NativeService) -> ExecError {
        let query = parse(source).expect("parse");
        execute_on_engine(&query, db.graph(), HashMap::new()).expect_err("expected execution error")
    }

    // ---- KV secondary retirement (epic #444) ------------------------------
    //
    // The executor no longer carries a KV secondary handle: `execute_on_engine`
    // runs core Cypher over any `GraphEngine` but has no KV fallback for the
    // secondary subsystems. Reached over a bare engine (here the KV store as a
    // plain graph engine) with no native index/service attached, each such
    // procedure must surface `EngineCapability` deterministically rather than
    // panic or answer wrongly. The durable-native serving layer supplies these
    // through its native index stack instead (exercised in its own suites).

    /// Assert that `source` fails with [`ExecError::EngineCapability`] naming
    /// `feature` when run over an engine with no native subsystem attached.
    fn assert_engine_capability(source: &str, feature: &str) {
        let db = drevo();
        match err(source, &db) {
            ExecError::EngineCapability { feature: f } => assert_eq!(f, feature),
            other => panic!("expected EngineCapability({feature}), got {other:?}"),
        }
    }

    #[test]
    fn fts_search_without_native_index_is_a_capability_error() {
        assert_engine_capability("CALL fts.search('hello', 5)", "fts.search");
    }

    #[test]
    fn fts_search_relationships_without_native_index_is_a_capability_error() {
        assert_engine_capability(
            "CALL fts.searchRelationships('hello', 5)",
            "fts.searchRelationships",
        );
    }

    #[test]
    fn keywords_without_native_index_is_a_capability_error() {
        assert_engine_capability("RETURN keywords('the quick brown fox', 3)", "keywords()");
    }

    #[test]
    fn semantic_status_without_native_service_is_a_capability_error() {
        assert_engine_capability("CALL drevo.semantic.status()", "drevo.semantic.status");
    }

    #[test]
    fn semantic_register_without_native_service_is_a_capability_error() {
        assert_engine_capability(
            "CALL drevo.semantic.register('Doc', 'body', 'embedding', 'manual')",
            "drevo.semantic.register",
        );
    }

    #[test]
    fn engine_status_is_a_capability_error() {
        assert_engine_capability("CALL drevo.engine.status()", "drevo.engine.status");
    }

    // ---- CREATE -----------------------------------------------------------

    #[test]
    fn create_single_node_persists_label_and_properties() {
        let db = drevo();
        let res = run("CREATE (n:Person {name: 'Alice', age: 30})", &db);
        assert_eq!(res.stats.nodes_created, 1);
        assert!(res.columns.is_empty());
        let persisted = db.list_nodes_by_kind("Person", 10, 0);
        assert_eq!(persisted.len(), 1);
        let n = &persisted[0];
        assert_eq!(n.properties.get("name").unwrap().as_str(), Some("Alice"));
        assert_eq!(n.properties.get("age").unwrap().as_i64(), Some(30));
    }

    #[test]
    fn create_then_return_yields_node_value() {
        let db = drevo();
        let res = run(
            "CREATE (n:Note {title: 'Hello', body: 'World'}) RETURN n.title AS title, n.body AS body",
            &db,
        );
        assert_eq!(res.stats.nodes_created, 1);
        assert_eq!(res.columns, vec!["title", "body"]);
        assert_eq!(res.rows.len(), 1);
        assert_eq!(res.rows[0][0], Value::String("Hello".into()));
        assert_eq!(res.rows[0][1], Value::String("World".into()));
    }

    #[test]
    fn create_multiple_unnamed_nodes_does_not_collide_on_title() {
        let db = drevo();
        let res = run("CREATE (:Person), (:Person), (:Person)", &db);
        assert_eq!(res.stats.nodes_created, 3);
        assert_eq!(db.list_nodes_by_kind("Person", 100, 0).len(), 3);
    }

    #[test]
    fn create_relationship_between_two_fresh_nodes() {
        let db = drevo();
        let res = run(
            "CREATE (a:Person {name: 'A'})-[:KNOWS {since: 2020}]->(b:Person {name: 'B'})",
            &db,
        );
        assert_eq!(res.stats.nodes_created, 2);
        assert_eq!(res.stats.relationships_created, 1);
        let people = db.list_nodes_by_kind("Person", 10, 0);
        assert_eq!(people.len(), 2);
    }

    #[test]
    fn create_relationship_requires_direction() {
        let db = drevo();
        let e = err(
            "CREATE (a:Person {name: 'A'})-[:KNOWS]-(b:Person {name: 'B'})",
            &db,
        );
        assert!(matches!(e, ExecError::InvalidCreate(_)), "got {:?}", e);
    }

    // ---- MATCH ------------------------------------------------------------

    #[test]
    fn match_by_label_returns_all_nodes_of_that_kind() {
        let db = drevo();
        run(
            "CREATE (:Person {name: 'A'}), (:Person {name: 'B'}), (:Animal {name: 'C'})",
            &db,
        );
        let res = run("MATCH (n:Person) RETURN n.name AS name", &db);
        let mut names: Vec<String> = res
            .rows
            .iter()
            .map(|r| match &r[0] {
                Value::String(s) => s.clone(),
                _ => String::new(),
            })
            .collect();
        names.sort();
        assert_eq!(names, vec!["A".to_string(), "B".to_string()]);
    }

    #[test]
    fn match_with_inline_property_filters() {
        let db = drevo();
        run("CREATE (:Person {name: 'A', age: 30})", &db);
        run("CREATE (:Person {name: 'B', age: 40})", &db);
        let res = run("MATCH (n:Person {age: 30}) RETURN n.name AS name", &db);
        assert_eq!(res.rows.len(), 1);
        assert_eq!(res.rows[0][0], Value::String("A".into()));
    }

    #[test]
    fn match_single_hop_relationship() {
        let db = drevo();
        run(
            "CREATE (a:Person {name: 'A'})-[:KNOWS]->(b:Person {name: 'B'})",
            &db,
        );
        let res = run(
            "MATCH (a:Person)-[:KNOWS]->(b:Person) RETURN a.name AS src, b.name AS dst",
            &db,
        );
        assert_eq!(res.rows.len(), 1);
        assert_eq!(res.rows[0][0], Value::String("A".into()));
        assert_eq!(res.rows[0][1], Value::String("B".into()));
    }

    #[test]
    fn match_then_create_extends_existing_node() {
        let db = drevo();
        run("CREATE (:Person {name: 'A'})", &db);
        let res = run(
            "MATCH (a:Person {name: 'A'}) CREATE (a)-[:HAS_PET]->(p:Animal {name: 'Rex'})",
            &db,
        );
        assert_eq!(res.stats.nodes_created, 1);
        assert_eq!(res.stats.relationships_created, 1);
        assert_eq!(db.list_nodes_by_kind("Person", 10, 0).len(), 1);
        assert_eq!(db.list_nodes_by_kind("Animal", 10, 0).len(), 1);
    }

    #[test]
    fn keyword_rel_type_round_trips_through_storage() {
        // `CONTAINS` is a reserved Cypher keyword (string predicate). Used
        // as a relationship type it must be stored verbatim, not lowercased
        // (regression: consume_name used to .to_lowercase() keyword names).
        // The read side uses a type-less `-[r]->` pattern so no consume_name
        // lowercasing can mask the bug; type(r) returns the stored kind.
        let db = drevo();
        run("CREATE (a:N)-[:CONTAINS]->(b:N)", &db);
        let res = run("MATCH (a)-[r]->(b) RETURN type(r) AS t", &db);
        assert_eq!(res.rows.len(), 1);
        assert_eq!(res.rows[0][0], Value::String("CONTAINS".into()));
    }

    #[test]
    fn match_anonymous_target_label_filters_pairs() {
        let db = drevo();
        run(
            "CREATE (a:Thought {title: 'T1'})-[:HAS_DISTORTION]->(d:Distortion {kind: 'catastrophizing'})",
            &db,
        );
        run(
            "CREATE (a:Thought {title: 'T2'})-[:HAS_DISTORTION]->(d:Distortion {kind: 'mind_reading'})",
            &db,
        );
        let res = run(
            "MATCH (t:Thought)-[:HAS_DISTORTION]->(:Distortion {kind: 'mind_reading'}) RETURN t.title AS title",
            &db,
        );
        assert_eq!(res.rows.len(), 1);
        assert_eq!(res.rows[0][0], Value::String("T2".into()));
    }

    // ---- anonymous head / intermediate nodes in MATCH (task 00143) --------

    #[test]
    fn match_anonymous_labeled_head_single_hop() {
        // `MATCH (:Person)-->(b)` - the head binds no variable but is still
        // a real node that must be threaded into the relationship segment.
        let db = drevo();
        run(
            "CREATE (:Person {name: 'Alice'})-[:KNOWS]->(b:Person {name: 'Bob'})",
            &db,
        );
        let res = run("MATCH (:Person)-[:KNOWS]->(b) RETURN b.name AS name", &db);
        assert_eq!(res.rows.len(), 1);
        assert_eq!(res.rows[0][0], Value::String("Bob".into()));
    }

    #[test]
    fn match_bare_anonymous_head_single_hop() {
        // `MATCH ()-->(b)` - a totally bare anonymous head (no label) is the
        // most permissive form; every relationship's target should surface.
        let db = drevo();
        run(
            "CREATE (:Person {name: 'Alice'})-[:KNOWS]->(b:Person {name: 'Bob'})",
            &db,
        );
        let res = run("MATCH ()-[:KNOWS]->(b) RETURN b.name AS name", &db);
        assert_eq!(res.rows.len(), 1);
        assert_eq!(res.rows[0][0], Value::String("Bob".into()));
    }

    #[test]
    fn match_anonymous_intermediate_in_unnamed_multi_hop() {
        // `MATCH (a)-->()-->(c)` - the middle node is anonymous and the path
        // is unnamed (no accumulator), so the endpoint must be threaded
        // directly hop-to-hop.
        let db = drevo();
        run(
            "CREATE (a:Person {name: 'Alice'})-[:KNOWS]->(b:Person {name: 'Bob'})-[:KNOWS]->(c:Person {name: 'Carol'})",
            &db,
        );
        let res = run(
            "MATCH (a:Person {name: 'Alice'})-[:KNOWS]->()-[:KNOWS]->(c) RETURN c.name AS name",
            &db,
        );
        assert_eq!(res.rows.len(), 1);
        assert_eq!(res.rows[0][0], Value::String("Carol".into()));
    }

    #[test]
    fn match_anonymous_head_with_anonymous_intermediate() {
        // Both head and intermediate anonymous: `MATCH (:Person)-->()-->(c)`.
        let db = drevo();
        run(
            "CREATE (a:Person {name: 'Alice'})-[:KNOWS]->(b:Person {name: 'Bob'})-[:KNOWS]->(c:Person {name: 'Carol'})",
            &db,
        );
        let res = run(
            "MATCH (:Person)-[:KNOWS]->()-[:KNOWS]->(c) RETURN c.name AS name",
            &db,
        );
        assert_eq!(res.rows.len(), 1);
        assert_eq!(res.rows[0][0], Value::String("Carol".into()));
    }

    #[test]
    fn match_anonymous_head_varlen() {
        // Anonymous head feeding a variable-length segment.
        let db = drevo();
        run(
            "CREATE (a:Person {name: 'Alice'})-[:KNOWS]->(b:Person {name: 'Bob'})-[:KNOWS]->(c:Person {name: 'Carol'})",
            &db,
        );
        let res = run(
            "MATCH (:Person {name: 'Alice'})-[:KNOWS*1..2]->(reached) RETURN reached.name AS name ORDER BY name",
            &db,
        );
        let names: Vec<Value> = res.rows.iter().map(|r| r[0].clone()).collect();
        assert_eq!(
            names,
            vec![Value::String("Bob".into()), Value::String("Carol".into())]
        );
    }

    #[test]
    fn match_anonymous_head_no_match_yields_empty_not_error() {
        // No relationship of the requested type - empty result, never the
        // old spurious `InvalidCreate`.
        let db = drevo();
        run("CREATE (:Person {name: 'Alice'})", &db);
        let res = run("MATCH (:Person)-[:KNOWS]->(b) RETURN b.name AS name", &db);
        assert!(res.rows.is_empty());
    }

    #[test]
    fn match_named_path_through_anonymous_head_still_binds_path() {
        // The named-path accumulator (00141) keeps working with the new
        // threading: a named path over an anonymous head binds the full
        // alternating node/relationship sequence.
        let db = drevo();
        run(
            "CREATE (:Person {name: 'Alice'})-[:KNOWS]->(b:Person {name: 'Bob'})",
            &db,
        );
        let res = run(
            "MATCH p = (:Person)-[:KNOWS]->(b) RETURN length(p) AS hops",
            &db,
        );
        assert_eq!(res.rows.len(), 1);
        assert_eq!(res.rows[0][0], Value::Integer(1));
    }

    // ---- RETURN -----------------------------------------------------------

    #[test]
    fn return_order_by_skip_limit() {
        let db = drevo();
        for name in ["a", "b", "c", "d", "e"] {
            run(&format!("CREATE (:Person {{name: '{}'}})", name), &db);
        }
        let res = run(
            "MATCH (n:Person) RETURN n.name AS name ORDER BY n.name DESC SKIP 1 LIMIT 2",
            &db,
        );
        assert_eq!(res.rows.len(), 2);
        assert_eq!(res.rows[0][0], Value::String("d".into()));
        assert_eq!(res.rows[1][0], Value::String("c".into()));
    }

    #[test]
    fn return_distinct_dedupes_rows() {
        let db = drevo();
        run("CREATE (:Person {name: 'A', team: 'red'})", &db);
        run("CREATE (:Person {name: 'B', team: 'red'})", &db);
        run("CREATE (:Person {name: 'C', team: 'blue'})", &db);
        let res = run("MATCH (n:Person) RETURN DISTINCT n.team AS team", &db);
        let mut teams: Vec<String> = res
            .rows
            .iter()
            .map(|r| match &r[0] {
                Value::String(s) => s.clone(),
                _ => String::new(),
            })
            .collect();
        teams.sort();
        assert_eq!(teams, vec!["blue".to_string(), "red".to_string()]);
    }

    #[test]
    fn return_arithmetic_and_comparison() {
        let db = drevo();
        run("CREATE (:Person {name: 'A', age: 30})", &db);
        let res = run(
            "MATCH (n:Person) RETURN n.age + 5 AS older, n.age > 18 AS adult",
            &db,
        );
        assert_eq!(res.rows[0][0], Value::Integer(35));
        assert_eq!(res.rows[0][1], Value::Bool(true));
    }

    #[test]
    fn return_parameter_value() {
        let db = drevo();
        run("CREATE (:Person {name: 'A'})", &db);
        let mut params = HashMap::new();
        params.insert("name".to_string(), Value::String("A".into()));
        let q = parse("MATCH (n:Person {name: $name}) RETURN n.name AS name").unwrap();
        let res = execute_on_engine(&q, db.graph(), params).unwrap();
        assert_eq!(res.rows.len(), 1);
    }

    #[test]
    fn return_is_null_propagates_three_valued_logic() {
        let db = drevo();
        run("CREATE (:Person {name: 'A'})", &db);
        let res = run(
            "MATCH (n:Person) RETURN n.missing IS NULL AS missing, n.name IS NOT NULL AS named",
            &db,
        );
        assert_eq!(res.rows[0][0], Value::Bool(true));
        assert_eq!(res.rows[0][1], Value::Bool(true));
    }

    #[test]
    fn return_star_projects_all_bound_variables() {
        let db = drevo();
        run("CREATE (:Person {name: 'A'})", &db);
        let res = run("MATCH (n:Person) RETURN *", &db);
        assert_eq!(res.columns, vec!["n"]);
        assert_eq!(res.rows.len(), 1);
    }

    // ---- Errors -----------------------------------------------------------

    #[test]
    fn unbound_variable_reports_name() {
        let db = drevo();
        let e = err("RETURN unknown", &db);
        match e {
            ExecError::UnboundVariable { name, .. } => assert_eq!(name, "unknown"),
            other => panic!("expected UnboundVariable, got {:?}", other),
        }
    }

    #[test]
    fn missing_parameter_is_reported() {
        let db = drevo();
        let q = parse("RETURN $missing AS m").unwrap();
        let e = execute_on_engine(&q, db.graph(), HashMap::new()).expect_err("expected error");
        assert!(matches!(e, ExecError::MissingParameter(name) if name == "missing"));
    }

    // ---- SET --------------------------------------------------------------

    #[test]
    fn set_single_property_assigns_value() {
        let db = drevo();
        run("CREATE (:Person {name: 'A', age: 30})", &db);
        let res = run("MATCH (n:Person {name: 'A'}) SET n.age = 31", &db);
        assert_eq!(res.stats.properties_set, 1);
        let persisted = &db.list_nodes_by_kind("Person", 10, 0)[0];
        assert_eq!(persisted.properties.get("age").unwrap().as_i64(), Some(31));
    }

    #[test]
    fn set_property_creates_new_one_if_missing() {
        let db = drevo();
        run("CREATE (:Person {name: 'A'})", &db);
        run("MATCH (n:Person) SET n.email = 'a@b.com'", &db);
        let persisted = &db.list_nodes_by_kind("Person", 10, 0)[0];
        assert_eq!(
            persisted.properties.get("email").unwrap().as_str(),
            Some("a@b.com")
        );
    }

    #[test]
    fn set_title_alias_updates_node_title() {
        let db = drevo();
        run("CREATE (:Note {title: 'Old'})", &db);
        run("MATCH (n:Note) SET n.title = 'New'", &db);
        let persisted = &db.list_nodes_by_kind("Note", 10, 0)[0];
        assert_eq!(persisted.title, "New");
    }

    #[test]
    fn set_body_alias_updates_node_body() {
        let db = drevo();
        run("CREATE (:Note {title: 'T', body: 'Old body'})", &db);
        run("MATCH (n:Note) SET n.body = 'New body'", &db);
        let persisted = &db.list_nodes_by_kind("Note", 10, 0)[0];
        assert_eq!(persisted.body, "New body");
    }

    #[test]
    fn set_replace_overwrites_entire_property_map() {
        let db = drevo();
        run("CREATE (:Person {name: 'A', age: 30, team: 'red'})", &db);
        run(
            "MATCH (n:Person {name: 'A'}) SET n = {name: 'A', score: 99}",
            &db,
        );
        let persisted = &db.list_nodes_by_kind("Person", 10, 0)[0];
        assert!(persisted.properties.get("age").is_none());
        assert!(persisted.properties.get("team").is_none());
        assert_eq!(
            persisted.properties.get("score").unwrap().as_i64(),
            Some(99)
        );
    }

    #[test]
    fn set_merge_keeps_old_and_adds_new() {
        let db = drevo();
        run("CREATE (:Person {name: 'A', age: 30})", &db);
        run(
            "MATCH (n:Person {name: 'A'}) SET n += {age: 31, team: 'blue'}",
            &db,
        );
        let persisted = &db.list_nodes_by_kind("Person", 10, 0)[0];
        assert_eq!(persisted.properties.get("age").unwrap().as_i64(), Some(31));
        assert_eq!(
            persisted.properties.get("team").unwrap().as_str(),
            Some("blue")
        );
    }

    #[test]
    fn set_label_adds_secondary_label_to_node() {
        let db = drevo();
        run("CREATE (:Person {name: 'A'})", &db);
        run("MATCH (n:Person) SET n:Employee", &db);
        let res = run("MATCH (n:Employee) RETURN n.name AS name", &db);
        assert_eq!(res.rows.len(), 1);
        assert_eq!(res.rows[0][0], Value::String("A".into()));
    }

    #[test]
    fn set_multiple_labels_in_one_clause() {
        let db = drevo();
        run("CREATE (:Person {name: 'A'})", &db);
        run("MATCH (n:Person) SET n:Employee:Manager", &db);
        let r1 = run("MATCH (n:Employee) RETURN n.name AS name", &db);
        let r2 = run("MATCH (n:Manager) RETURN n.name AS name", &db);
        assert_eq!(r1.rows.len(), 1);
        assert_eq!(r2.rows.len(), 1);
    }

    #[test]
    fn set_property_on_relationship() {
        let db = drevo();
        run(
            "CREATE (a:Person {name: 'A'})-[:KNOWS {since: 2020}]->(b:Person {name: 'B'})",
            &db,
        );
        let res = run(
            "MATCH (a:Person)-[r:KNOWS]->(b:Person) SET r.since = 2024 RETURN r.since AS since",
            &db,
        );
        assert_eq!(res.rows[0][0], Value::Integer(2024));
    }

    // ---- REMOVE -----------------------------------------------------------

    #[test]
    fn remove_property_drops_key_from_map() {
        let db = drevo();
        run("CREATE (:Person {name: 'A', age: 30, team: 'red'})", &db);
        run("MATCH (n:Person) REMOVE n.team", &db);
        let persisted = &db.list_nodes_by_kind("Person", 10, 0)[0];
        assert!(persisted.properties.get("team").is_none());
        assert_eq!(persisted.properties.get("age").unwrap().as_i64(), Some(30));
    }

    #[test]
    fn remove_label_drops_secondary_label() {
        let db = drevo();
        run("CREATE (:Person {name: 'A'})", &db);
        run("MATCH (n:Person) SET n:Employee", &db);
        run("MATCH (n:Employee) REMOVE n:Employee", &db);
        let res = run("MATCH (n:Employee) RETURN n", &db);
        assert!(res.rows.is_empty());
    }

    #[test]
    fn remove_primary_label_is_rejected() {
        let db = drevo();
        run("CREATE (:Person {name: 'A'})", &db);
        let e = err("MATCH (n:Person) REMOVE n:Person", &db);
        assert!(
            matches!(e, ExecError::InvalidMutation(_)),
            "expected InvalidMutation, got {:?}",
            e
        );
    }

    // ---- DELETE -----------------------------------------------------------

    #[test]
    fn delete_unconnected_node_removes_it() {
        let db = drevo();
        run("CREATE (:Person {name: 'Solo'})", &db);
        let res = run("MATCH (n:Person {name: 'Solo'}) DELETE n", &db);
        assert_eq!(res.stats.nodes_deleted, 1);
        assert!(db.list_nodes_by_kind("Person", 10, 0).is_empty());
    }

    #[test]
    fn delete_connected_node_without_detach_errors() {
        let db = drevo();
        run(
            "CREATE (a:Person {name: 'A'})-[:KNOWS]->(b:Person {name: 'B'})",
            &db,
        );
        let e = err("MATCH (a:Person {name: 'A'}) DELETE a", &db);
        assert!(
            matches!(e, ExecError::InvalidMutation(_)),
            "expected InvalidMutation, got {:?}",
            e
        );
        // The error is fail-fast - node should still exist.
        assert_eq!(db.list_nodes_by_kind("Person", 10, 0).len(), 2);
    }

    #[test]
    fn detach_delete_removes_node_and_its_edges() {
        let db = drevo();
        run(
            "CREATE (a:Person {name: 'A'})-[:KNOWS]->(b:Person {name: 'B'})",
            &db,
        );
        let res = run("MATCH (a:Person {name: 'A'}) DETACH DELETE a", &db);
        assert_eq!(res.stats.nodes_deleted, 1);
        assert_eq!(res.stats.relationships_deleted, 1);
        let people = db.list_nodes_by_kind("Person", 10, 0);
        assert_eq!(people.len(), 1);
        assert_eq!(people[0].properties.get_str("name"), Some("B"));
    }

    #[test]
    fn delete_relationship_only() {
        let db = drevo();
        run(
            "CREATE (a:Person {name: 'A'})-[:KNOWS]->(b:Person {name: 'B'})",
            &db,
        );
        let res = run("MATCH (a:Person)-[r:KNOWS]->(b:Person) DELETE r", &db);
        assert_eq!(res.stats.relationships_deleted, 1);
        assert_eq!(res.stats.nodes_deleted, 0);
        assert_eq!(db.list_nodes_by_kind("Person", 10, 0).len(), 2);
    }

    #[test]
    fn delete_same_node_twice_is_idempotent_per_run() {
        let db = drevo();
        run("CREATE (:Person {name: 'A'})", &db);
        // Two MATCH rows would target the same node only if we double-bind,
        // but DELETE on an already-removed id should not panic.
        let res = run("MATCH (n:Person) DELETE n", &db);
        assert_eq!(res.stats.nodes_deleted, 1);
        let res2 = run("MATCH (n:Person) DELETE n", &db);
        assert_eq!(res2.stats.nodes_deleted, 0);
    }

    // ---- MERGE ------------------------------------------------------------

    #[test]
    fn merge_creates_when_missing() {
        let db = drevo();
        let res = run("MERGE (n:Person {name: 'A'})", &db);
        assert_eq!(res.stats.nodes_created, 1);
        assert_eq!(db.list_nodes_by_kind("Person", 10, 0).len(), 1);
    }

    #[test]
    fn merge_matches_existing_and_does_not_recreate() {
        let db = drevo();
        run("CREATE (:Person {name: 'A'})", &db);
        let res = run("MERGE (n:Person {name: 'A'})", &db);
        assert_eq!(res.stats.nodes_created, 0);
        assert_eq!(db.list_nodes_by_kind("Person", 10, 0).len(), 1);
    }

    #[test]
    fn merge_is_idempotent_when_repeated() {
        let db = drevo();
        for _ in 0..3 {
            run("MERGE (n:Person {name: 'A'})", &db);
        }
        assert_eq!(db.list_nodes_by_kind("Person", 10, 0).len(), 1);
    }

    #[test]
    fn merge_on_create_set_runs_only_on_create() {
        let db = drevo();
        run(
            "MERGE (n:Person {name: 'A'}) ON CREATE SET n.created = true ON MATCH SET n.matched = true",
            &db,
        );
        let p = &db.list_nodes_by_kind("Person", 10, 0)[0];
        assert_eq!(p.properties.get("created").unwrap().as_bool(), Some(true));
        assert!(p.properties.get("matched").is_none());
    }

    #[test]
    fn merge_on_match_set_runs_only_on_match() {
        let db = drevo();
        run("CREATE (:Person {name: 'A'})", &db);
        run(
            "MERGE (n:Person {name: 'A'}) ON CREATE SET n.created = true ON MATCH SET n.matched = true",
            &db,
        );
        let p = &db.list_nodes_by_kind("Person", 10, 0)[0];
        assert_eq!(p.properties.get("matched").unwrap().as_bool(), Some(true));
        assert!(p.properties.get("created").is_none());
    }

    #[test]
    fn merge_relationship_between_bound_vars() {
        let db = drevo();
        run("CREATE (:Person {name: 'A'})", &db);
        run("CREATE (:Person {name: 'B'})", &db);
        let res = run(
            "MATCH (a:Person {name: 'A'}), (b:Person {name: 'B'}) MERGE (a)-[:KNOWS]->(b)",
            &db,
        );
        assert_eq!(res.stats.relationships_created, 1);
        // Second MERGE must not double-create.
        let res2 = run(
            "MATCH (a:Person {name: 'A'}), (b:Person {name: 'B'}) MERGE (a)-[:KNOWS]->(b)",
            &db,
        );
        assert_eq!(res2.stats.relationships_created, 0);
    }

    // ---- WHERE ------------------------------------------------------------

    #[test]
    fn where_filters_by_simple_equality() {
        let db = drevo();
        run("CREATE (:Person {name: 'A', age: 30})", &db);
        run("CREATE (:Person {name: 'B', age: 25})", &db);
        let res = run(
            "MATCH (n:Person) WHERE n.name = 'A' RETURN n.name AS name",
            &db,
        );
        assert_eq!(res.rows.len(), 1);
        assert_eq!(res.rows[0][0], Value::String("A".into()));
    }

    #[test]
    fn where_filters_by_numeric_comparison() {
        let db = drevo();
        for (name, age) in [("A", 17), ("B", 18), ("C", 25), ("D", 40)] {
            run(
                &format!("CREATE (:Person {{name: '{}', age: {}}})", name, age),
                &db,
            );
        }
        let res = run(
            "MATCH (n:Person) WHERE n.age >= 18 RETURN n.name AS name ORDER BY n.name",
            &db,
        );
        let names: Vec<String> = res
            .rows
            .iter()
            .map(|r| match &r[0] {
                Value::String(s) => s.clone(),
                _ => String::new(),
            })
            .collect();
        assert_eq!(
            names,
            vec!["B".to_string(), "C".to_string(), "D".to_string()]
        );
    }

    #[test]
    fn where_combines_predicates_with_and_or_not() {
        let db = drevo();
        for (n, age, team) in [
            ("A", 25, "red"),
            ("B", 35, "red"),
            ("C", 30, "blue"),
            ("D", 45, "blue"),
        ] {
            run(
                &format!(
                    "CREATE (:Person {{name: '{}', age: {}, team: '{}'}})",
                    n, age, team
                ),
                &db,
            );
        }
        let res = run(
            "MATCH (n:Person) WHERE n.age > 30 AND n.team = 'blue' RETURN n.name AS name",
            &db,
        );
        assert_eq!(res.rows.len(), 1);
        assert_eq!(res.rows[0][0], Value::String("D".into()));

        let res = run(
            "MATCH (n:Person) WHERE n.team = 'red' OR n.age >= 45 RETURN n.name AS name ORDER BY n.name",
            &db,
        );
        let names: Vec<String> = res
            .rows
            .iter()
            .map(|r| match &r[0] {
                Value::String(s) => s.clone(),
                _ => String::new(),
            })
            .collect();
        assert_eq!(
            names,
            vec!["A".to_string(), "B".to_string(), "D".to_string()]
        );

        let res = run(
            "MATCH (n:Person) WHERE NOT n.team = 'red' RETURN n.name AS name ORDER BY n.name",
            &db,
        );
        let names: Vec<String> = res
            .rows
            .iter()
            .map(|r| match &r[0] {
                Value::String(s) => s.clone(),
                _ => String::new(),
            })
            .collect();
        assert_eq!(names, vec!["C".to_string(), "D".to_string()]);
    }

    #[test]
    fn where_in_list_membership() {
        let db = drevo();
        for n in ["A", "B", "C", "D"] {
            run(&format!("CREATE (:Person {{name: '{}'}})", n), &db);
        }
        let res = run(
            "MATCH (n:Person) WHERE n.name IN ['A', 'C', 'Z'] RETURN n.name AS name ORDER BY n.name",
            &db,
        );
        let names: Vec<String> = res
            .rows
            .iter()
            .map(|r| match &r[0] {
                Value::String(s) => s.clone(),
                _ => String::new(),
            })
            .collect();
        assert_eq!(names, vec!["A".to_string(), "C".to_string()]);
    }

    #[test]
    fn where_is_null_and_is_not_null() {
        let db = drevo();
        run("CREATE (:Person {name: 'A', email: 'a@b.com'})", &db);
        run("CREATE (:Person {name: 'B'})", &db);
        let res = run(
            "MATCH (n:Person) WHERE n.email IS NULL RETURN n.name AS name",
            &db,
        );
        assert_eq!(res.rows.len(), 1);
        assert_eq!(res.rows[0][0], Value::String("B".into()));

        let res = run(
            "MATCH (n:Person) WHERE n.email IS NOT NULL RETURN n.name AS name",
            &db,
        );
        assert_eq!(res.rows.len(), 1);
        assert_eq!(res.rows[0][0], Value::String("A".into()));
    }

    #[test]
    fn where_string_predicates_starts_with_ends_with_contains() {
        let db = drevo();
        for s in ["alpha", "beta", "gamma", "alphabet"] {
            run(&format!("CREATE (:Word {{title: '{}'}})", s), &db);
        }
        let res = run(
            "MATCH (n:Word) WHERE n.title STARTS WITH 'alpha' RETURN n.title AS title ORDER BY n.title",
            &db,
        );
        let titles: Vec<String> = res
            .rows
            .iter()
            .map(|r| match &r[0] {
                Value::String(s) => s.clone(),
                _ => String::new(),
            })
            .collect();
        assert_eq!(titles, vec!["alpha".to_string(), "alphabet".to_string()]);

        let res = run(
            "MATCH (n:Word) WHERE n.title ENDS WITH 'a' RETURN n.title AS title ORDER BY n.title",
            &db,
        );
        let titles: Vec<String> = res
            .rows
            .iter()
            .map(|r| match &r[0] {
                Value::String(s) => s.clone(),
                _ => String::new(),
            })
            .collect();
        assert_eq!(
            titles,
            vec!["alpha".to_string(), "beta".to_string(), "gamma".to_string()]
        );

        let res = run(
            "MATCH (n:Word) WHERE n.title CONTAINS 'amma' RETURN n.title AS title",
            &db,
        );
        assert_eq!(res.rows.len(), 1);
        assert_eq!(res.rows[0][0], Value::String("gamma".into()));
    }

    #[test]
    fn where_null_predicate_drops_row() {
        let db = drevo();
        run("CREATE (:Person {name: 'A'})", &db);
        // Comparing against a missing property yields NULL; WHERE keeps
        // only TRUE rows, so this should return zero results.
        let res = run(
            "MATCH (n:Person) WHERE n.missing = 'x' RETURN n.name AS name",
            &db,
        );
        assert!(res.rows.is_empty());
    }

    #[test]
    fn where_on_relationship_pattern() {
        let db = drevo();
        run(
            "CREATE (a:Person {name: 'A'})-[:KNOWS {since: 2020}]->(b:Person {name: 'B'})",
            &db,
        );
        run(
            "CREATE (a:Person {name: 'C'})-[:KNOWS {since: 2024}]->(b:Person {name: 'D'})",
            &db,
        );
        let res = run(
            "MATCH (a:Person)-[r:KNOWS]->(b:Person) WHERE r.since >= 2024 RETURN a.name AS name",
            &db,
        );
        assert_eq!(res.rows.len(), 1);
        assert_eq!(res.rows[0][0], Value::String("C".into()));
    }

    #[test]
    fn where_with_parameter() {
        let db = drevo();
        run("CREATE (:Person {name: 'Alice'})", &db);
        run("CREATE (:Person {name: 'Bob'})", &db);
        let mut params = HashMap::new();
        params.insert("who".to_string(), Value::String("Alice".into()));
        let q = parse("MATCH (n:Person) WHERE n.name = $who RETURN n.name AS name").unwrap();
        let res = execute_on_engine(&q, db.graph(), params).unwrap();
        assert_eq!(res.rows.len(), 1);
        assert_eq!(res.rows[0][0], Value::String("Alice".into()));
    }

    #[test]
    fn where_arithmetic_in_predicate() {
        let db = drevo();
        run("CREATE (:Person {name: 'A', age: 30})", &db);
        run("CREATE (:Person {name: 'B', age: 17})", &db);
        let res = run(
            "MATCH (n:Person) WHERE n.age + 1 > 18 RETURN n.name AS name",
            &db,
        );
        assert_eq!(res.rows.len(), 1);
        assert_eq!(res.rows[0][0], Value::String("A".into()));
    }

    #[test]
    fn where_with_unbound_variable_errors() {
        let db = drevo();
        run("CREATE (:Person {name: 'A'})", &db);
        let e = err("MATCH (n:Person) WHERE unknown_var.x > 1 RETURN n", &db);
        assert!(
            matches!(e, ExecError::UnboundVariable { .. }),
            "got {:?}",
            e
        );
    }

    // ---- Aggregations (00066) --------------------------------------------

    #[test]
    fn count_star_counts_all_rows() {
        let db = drevo();
        for n in ["A", "B", "C"] {
            run(&format!("CREATE (:Person {{name: '{}'}})", n), &db);
        }
        let res = run("MATCH (n:Person) RETURN count(*) AS total", &db);
        assert_eq!(res.columns, vec!["total".to_string()]);
        assert_eq!(res.rows, vec![vec![Value::Integer(3)]]);
    }

    #[test]
    fn count_star_on_empty_match_returns_zero_row() {
        let db = drevo();
        let res = run("MATCH (n:Person) RETURN count(*) AS total", &db);
        assert_eq!(res.rows, vec![vec![Value::Integer(0)]]);
    }

    #[test]
    fn count_expression_skips_nulls() {
        let db = drevo();
        run("CREATE (:Person {name: 'A', score: 10})", &db);
        run("CREATE (:Person {name: 'B'})", &db);
        run("CREATE (:Person {name: 'C', score: 20})", &db);
        let res = run("MATCH (n:Person) RETURN count(n.score) AS c", &db);
        assert_eq!(res.rows, vec![vec![Value::Integer(2)]]);
    }

    #[test]
    fn count_distinct_dedupes_argument_values() {
        let db = drevo();
        for v in [10, 10, 20, 30, 30] {
            run(&format!("CREATE (:Person {{score: {}}})", v), &db);
        }
        let res = run("MATCH (n:Person) RETURN count(DISTINCT n.score) AS c", &db);
        assert_eq!(res.rows, vec![vec![Value::Integer(3)]]);
    }

    #[test]
    fn sum_integer_returns_integer() {
        let db = drevo();
        for v in [1, 2, 3, 4] {
            run(&format!("CREATE (:Person {{score: {}}})", v), &db);
        }
        let res = run("MATCH (n:Person) RETURN sum(n.score) AS s", &db);
        assert_eq!(res.rows, vec![vec![Value::Integer(10)]]);
    }

    #[test]
    fn sum_with_float_promotes_to_float() {
        let db = drevo();
        run("CREATE (:Person {score: 1.5})", &db);
        run("CREATE (:Person {score: 2})", &db);
        let res = run("MATCH (n:Person) RETURN sum(n.score) AS s", &db);
        assert_eq!(res.rows, vec![vec![Value::Float(3.5)]]);
    }

    #[test]
    fn sum_skips_nulls() {
        let db = drevo();
        run("CREATE (:Person {score: 5})", &db);
        run("CREATE (:Person {})", &db);
        run("CREATE (:Person {score: 7})", &db);
        let res = run("MATCH (n:Person) RETURN sum(n.score) AS s", &db);
        assert_eq!(res.rows, vec![vec![Value::Integer(12)]]);
    }

    #[test]
    fn sum_on_empty_returns_zero() {
        let db = drevo();
        let res = run("MATCH (n:Person) RETURN sum(n.score) AS s", &db);
        assert_eq!(res.rows, vec![vec![Value::Integer(0)]]);
    }

    #[test]
    fn avg_returns_float_mean_of_non_nulls() {
        let db = drevo();
        for v in [2, 4, 6] {
            run(&format!("CREATE (:Person {{score: {}}})", v), &db);
        }
        let res = run("MATCH (n:Person) RETURN avg(n.score) AS a", &db);
        assert_eq!(res.rows, vec![vec![Value::Float(4.0)]]);
    }

    #[test]
    fn avg_on_empty_returns_null() {
        let db = drevo();
        let res = run("MATCH (n:Person) RETURN avg(n.score) AS a", &db);
        assert_eq!(res.rows, vec![vec![Value::Null]]);
    }

    #[test]
    fn min_and_max_skip_nulls() {
        let db = drevo();
        run("CREATE (:Person {score: 10})", &db);
        run("CREATE (:Person {})", &db);
        run("CREATE (:Person {score: 3})", &db);
        run("CREATE (:Person {score: 27})", &db);
        let res = run(
            "MATCH (n:Person) RETURN min(n.score) AS lo, max(n.score) AS hi",
            &db,
        );
        assert_eq!(res.rows, vec![vec![Value::Integer(3), Value::Integer(27)]]);
    }

    #[test]
    fn min_max_on_empty_returns_null() {
        let db = drevo();
        let res = run(
            "MATCH (n:Person) RETURN min(n.score) AS lo, max(n.score) AS hi",
            &db,
        );
        assert_eq!(res.rows, vec![vec![Value::Null, Value::Null]]);
    }

    #[test]
    fn collect_returns_list_of_non_null_values_preserving_input_order() {
        let db = drevo();
        for name in ["A", "B", "C"] {
            run(&format!("CREATE (:Person {{name: '{}'}})", name), &db);
        }
        let res = run(
            "MATCH (n:Person) RETURN collect(n.name) AS names ORDER BY names",
            &db,
        );
        let row = &res.rows[0];
        let list = match &row[0] {
            Value::List(items) => items.clone(),
            other => panic!("expected list, got {:?}", other),
        };
        let mut names: Vec<String> = list
            .into_iter()
            .map(|v| match v {
                Value::String(s) => s,
                other => panic!("expected string, got {:?}", other),
            })
            .collect();
        names.sort();
        assert_eq!(
            names,
            vec!["A".to_string(), "B".to_string(), "C".to_string()]
        );
    }

    #[test]
    fn collect_distinct_dedupes() {
        let db = drevo();
        for v in ["red", "red", "blue", "blue", "red"] {
            run(&format!("CREATE (:Person {{team: '{}'}})", v), &db);
        }
        let res = run(
            "MATCH (n:Person) RETURN collect(DISTINCT n.team) AS teams",
            &db,
        );
        let list = match &res.rows[0][0] {
            Value::List(items) => items.clone(),
            other => panic!("expected list, got {:?}", other),
        };
        let mut teams: Vec<String> = list
            .into_iter()
            .map(|v| match v {
                Value::String(s) => s,
                other => panic!("expected string, got {:?}", other),
            })
            .collect();
        teams.sort();
        assert_eq!(teams, vec!["blue".to_string(), "red".to_string()]);
    }

    #[test]
    fn group_by_implicit_via_non_agg_projection() {
        let db = drevo();
        for (team, score) in [
            ("red", 10),
            ("red", 20),
            ("blue", 5),
            ("blue", 15),
            ("blue", 100),
        ] {
            run(
                &format!("CREATE (:Person {{team: '{}', score: {}}})", team, score),
                &db,
            );
        }
        let res = run(
            "MATCH (n:Person) RETURN n.team AS team, sum(n.score) AS total ORDER BY team",
            &db,
        );
        assert_eq!(res.columns, vec!["team".to_string(), "total".to_string()]);
        assert_eq!(
            res.rows,
            vec![
                vec![Value::String("blue".into()), Value::Integer(120)],
                vec![Value::String("red".into()), Value::Integer(30)],
            ]
        );
    }

    #[test]
    fn group_by_with_count_per_group() {
        let db = drevo();
        for kind in ["a", "a", "a", "b", "b", "c"] {
            run(&format!("CREATE (:Item {{kind: '{}'}})", kind), &db);
        }
        let res = run(
            "MATCH (n:Item) RETURN n.kind AS k, count(*) AS c ORDER BY k",
            &db,
        );
        assert_eq!(
            res.rows,
            vec![
                vec![Value::String("a".into()), Value::Integer(3)],
                vec![Value::String("b".into()), Value::Integer(2)],
                vec![Value::String("c".into()), Value::Integer(1)],
            ]
        );
    }

    #[test]
    fn aggregation_combined_with_arithmetic() {
        let db = drevo();
        for v in [1, 2, 3, 4] {
            run(&format!("CREATE (:Person {{score: {}}})", v), &db);
        }
        let res = run("MATCH (n:Person) RETURN sum(n.score) * 2 AS doubled", &db);
        assert_eq!(res.rows, vec![vec![Value::Integer(20)]]);
    }

    fn ints(values: &[i64]) -> Value {
        Value::List(values.iter().map(|v| Value::Integer(*v)).collect())
    }

    #[test]
    fn aggregation_as_a_scalar_function_argument() {
        let db = drevo();
        let res = run(
            "UNWIND [1, 2, 3] AS x \
             RETURN size(collect(x)) AS n, toFloat(sum(x)) / count(x) AS mean, \
                    coalesce(max(x), 0) AS top",
            &db,
        );
        assert_eq!(
            res.rows,
            vec![vec![
                Value::Integer(3),
                Value::Float(2.0),
                Value::Integer(3)
            ]]
        );
    }

    #[test]
    fn aggregation_indexed_and_sliced() {
        let db = drevo();
        let res = run(
            "UNWIND [1, 2, 3] AS x \
             RETURN collect(x)[0] AS first, collect(x)[0..2] AS firstTwo, \
                    collect(x)[-1] AS last",
            &db,
        );
        assert_eq!(
            res.rows,
            vec![vec![Value::Integer(1), ints(&[1, 2]), Value::Integer(3)]]
        );
    }

    #[test]
    fn aggregation_inside_a_map_literal() {
        let db = drevo();
        let res = run(
            "UNWIND [1, 2] AS x RETURN {c: count(x), s: sum(x)} AS m",
            &db,
        );
        let Value::Map(m) = &res.rows[0][0] else {
            panic!("expected a map, got {:?}", res.rows[0][0]);
        };
        assert_eq!(m.get("c"), Some(&Value::Integer(2)));
        assert_eq!(m.get("s"), Some(&Value::Integer(3)));
    }

    #[test]
    fn aggregation_as_the_list_of_a_comprehension_predicate_and_reduce() {
        let db = drevo();
        let res = run(
            "UNWIND [1, 2, 3] AS x \
             RETURN [y IN collect(x) WHERE y > 1] AS big, \
                    [y IN collect(x) | y * 10] AS tens, \
                    any(y IN collect(x) WHERE y > 2) AS some, \
                    reduce(s = 0, y IN collect(x) | s + y) AS total",
            &db,
        );
        assert_eq!(
            res.rows,
            vec![vec![
                ints(&[2, 3]),
                ints(&[10, 20, 30]),
                Value::Bool(true),
                Value::Integer(6)
            ]]
        );
    }

    #[test]
    fn aggregation_inside_an_expression_folds_per_group() {
        let db = drevo();
        for (team, score) in [("red", 1), ("red", 2), ("blue", 5)] {
            run(
                &format!("CREATE (:Player {{team: '{team}', score: {score}}})"),
                &db,
            );
        }
        let res = run(
            "MATCH (p:Player) \
             RETURN p.team AS team, size(collect(p.score)) AS n, \
                    collect(p.score)[0] AS first \
             ORDER BY team",
            &db,
        );
        assert_eq!(
            res.rows,
            vec![
                vec![
                    Value::String("blue".into()),
                    Value::Integer(1),
                    Value::Integer(5)
                ],
                vec![
                    Value::String("red".into()),
                    Value::Integer(2),
                    Value::Integer(1)
                ],
            ]
        );
    }

    #[test]
    fn aggregation_inside_an_expression_over_no_rows() {
        let db = drevo();
        let res = run(
            "MATCH (n:Nobody) \
             RETURN size(collect(n)) AS n, collect(n)[0] AS first, \
                    coalesce(max(n.v), -1) AS top",
            &db,
        );
        assert_eq!(
            res.rows,
            vec![vec![Value::Integer(0), Value::Null, Value::Integer(-1)]]
        );
    }

    #[test]
    fn aggregation_inside_an_expression_in_with() {
        let db = drevo();
        let res = run(
            "UNWIND [1, 2, 3] AS x WITH size(collect(x)) AS n RETURN n + 1 AS m",
            &db,
        );
        assert_eq!(res.rows, vec![vec![Value::Integer(4)]]);
    }

    #[test]
    fn aggregation_inside_a_function_inside_an_aggregation_is_rejected() {
        let db = drevo();
        let e = err(
            "UNWIND [1, 2] AS x RETURN count(size(collect(x))) AS c",
            &db,
        );
        assert!(
            matches!(e, ExecError::InvalidMutation(ref s) if s.contains("nested aggregations")),
            "got {e:?}"
        );
    }

    #[test]
    fn aggregation_in_a_comprehension_body_is_rejected() {
        let db = drevo();
        // The body runs once per element; Neo4j refuses an aggregation there.
        // The error says where an aggregate may stand (#898), not that
        // `count` is not supported.
        let e = err(
            "UNWIND [1, 2] AS x RETURN [y IN [1, 2] | count(y)] AS c",
            &db,
        );
        assert!(
            matches!(
                e,
                ExecError::InvalidFunctionCall { ref name, ref message, .. }
                    if name == "count" && message.contains("aggregate")
            ),
            "got {e:?}"
        );
    }

    #[test]
    fn aggregation_order_by_alias_then_limit() {
        let db = drevo();
        for kind in ["a", "a", "b", "b", "b", "c"] {
            run(&format!("CREATE (:Item {{kind: '{}'}})", kind), &db);
        }
        let res = run(
            "MATCH (n:Item) RETURN n.kind AS k, count(*) AS c ORDER BY c DESC LIMIT 2",
            &db,
        );
        assert_eq!(
            res.rows,
            vec![
                vec![Value::String("b".into()), Value::Integer(3)],
                vec![Value::String("a".into()), Value::Integer(2)],
            ]
        );
    }

    #[test]
    fn nested_aggregations_are_rejected() {
        let db = drevo();
        run("CREATE (:Person {score: 10})", &db);
        let e = err("MATCH (n:Person) RETURN count(sum(n.score)) AS c", &db);
        assert!(
            matches!(e, ExecError::InvalidMutation(ref s) if s.contains("nested aggregations")),
            "got {:?}",
            e
        );
    }

    #[test]
    fn stdevp_and_stdev_fold_a_group() {
        let db = drevo();
        for v in [2, 4, 4, 4, 5, 5, 7, 9] {
            run(&format!("CREATE (:M {{v: {}}})", v), &db);
        }
        // Population stdev of the textbook sample is exactly 2.0.
        let res = run("MATCH (n:M) RETURN stDevP(n.v) AS sd", &db);
        match res.rows[0][0] {
            Value::Float(f) => assert!((f - 2.0).abs() < 1e-9, "got {f}"),
            ref other => panic!("expected Float, got {other:?}"),
        }
        // Sample stdev uses the n-1 divisor: sqrt(32/7).
        let res = run("MATCH (n:M) RETURN stDev(n.v) AS sd", &db);
        match res.rows[0][0] {
            Value::Float(f) => assert!((f - (32.0f64 / 7.0).sqrt()).abs() < 1e-9, "got {f}"),
            ref other => panic!("expected Float, got {other:?}"),
        }
    }

    #[test]
    fn percentile_disc_preserves_integer_and_cont_interpolates() {
        let db = drevo();
        for v in [1, 2, 3, 4] {
            run(&format!("CREATE (:M {{v: {}}})", v), &db);
        }
        // Discrete median keeps the Integer type.
        let res = run("MATCH (n:M) RETURN percentileDisc(n.v, 0.5) AS p", &db);
        assert_eq!(res.rows[0][0], Value::Integer(2));
        // Continuous median interpolates to a Float halfway between 2 and 3.
        let res = run("MATCH (n:M) RETURN percentileCont(n.v, 0.5) AS p", &db);
        assert_eq!(res.rows[0][0], Value::Float(2.5));
    }

    #[test]
    fn percentile_fraction_out_of_range_is_invalid() {
        let db = drevo();
        run("CREATE (:M {v: 1})", &db);
        let e = err("MATCH (n:M) RETURN percentileCont(n.v, 2.0) AS p", &db);
        assert!(
            matches!(e, ExecError::InvalidFunctionCall { ref message, .. } if message.contains("between 0.0 and 1.0")),
            "got {:?}",
            e
        );
    }

    #[test]
    fn percentile_wrong_arity_is_rejected() {
        let db = drevo();
        run("CREATE (:M {v: 1})", &db);
        // The one-arg form is missing the mandatory fraction.
        let e = err("MATCH (n:M) RETURN percentileDisc(n.v) AS p", &db);
        assert!(
            matches!(e, ExecError::InvalidMutation(ref s) if s.contains("takes exactly 2 arguments")),
            "got {:?}",
            e
        );
    }

    #[test]
    fn percentile_disc_index_matches_neo4j_boundaries() {
        // Over four values: exact rank boundaries step back to the lower value.
        assert_eq!(percentile_disc_index(0.0, 4), 0);
        assert_eq!(percentile_disc_index(0.5, 4), 1);
        assert_eq!(percentile_disc_index(0.75, 4), 2);
        assert_eq!(percentile_disc_index(1.0, 4), 3);
        // Single-element group always resolves to index 0.
        assert_eq!(percentile_disc_index(0.5, 1), 0);
    }

    #[test]
    fn percentile_cont_interpolation_is_linear() {
        let xs = [1.0, 2.0, 3.0, 4.0];
        assert_eq!(percentile_cont(&xs, 0.0), 1.0);
        assert_eq!(percentile_cont(&xs, 0.5), 2.5);
        assert_eq!(percentile_cont(&xs, 0.75), 3.25);
        assert_eq!(percentile_cont(&xs, 1.0), 4.0);
        // A single element is its own percentile at any fraction.
        assert_eq!(percentile_cont(&[7.0], 0.3), 7.0);
    }

    #[test]
    fn unknown_function_still_unsupported() {
        let db = drevo();
        run("CREATE (:Person {name: 'A'})", &db);
        // `nosuchfn` is not a built-in scalar, aggregation, or drevo
        // extension, so it must stay a deterministic `Unsupported`.
        let e = err("MATCH (n:Person) RETURN nosuchfn(n.name) AS s", &db);
        assert!(
            matches!(e, ExecError::Unsupported { ref feature, .. } if feature.contains("function call")),
            "got {:?}",
            e
        );
    }

    #[test]
    fn distinct_on_count_star_is_rejected() {
        let db = drevo();
        run("CREATE (:Person {name: 'A'})", &db);
        let e = err("MATCH (n:Person) RETURN count(DISTINCT *) AS c", &db);
        assert!(
            matches!(e, ExecError::InvalidMutation(ref s) if s.contains("DISTINCT")),
            "got {:?}",
            e
        );
    }

    // ---- OPTIONAL MATCH (00067) -----------------------------------------

    #[test]
    fn optional_match_on_empty_db_yields_single_null_row() {
        let db = drevo();
        let res = run("OPTIONAL MATCH (n:Person) RETURN n", &db);
        assert_eq!(res.rows.len(), 1);
        assert_eq!(res.rows[0][0], Value::Null);
    }

    #[test]
    fn optional_match_with_results_returns_those_rows() {
        let db = drevo();
        run("CREATE (:Person {name: 'A'})", &db);
        run("CREATE (:Person {name: 'B'})", &db);
        let res = run(
            "OPTIONAL MATCH (n:Person) RETURN n.name AS name ORDER BY name",
            &db,
        );
        assert_eq!(res.rows.len(), 2);
        assert_eq!(res.rows[0][0], Value::String("A".into()));
        assert_eq!(res.rows[1][0], Value::String("B".into()));
    }

    #[test]
    fn match_then_optional_match_preserves_left_rows_with_null() {
        let db = drevo();
        // Two people; only one has a KNOWS edge.
        run(
            "CREATE (:Person {name: 'A'})-[:KNOWS]->(:Person {name: 'X'})",
            &db,
        );
        run("CREATE (:Person {name: 'B'})", &db);
        // B has no outgoing KNOWS - its friend column should be NULL.
        let res = run(
            "MATCH (n:Person) WHERE n.name IN ['A', 'B'] OPTIONAL MATCH (n)-[:KNOWS]->(f:Person) RETURN n.name AS who, f.name AS friend ORDER BY who",
            &db,
        );
        assert_eq!(res.rows.len(), 2);
        assert_eq!(res.rows[0][0], Value::String("A".into()));
        assert_eq!(res.rows[0][1], Value::String("X".into()));
        assert_eq!(res.rows[1][0], Value::String("B".into()));
        assert_eq!(res.rows[1][1], Value::Null);
    }

    #[test]
    fn optional_match_relationship_introduces_null_rel_variable() {
        let db = drevo();
        run("CREATE (:Person {name: 'A'})", &db);
        let res = run(
            "MATCH (n:Person) OPTIONAL MATCH (n)-[r:KNOWS]->(f) RETURN n.name AS who, r, f",
            &db,
        );
        assert_eq!(res.rows.len(), 1);
        assert_eq!(res.rows[0][0], Value::String("A".into()));
        assert_eq!(res.rows[0][1], Value::Null);
        assert_eq!(res.rows[0][2], Value::Null);
    }

    #[test]
    fn optional_match_with_where_falling_to_no_rows_yields_null_row() {
        let db = drevo();
        run(
            "CREATE (:Person {name: 'A'})-[:KNOWS {since: 2020}]->(:Person {name: 'X'})",
            &db,
        );
        let res = run(
            "MATCH (n:Person {name: 'A'}) OPTIONAL MATCH (n)-[r:KNOWS]->(f) WHERE r.since > 2024 RETURN n.name AS who, f.name AS friend",
            &db,
        );
        assert_eq!(res.rows.len(), 1);
        assert_eq!(res.rows[0][0], Value::String("A".into()));
        assert_eq!(res.rows[0][1], Value::Null);
    }

    #[test]
    fn optional_match_does_not_drop_input_row_when_pattern_matches_in_another() {
        let db = drevo();
        run(
            "CREATE (:Person {name: 'A'})-[:KNOWS]->(:Person {name: 'X'})",
            &db,
        );
        run("CREATE (:Person {name: 'B'})", &db);
        run(
            "CREATE (:Person {name: 'C'})-[:KNOWS]->(:Person {name: 'Y'})",
            &db,
        );
        // A and C have friends; B does not - but it must still appear.
        let res = run(
            "MATCH (n:Person) WHERE n.name IN ['A', 'B', 'C'] OPTIONAL MATCH (n)-[:KNOWS]->(f) RETURN n.name AS who, f.name AS friend ORDER BY who",
            &db,
        );
        assert_eq!(res.rows.len(), 3);
        assert_eq!(res.rows[0][0], Value::String("A".into()));
        assert_eq!(res.rows[0][1], Value::String("X".into()));
        assert_eq!(res.rows[1][0], Value::String("B".into()));
        assert_eq!(res.rows[1][1], Value::Null);
        assert_eq!(res.rows[2][0], Value::String("C".into()));
        assert_eq!(res.rows[2][1], Value::String("Y".into()));
    }

    #[test]
    fn optional_match_chained_independently() {
        let db = drevo();
        run("CREATE (:Person {name: 'A'})", &db);
        // Two independent OPTIONAL MATCHes that both miss → single all-null row.
        let res = run(
            "MATCH (n:Person {name: 'A'}) OPTIONAL MATCH (n)-[:KNOWS]->(f) OPTIONAL MATCH (n)-[:LIKES]->(t) RETURN n.name AS who, f, t",
            &db,
        );
        assert_eq!(res.rows.len(), 1);
        assert_eq!(res.rows[0][0], Value::String("A".into()));
        assert_eq!(res.rows[0][1], Value::Null);
        assert_eq!(res.rows[0][2], Value::Null);
    }

    #[test]
    fn optional_match_with_aggregation_counts_zero_for_unmatched() {
        let db = drevo();
        run(
            "CREATE (:Person {name: 'A'})-[:KNOWS]->(:Person {name: 'X'})",
            &db,
        );
        run(
            "CREATE (:Person {name: 'A'})-[:KNOWS]->(:Person {name: 'Y'})",
            &db,
        );
        run("CREATE (:Person {name: 'B'})", &db);
        let res = run(
            "MATCH (n:Person) WHERE n.name IN ['A', 'B'] OPTIONAL MATCH (n)-[:KNOWS]->(f) RETURN n.name AS who, count(f) AS friends ORDER BY who",
            &db,
        );
        assert_eq!(res.rows.len(), 2);
        // A has 2 friends; the (n=A, f=X) and (n=A, f=Y) rows both
        // contribute to the same group key 'A'.
        assert_eq!(res.rows[0][0], Value::String("A".into()));
        assert_eq!(res.rows[0][1], Value::Integer(2));
        // B has none; the synthesized (n=B, f=Null) row contributes 0
        // because count(f) skips nulls.
        assert_eq!(res.rows[1][0], Value::String("B".into()));
        assert_eq!(res.rows[1][1], Value::Integer(0));
    }

    // ---- WITH (00068) ---------------------------------------------------

    #[test]
    fn with_renames_variable_for_downstream_use() {
        let db = drevo();
        run("CREATE (:Person {name: 'A', age: 30})", &db);
        let res = run(
            "MATCH (n:Person) WITH n AS person RETURN person.name AS name",
            &db,
        );
        assert_eq!(res.rows.len(), 1);
        assert_eq!(res.rows[0][0], Value::String("A".into()));
    }

    #[test]
    fn with_distinct_dedupes_intermediate_rows() {
        let db = drevo();
        for team in ["red", "red", "blue", "red", "blue"] {
            run(&format!("CREATE (:Person {{team: '{}'}})", team), &db);
        }
        let res = run(
            "MATCH (n:Person) WITH DISTINCT n.team AS team RETURN team ORDER BY team",
            &db,
        );
        assert_eq!(res.rows.len(), 2);
        assert_eq!(res.rows[0][0], Value::String("blue".into()));
        assert_eq!(res.rows[1][0], Value::String("red".into()));
    }

    #[test]
    fn with_where_filters_after_projection() {
        let db = drevo();
        for (n, age) in [("A", 10), ("B", 20), ("C", 30), ("D", 40)] {
            run(
                &format!("CREATE (:Person {{name: '{}', age: {}}})", n, age),
                &db,
            );
        }
        let res = run(
            "MATCH (p:Person) WITH p.name AS name, p.age AS age WHERE age > 20 RETURN name ORDER BY name",
            &db,
        );
        assert_eq!(res.rows.len(), 2);
        assert_eq!(res.rows[0][0], Value::String("C".into()));
        assert_eq!(res.rows[1][0], Value::String("D".into()));
    }

    #[test]
    fn with_aggregation_then_where_filter_on_aggregate() {
        let db = drevo();
        // Pre-aggregate count(*) per team, then keep only teams with >= 2.
        for team in ["a", "a", "b", "b", "b", "c"] {
            run(&format!("CREATE (:Item {{team: '{}'}})", team), &db);
        }
        let res = run(
            "MATCH (n:Item) WITH n.team AS team, count(*) AS c WHERE c >= 2 RETURN team, c ORDER BY team",
            &db,
        );
        assert_eq!(res.rows.len(), 2);
        assert_eq!(res.rows[0][0], Value::String("a".into()));
        assert_eq!(res.rows[0][1], Value::Integer(2));
        assert_eq!(res.rows[1][0], Value::String("b".into()));
        assert_eq!(res.rows[1][1], Value::Integer(3));
    }

    #[test]
    fn with_order_by_skip_limit_pipeline_to_return() {
        let db = drevo();
        for (n, age) in [("A", 10), ("B", 20), ("C", 30), ("D", 40), ("E", 50)] {
            run(
                &format!("CREATE (:Person {{name: '{}', age: {}}})", n, age),
                &db,
            );
        }
        let res = run(
            "MATCH (p:Person) WITH p.name AS name, p.age AS age ORDER BY age DESC SKIP 1 LIMIT 2 RETURN name ORDER BY name",
            &db,
        );
        // Sort by age DESC: E(50), D(40), C(30), B(20), A(10).
        // SKIP 1 LIMIT 2 → D, C. Then RETURN sorted by name → C, D.
        assert_eq!(res.rows.len(), 2);
        assert_eq!(res.rows[0][0], Value::String("C".into()));
        assert_eq!(res.rows[1][0], Value::String("D".into()));
    }

    #[test]
    fn with_chained_pipelines_through_multiple_stages() {
        let db = drevo();
        for v in 1..=10 {
            run(&format!("CREATE (:N {{v: {}}})", v), &db);
        }
        // Stage 1: keep v >= 4. Stage 2: keep v <= 8. Stage 3: sum v.
        let res = run(
            "MATCH (n:N) WITH n.v AS v WHERE v >= 4 WITH v WHERE v <= 8 RETURN sum(v) AS total",
            &db,
        );
        // 4+5+6+7+8 = 30
        assert_eq!(res.rows.len(), 1);
        assert_eq!(res.rows[0][0], Value::Integer(30));
    }

    #[test]
    fn with_projection_without_alias_for_complex_expression_is_rejected() {
        let db = drevo();
        run("CREATE (:Person {name: 'A'})", &db);
        // `WITH n.name` without AS is not legal in Cypher - must be either
        // a bare variable or an aliased expression.
        let e = err("MATCH (n:Person) WITH n.name RETURN n.name", &db);
        assert!(
            matches!(e, ExecError::InvalidMutation(ref s) if s.contains("alias")),
            "got {:?}",
            e
        );
    }

    #[test]
    fn with_bare_variable_is_allowed_without_alias() {
        let db = drevo();
        run("CREATE (:Person {name: 'A'})", &db);
        // `WITH n` without alias is fine - `n` becomes the column name.
        let res = run("MATCH (n:Person) WITH n RETURN n.name AS name", &db);
        assert_eq!(res.rows.len(), 1);
        assert_eq!(res.rows[0][0], Value::String("A".into()));
    }

    #[test]
    fn with_star_passes_all_bound_variables() {
        let db = drevo();
        run("CREATE (:Person {name: 'A'})", &db);
        let res = run("MATCH (n:Person) WITH * RETURN n.name AS name", &db);
        assert_eq!(res.rows.len(), 1);
        assert_eq!(res.rows[0][0], Value::String("A".into()));
    }

    #[test]
    fn with_drops_unprojected_variables() {
        let db = drevo();
        run("CREATE (:Person {name: 'A', age: 30})", &db);
        // After WITH p.name AS name, the variable `p` is no longer bound.
        let e = err("MATCH (p:Person) WITH p.name AS name RETURN p.age", &db);
        assert!(
            matches!(e, ExecError::UnboundVariable { ref name, .. } if name == "p"),
            "got {:?}",
            e
        );
    }

    // ---- UNWIND (00135) -------------------------------------------------

    #[test]
    fn unwind_list_literal_expands_into_one_row_per_element() {
        let db = drevo();
        let res = run("UNWIND [1, 2, 3] AS x RETURN x", &db);
        assert_eq!(res.columns, vec!["x"]);
        assert_eq!(
            res.rows,
            vec![
                vec![Value::Integer(1)],
                vec![Value::Integer(2)],
                vec![Value::Integer(3)],
            ]
        );
    }

    #[test]
    fn unwind_preserves_element_order() {
        let db = drevo();
        let res = run("UNWIND [3, 1, 2] AS x RETURN x", &db);
        assert_eq!(
            res.rows,
            vec![
                vec![Value::Integer(3)],
                vec![Value::Integer(1)],
                vec![Value::Integer(2)],
            ]
        );
    }

    #[test]
    fn unwind_empty_list_yields_no_rows() {
        let db = drevo();
        let res = run("UNWIND [] AS x RETURN x", &db);
        assert_eq!(res.columns, vec!["x"]);
        assert!(res.rows.is_empty());
    }

    #[test]
    fn unwind_null_yields_no_rows() {
        let db = drevo();
        let res = run("UNWIND null AS x RETURN x", &db);
        assert!(res.rows.is_empty());
    }

    #[test]
    fn unwind_from_parameter_list() {
        let db = drevo();
        let mut params = HashMap::new();
        params.insert(
            "xs".into(),
            Value::List(vec![Value::String("a".into()), Value::String("b".into())]),
        );
        let res = run_with_params("UNWIND $xs AS x RETURN x", &db, params);
        assert_eq!(
            res.rows,
            vec![
                vec![Value::String("a".into())],
                vec![Value::String("b".into())],
            ]
        );
    }

    #[test]
    fn unwind_multiplies_each_prior_binding_row() {
        let db = drevo();
        run("CREATE (:Person {name: 'A'})", &db);
        run("CREATE (:Person {name: 'B'})", &db);
        // Two matched people × two list elements = four rows.
        let res = run(
            "MATCH (p:Person) UNWIND [1, 2] AS n RETURN p.name AS name, n ORDER BY name, n",
            &db,
        );
        assert_eq!(res.columns, vec!["name", "n"]);
        assert_eq!(
            res.rows,
            vec![
                vec![Value::String("A".into()), Value::Integer(1)],
                vec![Value::String("A".into()), Value::Integer(2)],
                vec![Value::String("B".into()), Value::Integer(1)],
                vec![Value::String("B".into()), Value::Integer(2)],
            ]
        );
    }

    #[test]
    fn unwind_after_empty_match_yields_no_rows() {
        let db = drevo();
        // No Person nodes exist → MATCH yields zero rows → UNWIND has
        // nothing to expand, so the leading-row seed must NOT resurrect.
        let res = run("MATCH (p:Person) UNWIND [1, 2, 3] AS n RETURN n", &db);
        assert!(res.rows.is_empty());
    }

    #[test]
    fn unwind_alias_is_visible_to_downstream_with_and_aggregation() {
        let db = drevo();
        let res = run(
            "UNWIND [1, 2, 2, 3, 3, 3] AS x WITH x, count(*) AS c RETURN x, c ORDER BY x",
            &db,
        );
        assert_eq!(res.columns, vec!["x", "c"]);
        assert_eq!(
            res.rows,
            vec![
                vec![Value::Integer(1), Value::Integer(1)],
                vec![Value::Integer(2), Value::Integer(2)],
                vec![Value::Integer(3), Value::Integer(3)],
            ]
        );
    }

    #[test]
    fn unwind_feeds_create_one_node_per_element() {
        let db = drevo();
        run(
            "UNWIND ['Alice', 'Bob', 'Carol'] AS nm CREATE (:Person {name: nm})",
            &db,
        );
        let people = db.list_nodes_by_kind("Person", 100, 0);
        assert_eq!(people.len(), 3);
    }

    #[test]
    fn unwind_non_list_scalar_is_type_mismatch() {
        let db = drevo();
        let e = err("UNWIND 42 AS x RETURN x", &db);
        assert!(
            matches!(e, ExecError::TypeMismatch { ref expected, .. } if expected == "List"),
            "got {:?}",
            e
        );
    }

    #[test]
    fn unwind_nested_list_elements_are_preserved() {
        let db = drevo();
        let res = run("UNWIND [[1, 2], [3]] AS pair RETURN pair", &db);
        assert_eq!(
            res.rows,
            vec![
                vec![Value::List(vec![Value::Integer(1), Value::Integer(2)])],
                vec![Value::List(vec![Value::Integer(3)])],
            ]
        );
    }

    // ---- FOREACH (00144) ------------------------------------------------

    #[test]
    fn foreach_over_literal_list_creates_one_node_per_element() {
        let db = drevo();
        let res = run(
            "FOREACH (x IN [1, 2, 3] | CREATE (:Task {title: 'task-' + toString(x)}))",
            &db,
        );
        assert_eq!(res.stats.nodes_created, 3);
        let tasks = db.list_nodes_by_kind("Task", 100, 0);
        assert_eq!(tasks.len(), 3);
    }

    #[test]
    fn foreach_over_empty_list_is_a_noop() {
        let db = drevo();
        let res = run(
            "FOREACH (x IN [] | CREATE (:Task {title: toString(x)}))",
            &db,
        );
        assert_eq!(res.stats.nodes_created, 0);
        assert!(db.list_nodes_by_kind("Task", 100, 0).is_empty());
    }

    #[test]
    fn foreach_over_null_is_a_noop() {
        let db = drevo();
        // Mirrors `UNWIND null` - a null list iterates zero times rather
        // than raising a type error.
        let res = run(
            "FOREACH (x IN null | CREATE (:Task {title: toString(x)}))",
            &db,
        );
        assert_eq!(res.stats.nodes_created, 0);
        assert!(db.list_nodes_by_kind("Task", 100, 0).is_empty());
    }

    #[test]
    fn foreach_over_non_list_scalar_is_type_mismatch() {
        let db = drevo();
        let e = err("FOREACH (x IN 42 | CREATE (:Task {title: 'x'}))", &db);
        assert!(
            matches!(e, ExecError::TypeMismatch { ref expected, .. } if expected == "List"),
            "got {:?}",
            e
        );
    }

    #[test]
    fn foreach_sets_property_on_every_matched_node() {
        let db = drevo();
        run(
            "CREATE (:Task {title: 'A'}) CREATE (:Task {title: 'B'})",
            &db,
        );
        // Collect the matched nodes into a list, then SET a property on
        // each via FOREACH.
        run(
            "MATCH (t:Task) WITH collect(t) AS ts FOREACH (n IN ts | SET n.done = true)",
            &db,
        );
        let tasks = db.list_nodes_by_kind("Task", 100, 0);
        assert_eq!(tasks.len(), 2);
        for t in tasks {
            assert_eq!(
                t.properties.get("done").and_then(|v| v.as_bool()),
                Some(true)
            );
        }
    }

    #[test]
    fn foreach_runs_multiple_update_clauses_per_element() {
        let db = drevo();
        let res = run(
            "FOREACH (x IN [1, 2] | CREATE (n:Task {title: 'item-' + toString(x)}) SET n.flag = true)",
            &db,
        );
        assert_eq!(res.stats.nodes_created, 2);
        assert_eq!(res.stats.properties_set, 2);
        let tasks = db.list_nodes_by_kind("Task", 100, 0);
        assert!(tasks
            .iter()
            .all(|t| t.properties.get("flag").and_then(|v| v.as_bool()) == Some(true)));
    }

    #[test]
    fn foreach_loop_variable_is_not_visible_after_the_clause() {
        let db = drevo();
        // `x` is scoped to the FOREACH body; referencing it in a trailing
        // RETURN must fail as an unbound variable rather than leaking the
        // last element of the list.
        let e = err(
            "FOREACH (x IN [1, 2, 3] | CREATE (:Task {title: toString(x)})) RETURN x",
            &db,
        );
        assert!(
            matches!(e, ExecError::UnboundVariable { ref name, .. } if name == "x"),
            "got {:?}",
            e
        );
    }

    #[test]
    fn foreach_references_outer_bound_variable() {
        let db = drevo();
        run("CREATE (:Project {title: 'Launch'})", &db);
        // For the matched project, create a subtask per title and link it.
        run(
            "MATCH (p:Project {title: 'Launch'}) \
             FOREACH (name IN ['design', 'build', 'ship'] | \
               CREATE (p)-[:HAS_SUBTASK]->(:Task {title: name}))",
            &db,
        );
        let subtasks = db.list_nodes_by_kind("Task", 100, 0);
        assert_eq!(subtasks.len(), 3);
        let res = run(
            "MATCH (:Project {title: 'Launch'})-[:HAS_SUBTASK]->(t:Task) RETURN count(t)",
            &db,
        );
        assert_eq!(res.rows, vec![vec![Value::Integer(3)]]);
    }

    #[test]
    fn foreach_nested_iterates_the_cross_product() {
        let db = drevo();
        run(
            "FOREACH (row IN [[1, 2], [3, 4]] | \
               FOREACH (cell IN row | CREATE (:Cell {title: 'c' + toString(cell)})))",
            &db,
        );
        let cells = db.list_nodes_by_kind("Cell", 100, 0);
        assert_eq!(cells.len(), 4);
    }

    #[test]
    fn foreach_preserves_outer_cardinality() {
        let db = drevo();
        run(
            "CREATE (:Task {title: 'A'}) CREATE (:Task {title: 'B'})",
            &db,
        );
        // Two matched rows; FOREACH creates a child each but must not
        // multiply or collapse the outer rows - RETURN still sees both.
        let res = run(
            "MATCH (t:Task) FOREACH (n IN [1] | SET t.touched = true) RETURN t.title ORDER BY t.title",
            &db,
        );
        assert_eq!(
            res.rows,
            vec![
                vec![Value::String("A".into())],
                vec![Value::String("B".into())],
            ]
        );
    }

    #[test]
    fn foreach_over_an_empty_match_runs_zero_iterations() {
        let db = drevo();
        // No Project nodes → MATCH yields zero rows → FOREACH body never
        // runs, even though its list is non-empty.
        run(
            "MATCH (p:Project) FOREACH (name IN ['a', 'b'] | CREATE (p)-[:HAS_SUBTASK]->(:Task {title: name}))",
            &db,
        );
        assert!(db.list_nodes_by_kind("Task", 100, 0).is_empty());
    }

    #[test]
    fn foreach_merge_keyed_by_loop_variable_is_idempotent() {
        let db = drevo();
        run("CREATE (:Bug {title: 'crash'})", &db);
        // MERGE inside FOREACH, keyed on the loop variable - the canonical
        // "tag each from a list" idiom. Running it twice must not duplicate.
        let q = "MATCH (b:Bug {title: 'crash'}) \
                 FOREACH (lbl IN ['regression', 'p1'] | \
                   MERGE (l:Label {title: lbl}) \
                   MERGE (b)-[:TAGGED]->(l))";
        run(q, &db);
        run(q, &db);
        let res = run(
            "MATCH (:Bug {title: 'crash'})-[:TAGGED]->(l:Label) RETURN count(l)",
            &db,
        );
        assert_eq!(res.rows, vec![vec![Value::Integer(2)]]);
    }

    #[test]
    fn match_node_property_filter_resolves_a_bound_variable() {
        let db = drevo();
        run(
            "CREATE (:Tag {title: 'urgent'}) CREATE (:Item {title: 'I1', tag: 'urgent'}) \
             CREATE (:Item {title: 'I2', tag: 'low'})",
            &db,
        );
        // The second pattern's property filter references `t.title`, a value
        // bound by the first MATCH - previously this raised UnboundVariable
        // because filters evaluated against an empty row.
        let res = run(
            "MATCH (t:Tag {title: 'urgent'}) MATCH (i:Item {tag: t.title}) RETURN i.title",
            &db,
        );
        assert_eq!(res.rows, vec![vec![Value::String("I1".into())]]);
    }

    #[test]
    fn foreach_body_rejects_read_clause_at_parse_time() {
        // A read clause inside FOREACH is a grammar error - the body is
        // restricted to update clauses.
        let e = parse("FOREACH (x IN [1] | MATCH (n:Task) SET n.done = true)")
            .expect_err("expected parse error");
        assert!(
            matches!(e, crate::cypher::parser::ParseError::Expected { .. }),
            "got {:?}",
            e
        );
    }

    // ---- Variable-length paths (00069) ----------------------------------

    fn varlen_chain(db: &NativeService, names: &[&str]) {
        // CREATE (:N {name: names[0]})-[:NEXT]->(:N {name: names[1]})-[:NEXT]->...
        if names.is_empty() {
            return;
        }
        let mut q = format!("CREATE (:N {{name: '{}'}})", names[0]);
        for next in &names[1..] {
            q = format!("{} CREATE (:N {{name: '{}'}})", q, next);
        }
        run(&q, db);
        for pair in names.windows(2) {
            run(
                &format!(
                    "MATCH (a:N {{name: '{}'}}), (b:N {{name: '{}'}}) CREATE (a)-[:NEXT]->(b)",
                    pair[0], pair[1]
                ),
                db,
            );
        }
    }

    #[test]
    fn varlen_exact_two_hops_matches_only_two_step_paths() {
        let db = drevo();
        varlen_chain(&db, &["A", "B", "C", "D"]);
        // A→B→C→D : exactly 2 hops from A reaches C.
        let res = run(
            "MATCH (a:N {name: 'A'})-[:NEXT*2]->(b:N) RETURN b.name AS name",
            &db,
        );
        assert_eq!(res.rows.len(), 1);
        assert_eq!(res.rows[0][0], Value::String("C".into()));
    }

    #[test]
    fn varlen_range_one_to_three_returns_all_reachable() {
        let db = drevo();
        varlen_chain(&db, &["A", "B", "C", "D"]);
        let res = run(
            "MATCH (a:N {name: 'A'})-[:NEXT*1..3]->(b:N) RETURN b.name AS name ORDER BY name",
            &db,
        );
        // 1: B, 2: C, 3: D
        assert_eq!(res.rows.len(), 3);
        assert_eq!(res.rows[0][0], Value::String("B".into()));
        assert_eq!(res.rows[1][0], Value::String("C".into()));
        assert_eq!(res.rows[2][0], Value::String("D".into()));
    }

    #[test]
    fn varlen_unbounded_star_returns_all_reachable() {
        let db = drevo();
        varlen_chain(&db, &["A", "B", "C", "D"]);
        let res = run(
            "MATCH (a:N {name: 'A'})-[:NEXT*]->(b:N) RETURN b.name AS name ORDER BY name",
            &db,
        );
        assert_eq!(res.rows.len(), 3);
        assert_eq!(res.rows[0][0], Value::String("B".into()));
        assert_eq!(res.rows[1][0], Value::String("C".into()));
        assert_eq!(res.rows[2][0], Value::String("D".into()));
    }

    #[test]
    fn varlen_zero_hop_lower_includes_source() {
        let db = drevo();
        varlen_chain(&db, &["A", "B", "C"]);
        let res = run(
            "MATCH (a:N {name: 'A'})-[:NEXT*0..2]->(b:N) RETURN b.name AS name ORDER BY name",
            &db,
        );
        // 0: A, 1: B, 2: C
        assert_eq!(res.rows.len(), 3);
        assert_eq!(res.rows[0][0], Value::String("A".into()));
        assert_eq!(res.rows[1][0], Value::String("B".into()));
        assert_eq!(res.rows[2][0], Value::String("C".into()));
    }

    #[test]
    fn varlen_no_relationship_is_repeated_within_a_single_path() {
        let db = drevo();
        // A cycle: A → B → A. With *2 we'd reach A again only by reusing
        // an edge, which Cypher's "trail" uniqueness forbids - so the
        // result must be empty even though the cycle exists.
        run("CREATE (:N {name: 'A'})-[:R]->(:N {name: 'B'})", &db);
        run(
            "MATCH (a:N {name: 'B'}), (b:N {name: 'A'}) CREATE (a)-[:R]->(b)",
            &db,
        );
        // Two-hop with strict relationship-uniqueness: A→B→A traverses
        // two distinct edges → that's allowed.
        let res = run(
            "MATCH (a:N {name: 'A'})-[:R*2]->(b:N) RETURN b.name AS name",
            &db,
        );
        assert_eq!(res.rows.len(), 1);
        assert_eq!(res.rows[0][0], Value::String("A".into()));
        // Three-hop would require reusing one of the two edges → no result.
        let res = run(
            "MATCH (a:N {name: 'A'})-[:R*3]->(b:N) RETURN b.name AS name",
            &db,
        );
        assert!(res.rows.is_empty());
    }

    #[test]
    fn varlen_relationship_variable_yields_list_of_relationships() {
        let db = drevo();
        varlen_chain(&db, &["A", "B", "C"]);
        let res = run("MATCH (a:N {name: 'A'})-[r:NEXT*2]->(b:N) RETURN r", &db);
        assert_eq!(res.rows.len(), 1);
        match &res.rows[0][0] {
            Value::List(items) => {
                assert_eq!(items.len(), 2);
                for item in items {
                    assert!(
                        matches!(item, Value::Relationship(_)),
                        "expected relationship, got {:?}",
                        item
                    );
                }
            }
            other => panic!("expected list, got {:?}", other),
        }
    }

    #[test]
    fn varlen_with_target_node_filter() {
        let db = drevo();
        varlen_chain(&db, &["A", "B", "C", "D"]);
        let res = run(
            "MATCH (a:N {name: 'A'})-[:NEXT*1..3]->(b:N {name: 'C'}) RETURN b.name AS name",
            &db,
        );
        assert_eq!(res.rows.len(), 1);
        assert_eq!(res.rows[0][0], Value::String("C".into()));
    }

    #[test]
    fn varlen_with_optional_match_yields_null_on_no_path() {
        let db = drevo();
        run("CREATE (:N {name: 'A'})", &db);
        // No edges out of A - OPTIONAL MATCH with varlen should still
        // emit one row with `b = NULL`.
        let res = run(
            "MATCH (a:N {name: 'A'}) OPTIONAL MATCH (a)-[:NEXT*]->(b:N) RETURN a.name AS who, b.name AS friend",
            &db,
        );
        assert_eq!(res.rows.len(), 1);
        assert_eq!(res.rows[0][0], Value::String("A".into()));
        assert_eq!(res.rows[0][1], Value::Null);
    }

    #[test]
    fn varlen_invalid_range_errors_cleanly() {
        let db = drevo();
        run("CREATE (:N {name: 'A'})", &db);
        let e = err("MATCH (a:N)-[:NEXT*5..2]->(b:N) RETURN b", &db);
        assert!(
            matches!(e, ExecError::InvalidMutation(ref s) if s.contains("variable-length range")),
            "got {:?}",
            e
        );
    }

    #[test]
    fn varlen_create_still_unsupported() {
        let db = drevo();
        // CREATE with varlen path makes no sense - must remain rejected.
        let e = err("CREATE (a:N)-[:NEXT*1..3]->(b:N)", &db);
        assert!(
            matches!(e, ExecError::Unsupported { ref feature, .. } if feature.contains("variable-length CREATE")),
            "got {:?}",
            e
        );
    }

    // ---- CALL / YIELD procedures (00145) ----------------------------------

    /// Collect a single-column result's rows as `String`s, for terse
    /// assertions on the introspection procedures.
    fn string_column(res: &ExecResult) -> Vec<String> {
        res.rows
            .iter()
            .map(|r| match &r[0] {
                Value::String(s) => s.clone(),
                other => panic!("expected String, got {other:?}"),
            })
            .collect()
    }

    #[test]
    fn call_db_labels_standalone_lists_sorted_distinct_labels() {
        let db = drevo();
        run("CREATE (:Person), (:Person), (:Company)", &db);
        let res = run("CALL db.labels()", &db);
        assert_eq!(res.columns, vec!["label"]);
        assert_eq!(string_column(&res), vec!["Company", "Person"]);
    }

    #[test]
    fn call_db_labels_includes_secondary_labels() {
        let db = drevo();
        run("CREATE (n:Person:Employee)", &db);
        let res = run("CALL db.labels()", &db);
        assert_eq!(string_column(&res), vec!["Employee", "Person"]);
    }

    #[test]
    fn call_db_labels_on_empty_graph_yields_no_rows() {
        let db = drevo();
        let res = run("CALL db.labels()", &db);
        assert_eq!(res.columns, vec!["label"]);
        assert!(res.rows.is_empty());
    }

    #[test]
    fn call_db_relationship_types_lists_sorted_distinct_kinds() {
        let db = drevo();
        run("CREATE (a:N)-[:KNOWS]->(b:N)-[:LIKES]->(c:N)", &db);
        run("CREATE (d:N)-[:KNOWS]->(e:N)", &db);
        let res = run("CALL db.relationshipTypes()", &db);
        assert_eq!(res.columns, vec!["relationshipType"]);
        assert_eq!(string_column(&res), vec!["KNOWS", "LIKES"]);
    }

    #[test]
    fn call_db_property_keys_unions_node_and_edge_keys() {
        let db = drevo();
        run(
            "CREATE (a:N {name: 'x', age: 1})-[:R {since: 2020}]->(b:N {name: 'y'})",
            &db,
        );
        let res = run("CALL db.propertyKeys()", &db);
        assert_eq!(res.columns, vec!["propertyKey"]);
        // Sorted, distinct across nodes + edges. The placeholder `title`
        // drevo synthesises for untitled nodes is storage plumbing and is
        // not a property key (#545); the reserved `_labels` key is never
        // surfaced either.
        let keys = string_column(&res);
        assert_eq!(keys, vec!["age", "name", "since"]);
        assert!(!keys.contains(&"_labels".to_string()));
    }

    #[test]
    fn call_yield_binds_column_for_downstream_return() {
        let db = drevo();
        run("CREATE (:Person), (:Company)", &db);
        let res = run("CALL db.labels() YIELD label RETURN label", &db);
        assert_eq!(res.columns, vec!["label"]);
        assert_eq!(string_column(&res), vec!["Company", "Person"]);
    }

    #[test]
    fn call_yield_alias_renames_bound_variable() {
        let db = drevo();
        run("CREATE (:Person)", &db);
        let res = run("CALL db.labels() YIELD label AS l RETURN l", &db);
        assert_eq!(res.columns, vec!["l"]);
        assert_eq!(string_column(&res), vec!["Person"]);
    }

    #[test]
    fn call_yield_where_filters_rows() {
        let db = drevo();
        run("CREATE (:Person), (:Company), (:Project)", &db);
        let res = run(
            "CALL db.labels() YIELD label WHERE label = 'Person' RETURN label",
            &db,
        );
        assert_eq!(string_column(&res), vec!["Person"]);
    }

    #[test]
    fn call_yield_feeds_aggregation() {
        let db = drevo();
        run("CREATE (:Person), (:Company), (:Project)", &db);
        let res = run("CALL db.labels() YIELD label RETURN count(label) AS n", &db);
        assert_eq!(res.rows[0][0], Value::Integer(3));
    }

    #[test]
    fn call_unknown_procedure_is_invalid_procedure_call() {
        let db = drevo();
        let e = err("CALL db.bogus()", &db);
        assert!(
            matches!(e, ExecError::InvalidProcedureCall { ref name, .. } if name == "db.bogus"),
            "got {e:?}"
        );
    }

    #[test]
    fn call_with_arguments_is_rejected() {
        let db = drevo();
        let e = err("CALL db.labels('extra')", &db);
        assert!(
            matches!(e, ExecError::InvalidProcedureCall { ref message, .. } if message.contains("0 arguments")),
            "got {e:?}"
        );
    }

    #[test]
    fn call_yield_unknown_column_is_rejected() {
        let db = drevo();
        let e = err("CALL db.labels() YIELD nope RETURN nope", &db);
        assert!(
            matches!(e, ExecError::InvalidProcedureCall { ref message, .. } if message.contains("does not yield")),
            "got {e:?}"
        );
    }

    #[test]
    fn call_unknown_procedure_rejected_on_empty_graph_before_side_effects() {
        // The upfront sweep must surface the error deterministically even
        // when the graph is empty (no rows to produce).
        let db = drevo();
        let e = err("CALL db.bogus() YIELD x RETURN x", &db);
        assert!(
            matches!(e, ExecError::InvalidProcedureCall { .. }),
            "got {e:?}"
        );
    }

    // ---- similar() scalar function (00077) --------------------------------

    /// A zero span for unit-testing the pure helpers (`Span` carries no
    /// `Default`, so we spell one out).
    fn zero_span() -> Span {
        Span {
            start: 0,
            end: 0,
            line: 0,
            column: 0,
        }
    }

    #[test]
    fn scalar_function_name_recognises_similar_case_insensitively() {
        assert!(is_scalar_function_name(&["similar".to_string()]));
        assert!(is_scalar_function_name(&["SIMILAR".to_string()]));
        assert!(is_scalar_function_name(&["Similar".to_string()]));
        assert!(is_scalar_function_name(&["keywords".to_string()]));
        assert!(is_scalar_function_name(&["KEYWORDS".to_string()]));
        // The `00138` built-ins are recognised (case-insensitively) too.
        assert!(is_scalar_function_name(&["size".to_string()]));
        assert!(is_scalar_function_name(&["toUpper".to_string()]));
        assert!(is_scalar_function_name(&["COALESCE".to_string()]));
        // Aggregations and unknown names are not scalar functions.
        assert!(!is_scalar_function_name(&["count".to_string()]));
        assert!(!is_scalar_function_name(&["nosuchfn".to_string()]));
        // A dotted name is never a built-in scalar function.
        assert!(!is_scalar_function_name(&[
            "apoc".to_string(),
            "similar".to_string()
        ]));
    }

    #[test]
    fn similar_operand_accepts_mixed_int_and_float_elements() {
        let span = zero_span();
        let v = Value::List(vec![
            Value::Integer(1),
            Value::Float(2.5),
            Value::Integer(0),
        ]);
        assert_eq!(
            similar_operand(&v, "similar", "vector", span).unwrap(),
            vec![1.0_f32, 2.5, 0.0]
        );
    }

    #[test]
    fn similar_operand_rejects_non_list() {
        let span = zero_span();
        let e =
            similar_operand(&Value::String("nope".into()), "similar", "query", span).unwrap_err();
        assert!(matches!(e, ExecError::InvalidFunctionCall { .. }), "{e:?}");
    }

    #[test]
    fn similar_operand_rejects_non_numeric_element() {
        let span = zero_span();
        let v = Value::List(vec![Value::Float(1.0), Value::Bool(true)]);
        let e = similar_operand(&v, "similar", "vector", span).unwrap_err();
        match e {
            ExecError::InvalidFunctionCall { message, .. } => {
                assert!(message.contains("index 1"), "message was {message:?}");
            }
            other => panic!("expected InvalidFunctionCall, got {other:?}"),
        }
    }

    #[test]
    fn zero_magnitude_embedding_is_an_error() {
        let db = drevo();
        run("CREATE (:Doc {title: 'zero', embedding: [0.0, 0.0]})", &db);
        let mut params = HashMap::new();
        params.insert(
            "q".to_string(),
            Value::List(vec![Value::Float(1.0), Value::Float(0.0)]),
        );
        let query =
            parse("MATCH (d:Doc) WHERE similar(d.embedding, $q, 0.5) RETURN d.title").unwrap();
        let e = execute_on_engine(&query, db.graph(), params).expect_err("zero vector must error");
        assert!(matches!(e, ExecError::InvalidFunctionCall { .. }), "{e:?}");
    }

    // ---- UNION (00136) ----------------------------------------------------

    #[test]
    fn union_all_concatenates_arm_rows() {
        let db = drevo();
        let res = run("RETURN 1 AS n UNION ALL RETURN 2 AS n", &db);
        assert_eq!(res.columns, vec!["n"]);
        assert_eq!(res.rows.len(), 2);
        assert_eq!(res.rows[0][0], Value::Integer(1));
        assert_eq!(res.rows[1][0], Value::Integer(2));
    }

    #[test]
    fn union_all_keeps_duplicates() {
        let db = drevo();
        let res = run("RETURN 7 AS n UNION ALL RETURN 7 AS n", &db);
        assert_eq!(res.rows.len(), 2);
    }

    #[test]
    fn union_distinct_dedups_across_arms() {
        let db = drevo();
        let res = run("RETURN 7 AS n UNION RETURN 7 AS n", &db);
        assert_eq!(res.rows.len(), 1);
        assert_eq!(res.rows[0][0], Value::Integer(7));
    }

    #[test]
    fn union_distinct_preserves_first_seen_order() {
        let db = drevo();
        let res = run("RETURN 2 AS n UNION RETURN 1 AS n UNION RETURN 2 AS n", &db);
        assert_eq!(res.rows.len(), 2);
        assert_eq!(res.rows[0][0], Value::Integer(2));
        assert_eq!(res.rows[1][0], Value::Integer(1));
    }

    #[test]
    fn union_mismatched_column_names_errors() {
        let db = drevo();
        let e = err("RETURN 1 AS a UNION RETURN 2 AS b", &db);
        assert!(matches!(e, ExecError::UnionMismatch { .. }), "{e:?}");
    }

    #[test]
    fn union_swapped_column_order_errors() {
        let db = drevo();
        let e = err("RETURN 1 AS a, 2 AS b UNION RETURN 3 AS b, 4 AS a", &db);
        assert!(matches!(e, ExecError::UnionMismatch { .. }), "{e:?}");
    }

    #[test]
    fn union_different_column_count_errors() {
        let db = drevo();
        let e = err("RETURN 1 AS a UNION RETURN 2 AS a, 3 AS b", &db);
        assert!(matches!(e, ExecError::UnionMismatch { .. }), "{e:?}");
    }

    #[test]
    fn mixing_union_and_union_all_errors() {
        let db = drevo();
        let e = err(
            "RETURN 1 AS n UNION RETURN 2 AS n UNION ALL RETURN 3 AS n",
            &db,
        );
        match e {
            ExecError::UnionMismatch { message, .. } => {
                assert!(message.contains("mix"), "message was {message:?}");
            }
            other => panic!("expected UnionMismatch, got {other:?}"),
        }
    }

    #[test]
    fn union_mismatch_carries_a_span() {
        let db = drevo();
        let e = err("RETURN 1 AS a UNION RETURN 2 AS b", &db);
        assert!(e.span().is_some());
    }

    #[test]
    fn union_arm_unsupported_construct_surfaces() {
        let db = drevo();
        // A function with no executor implementation (an unknown name, since
        // the `00138` built-ins plus `similar` / `keywords` are now all
        // recognised) stays `Unsupported` when it appears inside a UNION arm.
        let e = err("RETURN 1 AS n UNION RETURN nosuchfn('x') AS n", &db);
        assert!(matches!(e, ExecError::Unsupported { .. }), "{e:?}");
    }

    #[test]
    fn union_accumulates_stats_across_arms() {
        let db = drevo();
        let res = run(
            "CREATE (:Note {title: 'A'}) RETURN 1 AS k \
             UNION ALL \
             CREATE (:Note {title: 'B'}) RETURN 2 AS k",
            &db,
        );
        assert_eq!(res.stats.nodes_created, 2);
        assert_eq!(res.rows.len(), 2);
    }

    // ---- CASE expression (00137) ------------------------------------------

    #[test]
    fn case_generic_selects_first_true_arm() {
        let db = drevo();
        let res = run(
            "RETURN CASE WHEN false THEN 'a' WHEN true THEN 'b' ELSE 'c' END AS r",
            &db,
        );
        assert_eq!(res.rows[0][0], Value::String("b".into()));
    }

    #[test]
    fn case_generic_else_when_all_false() {
        let db = drevo();
        let res = run("RETURN CASE WHEN false THEN 1 ELSE 2 END AS r", &db);
        assert_eq!(res.rows[0][0], Value::Integer(2));
    }

    #[test]
    fn case_generic_no_else_and_no_match_is_null() {
        let db = drevo();
        let res = run("RETURN CASE WHEN false THEN 1 END AS r", &db);
        assert_eq!(res.rows[0][0], Value::Null);
    }

    #[test]
    fn case_generic_null_condition_skipped() {
        let db = drevo();
        let res = run(
            "RETURN CASE WHEN null THEN 'a' WHEN true THEN 'b' END AS r",
            &db,
        );
        assert_eq!(res.rows[0][0], Value::String("b".into()));
    }

    #[test]
    fn case_generic_non_boolean_condition_is_type_error() {
        let db = drevo();
        let e = err("RETURN CASE WHEN 1 THEN 'a' END AS r", &db);
        assert!(matches!(e, ExecError::TypeMismatch { .. }), "{e:?}");
    }

    #[test]
    fn case_simple_matches_scrutinee_by_equality() {
        let db = drevo();
        let res = run(
            "WITH 2 AS x RETURN CASE x WHEN 1 THEN 'one' WHEN 2 THEN 'two' ELSE 'n' END AS r",
            &db,
        );
        assert_eq!(res.rows[0][0], Value::String("two".into()));
    }

    #[test]
    fn case_simple_null_scrutinee_falls_to_else() {
        let db = drevo();
        // `null = null` is `null`, so the scrutinee never matches a WHEN arm.
        let res = run(
            "WITH null AS x RETURN CASE x WHEN null THEN 'isnull' ELSE 'other' END AS r",
            &db,
        );
        assert_eq!(res.rows[0][0], Value::String("other".into()));
    }

    #[test]
    fn case_simple_no_else_and_no_match_is_null() {
        let db = drevo();
        let res = run("WITH 9 AS x RETURN CASE x WHEN 1 THEN 'one' END AS r", &db);
        assert_eq!(res.rows[0][0], Value::Null);
    }

    #[test]
    fn case_usable_in_where_clause() {
        let db = drevo();
        run("CREATE (:N {title: 'keep', v: 5})", &db);
        run("CREATE (:N {title: 'drop', v: 1})", &db);
        let res = run(
            "MATCH (n:N) WHERE (CASE WHEN n.v > 3 THEN true ELSE false END) RETURN n.title AS t",
            &db,
        );
        assert_eq!(res.rows.len(), 1);
        assert_eq!(res.rows[0][0], Value::String("keep".into()));
    }

    // ---- WHERE-equality pushdown extraction (Phase 6.9) ------------------

    /// Parse `MATCH … WHERE <pred> …` and return the pushdown map the executor
    /// would lift from its WHERE clause.
    fn pushdown_of(query: &str) -> HashMap<String, Vec<PushConstraint>> {
        let q = crate::cypher::parser::parse(query).expect("parse");
        let mut out = HashMap::new();
        for clause in &q.parts[0].query.clauses {
            if let Clause::Match(m) = clause {
                if let Some(expr) = &m.where_clause {
                    extract_pushdown_constraints(expr, &mut out);
                }
            }
        }
        out
    }

    /// The constraint keys pushed down for `var`, sorted for a stable comparison.
    fn keys_for(map: &HashMap<String, Vec<PushConstraint>>, var: &str) -> Vec<String> {
        let mut ks: Vec<String> = map
            .get(var)
            .map(|v| v.iter().map(|c| c.key().to_string()).collect())
            .unwrap_or_default();
        ks.sort();
        ks
    }

    #[test]
    fn pushdown_extracts_conjunctive_equalities() {
        // A single equality on a bare variable property.
        let m = pushdown_of("MATCH (n) WHERE n.status = 'open' RETURN n");
        assert_eq!(keys_for(&m, "n"), vec!["status".to_string()]);

        // Top-level AND splits into two constraints; the property may sit on
        // either side of `=`.
        let m = pushdown_of("MATCH (n) WHERE n.status = 'open' AND 1 = n.prio RETURN n");
        assert_eq!(
            keys_for(&m, "n"),
            vec!["prio".to_string(), "status".to_string()]
        );

        // Multiple variables are keyed independently.
        let m = pushdown_of("MATCH (a)-->(b) WHERE a.x = 1 AND b.y = 2 RETURN a");
        assert_eq!(keys_for(&m, "a"), vec!["x".to_string()]);
        assert_eq!(keys_for(&m, "b"), vec!["y".to_string()]);
    }

    #[test]
    fn pushdown_extracts_in_membership() {
        // `IN` on a bare variable property is lifted as an In constraint.
        let m = pushdown_of("MATCH (n) WHERE n.status IN ['open', 'pending'] RETURN n");
        assert_eq!(keys_for(&m, "n"), vec!["status".to_string()]);
        assert!(matches!(m["n"].as_slice(), [PushConstraint::In { .. }]));

        // Mixed with a conjunctive equality.
        let m = pushdown_of("MATCH (n) WHERE n.status IN ['a','b'] AND n.prio = 1 RETURN n");
        assert_eq!(
            keys_for(&m, "n"),
            vec!["prio".to_string(), "status".to_string()]
        );
    }

    #[test]
    fn pushdown_extracts_id_seeks() {
        // `id(n) = X` lifts an IdEq, on either side of the equality.
        let m = pushdown_of("MATCH (n) WHERE id(n) = 5 RETURN n");
        assert!(matches!(m["n"].as_slice(), [PushConstraint::IdEq { .. }]));
        let m = pushdown_of("MATCH (n) WHERE 5 = id(n) RETURN n");
        assert!(matches!(m["n"].as_slice(), [PushConstraint::IdEq { .. }]));

        // `elementId(n)` seeks by id the same way.
        let m = pushdown_of("MATCH (n) WHERE elementId(n) = $e RETURN n");
        assert!(matches!(m["n"].as_slice(), [PushConstraint::IdEq { .. }]));
        let m = pushdown_of("MATCH (n) WHERE ELEMENTID(n) IN $ids RETURN n");
        assert!(matches!(m["n"].as_slice(), [PushConstraint::IdIn { .. }]));
        assert_eq!(element_id_number("42"), Some(42));
        assert_eq!(element_id_number("4:abc:42"), None);

        // Case-insensitive function name; `id(n) IN [...]` lifts an IdIn.
        let m = pushdown_of("MATCH (n) WHERE ID(n) IN [1, 2] RETURN n");
        assert!(matches!(m["n"].as_slice(), [PushConstraint::IdIn { .. }]));
        assert_eq!(keys_for(&m, "n"), vec!["id()".to_string()]);

        // Conjunctive with a property term - both lift, keyed to the variable.
        let m = pushdown_of("MATCH (n) WHERE id(n) = 3 AND n.status = 'open' RETURN n");
        assert_eq!(m["n"].len(), 2);

        // Under OR nothing lifts; `id(expr)` on a non-variable lifts nothing.
        assert!(pushdown_of("MATCH (n) WHERE id(n) = 1 OR n.x = 2 RETURN n").is_empty());
        assert!(pushdown_of("MATCH (n)-->(m) WHERE id(head([n])) = 1 RETURN n").is_empty());
    }

    #[test]
    fn pushdown_extracts_range_comparisons() {
        use crate::native_property_index::RangeOp;

        // `prop > bound` lifts a Range with the operator as written.
        let m = pushdown_of("MATCH (n) WHERE n.age > 30 RETURN n");
        assert!(matches!(
            m["n"].as_slice(),
            [PushConstraint::Range {
                op: RangeOp::Gt,
                ..
            }]
        ));

        // `bound < prop` flips so it reads relative to the property (`prop > bound`).
        let m = pushdown_of("MATCH (n) WHERE 30 < n.age RETURN n");
        assert!(matches!(
            m["n"].as_slice(),
            [PushConstraint::Range {
                op: RangeOp::Gt,
                ..
            }]
        ));

        // BETWEEN as two conjunctive range constraints on the same key.
        let m = pushdown_of("MATCH (n) WHERE n.age >= 18 AND n.age <= 65 RETURN n");
        assert_eq!(
            keys_for(&m, "n"),
            vec!["age".to_string(), "age".to_string()]
        );
        assert!(m["n"]
            .iter()
            .all(|c| matches!(c, PushConstraint::Range { .. })));
    }

    #[test]
    fn pushdown_ignores_non_conjunctive_and_non_equality_terms() {
        // OR must never be pushed - narrowing on one arm would drop matches.
        assert!(pushdown_of("MATCH (n) WHERE n.a = 1 OR n.b = 2 RETURN n").is_empty());
        // A term under NOT is not a required equality.
        assert!(pushdown_of("MATCH (n) WHERE NOT n.a = 1 RETURN n").is_empty());
        // `<>` (not-equal) is neither an equality nor a range comparison.
        assert!(pushdown_of("MATCH (n) WHERE n.a <> 1 RETURN n").is_empty());
        // An IN under OR must not be pushed either.
        assert!(pushdown_of("MATCH (n) WHERE n.a IN [1] OR n.b = 2 RETURN n").is_empty());
        // A range under OR must not be pushed.
        assert!(pushdown_of("MATCH (n) WHERE n.a > 1 OR n.b < 2 RETURN n").is_empty());
        // A conjunct that IS a top-level equality is still lifted even when a
        // sibling conjunct is an OR (the OR sibling contributes nothing).
        let m = pushdown_of("MATCH (n) WHERE n.a = 1 AND (n.b = 2 OR n.c = 3) RETURN n");
        assert_eq!(keys_for(&m, "n"), vec!["a".to_string()]);
    }

    // ---- Aggregations nested inside a CASE arm (00142) -------------------

    #[test]
    fn case_generic_then_aggregation_folds_over_group() {
        let db = drevo();
        run("CREATE (:N), (:N), (:N)", &db);
        // count(*) inside a THEN folds over the (single) group of 3 rows.
        let res = run(
            "MATCH (n:N) RETURN CASE WHEN true THEN count(*) ELSE 0 END AS r",
            &db,
        );
        assert_eq!(res.rows.len(), 1);
        assert_eq!(res.rows[0][0], Value::Integer(3));
    }

    #[test]
    fn case_generic_aggregation_in_when_condition() {
        let db = drevo();
        run("CREATE (:N), (:N), (:N)", &db);
        let res = run(
            "MATCH (n:N) RETURN CASE WHEN count(*) > 2 THEN 'many' ELSE 'few' END AS r",
            &db,
        );
        assert_eq!(res.rows[0][0], Value::String("many".into()));
    }

    #[test]
    fn case_aggregation_picks_else_on_empty_group() {
        let db = drevo();
        // No N nodes exist - the pure-aggregation group is synthetic and
        // count(*) is 0, so the CASE selects the ELSE branch.
        let res = run(
            "MATCH (n:N) RETURN CASE WHEN count(*) > 0 THEN 'some' ELSE 'none' END AS r",
            &db,
        );
        assert_eq!(res.rows.len(), 1);
        assert_eq!(res.rows[0][0], Value::String("none".into()));
    }

    #[test]
    fn case_aggregation_in_else_branch() {
        let db = drevo();
        run("CREATE (:N {v: 10}), (:N {v: 20})", &db);
        let res = run(
            "MATCH (n:N) RETURN CASE WHEN false THEN 0 ELSE sum(n.v) END AS r",
            &db,
        );
        assert_eq!(res.rows[0][0], Value::Integer(30));
    }

    #[test]
    fn case_with_group_key_evaluates_aggregation_per_group() {
        let db = drevo();
        run(
            "CREATE (:T {status: 'open'}), (:T {status: 'open'}), (:T {status: 'done'})",
            &db,
        );
        // Group by status; the CASE column folds count(*) per group.
        let mut res = run(
            "MATCH (t:T) RETURN t.status AS s, \
             CASE WHEN count(*) > 1 THEN 'many' ELSE 'one' END AS label \
             ORDER BY s",
            &db,
        );
        let rows = std::mem::take(&mut res.rows);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0][0], Value::String("done".into()));
        assert_eq!(rows[0][1], Value::String("one".into()));
        assert_eq!(rows[1][0], Value::String("open".into()));
        assert_eq!(rows[1][1], Value::String("many".into()));
    }

    #[test]
    fn case_simple_form_with_aggregation_scrutinee() {
        let db = drevo();
        run("CREATE (:N), (:N)", &db);
        // Simple form: scrutinee count(*) compared by equality to WHEN values.
        let res = run(
            "MATCH (n:N) RETURN CASE count(*) WHEN 2 THEN 'pair' WHEN 1 THEN 'single' ELSE 'other' END AS r",
            &db,
        );
        assert_eq!(res.rows[0][0], Value::String("pair".into()));
    }

    #[test]
    fn case_nested_aggregation_inside_aggregation_is_rejected() {
        let db = drevo();
        // An aggregation directly nested inside another aggregation stays
        // rejected even when reached through a CASE arm, matching Neo4j.
        let e = err(
            "MATCH (n) RETURN sum(CASE WHEN true THEN count(*) ELSE 0 END) AS r",
            &db,
        );
        assert!(matches!(e, ExecError::InvalidMutation(_)), "{e:?}");
    }

    #[test]
    fn case_aggregation_in_arm_usable_in_with_filter() {
        let db = drevo();
        run(
            "CREATE (:T {status: 'open'}), (:T {status: 'open'}), (:T {status: 'done'})",
            &db,
        );
        // The CASE-with-aggregation column survives a post-aggregation WHERE.
        let res = run(
            "MATCH (t:T) \
             WITH t.status AS s, CASE WHEN count(*) > 1 THEN 'many' ELSE 'one' END AS label \
             WHERE label = 'many' RETURN s",
            &db,
        );
        assert_eq!(res.rows.len(), 1);
        assert_eq!(res.rows[0][0], Value::String("open".into()));
    }

    // ---- Scalar functions (00138) ---------------------------------------

    /// Evaluate a single scalar expression via `RETURN <expr> AS v` and
    /// return the one projected value.
    fn scalar(source: &str, db: &NativeService) -> Value {
        let res = run(source, db);
        assert_eq!(res.rows.len(), 1, "expected one row from {source:?}");
        res.rows[0][0].clone()
    }

    #[test]
    fn rand_helper_stays_in_unit_interval_and_advances() {
        // `scalar_rand` must always land in [0,1) and the thread-local state
        // must advance, so two consecutive draws (almost surely) differ.
        let mut prev = None;
        let mut distinct = 0usize;
        for _ in 0..1000 {
            match super::scalar_rand(Vec::new(), zero_span()).unwrap() {
                Value::Float(f) => {
                    assert!((0.0..1.0).contains(&f), "rand() out of [0,1): {f}");
                    if Some(f.to_bits()) != prev {
                        distinct += 1;
                    }
                    prev = Some(f.to_bits());
                }
                other => panic!("expected Float, got {other:?}"),
            }
        }
        // A stuck generator would yield `distinct == 1`; splitmix64 advances.
        assert!(distinct > 900, "rand() barely advanced: {distinct} changes");
    }

    #[test]
    fn rand_and_randomuuid_reject_arguments() {
        assert!(matches!(
            super::scalar_rand(vec![Value::Integer(1)], zero_span()),
            Err(ExecError::InvalidFunctionCall { .. })
        ));
        assert!(matches!(
            super::scalar_random_uuid(vec![Value::Integer(1)], zero_span()),
            Err(ExecError::InvalidFunctionCall { .. })
        ));
    }

    #[test]
    fn datetime_and_timestamp_are_builtins() {
        assert!(super::is_builtin_scalar_function("datetime"));
        assert!(super::is_builtin_scalar_function("timestamp"));
    }

    #[test]
    fn timestamp_and_datetime_reject_arguments() {
        assert!(matches!(
            super::scalar_timestamp(vec![Value::Integer(1)], zero_span()),
            Err(ExecError::InvalidFunctionCall { .. })
        ));
        assert!(matches!(
            super::temporal_fns::scalar_datetime(vec![Value::Integer(1)], zero_span()),
            Err(ExecError::InvalidFunctionCall { .. })
        ));
    }

    #[test]
    fn timestamp_returns_recent_epoch_millis() {
        match super::scalar_timestamp(Vec::new(), zero_span()).unwrap() {
            Value::Integer(ms) => {
                assert!(ms > 1_600_000_000_000, "expected recent epoch ms, got {ms}")
            }
            other => panic!("expected Integer, got {other:?}"),
        }
    }

    #[test]
    fn datetime_is_a_moment_whose_text_is_iso8601() {
        match super::temporal_fns::scalar_datetime(Vec::new(), zero_span()).unwrap() {
            Value::Temporal(moment) => {
                let s = moment.to_string();
                assert_eq!(s.len(), 24, "iso8601 len: {s:?}");
                assert!(s.ends_with('Z'), "{s:?}");
                assert_eq!(&s[4..5], "-");
                assert_eq!(&s[10..11], "T");
                // The text a property stores, which `now_text` also writes.
                match super::now_text() {
                    Value::String(stored) => assert_eq!(stored.len(), s.len()),
                    other => panic!("expected String, got {other:?}"),
                }
            }
            other => panic!("expected a temporal value, got {other:?}"),
        }
    }

    #[test]
    fn iso8601_utc_known_instants() {
        assert_eq!(super::iso8601_utc(0), "1970-01-01T00:00:00.000Z");
        assert_eq!(
            super::iso8601_utc(1_609_459_200_000),
            "2021-01-01T00:00:00.000Z"
        );
        assert_eq!(
            super::iso8601_utc(1_609_459_200_000 + 3_661_001),
            "2021-01-01T01:01:01.001Z"
        );
        // Leap day.
        assert_eq!(
            super::iso8601_utc(1_456_704_000_000),
            "2016-02-29T00:00:00.000Z"
        );
    }

    #[test]
    fn random_uuid_helper_emits_canonical_v4() {
        for _ in 0..256 {
            match super::scalar_random_uuid(Vec::new(), zero_span()).unwrap() {
                Value::String(s) => {
                    assert_eq!(s.len(), 36, "uuid len: {s:?}");
                    let b = s.as_bytes();
                    assert_eq!(b[14], b'4', "version nibble must be 4: {s:?}");
                    assert!(
                        matches!(b[19], b'8' | b'9' | b'a' | b'b'),
                        "variant nibble must be 8/9/a/b: {s:?}"
                    );
                    assert!(
                        s.chars()
                            .all(|c| c == '-' || c.is_ascii_hexdigit() && !c.is_ascii_uppercase()),
                        "uuid must be lowercase hex/hyphen: {s:?}"
                    );
                }
                other => panic!("expected String, got {other:?}"),
            }
        }
    }

    #[test]
    fn is_nan_helper_classifies_values() {
        // NaN floats -> true; ordinary floats, infinities, and integers -> false.
        assert_eq!(
            super::scalar_is_nan(vec![Value::Float(f64::NAN)], zero_span()).unwrap(),
            Value::Bool(true)
        );
        for v in [
            Value::Float(0.0),
            Value::Float(2.5),
            Value::Float(f64::INFINITY),
            Value::Float(f64::NEG_INFINITY),
            Value::Integer(0),
            Value::Integer(42),
        ] {
            assert_eq!(
                super::scalar_is_nan(vec![v.clone()], zero_span()).unwrap(),
                Value::Bool(false),
                "isNaN({v:?}) should be false"
            );
        }
    }

    #[test]
    fn is_nan_helper_rejects_non_numeric_and_bad_arity() {
        assert!(matches!(
            super::scalar_is_nan(vec![Value::String("x".into())], zero_span()),
            Err(ExecError::InvalidFunctionCall { .. })
        ));
        assert!(matches!(
            super::scalar_is_nan(vec![], zero_span()),
            Err(ExecError::InvalidFunctionCall { .. })
        ));
        assert!(matches!(
            super::scalar_is_nan(vec![Value::Float(1.0), Value::Float(2.0)], zero_span()),
            Err(ExecError::InvalidFunctionCall { .. })
        ));
    }

    #[test]
    fn string_case_and_trim_functions() {
        let db = drevo();
        assert_eq!(
            scalar("RETURN toLower('HeLLo') AS v", &db),
            Value::String("hello".into())
        );
        assert_eq!(
            scalar("RETURN toUpper('HeLLo') AS v", &db),
            Value::String("HELLO".into())
        );
        assert_eq!(
            scalar("RETURN trim('  hi  ') AS v", &db),
            Value::String("hi".into())
        );
        assert_eq!(
            scalar("RETURN ltrim('  hi  ') AS v", &db),
            Value::String("hi  ".into())
        );
        assert_eq!(
            scalar("RETURN rtrim('  hi  ') AS v", &db),
            Value::String("  hi".into())
        );
    }

    #[test]
    fn substring_two_and_three_arg() {
        let db = drevo();
        assert_eq!(
            scalar("RETURN substring('hello', 1) AS v", &db),
            Value::String("ello".into())
        );
        assert_eq!(
            scalar("RETURN substring('hello', 1, 3) AS v", &db),
            Value::String("ell".into())
        );
        // start past the end yields the empty string, length over-runs clamp.
        assert_eq!(
            scalar("RETURN substring('hi', 9) AS v", &db),
            Value::String("".into())
        );
        assert_eq!(
            scalar("RETURN substring('hi', 1, 99) AS v", &db),
            Value::String("i".into())
        );
    }

    #[test]
    fn substring_negative_start_is_error() {
        let db = drevo();
        let e = err("RETURN substring('hi', -1) AS v", &db);
        assert!(matches!(e, ExecError::InvalidFunctionCall { .. }), "{e:?}");
    }

    #[test]
    fn replace_split_left_right_reverse() {
        let db = drevo();
        assert_eq!(
            scalar("RETURN replace('a.b.c', '.', '-') AS v", &db),
            Value::String("a-b-c".into())
        );
        // empty search leaves the string unchanged.
        assert_eq!(
            scalar("RETURN replace('abc', '', 'X') AS v", &db),
            Value::String("abc".into())
        );
        assert_eq!(
            scalar("RETURN split('a,b,c', ',') AS v", &db),
            Value::List(vec![
                Value::String("a".into()),
                Value::String("b".into()),
                Value::String("c".into())
            ])
        );
        assert_eq!(
            scalar("RETURN left('hello', 2) AS v", &db),
            Value::String("he".into())
        );
        assert_eq!(
            scalar("RETURN right('hello', 2) AS v", &db),
            Value::String("lo".into())
        );
        assert_eq!(
            scalar("RETURN reverse('abc') AS v", &db),
            Value::String("cba".into())
        );
        assert_eq!(
            scalar("RETURN reverse([1, 2, 3]) AS v", &db),
            Value::List(vec![
                Value::Integer(3),
                Value::Integer(2),
                Value::Integer(1)
            ])
        );
    }

    #[test]
    fn tostring_renders_each_scalar_type() {
        let db = drevo();
        assert_eq!(
            scalar("RETURN toString(42) AS v", &db),
            Value::String("42".into())
        );
        assert_eq!(
            scalar("RETURN toString(true) AS v", &db),
            Value::String("true".into())
        );
        // an integral float keeps a trailing .0
        assert_eq!(
            scalar("RETURN toString(2.0) AS v", &db),
            Value::String("2.0".into())
        );
        assert_eq!(
            scalar("RETURN toString(1.5) AS v", &db),
            Value::String("1.5".into())
        );
    }

    #[test]
    fn numeric_functions_preserve_or_widen_type() {
        let db = drevo();
        // abs preserves Integer vs Float.
        assert_eq!(scalar("RETURN abs(-3) AS v", &db), Value::Integer(3));
        assert_eq!(scalar("RETURN abs(-2.5) AS v", &db), Value::Float(2.5));
        // ceil / floor / round / sqrt widen to Float.
        assert_eq!(scalar("RETURN ceil(1.1) AS v", &db), Value::Float(2.0));
        assert_eq!(scalar("RETURN floor(1.9) AS v", &db), Value::Float(1.0));
        assert_eq!(scalar("RETURN round(1.5) AS v", &db), Value::Float(2.0));
        assert_eq!(scalar("RETURN sqrt(9) AS v", &db), Value::Float(3.0));
        // sign returns an Integer in {-1, 0, 1}.
        assert_eq!(scalar("RETURN sign(-7) AS v", &db), Value::Integer(-1));
        assert_eq!(scalar("RETURN sign(0) AS v", &db), Value::Integer(0));
        assert_eq!(scalar("RETURN sign(7) AS v", &db), Value::Integer(1));
    }

    #[test]
    fn to_integer_float_boolean_conversions() {
        let db = drevo();
        assert_eq!(
            scalar("RETURN toInteger('42') AS v", &db),
            Value::Integer(42)
        );
        assert_eq!(scalar("RETURN toInteger(3.9) AS v", &db), Value::Integer(3));
        // unparseable string => NULL, never an error.
        assert_eq!(scalar("RETURN toInteger('abc') AS v", &db), Value::Null);
        assert_eq!(scalar("RETURN toFloat('1.5') AS v", &db), Value::Float(1.5));
        assert_eq!(scalar("RETURN toFloat(2) AS v", &db), Value::Float(2.0));
        assert_eq!(scalar("RETURN toFloat('x') AS v", &db), Value::Null);
        assert_eq!(
            scalar("RETURN toBoolean('TRUE') AS v", &db),
            Value::Bool(true)
        );
        assert_eq!(scalar("RETURN toBoolean(0) AS v", &db), Value::Bool(false));
        assert_eq!(scalar("RETURN toBoolean('maybe') AS v", &db), Value::Null);
    }

    #[test]
    fn list_value_conversions_are_elementwise_and_lenient() {
        let db = drevo();
        // Each element converts via the scalar rules; unconvertible elements
        // (and NULL elements) become NULL while preserving list length.
        assert_eq!(
            scalar(
                r#"RETURN toIntegerList([1, 2.9, "3", "x", null]) AS v"#,
                &db
            ),
            Value::List(vec![
                Value::Integer(1),
                Value::Integer(2),
                Value::Integer(3),
                Value::Null,
                Value::Null,
            ])
        );
        assert_eq!(
            scalar(r#"RETURN toFloatList([1, "2.5", true]) AS v"#, &db),
            Value::List(vec![Value::Float(1.0), Value::Float(2.5), Value::Null])
        );
        assert_eq!(
            scalar(r#"RETURN toBooleanList(["true", 0, "no"]) AS v"#, &db),
            Value::List(vec![Value::Bool(true), Value::Bool(false), Value::Null])
        );
        assert_eq!(
            scalar(r#"RETURN toStringList([1, 2.5, [3]]) AS v"#, &db),
            Value::List(vec![
                Value::String("1".into()),
                Value::String("2.5".into()),
                Value::Null,
            ])
        );
        // NULL argument => NULL; non-list argument => recoverable error.
        assert_eq!(scalar("RETURN toIntegerList(null) AS v", &db), Value::Null);
        match err("RETURN toFloatList(42) AS v", &db) {
            ExecError::InvalidFunctionCall { .. } => {}
            other => panic!("expected InvalidFunctionCall, got {other:?}"),
        }
    }

    #[test]
    fn or_null_conversions_are_fully_lenient() {
        let db = drevo();
        // Happy paths mirror the strict scalar conversions.
        assert_eq!(
            scalar("RETURN toIntegerOrNull('42') AS v", &db),
            Value::Integer(42)
        );
        assert_eq!(
            scalar("RETURN toFloatOrNull(2) AS v", &db),
            Value::Float(2.0)
        );
        assert_eq!(
            scalar("RETURN toBooleanOrNull('TRUE') AS v", &db),
            Value::Bool(true)
        );
        assert_eq!(
            scalar("RETURN toStringOrNull(42) AS v", &db),
            Value::String("42".into())
        );
        // Unconvertible inputs yield NULL, never an error - including the cases
        // where the strict scalar `toString` would error (a List / Map).
        assert_eq!(
            scalar("RETURN toIntegerOrNull('abc') AS v", &db),
            Value::Null
        );
        assert_eq!(scalar("RETURN toFloatOrNull('x') AS v", &db), Value::Null);
        assert_eq!(
            scalar("RETURN toBooleanOrNull('maybe') AS v", &db),
            Value::Null
        );
        assert_eq!(
            scalar("RETURN toStringOrNull([1, 2]) AS v", &db),
            Value::Null
        );
        // NULL argument propagates to NULL.
        assert_eq!(
            scalar("RETURN toIntegerOrNull(null) AS v", &db),
            Value::Null
        );
        // Wrong arity is still a recoverable error.
        match err("RETURN toStringOrNull(1, 2) AS v", &db) {
            ExecError::InvalidFunctionCall { .. } => {}
            other => panic!("expected InvalidFunctionCall, got {other:?}"),
        }
    }

    #[test]
    fn is_empty_over_the_three_container_types() {
        let db = drevo();
        // Empty containers => true; non-empty => false; across String/List/Map.
        assert_eq!(scalar("RETURN isEmpty('') AS v", &db), Value::Bool(true));
        assert_eq!(scalar("RETURN isEmpty('x') AS v", &db), Value::Bool(false));
        assert_eq!(scalar("RETURN isEmpty([]) AS v", &db), Value::Bool(true));
        assert_eq!(scalar("RETURN isEmpty([1]) AS v", &db), Value::Bool(false));
        assert_eq!(scalar("RETURN isEmpty({}) AS v", &db), Value::Bool(true));
        assert_eq!(
            scalar("RETURN isEmpty({a: 1}) AS v", &db),
            Value::Bool(false)
        );
        // NULL argument propagates to NULL.
        assert_eq!(scalar("RETURN isEmpty(null) AS v", &db), Value::Null);
        // A non-container argument is a recoverable error, as is wrong arity.
        match err("RETURN isEmpty(5) AS v", &db) {
            ExecError::InvalidFunctionCall { .. } => {}
            other => panic!("expected InvalidFunctionCall, got {other:?}"),
        }
        match err("RETURN isEmpty('a', 'b') AS v", &db) {
            ExecError::InvalidFunctionCall { .. } => {}
            other => panic!("expected InvalidFunctionCall, got {other:?}"),
        }
    }

    #[test]
    fn round_decimal_unit_modes_and_precision() {
        use super::{round_decimal, RoundingMode};
        // Decimal-faithful HALF_UP at a precision the binary float can't hold
        // exactly: a naive `(x * 100).round() / 100` would yield 1.25.
        assert!((round_decimal(1.255, 2, RoundingMode::HalfUp) - 1.26).abs() < 1e-9);
        // Each mode breaking the same 1.25 tie at 1 decimal place.
        assert!((round_decimal(1.25, 1, RoundingMode::HalfDown) - 1.2).abs() < 1e-9);
        assert!((round_decimal(2.5, 0, RoundingMode::HalfEven) - 2.0).abs() < 1e-9);
        assert!((round_decimal(3.5, 0, RoundingMode::HalfEven) - 4.0).abs() < 1e-9);
        // Directed modes ignore the remainder's magnitude.
        assert!((round_decimal(1.21, 1, RoundingMode::Up) - 1.3).abs() < 1e-9);
        assert!((round_decimal(1.29, 1, RoundingMode::Down) - 1.2).abs() < 1e-9);
        assert!((round_decimal(-1.21, 1, RoundingMode::Floor) - -1.3).abs() < 1e-9);
        assert!((round_decimal(-1.29, 1, RoundingMode::Ceiling) - -1.2).abs() < 1e-9);
        // Negative precision rounds to the left of the point; carry can grow the
        // digit string (9.99 → 10.0).
        assert!((round_decimal(1234.5, -2, RoundingMode::HalfUp) - 1200.0).abs() < 1e-9);
        assert!((round_decimal(9.99, 1, RoundingMode::Up) - 10.0).abs() < 1e-9);
        // Non-finite values pass through untouched.
        assert!(round_decimal(f64::NAN, 2, RoundingMode::HalfUp).is_nan());
        assert!(round_decimal(f64::INFINITY, 2, RoundingMode::HalfUp).is_infinite());
    }

    #[test]
    fn round_mode_keyword_parsing_is_case_insensitive() {
        use super::RoundingMode;
        assert!(RoundingMode::from_name("half_even").is_some());
        assert!(RoundingMode::from_name("CEILING").is_some());
        assert!(RoundingMode::from_name("Floor").is_some());
        assert!(RoundingMode::from_name("sideways").is_none());
    }

    #[test]
    fn size_length_head_last_tail() {
        let db = drevo();
        assert_eq!(
            scalar("RETURN size([1, 2, 3]) AS v", &db),
            Value::Integer(3)
        );
        assert_eq!(scalar("RETURN size('hello') AS v", &db), Value::Integer(5));
        assert_eq!(
            scalar("RETURN length('hello') AS v", &db),
            Value::Integer(5)
        );
        assert_eq!(
            scalar("RETURN head([7, 8, 9]) AS v", &db),
            Value::Integer(7)
        );
        assert_eq!(
            scalar("RETURN last([7, 8, 9]) AS v", &db),
            Value::Integer(9)
        );
        assert_eq!(scalar("RETURN head([]) AS v", &db), Value::Null);
        assert_eq!(
            scalar("RETURN tail([7, 8, 9]) AS v", &db),
            Value::List(vec![Value::Integer(8), Value::Integer(9)])
        );
        assert_eq!(scalar("RETURN tail([]) AS v", &db), Value::List(vec![]));
    }

    #[test]
    fn range_inclusive_with_step() {
        let db = drevo();
        assert_eq!(
            scalar("RETURN range(1, 4) AS v", &db),
            Value::List(vec![
                Value::Integer(1),
                Value::Integer(2),
                Value::Integer(3),
                Value::Integer(4)
            ])
        );
        assert_eq!(
            scalar("RETURN range(0, 10, 5) AS v", &db),
            Value::List(vec![
                Value::Integer(0),
                Value::Integer(5),
                Value::Integer(10)
            ])
        );
        // descending range with a negative step.
        assert_eq!(
            scalar("RETURN range(3, 1, -1) AS v", &db),
            Value::List(vec![
                Value::Integer(3),
                Value::Integer(2),
                Value::Integer(1)
            ])
        );
        // step pointing away from end yields the empty list.
        assert_eq!(
            scalar("RETURN range(1, 5, -1) AS v", &db),
            Value::List(vec![])
        );
    }

    #[test]
    fn range_zero_step_is_error() {
        let db = drevo();
        let e = err("RETURN range(1, 5, 0) AS v", &db);
        assert!(matches!(e, ExecError::InvalidFunctionCall { .. }), "{e:?}");
    }

    #[test]
    fn coalesce_returns_first_non_null() {
        let db = drevo();
        assert_eq!(
            scalar("RETURN coalesce(null, null, 'third') AS v", &db),
            Value::String("third".into())
        );
        assert_eq!(scalar("RETURN coalesce(1, 2) AS v", &db), Value::Integer(1));
        // all-null => NULL (not an error).
        assert_eq!(scalar("RETURN coalesce(null, null) AS v", &db), Value::Null);
    }

    #[test]
    fn null_propagates_through_scalar_functions() {
        let db = drevo();
        assert_eq!(scalar("RETURN toUpper(null) AS v", &db), Value::Null);
        assert_eq!(scalar("RETURN size(null) AS v", &db), Value::Null);
        assert_eq!(scalar("RETURN abs(null) AS v", &db), Value::Null);
        assert_eq!(scalar("RETURN substring(null, 0) AS v", &db), Value::Null);
        assert_eq!(scalar("RETURN head(null) AS v", &db), Value::Null);
    }

    #[test]
    fn graph_scalar_functions_over_node_and_relationship() {
        let db = drevo();
        run(
            "CREATE (:Person {name: 'Ada', age: 36})-[:KNOWS {since: 2020}]->(:Person {name: 'Bo'})",
            &db,
        );
        // keys() over a node - sorted property names. The placeholder title
        // synthesised for an untitled node is hidden (see `node_to_value`),
        // so only the user-supplied `name` / `age` appear, as in Neo4j.
        assert_eq!(
            scalar("MATCH (n:Person {name: 'Ada'}) RETURN keys(n) AS v", &db),
            Value::List(vec![
                Value::String("age".into()),
                Value::String("name".into())
            ])
        );
        // labels() over a node.
        assert_eq!(
            scalar("MATCH (n:Person {name: 'Ada'}) RETURN labels(n) AS v", &db),
            Value::List(vec![Value::String("Person".into())])
        );
        // type() over a relationship. The path head must be a named node -
        // the executor looks up each segment's predecessor by variable.
        assert_eq!(
            scalar(
                "MATCH (a:Person)-[r:KNOWS]->(b:Person) RETURN type(r) AS v",
                &db
            ),
            Value::String("KNOWS".into())
        );
        // properties() over a relationship returns its property map.
        let props = scalar(
            "MATCH (a:Person)-[r:KNOWS]->(b:Person) RETURN properties(r) AS v",
            &db,
        );
        match props {
            Value::Map(m) => assert_eq!(m.get("since"), Some(&Value::Integer(2020))),
            other => panic!("expected Map, got {other:?}"),
        }
    }

    #[test]
    fn id_returns_node_storage_id() {
        let db = drevo();
        run("CREATE (:Doc {title: 'only'})", &db);
        // id() is an Integer >= 0; equal to the stored node id.
        let v = scalar("MATCH (n:Doc) RETURN id(n) AS v", &db);
        assert!(matches!(v, Value::Integer(_)), "{v:?}");
    }

    #[test]
    fn scalar_function_wrong_type_is_invalid_call() {
        let db = drevo();
        // size() of an Integer is a type error, not Unsupported.
        let e = err("RETURN size(5) AS v", &db);
        assert!(matches!(e, ExecError::InvalidFunctionCall { .. }), "{e:?}");
        // labels() of a non-node.
        let e2 = err("RETURN labels('x') AS v", &db);
        assert!(
            matches!(e2, ExecError::InvalidFunctionCall { .. }),
            "{e2:?}"
        );
    }

    #[test]
    fn scalar_functions_compose_and_nest() {
        let db = drevo();
        run("CREATE (:Person {name: '  Ada Lovelace  '})", &db);
        // size(split(trim(toUpper(...)), ' ')) == number of words.
        assert_eq!(
            scalar(
                "MATCH (n:Person) RETURN size(split(trim(toUpper(n.name)), ' ')) AS v",
                &db
            ),
            Value::Integer(2)
        );
    }

    #[test]
    fn scalar_function_alongside_aggregation_groups_by_it() {
        let db = drevo();
        run("CREATE (:Tag {label: 'urgent'})", &db);
        run("CREATE (:Tag {label: 'URGENT'})", &db);
        run("CREATE (:Tag {label: 'later'})", &db);
        // toLower(label) becomes the grouping key; count per group.
        let res = run(
            "MATCH (t:Tag) RETURN toLower(t.label) AS k, count(*) AS c ORDER BY k",
            &db,
        );
        assert_eq!(
            res.rows,
            vec![
                vec![Value::String("later".into()), Value::Integer(1)],
                vec![Value::String("urgent".into()), Value::Integer(2)],
            ]
        );
    }

    // ---- Trigonometric / logarithmic functions (00156) -------------------

    /// Pull the `f64` out of a scalar `Float` projection.
    fn scalar_float(source: &str, db: &NativeService) -> f64 {
        match scalar(source, db) {
            Value::Float(f) => f,
            other => panic!("expected Float from {source:?}, got {other:?}"),
        }
    }

    #[test]
    fn math_constants_and_one_arg_folds() {
        let db = drevo();
        assert!((scalar_float("RETURN pi() AS v", &db) - std::f64::consts::PI).abs() < 1e-12);
        assert!((scalar_float("RETURN e() AS v", &db) - std::f64::consts::E).abs() < 1e-12);
        // exp/log are inverses; integer args widen to Float.
        assert!((scalar_float("RETURN exp(0) AS v", &db) - 1.0).abs() < 1e-12);
        assert!((scalar_float("RETURN log10(1000) AS v", &db) - 3.0).abs() < 1e-9);
        assert!((scalar_float("RETURN sin(0) AS v", &db)).abs() < 1e-12);
        assert!((scalar_float("RETURN cos(0) AS v", &db) - 1.0).abs() < 1e-12);
        assert!((scalar_float("RETURN cot(pi() / 4) AS v", &db) - 1.0).abs() < 1e-9);
        assert!((scalar_float("RETURN degrees(pi()) AS v", &db) - 180.0).abs() < 1e-9);
        assert!((scalar_float("RETURN haversin(pi()) AS v", &db) - 1.0).abs() < 1e-12);
    }

    #[test]
    fn atan2_takes_two_arguments() {
        let db = drevo();
        assert!(
            (scalar_float("RETURN atan2(1, 1) AS v", &db) - std::f64::consts::FRAC_PI_4).abs()
                < 1e-12
        );
    }

    #[test]
    fn math_domain_edges_are_floats_not_errors() {
        let db = drevo();
        // log of a negative / asin out of range are NaN, never an error.
        assert!(scalar_float("RETURN log(-1) AS v", &db).is_nan());
        assert!(scalar_float("RETURN asin(2) AS v", &db).is_nan());
    }

    #[test]
    fn math_function_null_argument_propagates() {
        let db = drevo();
        assert_eq!(scalar("RETURN sin(null) AS v", &db), Value::Null);
        assert_eq!(scalar("RETURN atan2(null, 1) AS v", &db), Value::Null);
    }

    #[test]
    fn math_function_non_numeric_is_invalid_call() {
        let db = drevo();
        let e = err("RETURN cos('x') AS v", &db);
        assert!(matches!(e, ExecError::InvalidFunctionCall { .. }), "{e:?}");
        let e2 = err("RETURN atan2(1, 's') AS v", &db);
        assert!(
            matches!(e2, ExecError::InvalidFunctionCall { .. }),
            "{e2:?}"
        );
    }

    #[test]
    fn math_function_wrong_arity_is_invalid_call() {
        let db = drevo();
        // pi/e take zero args; sin one; atan2 two.
        let e = err("RETURN pi(1) AS v", &db);
        assert!(matches!(e, ExecError::InvalidFunctionCall { .. }), "{e:?}");
        let e2 = err("RETURN atan2(1) AS v", &db);
        assert!(
            matches!(e2, ExecError::InvalidFunctionCall { .. }),
            "{e2:?}"
        );
    }

    // ---- List / map indexing & slicing (00139) ----------------------------

    fn list(values: &[i64]) -> Value {
        Value::List(values.iter().map(|i| Value::Integer(*i)).collect())
    }

    #[test]
    fn list_element_zero_based_and_negative() {
        let xs = vec![Value::Integer(10), Value::Integer(20), Value::Integer(30)];
        assert_eq!(list_element(&xs, 0), Value::Integer(10));
        assert_eq!(list_element(&xs, 2), Value::Integer(30));
        // Negative counts from the end.
        assert_eq!(list_element(&xs, -1), Value::Integer(30));
        assert_eq!(list_element(&xs, -3), Value::Integer(10));
    }

    #[test]
    fn list_element_out_of_range_is_null() {
        let xs = vec![Value::Integer(1), Value::Integer(2)];
        assert_eq!(list_element(&xs, 2), Value::Null);
        assert_eq!(list_element(&xs, 99), Value::Null);
        assert_eq!(list_element(&xs, -3), Value::Null);
        assert_eq!(list_element(&[], 0), Value::Null);
    }

    #[test]
    fn eval_index_propagates_null() {
        let span = zero_span();
        assert_eq!(
            eval_index(Value::Null, Value::Integer(0), span).unwrap(),
            Value::Null
        );
        assert_eq!(
            eval_index(list(&[1, 2, 3]), Value::Null, span).unwrap(),
            Value::Null
        );
    }

    #[test]
    fn eval_index_non_integer_list_index_is_type_error() {
        let span = zero_span();
        let e = eval_index(list(&[1, 2, 3]), Value::String("x".into()), span).unwrap_err();
        assert!(matches!(e, ExecError::TypeMismatch { .. }), "{e:?}");
    }

    #[test]
    fn eval_index_map_by_string_key() {
        let span = zero_span();
        let mut m = BTreeMap::new();
        m.insert("a".to_string(), Value::Integer(1));
        let map = Value::Map(m);
        assert_eq!(
            eval_index(map.clone(), Value::String("a".into()), span).unwrap(),
            Value::Integer(1)
        );
        // Absent key -> NULL (no error).
        assert_eq!(
            eval_index(map, Value::String("missing".into()), span).unwrap(),
            Value::Null
        );
    }

    #[test]
    fn eval_index_map_by_non_string_key_is_type_error() {
        let span = zero_span();
        let mut m = BTreeMap::new();
        m.insert("a".to_string(), Value::Integer(1));
        let e = eval_index(Value::Map(m), Value::Integer(0), span).unwrap_err();
        assert!(matches!(e, ExecError::TypeMismatch { .. }), "{e:?}");
    }

    #[test]
    fn eval_index_scalar_base_is_type_error() {
        let span = zero_span();
        let e = eval_index(Value::Integer(7), Value::Integer(0), span).unwrap_err();
        assert!(matches!(e, ExecError::TypeMismatch { .. }), "{e:?}");
    }

    #[test]
    fn clamp_slice_bound_normalises_and_clamps() {
        assert_eq!(clamp_slice_bound(0, 5), 0);
        assert_eq!(clamp_slice_bound(3, 5), 3);
        assert_eq!(clamp_slice_bound(10, 5), 5); // past the end clamps to len
        assert_eq!(clamp_slice_bound(-1, 5), 4); // negative counts from end
        assert_eq!(clamp_slice_bound(-100, 5), 0); // far negative clamps to 0
    }

    #[test]
    fn eval_slice_basic_inclusive_exclusive() {
        let span = zero_span();
        let v = eval_slice(
            list(&[1, 2, 3, 4, 5]),
            Some(Value::Integer(1)),
            Some(Value::Integer(3)),
            span,
        )
        .unwrap();
        assert_eq!(v, list(&[2, 3]));
    }

    #[test]
    fn eval_slice_open_bounds() {
        let span = zero_span();
        // [..2]
        assert_eq!(
            eval_slice(list(&[1, 2, 3, 4]), None, Some(Value::Integer(2)), span).unwrap(),
            list(&[1, 2])
        );
        // [2..]
        assert_eq!(
            eval_slice(list(&[1, 2, 3, 4]), Some(Value::Integer(2)), None, span).unwrap(),
            list(&[3, 4])
        );
        // [..] is the whole list
        assert_eq!(
            eval_slice(list(&[1, 2, 3, 4]), None, None, span).unwrap(),
            list(&[1, 2, 3, 4])
        );
    }

    #[test]
    fn eval_slice_negative_and_clamped_bounds() {
        let span = zero_span();
        // [-3..-1] -> elements 3,4
        assert_eq!(
            eval_slice(
                list(&[1, 2, 3, 4, 5]),
                Some(Value::Integer(-3)),
                Some(Value::Integer(-1)),
                span
            )
            .unwrap(),
            list(&[3, 4])
        );
        // Out-of-range bounds clamp rather than panic.
        assert_eq!(
            eval_slice(
                list(&[1, 2, 3]),
                Some(Value::Integer(-100)),
                Some(Value::Integer(100)),
                span
            )
            .unwrap(),
            list(&[1, 2, 3])
        );
    }

    #[test]
    fn eval_slice_empty_when_from_ge_to() {
        let span = zero_span();
        assert_eq!(
            eval_slice(
                list(&[1, 2, 3]),
                Some(Value::Integer(2)),
                Some(Value::Integer(2)),
                span
            )
            .unwrap(),
            Value::List(Vec::new())
        );
        assert_eq!(
            eval_slice(
                list(&[1, 2, 3]),
                Some(Value::Integer(3)),
                Some(Value::Integer(1)),
                span
            )
            .unwrap(),
            Value::List(Vec::new())
        );
    }

    #[test]
    fn eval_slice_null_base_or_bound_is_null() {
        let span = zero_span();
        assert_eq!(
            eval_slice(Value::Null, None, None, span).unwrap(),
            Value::Null
        );
        assert_eq!(
            eval_slice(list(&[1, 2, 3]), Some(Value::Null), None, span).unwrap(),
            Value::Null
        );
        assert_eq!(
            eval_slice(list(&[1, 2, 3]), None, Some(Value::Null), span).unwrap(),
            Value::Null
        );
    }

    #[test]
    fn eval_slice_non_list_base_is_type_error() {
        let span = zero_span();
        let e = eval_slice(Value::Integer(5), None, None, span).unwrap_err();
        assert!(matches!(e, ExecError::TypeMismatch { .. }), "{e:?}");
    }

    #[test]
    fn eval_slice_non_integer_bound_is_type_error() {
        let span = zero_span();
        let e = eval_slice(
            list(&[1, 2, 3]),
            Some(Value::String("x".into())),
            None,
            span,
        )
        .unwrap_err();
        assert!(matches!(e, ExecError::TypeMismatch { .. }), "{e:?}");
    }

    #[test]
    fn index_literal_list_through_return() {
        let db = drevo();
        let res = run("RETURN [10, 20, 30][1] AS x", &db);
        assert_eq!(res.rows[0][0], Value::Integer(20));
    }

    #[test]
    fn index_property_list_with_parameter() {
        let db = drevo();
        run("CREATE (:Doc {title: 'd', tags: ['a', 'b', 'c']})", &db);
        let mut params = HashMap::new();
        params.insert("i".to_string(), Value::Integer(2));
        let res = run_with_params("MATCH (d:Doc) RETURN d.tags[$i] AS t", &db, params);
        assert_eq!(res.rows[0][0], Value::String("c".into()));
    }

    #[test]
    fn slice_property_list_through_return() {
        let db = drevo();
        run(
            "CREATE (:Doc {title: 'd', tags: ['a', 'b', 'c', 'd']})",
            &db,
        );
        let res = run("MATCH (d:Doc) RETURN d.tags[1..3] AS t", &db);
        assert_eq!(
            res.rows[0][0],
            Value::List(vec![Value::String("b".into()), Value::String("c".into())])
        );
    }

    #[test]
    fn index_in_where_filters_rows() {
        let db = drevo();
        run("CREATE (:Doc {title: 'keep', tags: ['x', 'y']})", &db);
        run("CREATE (:Doc {title: 'drop', tags: ['z', 'y']})", &db);
        let res = run(
            "MATCH (d:Doc) WHERE d.tags[0] = 'x' RETURN d.title AS title",
            &db,
        );
        assert_eq!(res.rows, vec![vec![Value::String("keep".into())]]);
    }

    // ---- Named paths (`00141`) -------------------------------------------

    fn single_path(res: &ExecResult) -> Arc<PathValue> {
        assert_eq!(res.rows.len(), 1, "expected one row");
        match &res.rows[0][0] {
            Value::Path(p) => p.clone(),
            other => panic!("expected a Path, got {other:?}"),
        }
    }

    #[test]
    fn named_path_is_a_path_value_with_correct_arity() {
        let db = drevo();
        run("CREATE (:A {title: 'x'})-[:R]->(:B {title: 'y'})", &db);
        let res = run("MATCH p = (:A)-[:R]->(:B) RETURN p", &db);
        let p = single_path(&res);
        assert_eq!(p.nodes.len(), 2);
        assert_eq!(p.relationships.len(), 1);
        assert_eq!(p.length(), 1);
        // The node/relationship endpoints are internally consistent.
        assert_eq!(p.relationships[0].from_id, p.nodes[0].id);
        assert_eq!(p.relationships[0].to_id, p.nodes[1].id);
    }

    #[test]
    fn named_path_type_name_is_path() {
        let db = drevo();
        run("CREATE (:A {title: 'x'})-[:R]->(:B {title: 'y'})", &db);
        let res = run("MATCH p = (:A)-[:R]->(:B) RETURN p", &db);
        assert_eq!(res.rows[0][0].type_name(), "Path");
    }

    #[test]
    fn length_of_named_path_counts_relationships() {
        let db = drevo();
        run(
            "CREATE (a:N {title: 'a'})-[:R]->(b:N {title: 'b'})-[:R]->(c:N {title: 'c'})",
            &db,
        );
        let res = run(
            "MATCH p = (:N)-[:R]->(:N)-[:R]->(:N) RETURN length(p) AS len",
            &db,
        );
        assert_eq!(res.rows[0][0], Value::Integer(2));
    }

    #[test]
    fn nodes_and_relationships_functions_return_lists() {
        let db = drevo();
        run("CREATE (a:N {title: 'a'})-[:R]->(b:N {title: 'b'})", &db);
        let res = run(
            "MATCH p = (:N)-[:R]->(:N) RETURN nodes(p) AS ns, relationships(p) AS rs",
            &db,
        );
        match (&res.rows[0][0], &res.rows[0][1]) {
            (Value::List(ns), Value::List(rs)) => {
                assert_eq!(ns.len(), 2);
                assert_eq!(rs.len(), 1);
                assert!(matches!(ns[0], Value::Node(_)));
                assert!(matches!(rs[0], Value::Relationship(_)));
            }
            other => panic!("expected two Lists, got {other:?}"),
        }
    }

    #[test]
    fn create_named_path_binds_and_persists() {
        let db = drevo();
        let res = run(
            "CREATE p = (:Step {title: 'a'})-[:THEN]->(:Step {title: 'b'}) RETURN length(p) AS len",
            &db,
        );
        assert_eq!(res.rows[0][0], Value::Integer(1));
        assert_eq!(res.stats.nodes_created, 2);
        assert_eq!(res.stats.relationships_created, 1);
    }

    #[test]
    fn path_functions_return_null_on_null() {
        let db = drevo();
        let res = run(
            "RETURN nodes(NULL) AS a, relationships(NULL) AS b, length(NULL) AS c",
            &db,
        );
        assert_eq!(res.rows[0], vec![Value::Null, Value::Null, Value::Null]);
    }

    #[test]
    fn nodes_of_scalar_is_invalid_call() {
        let db = drevo();
        let e = err("RETURN nodes(1)", &db);
        assert!(matches!(e, ExecError::InvalidFunctionCall { .. }), "{e:?}");
    }

    #[test]
    fn two_paths_are_equal_when_same_relationships() {
        // Path equality fixes DISTINCT collapsing of identical paths.
        let a = Value::Path(Arc::new(PathValue {
            nodes: vec![
                Arc::new(NodeValue {
                    id: 1,
                    uuid: [0; 16],
                    labels: vec![],
                    properties: BTreeMap::new(),
                }),
                Arc::new(NodeValue {
                    id: 2,
                    uuid: [0; 16],
                    labels: vec![],
                    properties: BTreeMap::new(),
                }),
            ],
            relationships: vec![Arc::new(RelationshipValue {
                id: 9,
                uuid: [0; 16],
                from_id: 1,
                to_id: 2,
                kind: "R".into(),
                properties: BTreeMap::new(),
            })],
        }));
        let b = a.clone();
        assert_eq!(a, b);
    }

    // ---- list predicate functions (all/any/none/single) -------------------

    #[test]
    fn list_predicate_all_true_when_every_element_satisfies() {
        let db = drevo();
        assert_eq!(
            scalar("RETURN all(x IN [1, 2, 3] WHERE x > 0)", &db),
            Value::Bool(true)
        );
    }

    #[test]
    fn list_predicate_all_false_when_one_element_fails() {
        let db = drevo();
        assert_eq!(
            scalar("RETURN all(x IN [1, 2, -3] WHERE x > 0)", &db),
            Value::Bool(false)
        );
    }

    #[test]
    fn list_predicate_any_true_when_some_element_satisfies() {
        let db = drevo();
        assert_eq!(
            scalar("RETURN any(x IN [-1, -2, 3] WHERE x > 0)", &db),
            Value::Bool(true)
        );
    }

    #[test]
    fn list_predicate_any_false_when_no_element_satisfies() {
        let db = drevo();
        assert_eq!(
            scalar("RETURN any(x IN [-1, -2, -3] WHERE x > 0)", &db),
            Value::Bool(false)
        );
    }

    #[test]
    fn list_predicate_none_true_when_no_element_satisfies() {
        let db = drevo();
        assert_eq!(
            scalar("RETURN none(x IN [-1, -2, -3] WHERE x > 0)", &db),
            Value::Bool(true)
        );
        assert_eq!(
            scalar("RETURN none(x IN [-1, 2, -3] WHERE x > 0)", &db),
            Value::Bool(false)
        );
    }

    #[test]
    fn list_predicate_single_true_only_for_exactly_one_match() {
        let db = drevo();
        assert_eq!(
            scalar("RETURN single(x IN [-1, 2, -3] WHERE x > 0)", &db),
            Value::Bool(true)
        );
        assert_eq!(
            scalar("RETURN single(x IN [-1, 2, 3] WHERE x > 0)", &db),
            Value::Bool(false)
        );
        assert_eq!(
            scalar("RETURN single(x IN [-1, -2, -3] WHERE x > 0)", &db),
            Value::Bool(false)
        );
    }

    #[test]
    fn list_predicate_empty_list_uses_identity_values() {
        let db = drevo();
        assert_eq!(
            scalar("RETURN all(x IN [] WHERE x > 0)", &db),
            Value::Bool(true)
        );
        assert_eq!(
            scalar("RETURN any(x IN [] WHERE x > 0)", &db),
            Value::Bool(false)
        );
        assert_eq!(
            scalar("RETURN none(x IN [] WHERE x > 0)", &db),
            Value::Bool(true)
        );
        assert_eq!(
            scalar("RETURN single(x IN [] WHERE x > 0)", &db),
            Value::Bool(false)
        );
    }

    #[test]
    fn list_predicate_null_list_propagates_null() {
        let db = drevo();
        for kw in ["all", "any", "none", "single"] {
            assert_eq!(
                scalar(&format!("RETURN {kw}(x IN null WHERE x > 0)"), &db),
                Value::Null,
                "{kw} over a null list should be null"
            );
        }
    }

    #[test]
    fn list_predicate_three_valued_logic_with_null_element() {
        let db = drevo();
        // No false, but an unknown → all is unknown.
        assert_eq!(
            scalar("RETURN all(x IN [1, null, 3] WHERE x > 0)", &db),
            Value::Null
        );
        // No true, but an unknown → any is unknown.
        assert_eq!(
            scalar("RETURN any(x IN [-1, null, -3] WHERE x > 0)", &db),
            Value::Null
        );
        // none is the negation of any.
        assert_eq!(
            scalar("RETURN none(x IN [-1, null, -3] WHERE x > 0)", &db),
            Value::Null
        );
        // A definite false short-circuits all regardless of the unknown.
        assert_eq!(
            scalar("RETURN all(x IN [1, null, -3] WHERE x > 0)", &db),
            Value::Bool(false)
        );
        // A definite true short-circuits any regardless of the unknown.
        assert_eq!(
            scalar("RETURN any(x IN [-1, null, 3] WHERE x > 0)", &db),
            Value::Bool(true)
        );
    }

    #[test]
    fn list_predicate_single_is_null_when_unknown_could_tip_the_count() {
        let db = drevo();
        // Exactly one true so far, but an unknown could make it two.
        assert_eq!(
            scalar("RETURN single(x IN [1, null, -3] WHERE x > 0)", &db),
            Value::Null
        );
        // Two definite trues already → false, the unknown cannot rescue it.
        assert_eq!(
            scalar("RETURN single(x IN [1, 2, null] WHERE x > 0)", &db),
            Value::Bool(false)
        );
    }

    #[test]
    fn list_predicate_non_list_is_type_mismatch() {
        let db = drevo();
        assert!(matches!(
            err("RETURN all(x IN 5 WHERE x > 0)", &db),
            ExecError::TypeMismatch { .. }
        ));
    }

    #[test]
    fn list_predicate_non_boolean_predicate_is_type_mismatch() {
        let db = drevo();
        assert!(matches!(
            err("RETURN any(x IN [1, 2] WHERE x)", &db),
            ExecError::TypeMismatch { .. }
        ));
    }

    #[test]
    fn list_predicate_reads_outer_scope_and_filters_in_where() {
        let db = drevo();
        run("CREATE (:Sprint {name: 'S1', points: [1, 3, 5]})", &db);
        run("CREATE (:Sprint {name: 'S2', points: [2, 4, 8]})", &db);
        // Only sprints all of whose point estimates are odd.
        let res = run(
            "MATCH (s:Sprint) WHERE all(p IN s.points WHERE p % 2 = 1) RETURN s.name AS name",
            &db,
        );
        assert_eq!(res.rows.len(), 1);
        assert_eq!(res.rows[0][0], Value::String("S1".into()));
    }

    // ---- Map projection (`00149`) ----------------------------------------

    /// The single `Map` value of a one-row, one-column result.
    fn one_map(res: &ExecResult) -> BTreeMap<String, Value> {
        assert_eq!(res.rows.len(), 1, "expected one row");
        assert_eq!(res.rows[0].len(), 1, "expected one column");
        match &res.rows[0][0] {
            Value::Map(m) => m.clone(),
            other => panic!("expected a Map, got {other:?}"),
        }
    }

    #[test]
    fn map_projection_property_selectors_copy_named_properties() {
        let db = drevo();
        run("CREATE (:Person {name: 'Ann', age: 30, city: 'NYC'})", &db);
        let m = one_map(&run("MATCH (p:Person) RETURN p {.name, .age} AS m", &db));
        assert_eq!(m.len(), 2);
        assert_eq!(m.get("name"), Some(&Value::String("Ann".into())));
        assert_eq!(m.get("age"), Some(&Value::Integer(30)));
        assert!(!m.contains_key("city"));
    }

    #[test]
    fn map_projection_absent_property_is_null() {
        let db = drevo();
        run("CREATE (:Person {name: 'Ann'})", &db);
        let m = one_map(&run(
            "MATCH (p:Person) RETURN p {.name, .nickname} AS m",
            &db,
        ));
        assert_eq!(m.get("name"), Some(&Value::String("Ann".into())));
        assert_eq!(m.get("nickname"), Some(&Value::Null));
    }

    #[test]
    fn map_projection_all_properties_copies_every_property() {
        let db = drevo();
        run("CREATE (:Person {name: 'Ann', age: 30})", &db);
        let m = one_map(&run("MATCH (p:Person) RETURN p {.*} AS m", &db));
        assert_eq!(m.get("name"), Some(&Value::String("Ann".into())));
        assert_eq!(m.get("age"), Some(&Value::Integer(30)));
    }

    #[test]
    fn map_projection_literal_entry_is_evaluated_in_scope() {
        let db = drevo();
        run("CREATE (:Person {name: 'Ann', age: 30})", &db);
        // A literal entry's expression sees the current row - `p.age * 2`.
        let m = one_map(&run(
            "MATCH (p:Person) RETURN p {.name, doubled: p.age * 2, role: 'admin'} AS m",
            &db,
        ));
        assert_eq!(m.get("name"), Some(&Value::String("Ann".into())));
        assert_eq!(m.get("doubled"), Some(&Value::Integer(60)));
        assert_eq!(m.get("role"), Some(&Value::String("admin".into())));
    }

    #[test]
    fn map_projection_variable_selector_is_shorthand() {
        let db = drevo();
        run("CREATE (:Person {name: 'Ann'})", &db);
        let m = one_map(&run(
            "MATCH (p:Person) WITH p, 99 AS extra RETURN p {.name, extra} AS m",
            &db,
        ));
        assert_eq!(m.get("name"), Some(&Value::String("Ann".into())));
        assert_eq!(m.get("extra"), Some(&Value::Integer(99)));
    }

    #[test]
    fn map_projection_unbound_variable_selector_errors() {
        let db = drevo();
        run("CREATE (:Person {name: 'Ann'})", &db);
        assert!(matches!(
            err("MATCH (p:Person) RETURN p {.name, missing} AS m", &db),
            ExecError::UnboundVariable { .. }
        ));
    }

    #[test]
    fn map_projection_later_selector_overwrites_earlier_key() {
        let db = drevo();
        run("CREATE (:Person {name: 'Ann'})", &db);
        // `.name` then `name: 'override'` - the literal wins.
        let m = one_map(&run(
            "MATCH (p:Person) RETURN p {.name, name: 'override'} AS m",
            &db,
        ));
        assert_eq!(m.get("name"), Some(&Value::String("override".into())));
    }

    #[test]
    fn map_projection_over_a_map_literal_base() {
        let db = drevo();
        let m = one_map(&run("RETURN {a: 1, b: 2, c: 3} {.a, .c} AS m", &db));
        assert_eq!(m.len(), 2);
        assert_eq!(m.get("a"), Some(&Value::Integer(1)));
        assert_eq!(m.get("c"), Some(&Value::Integer(3)));
    }

    #[test]
    fn map_projection_null_base_propagates_to_null() {
        let db = drevo();
        // An unmatched OPTIONAL MATCH binds `z` to null; projecting yields null.
        let res = run("OPTIONAL MATCH (z:Nope) RETURN z {.name} AS m", &db);
        assert_eq!(res.rows.len(), 1);
        assert_eq!(res.rows[0][0], Value::Null);
    }

    #[test]
    fn map_projection_scalar_base_is_type_mismatch() {
        let db = drevo();
        assert!(matches!(
            err("RETURN 7 {.name} AS m", &db),
            ExecError::TypeMismatch { .. }
        ));
    }

    #[test]
    fn map_projection_all_properties_on_scalar_base_is_type_mismatch() {
        let db = drevo();
        assert!(matches!(
            err("WITH 7 AS n RETURN n {.*} AS m", &db),
            ExecError::TypeMismatch { .. }
        ));
    }

    #[test]
    fn map_projection_empty_selectors_yields_empty_map() {
        let db = drevo();
        run("CREATE (:Person {name: 'Ann'})", &db);
        let m = one_map(&run("MATCH (p:Person) RETURN p {} AS m", &db));
        assert!(m.is_empty());
    }

    #[test]
    fn map_projection_is_a_group_key_alongside_aggregation() {
        let db = drevo();
        run("CREATE (:Item {cat: 'a', n: 1})", &db);
        run("CREATE (:Item {cat: 'a', n: 2})", &db);
        run("CREATE (:Item {cat: 'b', n: 5})", &db);
        // `i {.cat}` is a non-aggregating projection, so it forms the GROUP BY
        // key while `sum(i.n)` aggregates within each group.
        let res = run(
            "MATCH (i:Item) RETURN i {.cat} AS key, sum(i.n) AS total",
            &db,
        );
        assert_eq!(res.rows.len(), 2, "two distinct cat groups");
        // Collect (cat → total) by reaching into the projected key map.
        let mut totals: Vec<(String, i64)> = res
            .rows
            .iter()
            .map(|row| {
                let cat = match &row[0] {
                    Value::Map(m) => match m.get("cat") {
                        Some(Value::String(s)) => s.clone(),
                        other => panic!("expected cat string, got {other:?}"),
                    },
                    other => panic!("expected map key, got {other:?}"),
                };
                let total = match &row[1] {
                    Value::Integer(i) => *i,
                    other => panic!("expected integer total, got {other:?}"),
                };
                (cat, total)
            })
            .collect();
        totals.sort();
        assert_eq!(totals, vec![("a".to_string(), 3), ("b".to_string(), 5)]);
    }

    // ===== Pattern comprehension (task 00150) ==============================

    /// The single `List` value of a one-row, one-column result.
    fn one_list(res: &ExecResult) -> Vec<Value> {
        assert_eq!(res.rows.len(), 1, "expected one row");
        assert_eq!(res.rows[0].len(), 1, "expected one column");
        match &res.rows[0][0] {
            Value::List(items) => items.clone(),
            other => panic!("expected a List, got {other:?}"),
        }
    }

    #[test]
    fn pattern_comprehension_collects_projection_off_each_match() {
        let db = drevo();
        run(
            "CREATE (a:Person {name: 'Ann'})
             CREATE (b:Person {name: 'Bob'})
             CREATE (a)-[:KNOWS]->(b)",
            &db,
        );
        let list = one_list(&run(
            "MATCH (a:Person {name: 'Ann'}) RETURN [(a)-[:KNOWS]->(f) | f.name] AS r",
            &db,
        ));
        assert_eq!(list, vec![Value::String("Bob".into())]);
    }

    #[test]
    fn pattern_comprehension_where_filters_matches() {
        let db = drevo();
        run(
            "CREATE (a:Person {name: 'Ann'})
             CREATE (b:Person {name: 'Bob', age: 40})
             CREATE (c:Person {name: 'Cal', age: 20})
             CREATE (a)-[:KNOWS]->(b)
             CREATE (a)-[:KNOWS]->(c)",
            &db,
        );
        let list = one_list(&run(
            "MATCH (a:Person {name: 'Ann'})
             RETURN [(a)-[:KNOWS]->(f) WHERE f.age > 30 | f.name] AS r",
            &db,
        ));
        assert_eq!(list, vec![Value::String("Bob".into())]);
    }

    #[test]
    fn pattern_comprehension_no_match_is_empty_list() {
        let db = drevo();
        run("CREATE (:Person {name: 'Loner'})", &db);
        let list = one_list(&run(
            "MATCH (a:Person) RETURN [(a)-[:KNOWS]->(f) | f.name] AS r",
            &db,
        ));
        assert!(list.is_empty());
    }

    #[test]
    fn pattern_comprehension_null_head_is_empty_list() {
        let db = drevo();
        // No match for the OPTIONAL node → `m` is null → comprehension is [].
        let res = run(
            "OPTIONAL MATCH (m:Nope) RETURN [(m)-[:KNOWS]->(f) | f.name] AS r",
            &db,
        );
        assert_eq!(res.rows.len(), 1);
        assert_eq!(res.rows[0][0], Value::List(vec![]));
    }

    #[test]
    fn pattern_comprehension_non_bool_predicate_is_type_mismatch() {
        let db = drevo();
        run(
            "CREATE (a:Person {name: 'Ann'})
             CREATE (b:Person {name: 'Bob', age: 40})
             CREATE (a)-[:KNOWS]->(b)",
            &db,
        );
        assert!(matches!(
            err(
                "MATCH (a:Person {name: 'Ann'}) RETURN [(a)-[:KNOWS]->(f) WHERE f.age | f.name] AS r",
                &db
            ),
            ExecError::TypeMismatch { .. }
        ));
    }

    #[test]
    fn pattern_comprehension_preserves_duplicate_matches() {
        let db = drevo();
        run(
            "CREATE (a:Person {name: 'Ann'})
             CREATE (b:Person {name: 'Bob'})
             CREATE (a)-[:KNOWS]->(b)
             CREATE (a)-[:KNOWS]->(b)",
            &db,
        );
        let list = one_list(&run(
            "MATCH (a:Person {name: 'Ann'}) RETURN [(a)-[:KNOWS]->(f) | f.name] AS r",
            &db,
        ));
        assert_eq!(
            list,
            vec![Value::String("Bob".into()), Value::String("Bob".into())]
        );
    }

    #[test]
    fn pattern_comprehension_anchors_per_row() {
        let db = drevo();
        run(
            "CREATE (a:Person {name: 'Ann'})
             CREATE (b:Person {name: 'Bob'})
             CREATE (a)-[:KNOWS]->(b)",
            &db,
        );
        let res = run(
            "MATCH (p:Person)
             RETURN p.name AS who, [(p)-[:KNOWS]->(f) | f.name] AS r
             ORDER BY who",
            &db,
        );
        assert_eq!(res.rows.len(), 2);
        assert_eq!(
            res.rows[0][1],
            Value::List(vec![Value::String("Bob".into())])
        );
        assert_eq!(res.rows[1][1], Value::List(vec![]));
    }

    #[test]
    fn pattern_comprehension_projection_may_be_a_map_projection() {
        let db = drevo();
        run(
            "CREATE (a:Person {name: 'Ann'})
             CREATE (b:Person {name: 'Bob', age: 40})
             CREATE (a)-[:KNOWS]->(b)",
            &db,
        );
        let list = one_list(&run(
            "MATCH (a:Person {name: 'Ann'}) RETURN [(a)-[:KNOWS]->(f) | f {.name}] AS r",
            &db,
        ));
        assert_eq!(list.len(), 1);
        match &list[0] {
            Value::Map(m) => assert_eq!(m.get("name"), Some(&Value::String("Bob".into()))),
            other => panic!("expected map element, got {other:?}"),
        }
    }

    // ---- shortestPath / allShortestPaths (00155) ------------------------

    /// A 4-node diamond `a → b → d`, `a → c → d` plus tail `d → e`.
    fn shortest_diamond() -> NativeService {
        let db = drevo();
        run(
            "CREATE (a:N {name:'a'}) CREATE (b:N {name:'b'}) CREATE (c:N {name:'c'})
             CREATE (d:N {name:'d'}) CREATE (e:N {name:'e'})
             CREATE (a)-[:R]->(b) CREATE (b)-[:R]->(d)
             CREATE (a)-[:R]->(c) CREATE (c)-[:R]->(d) CREATE (d)-[:R]->(e)",
            &db,
        );
        db
    }

    #[test]
    fn shortest_path_picks_minimum_length() {
        let db = shortest_diamond();
        let res = run(
            "MATCH (a:N {name:'a'}), (e:N {name:'e'})
             MATCH p = shortestPath((a)-[*]-(e))
             RETURN length(p)",
            &db,
        );
        assert_eq!(res.rows.len(), 1);
        assert_eq!(res.rows[0][0], Value::Integer(3));
    }

    #[test]
    fn shortest_path_yields_one_row_all_shortest_yields_all_ties() {
        let db = shortest_diamond();
        let single = run(
            "MATCH (a:N {name:'a'}), (d:N {name:'d'})
             MATCH p = shortestPath((a)-[*]-(d)) RETURN length(p)",
            &db,
        );
        assert_eq!(
            single.rows.len(),
            1,
            "shortestPath collapses ties to one row"
        );

        let all = run(
            "MATCH (a:N {name:'a'}), (d:N {name:'d'})
             MATCH p = allShortestPaths((a)-[*]-(d)) RETURN length(p)",
            &db,
        );
        assert_eq!(all.rows.len(), 2, "two equally-short paths a-b-d and a-c-d");
        assert!(all.rows.iter().all(|r| r[0] == Value::Integer(2)));
    }

    #[test]
    fn shortest_path_fixed_length_relationship_is_invalid_function_call() {
        let db = shortest_diamond();
        match err(
            "MATCH (a:N {name:'a'}), (b:N {name:'b'})
             MATCH p = shortestPath((a)-[:R]->(b)) RETURN p",
            &db,
        ) {
            ExecError::InvalidFunctionCall { name, message, .. } => {
                assert_eq!(name, "shortestPath");
                assert!(message.contains("variable-length"), "got: {message}");
            }
            other => panic!("expected InvalidFunctionCall, got {other:?}"),
        }
    }

    #[test]
    fn shortest_path_validate_rejects_multiple_relationships() {
        let db = shortest_diamond();
        match err(
            "MATCH (a:N {name:'a'}), (d:N {name:'d'})
             MATCH p = allShortestPaths((a)-[*]-(x)-[*]-(d)) RETURN p",
            &db,
        ) {
            ExecError::InvalidFunctionCall { name, message, .. } => {
                assert_eq!(name, "allShortestPaths");
                assert!(
                    message.contains("exactly one relationship"),
                    "got: {message}"
                );
            }
            other => panic!("expected InvalidFunctionCall, got {other:?}"),
        }
    }
}
