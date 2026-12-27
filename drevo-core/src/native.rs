//! [`NativeGraph`] - the graph engine.
//!
//! # What this is
//!
//! An **in-memory** implementation of [`GraphEngine`]:
//! nodes and edges are held directly in Rust maps.
//! [`open_durable`](crate::native::NativeGraph::open_durable) adds a
//! write-ahead log, so acknowledged writes survive a restart.
//! [`open_durable_with_storage`](crate::native::NativeGraph::open_durable_with_storage)
//! with [`Storage::Disk`] keeps only the records' ids, kinds and links in
//! memory and reads their values back from the log through a
//! [`ValueCache`].
//!
//! Adjacency is **denormalized**: each entry carries the neighbour node id and
//! the edge's kind (interned to a `u32`) inline alongside the edge id, so a
//! fan-out reads neighbour ids and filters by kind straight from a node's
//! adjacency vector - no second lookup into the edge map, no per-edge string
//! compare.
//!
//! # Snapshot isolation
//!
//! The whole store lives behind `RwLock<Arc<Inner>>`. A
//! [`GraphSnapshot`] is a cheap `Arc::clone` of
//! the current state - an **O(1)**, frozen, consistent view. Writers use
//! copy-on-write via [`Arc::make_mut`](std::sync::Arc::make_mut): they mutate the state
//! in place while no snapshot is outstanding, and clone it once on the first
//! write after a snapshot is taken. So a reader that holds a snapshot always
//! sees one consistent version of the graph regardless of concurrent writes -
//! the property a multi-hop retrieval needs (a traversal never observes half of
//! another writer's in-flight mutation). Transactions
//! ([`begin`](crate::native::NativeGraph::begin)) buffer their writes and
//! commit them atomically on top of this.
//!
//! # Guarantees
//!
//! Monotonic ids from 1,
//! endpoint existence on edge create
//! ([`CoreError::NodeNotFound`]), weight
//! finiteness ([`CoreError::InvalidWeight`]),
//! [`EdgeNotFound`](crate::error::CoreError::EdgeNotFound) on missing edge
//! update/delete, cascade edge deletion when a node is removed, and the
//! direction/kind-filtered adjacency contract. uuid and timestamp fields are
//! filled in by [`NewNode::into_node`](crate::model::NewNode::into_node) /
//! [`NewEdge::into_edge`](crate::model::NewEdge::into_edge).
//!
//! Secondary subsystems (full-text, labels, property values) are
//! intentionally **not** part of this engine: they live in their own modules
//! and follow the graph through its change-feed
//! ([`changes_since`](crate::native::NativeGraph::changes_since)).

use crate::conflict::{CommitHistory, ConflictReason, ConflictSet, ConflictStats};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::{Arc, RwLock};

use serde::{Deserialize, Serialize};

use crate::csr::CsrAdjacency;
use crate::delta::{ApplyStats, Delta, StampedChange, StampedEdge, VersionVector};
use crate::dump::{Dump, DumpError, ImportReport, FORMAT_V1};
use crate::engine::GraphEngine;
use crate::error::{CoreError, Result};
use crate::hlc::{Hlc, HlcClock};
use crate::lww::{OriginId, Stamp};
use crate::model::{now_ms, Direction, Edge, EdgePatch, NewEdge, NewNode, Node, NodePatch};

#[cfg(not(target_arch = "wasm32"))]
use crate::disk_values::cached_bytes;
use crate::disk_values::{DataShare, DiskValues, ReadMemo, Rec, Stored};
#[cfg(not(target_arch = "wasm32"))]
use crate::disk_values::{Loc, LogFile};
pub use crate::disk_values::{Relationships, Storage, ValueCache, ValueCacheStats};
pub use crate::free_ids::{ReusableIds, VacuumError};

use crate::adjacency::{adj_sort_key, insert_adj_sorted, kind_run, AdjEntry, AdjTable};

/// Interior state of a [`NativeGraph`]. Held behind `Arc` so a snapshot is a
/// cheap clone and writers copy-on-write via [`Arc::make_mut`]. `Clone` is what
/// makes that copy-on-write possible.
#[derive(Default, Clone)]
struct Inner {
    // Nodes and edges are stored behind `Arc` so a read can hand back a cheap
    // pointer-bump handle (`get_node_arc`/`neighbors_arc`) instead of deep-
    // cloning the record, and so copy-on-write of `Inner` for a snapshot clones
    // `Arc`s rather than every node body/property map.
    nodes: crate::dense_map::DenseMap<Rec<Node>>,
    /// With [`Relationships::Disk`], the relationships of the last
    /// compaction are read from its store; the table holds what came after.
    edges: crate::edge_table::EdgeTable,
    /// Where records kept on disk are read back from, for a graph opened
    /// with [`Storage::Disk`]. Shared by every copy of this state.
    disk: Option<Arc<DiskValues>>,
    /// The values this graph keeps on disk, counted when it opened, in the
    /// budget of its cache. Shared by every copy of this state: the last
    /// one dropped (the graph or a snapshot) gives the share back.
    disk_share: Option<Arc<DataShare>>,
    /// `from_id → entries` (neighbour = the edge's `to_id`), insertion order.
    out_adj: AdjTable,
    /// `to_id → entries` (neighbour = the edge's `from_id`), insertion order.
    in_adj: AdjTable,
    /// `title → ids of the nodes with that title`, ascending. Titles are
    /// ordinary values; any number of nodes may share one. Each set is
    /// behind `Arc`, as below: a transaction's copy of `Inner` shares them,
    /// and a write copies only the set it changes.
    titles: HashMap<String, Arc<crate::id_set::IdSet>>,
    /// `node kind → ids of that kind`: the primary-kind index, so
    /// `nodes_by_kind` is `O(matches · log)` instead of a full `O(n)` scan.
    /// The `BTreeSet` keeps ids ascending, the order `nodes_by_kind` returns
    /// (and what `offset`/`limit` pagination is defined against).
    kind_index: HashMap<String, Arc<BTreeSet<u64>>>,
    /// Edge-kind string → interned `u32` id (adjacency stores the id).
    kind_ids: HashMap<String, u32>,
    /// `node id → embedding vector` - the durable, typed embedding store. Kept
    /// separate from node `properties` (distinct lifecycle; the HNSW index is
    /// rebuilt from it), but keyed by node id and **cascaded on node
    /// deletion**.
    // Behind `Arc` like the records, so a transaction's copy of `Inner`
    // shares the vectors instead of copying every one.
    embeddings: HashMap<u64, Arc<Vec<f32>>>,
    /// Declared schema constraints. Uniqueness is checked on every node write
    /// through [`Inner::unique`]; existence on every write outside a
    /// transaction and at transaction commit.
    constraints: Vec<Constraint>,
    /// `(label, properties) → (value key → ids)` for every property tuple a
    /// constraint keeps unique: the lookup a write is checked against, so the
    /// check costs O(1), not O(label size). Ids are a set so data loaded in
    /// breach (replication, replay) is still tracked exactly.
    unique: HashMap<(String, Vec<String>), HashMap<String, BTreeSet<u64>>>,
    /// The last node and relationship ids handed out. Shared by every copy of
    /// this state - a snapshot, a transaction's working copy - so concurrent
    /// transactions never hand out the same id. An id is never reused: a
    /// rolled-back transaction leaves a gap, like a sequence.
    ids: Arc<IdCounters>,
    /// High-water mark of every `updated_at` timestamp the graph has issued.
    /// `update_node` draws a strictly-greater value from it so a touched node
    /// always sorts ahead in `list_recent`, even when several in-memory writes
    /// land in the same wall-clock millisecond.
    last_updated_at: i64,
    /// Two-phase commit: transactions prepared but not yet resolved,
    /// keyed by global transaction id. Kept with the graph so that replay,
    /// WAL-tailing replicas and compaction all carry it; non-empty means the
    /// write fence is up.
    prepared: BTreeMap<String, PreparedEntry>,
    /// Global transaction ids rolled back heuristically: a late
    /// `commit_prepared` for one of these reports the overridden outcome.
    heuristic: BTreeSet<String>,
    /// How many commits produced this state, counted from when the engine
    /// was opened. Every write path advances it by one (see
    /// [`NativeGraph::note_commit`]); a transaction compares the value of
    /// its snapshot with the live one to find the commits it did not see.
    commit_seq: u64,
}

/// The id counters of one graph, shared by all copies of its state.
/// How a store was opened ([`NativeGraph::open_report`]).
///
/// A compaction leaves a checkpoint next to the log: how long the compacted
/// log is, and, for a store opened with [`Storage::Disk`], every record's
/// place in the graph without its values. Opening such a store loads the
/// checkpoint and reads only the log written after it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct OpenReport {
    /// A checkpoint matching this log was found.
    pub checkpoint: bool,
    /// The graph was loaded from the checkpoint (disk storage), not by
    /// reading the whole log.
    pub from_checkpoint: bool,
    /// Ops in the log after the checkpoint; every op of the log when there
    /// is no checkpoint.
    pub ops_since_checkpoint: u64,
    /// The log is in another format than the one the store was opened
    /// with: a compaction rewrites it.
    pub other_format: bool,
}

#[derive(Debug, Default)]
struct IdCounters {
    node: std::sync::atomic::AtomicU64,
    edge: std::sync::atomic::AtomicU64,
    /// The ids the latest vacuum freed and nobody took since, handed out
    /// before new ones, and the id epoch.
    free: std::sync::Mutex<crate::free_ids::FreeIds>,
}

impl IdCounters {
    fn free(&self) -> std::sync::MutexGuard<'_, crate::free_ids::FreeIds> {
        self.free.lock().unwrap_or_else(|e| e.into_inner())
    }
    fn next_node(&self) -> u64 {
        if let Some(id) = self.free().nodes.pop_first() {
            return id;
        }
        self.node.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1
    }
    fn next_edge(&self) -> u64 {
        if let Some(id) = self.free().edges.pop_first() {
            return id;
        }
        self.edge.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1
    }
    /// An id in the log is taken: replaying a record created from the free
    /// ids takes it from them again.
    fn observe_node(&self, id: u64) {
        self.node.fetch_max(id, std::sync::atomic::Ordering::SeqCst);
        self.free().nodes.remove(id);
    }
    fn observe_edge(&self, id: u64) {
        self.edge.fetch_max(id, std::sync::atomic::Ordering::SeqCst);
        self.free().edges.remove(id);
    }
    fn last_node(&self) -> u64 {
        self.node.load(std::sync::atomic::Ordering::SeqCst)
    }
    fn last_edge(&self) -> u64 {
        self.edge.load(std::sync::atomic::Ordering::SeqCst)
    }
}

impl Inner {
    /// Record that a timestamp has been observed, advancing the recency
    /// high-water mark. Called on every create and every WAL-replayed upsert so
    /// a later `update_node` is guaranteed to out-rank it.
    fn observe_updated_at(&mut self, ts: i64) {
        self.last_updated_at = self.last_updated_at.max(ts);
    }

    /// Issue the next `updated_at` for a mutation: the wall clock, but never
    /// less than one past the high-water mark, so recency ordering stays strict
    /// under sub-millisecond writes.
    fn next_updated_at(&mut self) -> i64 {
        let ts = now_ms().max(self.last_updated_at + 1);
        self.last_updated_at = ts;
        ts
    }

    /// Intern an edge kind, assigning a fresh id on first sight.
    fn intern_kind(&mut self, kind: &str) -> u32 {
        if let Some(&id) = self.kind_ids.get(kind) {
            return id;
        }
        let id = self.kind_ids.len() as u32;
        self.kind_ids.insert(kind.to_string(), id);
        id
    }

    /// The interned id for `kind`, or `None` if no edge of that kind has ever
    /// existed (so a kind-filtered scan can short-circuit to empty).
    fn kind_id_of(&self, kind: &str) -> Option<u32> {
        self.kind_ids.get(kind).copied()
    }

    /// Add `id` to the `kind` bucket of the node-kind index.
    fn index_node_kind(&mut self, id: u64, kind: &str) {
        Arc::make_mut(self.kind_index.entry(kind.to_string()).or_default()).insert(id);
    }

    /// Remove `id` from the `kind` bucket, dropping the bucket when it empties
    /// so an absent kind is truly absent (no lingering empty set).
    fn unindex_node_kind(&mut self, id: u64, kind: &str) {
        if let Some(set) = self.kind_index.get_mut(kind) {
            Arc::make_mut(set).remove(&id);
            if set.is_empty() {
                self.kind_index.remove(kind);
            }
        }
    }

    /// Invoke `f` for each adjacency entry incident to `node_id` in `direction`,
    /// in `edges_of` order (the outgoing pass, then the incoming pass) -
    /// **without allocating**, so the hot fan-out paths spend no time on a
    /// scratch `Vec`/`HashSet`.
    ///
    /// A **self-loop** under [`Direction::Both`] sits in both the out- and
    /// in-lists; it is reported once, so the incoming pass skips it. That is
    /// exact: a self-loop is the *only* way one edge lands in both a node's out-
    /// and in-lists (a non-loop edge `x→y` is in `out[x]` and `in[y]` only), and
    /// a self-loop's entry is exactly the one whose `neighbor_id == node_id`.
    fn for_each_incident<F: FnMut(&AdjEntry)>(&self, node_id: u64, direction: Direction, mut f: F) {
        if matches!(direction, Direction::Outgoing | Direction::Both) {
            if let Some(v) = self.out_adj.get(&node_id) {
                for e in v.iter() {
                    f(e);
                }
            }
        }
        if matches!(direction, Direction::Incoming | Direction::Both) {
            if let Some(v) = self.in_adj.get(&node_id) {
                for e in v.iter() {
                    // Under `Both`, the outgoing pass already emitted any
                    // self-loop; skip its mirror here to keep `Drevo`'s count.
                    if matches!(direction, Direction::Both) && e.neighbor_id == node_id {
                        continue;
                    }
                    f(e);
                }
            }
        }
    }

    /// Like [`for_each_incident`](Self::for_each_incident) but visits only the
    /// entries whose interned kind is `kind_id`, using the kind-sorted invariant
    /// to binary-search each direction's run instead of scanning the whole list.
    /// The same self-loop-under-`Both` dedup as `for_each_incident` applies.
    fn for_each_incident_of_kind<F: FnMut(&AdjEntry)>(
        &self,
        node_id: u64,
        direction: Direction,
        kind_id: u32,
        mut f: F,
    ) {
        if matches!(direction, Direction::Outgoing | Direction::Both) {
            if let Some(v) = self.out_adj.get(&node_id) {
                for e in kind_run(&v, kind_id) {
                    f(e);
                }
            }
        }
        if matches!(direction, Direction::Incoming | Direction::Both) {
            if let Some(v) = self.in_adj.get(&node_id) {
                for e in kind_run(&v, kind_id) {
                    if matches!(direction, Direction::Both) && e.neighbor_id == node_id {
                        continue;
                    }
                    f(e);
                }
            }
        }
    }

    /// The adjacency entries incident to `node_id`, collected into a `Vec`. Used
    /// by the **mutating** paths (`delete_node`), which need an owned list
    /// because they borrow `self` mutably while iterating; read paths use the
    /// allocation-free [`for_each_incident`](Self::for_each_incident).
    fn incident_entries(&self, node_id: u64, direction: Direction) -> Vec<AdjEntry> {
        let mut entries = Vec::new();
        self.for_each_incident(node_id, direction, |e| entries.push(*e));
        entries
    }

    /// The log ops that delete node `id`: a `DeleteEdge` per relationship it
    /// has (a self-loop once), then the `DeleteNode`. Deleting the node alone
    /// would drop those relationships too, but the change feed has to say
    /// so for the readers that follow it, such as the full-text index on
    /// relationships.
    fn delete_node_ops(&self, id: u64) -> Vec<WalOp> {
        let mut edges: Vec<u64> = self
            .incident_entries(id, Direction::Both)
            .into_iter()
            .map(|e| e.edge_id)
            .collect();
        edges.sort_unstable();
        edges.dedup();
        let mut ops: Vec<WalOp> = edges.into_iter().map(WalOp::DeleteEdge).collect();
        ops.push(WalOp::DeleteNode(id));
        ops
    }

    // ----- read operations (shared by the engine and by GraphSnapshot) -------

    fn get_node(&self, id: u64) -> Option<Node> {
        self.node(id).map(|a| (*a).clone())
    }

    fn get_edge(&self, id: u64) -> Option<Edge> {
        self.edge(id).map(|a| (*a).clone())
    }

    /// Zero-copy node fetch: clones the `Arc` (a refcount bump), not the record.
    fn get_node_arc(&self, id: u64) -> Option<Arc<Node>> {
        self.node(id)
    }

    /// Zero-copy edge fetch: clones the `Arc`, not the record.
    fn get_edge_arc(&self, id: u64) -> Option<Arc<Edge>> {
        self.edge(id)
    }

    /// The node `id`: the record in memory, or its values read back from
    /// disk through the value cache ([`Storage::Disk`]).
    fn node(&self, id: u64) -> Option<Arc<Node>> {
        self.load(self.nodes.get(&id)?)
    }

    /// The relationship `id`, as [`node`](Self::node).
    fn edge(&self, id: u64) -> Option<Arc<Edge>> {
        self.load(&self.edges.get(&id)?)
    }

    fn load<T: Stored>(&self, rec: &Rec<T>) -> Option<Arc<T>> {
        match rec {
            Rec::Mem(a) => Some(Arc::clone(a)),
            Rec::Disk(loc, _) => match &self.disk {
                Some(disk) => disk.get(loc),
                None => None,
            },
        }
    }

    /// A record whole, read from disk without passing through the cache:
    /// for a pass over every record, which would only push out what
    /// readers use.
    fn load_uncached<T: Stored + Clone>(&self, rec: &Rec<T>, memo: &mut ReadMemo) -> Option<T> {
        match rec {
            Rec::Mem(a) => Some((**a).clone()),
            Rec::Disk(loc, _) => {
                let disk = self.disk.as_ref()?;
                let found = disk.read(loc, memo);
                if found.is_none() {
                    disk.note_read_error();
                }
                found
            }
        }
    }

    /// Every node, id-ascending.
    fn node_arcs(&self) -> impl Iterator<Item = Arc<Node>> + '_ {
        self.nodes.values().filter_map(|r| self.load(r))
    }

    /// Every relationship, id-ascending.
    fn edge_arcs(&self) -> impl Iterator<Item = Arc<Edge>> + '_ {
        self.edges.values().filter_map(move |r| self.load(&r))
    }

    /// Keep only where the record `target` is on disk, dropping its values
    /// from memory. A record already on disk moves to `loc` too. Returns the
    /// bytes its values take when read back, by estimate (0 when it was
    /// already on disk).
    #[cfg(not(target_arch = "wasm32"))]
    fn spill(&mut self, target: StampTarget, loc: Loc) -> usize {
        match target {
            StampTarget::Node(id) => {
                let Some(rec) = self.nodes.get_mut(&id) else {
                    return 0;
                };
                let bytes = match rec {
                    Rec::Mem(node) => cached_bytes(&**node),
                    Rec::Disk(..) => 0,
                };
                // A node keeps nothing next to its location.
                *rec = Rec::Disk(loc, ());
                bytes
            }
            StampTarget::Edge(id) => {
                let Some(rec) = self.edges.get(&id) else {
                    return 0;
                };
                let bytes = match &rec {
                    Rec::Mem(edge) => cached_bytes(&**edge),
                    Rec::Disk(..) => 0,
                };
                self.edges.insert(id, Rec::Disk(loc, rec.pin()));
                bytes
            }
        }
    }

    /// Read node `id` back into memory if it is on disk, through `memo`
    /// and not the cache: replaying a rewrite or a delete needs the record
    /// it replaces, and a log record many records share is then decoded
    /// once for all of them instead of once per record.
    #[cfg(not(target_arch = "wasm32"))]
    fn bring_back_node(&mut self, id: u64, memo: &mut ReadMemo) {
        let Some(rec @ Rec::Disk(..)) = self.nodes.get(&id) else {
            return;
        };
        // Unreadable: the record stays where it is, and the replay reads it
        // through the cache as before.
        if let Some(node) = self.load_uncached(rec, memo) {
            self.nodes.insert(id, Rec::Mem(Arc::new(node)));
        }
    }

    /// A graph on disk loaded from `checkpoint`: every record where the
    /// checkpoint says it is in `file`, with the title, kind and
    /// neighbour indexes and the id counters, and no values. With `rels`,
    /// the relationships are read from that store and only their entries
    /// in the neighbour lists are kept. `None` when the checkpoint does not
    /// decode.
    #[cfg(not(target_arch = "wasm32"))]
    fn from_checkpoint(
        checkpoint: &crate::checkpoint::Checkpoint,
        file: &Arc<LogFile>,
        disk: &Arc<DiskValues>,
        rels: Option<Arc<crate::rel_store::RelStore>>,
        adj: Option<Arc<crate::adj_store::AdjStore>>,
    ) -> Option<Inner> {
        use crate::adj_store::Way;
        use crate::checkpoint::Entry;
        let head = &checkpoint.head;
        let in_store = rels.is_some();
        let lists_in_store = adj.is_some();
        let mut inner = Inner {
            disk: Some(Arc::clone(disk)),
            edges: rels
                .map(crate::edge_table::EdgeTable::with_base)
                .unwrap_or_default(),
            out_adj: adj
                .clone()
                .map(|s| AdjTable::with_base(s, Way::Out))
                .unwrap_or_default(),
            in_adj: adj
                .map(|s| AdjTable::with_base(s, Way::In))
                .unwrap_or_default(),
            ..Inner::default()
        };
        for (id, kind) in head.edge_kinds.iter().enumerate() {
            inner.kind_ids.insert(kind.clone(), u32::try_from(id).ok()?);
        }
        checkpoint.visit(|entry| match entry {
            Entry::Node(n) => {
                let loc = Loc::new(file, n.offset, u64::from(n.len), 0);
                inner.nodes.insert(n.id, Rec::Disk(loc, ()));
                inner.index_title(n.id, &n.title);
                inner.index_node_kind(n.id, &head.node_kinds[n.kind as usize]);
            }
            Entry::Edge(e) => {
                if !in_store {
                    let loc = Loc::new(file, e.offset, u64::from(e.len), 0);
                    inner.edges.insert(e.id, Rec::Disk(loc, e.from));
                }
                if lists_in_store {
                    return;
                }
                inner.out_adj.entry_or_default(e.from).push(AdjEntry {
                    edge_id: e.id,
                    neighbor_id: e.to,
                    kind_id: e.kind,
                });
                inner.in_adj.entry_or_default(e.to).push(AdjEntry {
                    edge_id: e.id,
                    neighbor_id: e.from,
                    kind_id: e.kind,
                });
            }
        })?;
        inner
            .out_adj
            .for_each_mut(|v| v.sort_unstable_by_key(adj_sort_key));
        inner
            .in_adj
            .for_each_mut(|v| v.sort_unstable_by_key(adj_sort_key));
        inner.ids.observe_node(head.last_node);
        inner.ids.observe_edge(head.last_edge);
        inner.observe_updated_at(head.last_updated_at);
        Some(inner)
    }

    /// Drop the spare room of every neighbour list. Replaying a log adds
    /// entries one at a time, so a list grows by doubling and can keep
    /// nearly half of itself unused.
    #[cfg(not(target_arch = "wasm32"))]
    fn trim_adjacency(&mut self) {
        self.out_adj.for_each_mut(Vec::shrink_to_fit);
        self.in_adj.for_each_mut(Vec::shrink_to_fit);
    }

    /// The nodes and the edges kept on disk.
    #[cfg(not(target_arch = "wasm32"))]
    fn on_disk(&self) -> (usize, usize) {
        let nodes = self.nodes.values().filter(|r| matches!(r, Rec::Disk(..)));
        (nodes.count(), self.edges.on_disk())
    }

    fn neighbor_ids(&self, node_id: u64, direction: Direction, kind: Option<&str>) -> Vec<u64> {
        // A kind that was never seen means no matching edges.
        let want_kind = match kind {
            Some(k) => match self.kind_id_of(k) {
                Some(id) => Some(id),
                None => return Vec::new(),
            },
            None => None,
        };
        let mut seen = std::collections::HashSet::new();
        seen.insert(node_id);
        let mut ids = Vec::new();
        let push = |e: &AdjEntry| {
            if seen.insert(e.neighbor_id) {
                ids.push(e.neighbor_id);
            }
        };
        // A relationship-type filter takes the binary-searched kind run; an
        // unfiltered fan-out still walks every incident edge.
        match want_kind {
            Some(k) => self.for_each_incident_of_kind(node_id, direction, k, push),
            None => self.for_each_incident(node_id, direction, push),
        }
        ids
    }

    fn neighbors(&self, node_id: u64, direction: Direction, kind: Option<&str>) -> Vec<Node> {
        self.neighbor_ids(node_id, direction, kind)
            .into_iter()
            .filter_map(|id| self.node(id).map(|a| (*a).clone()))
            .collect()
    }

    /// Zero-copy neighbour fetch: each neighbour comes back as an `Arc<Node>`
    /// handle (refcount bump), so a fan-out that reads many neighbours never
    /// deep-clones their bodies/properties.
    fn neighbors_arc(
        &self,
        node_id: u64,
        direction: Direction,
        kind: Option<&str>,
    ) -> Vec<Arc<Node>> {
        self.neighbor_ids(node_id, direction, kind)
            .into_iter()
            .filter_map(|id| self.node(id))
            .collect()
    }

    fn edges_of(&self, node_id: u64, direction: Direction) -> Vec<Edge> {
        let mut out = Vec::new();
        self.for_each_edge_of(node_id, direction, &mut |edge| out.push(edge.clone()));
        out
    }

    /// Call `f` with each relationship of `node_id` in `direction`, by
    /// reference, in [`edges_of`](Self::edges_of) order.
    fn for_each_edge_of(&self, node_id: u64, direction: Direction, f: &mut dyn FnMut(&Edge)) {
        self.for_each_incident(node_id, direction, |e| {
            if let Some(edge) = self.edge(e.edge_id) {
                f(&edge);
            }
        });
    }

    fn all_nodes(&self) -> Vec<Node> {
        // Id-ascending, not HashMap iteration order: full scans must
        // enumerate deterministically (and identically to the KV engine's
        // `collect_all_nodes`) so an unordered Cypher `MATCH` produces the
        // same row order on both engines.
        let mut nodes: Vec<Node> = self.node_arcs().map(|a| (*a).clone()).collect();
        nodes.sort_unstable_by_key(|n| n.id);
        nodes
    }

    /// Zero-copy full scan: id-ascending `Arc<Node>` handles (refcount bumps
    /// only), so enumerating the whole graph never deep-clones node bodies.
    fn all_nodes_arc(&self) -> Vec<Arc<Node>> {
        let mut nodes: Vec<Arc<Node>> = self.node_arcs().collect();
        nodes.sort_unstable_by_key(|n| n.id);
        nodes
    }

    fn all_edges(&self) -> Vec<Edge> {
        // Id-ascending, for the same determinism contract as `all_nodes`.
        let mut edges: Vec<Edge> = self.edge_arcs().map(|a| (*a).clone()).collect();
        edges.sort_unstable_by_key(|e| e.id);
        edges
    }

    fn nodes_by_kind(&self, kind: &str, limit: usize, offset: usize) -> Vec<Node> {
        // Index-driven: walk only this kind's ids (already ascending in the
        // `BTreeSet`, matching Drevo's order) and materialise the page. An
        // unknown kind has no bucket → empty, no scan.
        let Some(ids) = self.kind_index.get(kind) else {
            return Vec::new();
        };
        ids.iter()
            .skip(offset)
            .take(limit)
            .filter_map(|id| self.node(*id).map(|a| (*a).clone()))
            .collect()
    }

    /// The oldest node (lowest id) with `title`, via the `titles` index.
    fn get_node_by_title(&self, title: &str) -> Option<Node> {
        self.titles
            .get(title)
            .and_then(|ids| ids.first())
            .and_then(|id| self.node(*id))
            .map(|a| (*a).clone())
    }

    /// Every node with `title`, id-ascending.
    fn nodes_by_title(&self, title: &str) -> Vec<Node> {
        self.titles
            .get(title)
            .map(|ids| &**ids)
            .into_iter()
            .flatten()
            .filter_map(|id| self.node(*id).map(|a| (*a).clone()))
            .collect()
    }

    fn index_title(&mut self, id: u64, title: &str) {
        Arc::make_mut(self.titles.entry(title.to_string()).or_default()).insert(id);
    }

    fn unindex_title(&mut self, id: u64, title: &str) {
        if let Some(ids) = self.titles.get_mut(title) {
            Arc::make_mut(ids).remove(&id);
            if ids.is_empty() {
                self.titles.remove(title);
            }
        }
    }

    /// The first uniqueness rule `node` would break against the other nodes,
    /// if any.
    fn check_unique(&self, node: &Node) -> std::result::Result<(), ConstraintViolation> {
        for ((label, properties), values) in &self.unique {
            if !has_label(node, label) {
                continue;
            }
            let Some(key) = tuple_key(node, properties) else {
                continue;
            };
            if let Some(other) = values
                .get(&key)
                .and_then(|ids| ids.iter().find(|&&other| other != node.id))
            {
                return Err(ConstraintViolation {
                    kind: label.clone(),
                    message: format!(
                        "node {other} already has {} = {} (unique constraint)",
                        describe_properties(properties),
                        describe_key(&key)
                    ),
                });
            }
        }
        Ok(())
    }

    /// The first existence rule `node` breaks, if any: a property a
    /// `PropertyExists` or `NodeKey` constraint on one of its labels requires
    /// and the node lacks.
    fn check_exists(&self, node: &Node) -> std::result::Result<(), ConstraintViolation> {
        for c in &self.constraints {
            let (kind, required): (&String, &[String]) = match c {
                Constraint::PropertyExists { kind, property } => {
                    (kind, std::slice::from_ref(property))
                }
                Constraint::NodeKey { kind, properties } => (kind, properties),
                _ => continue,
            };
            if !has_label(node, kind) {
                continue;
            }
            if let Some(missing) = required.iter().find(|p| unique_key(node, p).is_none()) {
                return Err(ConstraintViolation {
                    kind: kind.clone(),
                    message: format!("node {} is missing required property `{missing}`", node.id),
                });
            }
        }
        Ok(())
    }

    /// Record `node`'s values under every unique property tuple covering it.
    fn index_unique(&mut self, node: &Node) {
        for ((label, properties), values) in &mut self.unique {
            if has_label(node, label) {
                if let Some(key) = tuple_key(node, properties) {
                    values.entry(key).or_default().insert(node.id);
                }
            }
        }
    }

    /// Drop `node`'s values from every unique property tuple's lookup.
    fn unindex_unique(&mut self, node: &Node) {
        for ((label, properties), values) in &mut self.unique {
            if !has_label(node, label) {
                continue;
            }
            let Some(key) = tuple_key(node, properties) else {
                continue;
            };
            if let Some(ids) = values.get_mut(&key) {
                ids.remove(&node.id);
                if ids.is_empty() {
                    values.remove(&key);
                }
            }
        }
    }

    /// Build the lookup for a unique property tuple from the current nodes.
    fn build_unique(&self, label: &str, properties: &[String]) -> HashMap<String, BTreeSet<u64>> {
        let mut values: HashMap<String, BTreeSet<u64>> = HashMap::new();
        for node in self.node_arcs().filter(|n| has_label(n, label)) {
            if let Some(key) = tuple_key(&node, properties) {
                values.entry(key).or_default().insert(node.id);
            }
        }
        values
    }

    /// Make [`Inner::unique`] hold exactly the lookups the declared
    /// constraints need: build the missing ones, drop the unused ones.
    fn sync_unique(&mut self) {
        let needed: Vec<(String, Vec<String>)> = self
            .constraints
            .iter()
            .filter_map(Constraint::unique_tuple)
            .map(|(kind, properties)| (kind.to_string(), properties.to_vec()))
            .collect();
        self.unique.retain(|key, _| needed.contains(key));
        for (label, properties) in needed {
            if !self
                .unique
                .contains_key(&(label.clone(), properties.clone()))
            {
                let values = self.build_unique(&label, &properties);
                self.unique.insert((label, properties), values);
            }
        }
    }

    /// Most-recently-updated nodes first, capped at `limit`: `updated_at`
    /// descending, ties broken by node id
    /// descending (a higher id was allocated later, so it is the newer insert).
    fn list_recent(&self, limit: usize) -> Vec<Node> {
        if limit == 0 {
            return Vec::new();
        }
        let mut nodes: Vec<Node> = self.node_arcs().map(|a| (*a).clone()).collect();
        nodes.sort_unstable_by(|a, b| {
            b.updated_at
                .cmp(&a.updated_at)
                .then_with(|| b.id.cmp(&a.id))
        });
        nodes.truncate(limit);
        nodes
    }

    /// Edges of a given `kind`, id-ascending, paginated - the edge counterpart
    /// of [`Inner::nodes_by_kind`]. No edge-kind index exists yet, so this
    /// scans; `all_edges` is already id-sorted for the pagination contract.
    fn list_edges_by_kind(&self, kind: &str, limit: usize, offset: usize) -> Vec<Edge> {
        let mut edges: Vec<Edge> = self
            .edge_arcs()
            .filter(|e| e.kind == kind)
            .map(|a| (*a).clone())
            .collect();
        edges.sort_unstable_by_key(|e| e.id);
        edges.into_iter().skip(offset).take(limit).collect()
    }

    /// Zero-copy label scan (see [`Inner::all_nodes_arc`]): the page's nodes
    /// come back as `Arc<Node>` handles instead of deep clones.
    fn nodes_by_kind_arc(&self, kind: &str, limit: usize, offset: usize) -> Vec<Arc<Node>> {
        let Some(ids) = self.kind_index.get(kind) else {
            return Vec::new();
        };
        ids.iter()
            .skip(offset)
            .take(limit)
            .filter_map(|id| self.node(*id))
            .collect()
    }

    // ----- write operations (mutate through Arc::make_mut) -------------------

    fn create_node(&mut self, new_node: NewNode) -> Result<Node> {
        self.create_node_checked(new_node, false)
    }

    /// Create a node; `require` also checks the existence rules, which a
    /// write outside a transaction must satisfy at once (a transaction is
    /// checked at commit instead).
    fn create_node_checked(&mut self, new_node: NewNode, require: bool) -> Result<Node> {
        let id = self.ids.next_node();
        let node = new_node.into_node(id);
        self.check_unique(&node)
            .map_err(CoreError::ConstraintViolation)?;
        if require {
            self.check_exists(&node)
                .map_err(CoreError::ConstraintViolation)?;
        }
        self.observe_updated_at(node.updated_at);
        self.index_title(id, &node.title);
        self.index_node_kind(id, &node.kind);
        self.index_unique(&node);
        self.nodes.insert(id, Rec::Mem(Arc::new(node.clone())));
        Ok(node)
    }

    fn update_node(&mut self, id: u64, patch: NodePatch) -> Result<Node> {
        self.update_node_checked(id, patch, false)
    }

    /// Update a node; `require` as in [`Inner::create_node_checked`].
    fn update_node_checked(&mut self, id: u64, patch: NodePatch, require: bool) -> Result<Node> {
        let old = self
            .node(id)
            .map(|a| (*a).clone())
            .ok_or(CoreError::NodeNotFound(id))?;
        let mut node = old.clone();
        if let Some(ref new_title) = patch.title {
            node.title = new_title.clone();
        }
        if let Some(kind) = patch.kind {
            node.kind = kind;
        }
        if let Some(body) = patch.body {
            node.body = body;
        }
        if let Some(body_html) = patch.body_html {
            node.body_html = body_html;
        }
        if let Some(properties) = patch.properties {
            node.properties = properties;
        }
        // Validate before touching any index, so a rejected update leaves
        // everything as it was.
        self.check_unique(&node)
            .map_err(CoreError::ConstraintViolation)?;
        if require {
            self.check_exists(&node)
                .map_err(CoreError::ConstraintViolation)?;
        }
        if old.title != node.title {
            self.unindex_title(id, &old.title);
            self.index_title(id, &node.title);
        }
        if old.kind != node.kind {
            self.unindex_node_kind(id, &old.kind);
            self.index_node_kind(id, &node.kind);
        }
        self.unindex_unique(&old);
        self.index_unique(&node);
        // Bump the recency timestamp so `list_recent` surfaces the touched node
        // as most-recent - parity with the KV engine's `Node::apply_patch`
        // (and the documented `updated_at > created_at`-after-update contract).
        // A per-graph monotonic clock keeps the ordering strict even when two
        // in-memory writes land in the same wall-clock millisecond.
        node.updated_at = self.next_updated_at();
        self.nodes.insert(id, Rec::Mem(Arc::new(node.clone())));
        Ok(node)
    }

    fn delete_node(&mut self, id: u64) -> Result<()> {
        let node = self
            .node(id)
            .map(|a| (*a).clone())
            .ok_or(CoreError::NodeNotFound(id))?;
        let edge_ids: Vec<u64> = self
            .incident_entries(id, Direction::Both)
            .into_iter()
            .map(|e| e.edge_id)
            .collect();
        for eid in edge_ids {
            self.remove_edge(eid);
        }
        self.unindex_title(id, &node.title);
        self.unindex_node_kind(id, &node.kind);
        self.unindex_unique(&node);
        self.nodes.remove(&id);
        // Its relationships are gone; so are its (now empty) adjacency lists.
        self.out_adj.remove(&id);
        self.in_adj.remove(&id);
        // Deleting a node cascades to its embedding (parity with the KV handle,
        // issue #446): the durable `vec:` entry is keyed by node id and dropped
        // with the node, so no orphan survives.
        self.embeddings.remove(&id);
        Ok(())
    }

    fn create_edge(&mut self, new_edge: NewEdge) -> Result<Edge> {
        if !new_edge.weight.is_finite() {
            return Err(CoreError::InvalidWeight(new_edge.weight));
        }
        if !self.nodes.contains_key(&new_edge.from_id) {
            return Err(CoreError::NodeNotFound(new_edge.from_id));
        }
        if !self.nodes.contains_key(&new_edge.to_id) {
            return Err(CoreError::NodeNotFound(new_edge.to_id));
        }
        let id = self.ids.next_edge();
        let edge = new_edge.into_edge(id);
        let kind_id = self.intern_kind(&edge.kind);
        insert_adj_sorted(
            self.out_adj.entry_or_default(edge.from_id),
            AdjEntry {
                edge_id: id,
                neighbor_id: edge.to_id,
                kind_id,
            },
        );
        insert_adj_sorted(
            self.in_adj.entry_or_default(edge.to_id),
            AdjEntry {
                edge_id: id,
                neighbor_id: edge.from_id,
                kind_id,
            },
        );
        self.edges.insert(id, Rec::Mem(Arc::new(edge.clone())));
        Ok(edge)
    }

    fn update_edge(&mut self, id: u64, patch: EdgePatch) -> Result<Edge> {
        // Weight finiteness is validated before existence, matching Drevo.
        if let Some(w) = patch.weight {
            if !w.is_finite() {
                return Err(CoreError::InvalidWeight(w));
            }
        }
        let kind_changed = patch.kind.is_some();
        let mut edge = self
            .edge(id)
            .map(|a| (*a).clone())
            .ok_or(CoreError::EdgeNotFound(id))?;
        if let Some(kind) = patch.kind {
            edge.kind = kind;
        }
        if let Some(weight) = patch.weight {
            edge.weight = weight;
        }
        if let Some(properties) = patch.properties {
            edge.properties = properties;
        }
        if kind_changed {
            let new_kind_id = self.intern_kind(&edge.kind);
            // Changing an entry's kind moves it in the `(kind_id, …)` order, so
            // re-sort the two affected lists to preserve the kind-run invariant.
            if let Some(list) = self.out_adj.get_mut(&edge.from_id) {
                for e in list.iter_mut().filter(|e| e.edge_id == id) {
                    e.kind_id = new_kind_id;
                }
                list.sort_unstable_by_key(adj_sort_key);
            }
            if let Some(list) = self.in_adj.get_mut(&edge.to_id) {
                for e in list.iter_mut().filter(|e| e.edge_id == id) {
                    e.kind_id = new_kind_id;
                }
                list.sort_unstable_by_key(adj_sort_key);
            }
        }
        self.edges.insert(id, Rec::Mem(Arc::new(edge.clone())));
        Ok(edge)
    }

    fn delete_edge(&mut self, id: u64) -> Result<()> {
        if !self.edges.contains_key(&id) {
            return Err(CoreError::EdgeNotFound(id));
        }
        self.remove_edge(id);
        Ok(())
    }

    /// The state as a compact op log: every node then every edge as an
    /// `Upsert`, ascending id. Replaying it reproduces the graph, so it is the
    /// snapshot form `try_dump_wal` hands out.
    ///
    /// # Errors
    ///
    /// A record that cannot be read back from disk: a snapshot without it
    /// would not reproduce the graph.
    fn try_to_wal_ops(&self) -> Result<Vec<WalOp>> {
        let mut ops = Vec::with_capacity(self.nodes.len() + self.edges.len());
        self.for_each_wal_op(|op| {
            ops.push(op);
            Ok(())
        })?;
        Ok(ops)
    }

    /// [`try_to_wal_ops`](Self::try_to_wal_ops) for the uses that can take
    /// less than the whole graph: statistics, and a graph built in memory,
    /// where every record is readable. Stops at an unreadable record.
    fn to_wal_ops_lossy(&self) -> Vec<WalOp> {
        let mut ops = Vec::with_capacity(self.nodes.len() + self.edges.len());
        // An unreadable record ends the pass; what was read is kept.
        let _ = self.for_each_wal_op(|op| {
            ops.push(op);
            Ok(())
        });
        ops
    }

    /// Ops that carry the last node and relationship ids handed out into a
    /// compacted log, when no live record holds them: a record with that id
    /// is created and deleted again. Replaying them leaves nothing behind
    /// but the id counters, so an id is never handed out twice after a
    /// compaction and a restart, whoever reads the log (a backup, a replica,
    /// an older version).
    #[cfg(not(target_arch = "wasm32"))]
    fn id_marks(&self) -> Vec<WalOp> {
        let (node, edge) = (self.ids.last_node(), self.ids.last_edge());
        let mut ops = Vec::new();
        let mark_node = node > 0 && !self.nodes.contains_key(&node);
        if mark_node {
            ops.push(WalOp::UpsertNode(Node {
                id: node,
                uuid: [0; 16],
                kind: String::new(),
                title: String::new(),
                body: String::new(),
                body_html: String::new(),
                created_at: 0,
                updated_at: 0,
                properties: crate::model::Properties::new(),
            }));
        }
        // A relationship needs two ends: the marked node, or any live one.
        let end = if mark_node {
            Some(node)
        } else {
            self.nodes.keys().next()
        };
        if let Some(end) = end.filter(|_| edge > 0 && !self.edges.contains_key(&edge)) {
            ops.push(WalOp::UpsertEdge(Edge {
                id: edge,
                uuid: [0; 16],
                from_id: end,
                to_id: end,
                kind: String::new(),
                weight: 0.0,
                created_at: 0,
                properties: crate::model::Properties::new(),
            }));
            ops.push(WalOp::DeleteEdge(edge));
        }
        if mark_node {
            ops.push(WalOp::DeleteNode(node));
        }
        ops
    }

    /// Hand the snapshot form of the state to `f` one op at a time, in the
    /// order [`to_wal_ops`](Self::to_wal_ops) lists them, so a caller that
    /// writes them out (compaction) never holds a copy of the whole graph.
    /// Stops at the first error `f` returns.
    fn for_each_wal_op(&self, mut f: impl FnMut(WalOp) -> Result<()>) -> Result<()> {
        let mut memo = ReadMemo::default();
        let mut nodes: Vec<(u64, &Rec<Node>)> = self.nodes.iter().collect();
        nodes.sort_unstable_by_key(|(id, _)| *id);
        for (id, rec) in nodes {
            // A record that cannot be read back stops the pass: a compaction
            // must never write a log without it.
            let node = self
                .load_uncached(rec, &mut memo)
                .ok_or_else(|| unreadable("node", id))?;
            f(WalOp::UpsertNode(node))?;
        }
        let mut edge = |id: u64, rec: &Rec<Edge>| -> Result<()> {
            let edge = self
                .load_uncached(rec, &mut memo)
                .ok_or_else(|| unreadable("relationship", id))?;
            f(WalOp::UpsertEdge(edge))
        };
        if self.edges.base().is_some() {
            // Read from the store in id order.
            for found in self.edges.try_iter() {
                let (id, rec) = found.map_err(unreadable_page)?;
                edge(id, &rec)?;
            }
        } else {
            let mut ids: Vec<u64> = self.edges.keys().collect();
            ids.sort_unstable();
            for id in ids {
                if let Some(rec) = self.edges.get(&id) {
                    edge(id, &rec)?;
                }
            }
        }
        // Embeddings last, id-ascending, so compaction/dump preserves the
        // durable embedding store (issue #446).
        let mut embs: Vec<(&u64, &Arc<Vec<f32>>)> = self.embeddings.iter().collect();
        embs.sort_by_key(|(id, _)| **id);
        for (id, vec) in embs {
            f(WalOp::SetEmbedding(*id, (**vec).clone()))?;
        }
        // Unresolved prepared transactions last (#556), so a compaction or a
        // dump never forgets an in-doubt transaction.
        for (gid, entry) in &self.prepared {
            f(WalOp::Prepare {
                gid: gid.clone(),
                prepared_at_ms: entry.prepared_at_ms,
                ops: entry.ops.clone(),
            })?;
        }
        // Heuristic outcomes too, so a late commit is still told after a
        // compaction.
        for gid in &self.heuristic {
            f(WalOp::RollbackPrepared {
                gid: gid.clone(),
                heuristic: true,
            })?;
        }
        Ok(())
    }

    /// Apply one [`WalOp`] during replay. Upserts re-insert a stored record
    /// verbatim (ids/uuids/timestamps preserved) and advance the id counters so
    /// a post-recovery create never reuses an id; deletes mirror the live paths.
    /// Derived structures (adjacency, title and kind indexes) are rebuilt from
    /// the record.
    fn apply_wal_op(&mut self, op: WalOp) {
        match op {
            WalOp::UpsertNode(node) => {
                // A replacing upsert may change the record's title and/or kind;
                // clone the previous record so the derived indexes can be moved
                // off the old values before the new record lands.
                let old = self.node(node.id).map(|a| (*a).clone());
                if let Some(ref old) = old {
                    self.unindex_title(node.id, &old.title);
                    self.unindex_node_kind(node.id, &old.kind);
                    self.unindex_unique(old);
                }
                self.index_title(node.id, &node.title);
                self.index_unique(&node);
                self.index_node_kind(node.id, &node.kind);
                self.ids.observe_node(node.id);
                self.observe_updated_at(node.updated_at);
                self.nodes.insert(node.id, Rec::Mem(Arc::new(node)));
            }
            WalOp::DeleteNode(id) => {
                if let Some(node) = self.node(id).map(|a| (*a).clone()) {
                    let edge_ids: Vec<u64> = self
                        .incident_entries(id, Direction::Both)
                        .into_iter()
                        .map(|e| e.edge_id)
                        .collect();
                    for eid in edge_ids {
                        self.remove_edge(eid);
                    }
                    self.unindex_title(id, &node.title);
                    self.unindex_node_kind(id, &node.kind);
                    self.unindex_unique(&node);
                    self.nodes.remove(&id);
                    self.out_adj.remove(&id);
                    self.in_adj.remove(&id);
                    // Cascade the embedding, same as the live delete path.
                    self.embeddings.remove(&id);
                }
            }
            WalOp::UpsertEdge(edge) => {
                // On update, drop the old adjacency entries before re-adding.
                if self.edges.contains_key(&edge.id) {
                    self.remove_edge(edge.id);
                }
                let kind_id = self.intern_kind(&edge.kind);
                insert_adj_sorted(
                    self.out_adj.entry_or_default(edge.from_id),
                    AdjEntry {
                        edge_id: edge.id,
                        neighbor_id: edge.to_id,
                        kind_id,
                    },
                );
                insert_adj_sorted(
                    self.in_adj.entry_or_default(edge.to_id),
                    AdjEntry {
                        edge_id: edge.id,
                        neighbor_id: edge.from_id,
                        kind_id,
                    },
                );
                self.ids.observe_edge(edge.id);
                self.edges.insert(edge.id, Rec::Mem(Arc::new(edge)));
            }
            WalOp::DeleteEdge(id) => self.remove_edge(id),
            WalOp::SetEmbedding(id, vector) => {
                self.embeddings.insert(id, Arc::new(vector));
            }
            WalOp::DeleteEmbedding(id) => {
                self.embeddings.remove(&id);
            }
            WalOp::Prepare {
                gid,
                prepared_at_ms,
                ops,
            } => {
                // The records it creates hold their ids until it is
                // resolved: none is handed out again meanwhile, after a
                // restart either.
                for op in &ops {
                    match op {
                        WalOp::UpsertNode(node) => self.ids.observe_node(node.id),
                        WalOp::UpsertEdge(edge) => self.ids.observe_edge(edge.id),
                        _ => {}
                    }
                }
                // A new prepare reusing a gid starts afresh.
                self.heuristic.remove(&gid);
                self.prepared.insert(
                    gid,
                    PreparedEntry {
                        prepared_at_ms,
                        ops,
                    },
                );
            }
            // Applied at the resolution point, not at `Prepare`: an in-place
            // writer may log a change that became visible before the
            // transaction began *after* the `Prepare` line, and applying the
            // write set here keeps the runtime order (RFC §2.4a).
            WalOp::CommitPrepared { gid } => {
                if let Some(entry) = self.prepared.remove(&gid) {
                    for op in entry.ops {
                        self.apply_wal_op(op);
                    }
                }
            }
            WalOp::RollbackPrepared { gid, heuristic } => {
                self.prepared.remove(&gid);
                if heuristic {
                    self.heuristic.insert(gid);
                }
            }
        }
    }

    /// Remove an edge and its adjacency entries. A missing id is a no-op;
    /// callers that must error (`delete_edge`) check existence first.
    fn remove_edge(&mut self, id: u64) {
        let Some(edge) = self.edges.remove(&id) else {
            return;
        };
        // The slot keeps where the edge starts; where it ends is the
        // neighbour of its entry there.
        let from_id = edge.pin();
        let mut to_id = None;
        if let Some(v) = self.out_adj.get_mut(&from_id) {
            if let Some(at) = v.iter().position(|e| e.edge_id == id) {
                to_id = Some(v.remove(at).neighbor_id);
            }
        }
        if let Some(v) = to_id.and_then(|to_id| self.in_adj.get_mut(&to_id)) {
            v.retain(|e| e.edge_id != id);
        }
    }

    /// Check every declared constraint against the current node set, returning
    /// the first [`ConstraintViolation`] found: a node missing a required
    /// property, or two nodes sharing a unique value or tuple. Labels include
    /// secondary labels; nodes without (all of) a unique tuple are not
    /// constrained by it.
    fn validate_constraints(&self) -> std::result::Result<(), ConstraintViolation> {
        for node in self.node_arcs() {
            self.check_exists(&node)?;
        }
        for c in &self.constraints {
            let Some((kind, properties)) = c.unique_tuple() else {
                continue;
            };
            let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
            for n in self.node_arcs().filter(|n| has_label(n, kind)) {
                if let Some(key) = tuple_key(&n, properties) {
                    if !seen.insert(key.clone()) {
                        return Err(ConstraintViolation {
                            kind: kind.to_string(),
                            message: format!(
                                "duplicate value {} for unique {}",
                                describe_key(&key),
                                describe_properties(properties)
                            ),
                        });
                    }
                }
            }
        }
        Ok(())
    }
}

/// Whether `node` carries `label` as its primary kind or a secondary label.
/// The error for a record whose values on disk cannot be read back.
fn unreadable(what: &str, id: u64) -> CoreError {
    std::io::Error::new(
        std::io::ErrorKind::InvalidData,
        format!("the values of {what} {id} cannot be read back from the write-ahead log"),
    )
    .into()
}

fn unreadable_page(page: u64) -> CoreError {
    std::io::Error::new(
        std::io::ErrorKind::InvalidData,
        format!("page {page} of the relationship store cannot be read or does not check"),
    )
    .into()
}

#[cfg(not(target_arch = "wasm32"))]
fn unreadable_list_page(page: u64) -> CoreError {
    std::io::Error::new(
        std::io::ErrorKind::InvalidData,
        format!("page {page} of the neighbour store cannot be read or does not check"),
    )
    .into()
}

fn has_label(node: &Node, label: &str) -> bool {
    node.kind == label
        || crate::labels::secondary_labels(node)
            .iter()
            .any(|l| l == label)
}

/// The comparable value `node` holds for a UNIQUE constraint on `property`,
/// or `None` when it has none: the property-map entry (unless `null`), else
/// a non-empty `title` / `body` field. JSON text keeps the type (`1` vs `"1"`).
fn unique_key(node: &Node, property: &str) -> Option<String> {
    match node.properties.get(property).as_deref() {
        Some(serde_json::Value::Null) => None,
        Some(value) => Some(value.to_string()),
        None => {
            let field = match property {
                "title" => &node.title,
                "body" => &node.body,
                _ => return None,
            };
            (!field.is_empty()).then(|| serde_json::Value::String(field.clone()).to_string())
        }
    }
}

/// Separates the values of a property tuple in a lookup key. JSON text
/// escapes control characters, so it never occurs inside a value.
const TUPLE_SEPARATOR: char = '\u{1f}';

/// The comparable key of `node`'s values for `properties`, or `None` when it
/// lacks any of them (see [`unique_key`]).
fn tuple_key(node: &Node, properties: &[String]) -> Option<String> {
    let mut key = String::new();
    for (i, property) in properties.iter().enumerate() {
        if i > 0 {
            key.push(TUPLE_SEPARATOR);
        }
        key.push_str(&unique_key(node, property)?);
    }
    Some(key)
}

/// `` `email` `` for one property, `` (`first`, `last`) `` for a tuple.
fn describe_properties(properties: &[String]) -> String {
    match properties {
        [one] => format!("`{one}`"),
        many => format!(
            "({})",
            many.iter()
                .map(|p| format!("`{p}`"))
                .collect::<Vec<_>>()
                .join(", ")
        ),
    }
}

/// A lookup key as the values it holds: `"a@x"` or `("ann", "lee")`.
fn describe_key(key: &str) -> String {
    if key.contains(TUPLE_SEPARATOR) {
        format!(
            "({})",
            key.split(TUPLE_SEPARATOR).collect::<Vec<_>>().join(", ")
        )
    } else {
        key.to_string()
    }
}

/// A schema constraint a [`NativeGraph`] enforces - Neo4j's node
/// constraints: UNIQUE (on one property or a tuple), property existence
/// (`IS NOT NULL`) and NODE KEY.
///
/// All of them cover the nodes carrying the label `kind` as primary kind or
/// secondary label. `title` and `body` read the node's own fields unless the
/// property map has an entry of that name; an empty field and a `null` value
/// are no value. Values compare by type and content (`1` ≠ `"1"`).
///
/// Uniqueness is checked on every node write. Existence is checked on every
/// write made outside a transaction and, inside one, at commit - so a
/// transaction may create a node and set its required properties afterwards.
///
/// ```
/// use drevo_core::engine::GraphEngine;
/// use drevo_core::model::{NewNode, Properties};
/// use drevo_core::native::{Constraint, NativeGraph};
///
/// let g = NativeGraph::new();
/// g.add_constraint(Constraint::PropertyExists {
///     kind: "User".into(),
///     property: "email".into(),
/// })
/// .unwrap();
/// let user = NewNode {
///     kind: "User".into(),
///     title: "ada".into(),
///     body: String::new(),
///     body_html: String::new(),
///     properties: Properties::default(),
/// };
/// // No `email`: the write is refused.
/// assert!(g.create_node(user).is_err());
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Constraint {
    /// No two nodes of `kind` share a value of `property`. Nodes without a
    /// value are not constrained.
    UniqueNodeProperty {
        /// The node kind (label) the constraint applies to.
        kind: String,
        /// The property whose value must be unique within that kind.
        property: String,
    },
    /// No two nodes of `kind` share the combination of values of
    /// `properties`. Nodes lacking any of them are not constrained.
    UniqueNodeProperties {
        /// The node kind (label) the constraint applies to.
        kind: String,
        /// The properties whose combination must be unique, in order.
        properties: Vec<String>,
    },
    /// Every node of `kind` carries `property` (Neo4j `IS NOT NULL`).
    PropertyExists {
        /// The node kind the constraint applies to.
        kind: String,
        /// The property every such node must have.
        property: String,
    },
    /// Every node of `kind` carries all of `properties`, and no two share
    /// their combination - Neo4j's NODE KEY.
    NodeKey {
        /// The node kind the constraint applies to.
        kind: String,
        /// The properties whose combination forms the key.
        properties: Vec<String>,
    },
}

impl Constraint {
    /// The label and property tuple this constraint keeps unique, if any.
    fn unique_tuple(&self) -> Option<(&str, &[String])> {
        match self {
            Constraint::UniqueNodeProperty { kind, property } => {
                Some((kind, std::slice::from_ref(property)))
            }
            Constraint::UniqueNodeProperties { kind, properties }
            | Constraint::NodeKey { kind, properties } => Some((kind, properties)),
            Constraint::PropertyExists { .. } => None,
        }
    }

    /// Whether this constraint requires properties to be present.
    fn requires_presence(&self) -> bool {
        matches!(
            self,
            Constraint::PropertyExists { .. } | Constraint::NodeKey { .. }
        )
    }
}

/// The details of a [`Constraint`] that was violated: the node kind and a
/// human-readable description.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConstraintViolation {
    /// The node kind whose constraint was violated.
    pub kind: String,
    /// A human-readable description of the violation.
    pub message: String,
}

impl std::fmt::Display for ConstraintViolation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "constraint on `{}` violated: {}",
            self.kind, self.message
        )
    }
}

impl std::error::Error for ConstraintViolation {}

/// Why a [`NativeTx::commit`] failed. Both cases leave the graph unchanged and
/// the transaction's writes discarded. A local error type, so the crate-wide
/// [`CoreError`] is not widened.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CommitError {
    /// The graph changed since the transaction began (optimistic conflict);
    /// retry against the new state.
    Conflict,
    /// The transaction's writes would violate a declared [`Constraint`].
    Constraint(ConstraintViolation),
    /// Writing the transaction to the write-ahead log failed (durable engine
    /// only). The transaction is not applied; the message is the I/O error.
    Io(String),
    /// Two-phase commit: a transaction is prepared, and every other
    /// write is refused until it is resolved (the prepared fence). Retryable;
    /// carries the pending global transaction ids.
    PreparedPending(Vec<String>),
    /// The store is read-only ([`NativeGraph::is_read_only`]); nothing was
    /// written.
    ReadOnly,
    /// The committing code refused the transaction before handing it to the
    /// engine - for example because a database trigger that runs before the
    /// commit failed. Nothing was written; carries the reason.
    Rejected(String),
}

impl std::fmt::Display for CommitError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CommitError::Conflict => write!(
                f,
                "transaction conflict: the graph changed since the transaction began; retry"
            ),
            CommitError::Constraint(v) => write!(f, "{v}"),
            CommitError::Io(e) => write!(f, "write-ahead log write failed: {e}"),
            CommitError::PreparedPending(gids) => write!(
                f,
                "writes are paused while prepared transaction(s) {} await resolution; retry",
                gids.join(", ")
            ),
            CommitError::ReadOnly => write!(f, "{READ_ONLY_MESSAGE}"),
            CommitError::Rejected(reason) => write!(f, "commit refused: {reason}"),
        }
    }
}

impl std::error::Error for CommitError {}

/// What [`CoreError::ReadOnly`] and the transaction errors' `ReadOnly` say.
const READ_ONLY_MESSAGE: &str = "the database is read-only";

/// Why [`NativeGraph::tx_prepare`] failed. Every case closes the
/// transaction and leaves nothing prepared.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PrepareError {
    /// The id names no open registered transaction (never begun, or already
    /// committed, rolled back or prepared).
    UnknownTransaction,
    /// A commit the transaction did not see wrote what it wrote, as for
    /// [`CommitError::Conflict`] (optimistic conflict).
    Conflict,
    /// The transaction's writes would violate a declared [`Constraint`].
    Constraint(ConstraintViolation),
    /// A transaction is already prepared under this `gid`.
    DuplicateGid(String),
    /// The transaction touches what a prepared transaction wrote, or the two
    /// could not both commit under a declared constraint; carries the gids
    /// of the prepared transactions. Retry once they are resolved.
    PreparedPending(Vec<String>),
    /// Writing the `Prepare` record failed; nothing was prepared.
    Io(String),
    /// The store is read-only ([`NativeGraph::is_read_only`]).
    ReadOnly,
    /// The preparing code refused the transaction before handing it to the
    /// engine, as [`CommitError::Rejected`]; carries the reason.
    Rejected(String),
}

impl std::fmt::Display for PrepareError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PrepareError::UnknownTransaction => {
                write!(f, "unknown or already-closed transaction")
            }
            PrepareError::Conflict => write!(
                f,
                "transaction conflict: the graph changed since the transaction began; retry"
            ),
            PrepareError::Constraint(v) => write!(f, "{v}"),
            PrepareError::DuplicateGid(gid) => {
                write!(f, "a transaction is already prepared as {gid:?}")
            }
            PrepareError::PreparedPending(gids) => write!(
                f,
                "writes are paused while prepared transaction(s) {} await resolution; retry",
                gids.join(", ")
            ),
            PrepareError::Io(e) => write!(f, "write-ahead log write failed: {e}"),
            PrepareError::ReadOnly => write!(f, "{READ_ONLY_MESSAGE}"),
            PrepareError::Rejected(reason) => write!(f, "prepare refused: {reason}"),
        }
    }
}

impl std::error::Error for PrepareError {}

/// Why [`NativeGraph::commit_prepared`] / [`NativeGraph::rollback_prepared`]
/// failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResolveError {
    /// No transaction is prepared under this `gid` (never prepared, or
    /// already resolved).
    UnknownGid(String),
    /// The server rolled the transaction back heuristically (the opt-in
    /// prepared-transaction timeout), so it cannot be committed: the
    /// coordinator's decision was overridden and must be reconciled.
    HeuristicRollback(String),
    /// Writing the resolution record failed; the transaction stays prepared
    /// and the call can be retried.
    Io(String),
    /// The store is read-only ([`NativeGraph::is_read_only`]); the
    /// transaction stays prepared.
    ReadOnly,
}

impl std::fmt::Display for ResolveError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ResolveError::UnknownGid(gid) => write!(f, "no transaction is prepared as {gid:?}"),
            ResolveError::HeuristicRollback(gid) => write!(
                f,
                "transaction {gid:?} was rolled back heuristically after the prepared-transaction \
                 timeout; it cannot be committed"
            ),
            ResolveError::Io(e) => write!(f, "write-ahead log write failed: {e}"),
            ResolveError::ReadOnly => write!(f, "{READ_ONLY_MESSAGE}"),
        }
    }
}

impl std::error::Error for ResolveError {}

/// One prepared transaction, as reported by [`NativeGraph::list_prepared`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreparedInfo {
    /// The coordinator's global transaction id.
    pub gid: String,
    /// When it was prepared (Unix ms).
    pub prepared_at_ms: i64,
    /// Number of write operations in its write set.
    pub op_count: usize,
}

/// A prepared transaction's durable state inside [`Inner`].
#[derive(Debug, Clone)]
struct PreparedEntry {
    prepared_at_ms: i64,
    ops: Vec<WalOp>,
}

/// One entry in the write-ahead log: the durable,
/// replayable record of a single graph mutation. Upserts carry the **applied**
/// record (id/uuid/timestamps already assigned) so replay is deterministic and
/// never regenerates them; deletes carry the id. Appended in commit order and
/// replayed in order by [`NativeGraph::replay`] to reconstruct the in-memory
/// graph after a restart.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum WalOp {
    /// Insert or replace a node (create and update both log this).
    UpsertNode(Node),
    /// Delete a node (and, on replay, cascade its incident edges).
    DeleteNode(u64),
    /// Insert or replace an edge (create and update both log this).
    UpsertEdge(Edge),
    /// Delete an edge.
    DeleteEdge(u64),
    /// Insert or replace a node's embedding vector. The durable,
    /// typed embedding store - independent of node `properties`, keyed by node
    /// id.
    SetEmbedding(u64, Vec<f32>),
    /// Delete a node's embedding (idempotent).
    DeleteEmbedding(u64),
    /// Two-phase commit: a transaction prepared under `gid`, with its
    /// write set. Applied to the graph only when a matching
    /// [`WalOp::CommitPrepared`] follows; unresolved at the end of the log, it
    /// is restored as prepared (and the write fence is raised).
    Prepare {
        /// The coordinator's global transaction id.
        gid: String,
        /// When it was prepared (Unix ms).
        prepared_at_ms: i64,
        /// The transaction's write set, in commit order.
        ops: Vec<WalOp>,
    },
    /// Two-phase commit: apply the write set prepared under `gid`.
    CommitPrepared {
        /// The global transaction id being committed.
        gid: String,
    },
    /// Two-phase commit: discard the write set prepared under `gid`.
    RollbackPrepared {
        /// The global transaction id being rolled back.
        gid: String,
        /// `true` for a heuristic rollback taken by the server after the
        /// prepared-transaction timeout, not decided by the coordinator. The
        /// outcome is remembered, so a late `commit_prepared` reports
        /// [`ResolveError::HeuristicRollback`]. Absent in older records.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        heuristic: bool,
    },
}

/// How long tombstones are kept, in milliseconds; for ever unless set
/// ([`NativeGraph::set_tombstone_retention`]).
struct TombstoneRetention(std::sync::atomic::AtomicI64);

impl Default for TombstoneRetention {
    fn default() -> Self {
        TombstoneRetention(std::sync::atomic::AtomicI64::new(-1))
    }
}

impl TombstoneRetention {
    fn set(&self, keep: Option<std::time::Duration>) {
        let ms = keep.map_or(-1, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX));
        self.0.store(ms, std::sync::atomic::Ordering::Relaxed);
    }

    /// The retention in milliseconds; `None` for ever.
    fn get(&self) -> Option<i64> {
        let ms = self.0.load(std::sync::atomic::Ordering::Relaxed);
        (ms >= 0).then_some(ms)
    }
}

/// The graph engine: an in-memory [`GraphEngine`], optionally durable through
/// a write-ahead log ([`open_durable`](Self::open_durable)). See the
/// [module docs](self) for the guarantees.
#[derive(Default)]
pub struct NativeGraph {
    inner: RwLock<Arc<Inner>>,
    /// The write-ahead log sink, when the engine was opened durable via
    /// [`open_durable`](Self::open_durable). `None` for an in-memory-only
    /// engine ([`new`](Self::new)). Each direct write appends and fsyncs before
    /// returning, so an acknowledged write survives a crash.
    #[cfg(not(target_arch = "wasm32"))]
    wal: Option<std::sync::Mutex<WalSink>>,
    /// Registered (session-owned) transactions, keyed by [`NativeTxId`] -
    /// the executor-facing form of [`Self::begin`]: a Bolt
    /// session keeps only the id between statements and re-derives an
    /// ephemeral [`NativeTxEngine`] per statement, so no borrow outlives a
    /// statement. Slots are removed by commit / rollback.
    reg_txs: std::sync::Mutex<HashMap<u64, TxSlot>>,
    /// Monotonic source of registered-transaction ids (starts at 1).
    next_reg_tx: std::sync::atomic::AtomicU64,
    /// The ordered change-feed: every committed write, in commit order, as a
    /// [`WalOp`]. Secondary
    /// indexes off the graph seam (FTS, vector) keep themselves current by
    /// **tailing** this feed - snapshot the graph once, then apply each change
    /// since a cursor - instead of coupling to the write path. See
    /// [`changes_since`](Self::changes_since).
    feed: std::sync::Mutex<ChangeFeed>,
    /// Group-commit coordinator for durable writes: one `fsync`
    /// amortized across every write concurrently enqueued, so autocommit write
    /// throughput under concurrency is not one-fsync-per-edge. Idle for an
    /// in-memory engine (nothing to flush).
    #[cfg(not(target_arch = "wasm32"))]
    group: GroupCommit,
    /// This replica's stable identity (the multi-writer/P2P substrate).
    /// Persisted next to the WAL as `origin.json` for a durable
    /// store ([`open_durable`](Self::open_durable)); a fresh random ephemeral
    /// id for an in-memory one. Paired with [`clock`] it stamps autocommit
    /// writes with a total, causally-ordered [`Stamp`].
    origin: OriginId,
    /// The Hybrid Logical Clock issuing causal timestamps for this replica.
    clock: std::sync::Mutex<HlcClock>,
    /// The causal [`Stamp`] of each **live** node/edge's last autocommit write
    /// or applied upsert. A create/update sets it, a delete moves it into
    /// [`tombstones`]; queried via [`stamp_of`]. A durable store keeps it in the
    /// stamp log next to the WAL ([`stamp_log`]), so it survives a reopen.
    ///
    /// [`tombstones`]: Self::tombstones
    /// [`stamp_log`]: Self::stamp_log
    stamps: RwLock<StampTable>,
    /// The [`Tomb`] of each **deleted** node/edge - its causal [`Stamp`] plus the
    /// entity's `uuid`. Kept disjoint from [`stamps`]: a target is
    /// either live (in `stamps`) or deleted (here), and the greater stamp wins.
    /// Tombstones let a [`Delta`] carry deletes so a peer converges on removals,
    /// not just upserts; the stored `uuid` lets the receiver remap the deletion
    /// onto its own local id. A durable store checkpoints it to
    /// `tombstones.json` next to the WAL.
    ///
    /// [`stamps`]: Self::stamps
    tombstones: RwLock<HashMap<StampTarget, Tomb>>,
    /// How long a tombstone is kept, by its stamp's wall clock
    /// ([`set_tombstone_retention`]).
    ///
    /// [`set_tombstone_retention`]: Self::set_tombstone_retention
    tombstone_retention: TombstoneRetention,
    /// Held by [`apply_delta`](Self::apply_delta) from start to end, before any
    /// other lock.
    merging: std::sync::Mutex<()>,
    /// Held while the tombstone table is written to its file. Taken after the
    /// graph's lock and before the log's.
    #[cfg(not(target_arch = "wasm32"))]
    tombstone_file: std::sync::Mutex<()>,
    /// The stamp log of a durable store: `stamps.jsonl` next to the WAL, one
    /// `[target, stamp]` line per stamp set, appended as stamps are set and
    /// rewritten to one line per live entity on open, on WAL compaction and
    /// once it grows large. `None` for an in-memory engine.
    #[cfg(not(target_arch = "wasm32"))]
    stamp_log: std::sync::Mutex<Option<StampLog>>,
    /// The held exclusive-open lock for a durable store: the open
    /// lock-sidecar file whose advisory `flock`/`LockFileEx` this handle owns.
    /// Kept for the engine's whole lifetime so a second `open_durable` on the
    /// same path fails with [`CoreError::Locked`](crate::error::CoreError::Locked)
    /// instead of interleaving WAL appends and corrupting the log. Dropping the
    /// handle (or the process dying) closes the fd and releases the lock, so a
    /// crash never leaves a stale lock that would block the restart flow.
    /// `None` for an in-memory engine - nothing on disk to guard.
    ///
    /// Held purely for its `Drop` side-effect (releasing the advisory lock), so
    /// it is intentionally never read - the leading underscore keeps the
    /// dead-code lint quiet without an `allow`.
    #[cfg(not(target_arch = "wasm32"))]
    _lock: Option<std::fs::File>,
    /// Named sequences ([`crate::sequence`]); `sequences.json` next to the
    /// WAL for a durable store.
    sequences: crate::sequence::Sequences,
    /// The key every log record is sealed with, for an encrypted store.
    #[cfg(not(target_arch = "wasm32"))]
    seal_key: Option<Arc<crate::wal_format::SealKey>>,
    /// The format compaction writes the log in. An existing log
    /// keeps its own format for appends until compaction rewrites it.
    #[cfg(not(target_arch = "wasm32"))]
    wal_target: crate::wal_format::WalFormat,
    /// The current log file's format, readable without the sink lock so a
    /// writer can encode its record before queueing it. Compaction updates it
    /// under the sink lock; the flushing leader re-encodes any record queued
    /// in the old format.
    #[cfg(not(target_arch = "wasm32"))]
    wal_file_format: std::sync::atomic::AtomicU8,
    /// How the store was opened ([`open_report`](Self::open_report)).
    opened: OpenReport,
    /// Every write is refused ([`set_read_only`](Self::set_read_only)).
    read_only: std::sync::atomic::AtomicBool,
    /// Opened with [`open_read_only`](Self::open_read_only): the log was
    /// opened for reading only, so the store can never be made writable.
    opened_read_only: bool,
    /// What the most recent commits touched, by commit sequence.
    history: std::sync::Mutex<CommitHistory>,
    /// The commit sequences the open transactions began at, with how many
    /// began at each. The history keeps only the commits after the oldest.
    active_bases: std::sync::Mutex<BTreeMap<u64, usize>>,
    /// Rejected commits by [`ConflictReason`].
    conflicts: ConflictCounters,
    /// The [`Isolation`] of transactions that do not ask for one.
    isolation: std::sync::atomic::AtomicU8,
    /// How many writes an explicit transaction may buffer; 0 is no limit.
    max_tx_writes: std::sync::atomic::AtomicUsize,
    /// Where the values of records are kept.
    storage: Storage,
    /// Where relationships are kept: [`Relationships::Disk`] only for a
    /// graph that keeps its values on disk in a log that is not sealed.
    relationships: Relationships,
    /// Opened on disk from a log whose records hold more than one entity.
    #[cfg_attr(target_arch = "wasm32", allow(dead_code))] // no file system there
    batched_on_disk: bool,
}

/// Rejected and merged commits - see [`NativeGraph::conflict_stats`].
#[derive(Default)]
struct ConflictCounters {
    overlap: std::sync::atomic::AtomicU64,
    would_pass: std::sync::atomic::AtomicU64,
    history: std::sync::atomic::AtomicU64,
    merged: std::sync::atomic::AtomicU64,
}

/// When an explicit transaction may commit after other transactions
/// committed since it began.
///
/// ```
/// use drevo_core::engine::GraphEngine;
/// use drevo_core::model::{NewNode, NodePatch, Properties};
/// use drevo_core::native::{Isolation, NativeGraph};
///
/// let g = NativeGraph::new();
/// let note = |t: &str| NewNode {
///     kind: "note".into(),
///     title: t.into(),
///     body: String::new(),
///     body_html: String::new(),
///     properties: Properties::default(),
/// };
/// let (a, b) = (g.create_node(note("a")).unwrap(), g.create_node(note("b")).unwrap());
/// let patch = |text: &str| NodePatch { body: Some(text.into()), ..Default::default() };
///
/// // Snapshot (the default): different nodes, both commit.
/// let tx = g.tx_begin();
/// g.tx_engine(tx).unwrap().update_node(a.id, patch("tx")).unwrap();
/// g.update_node(b.id, patch("direct")).unwrap();
/// assert!(g.tx_commit(tx).is_ok());
///
/// // Serializable: any commit in between is a conflict.
/// let tx = g.tx_begin_with(Isolation::Serializable);
/// g.tx_engine(tx).unwrap().update_node(a.id, patch("tx")).unwrap();
/// g.update_node(b.id, patch("direct again")).unwrap();
/// assert!(g.tx_commit(tx).is_err());
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Isolation {
    /// The transaction commits unless a commit it did not see wrote a node
    /// or relationship it also wrote, or deleted a node a relationship it
    /// wrote depends on. It reads one snapshot, so two transactions that
    /// each read what the other writes can both commit (write skew).
    #[default]
    Snapshot,
    /// The transaction commits only if nothing at all was committed since it
    /// began: every committed history is serializable, and concurrent
    /// transactions take turns.
    Serializable,
}

impl Isolation {
    fn to_u8(self) -> u8 {
        match self {
            Isolation::Snapshot => 0,
            Isolation::Serializable => 1,
        }
    }
    fn from_u8(v: u8) -> Self {
        if v == 1 {
            Isolation::Serializable
        } else {
            Isolation::Snapshot
        }
    }
}

/// [`crate::wal_format::WalFormat`] ⇄ `u8`, for [`NativeGraph::wal_file_format`].
#[cfg(not(target_arch = "wasm32"))]
fn wal_format_to_u8(f: crate::wal_format::WalFormat) -> u8 {
    use crate::wal_format::WalFormat;
    match f {
        WalFormat::Json => 0,
        WalFormat::Cbor => 1,
        WalFormat::MsgPack => 2,
        WalFormat::CborZstd => 3,
        WalFormat::CborCompact => 4,
        WalFormat::CborCompactZstd => 5,
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn wal_format_from_u8(v: u8) -> crate::wal_format::WalFormat {
    use crate::wal_format::WalFormat;
    match v {
        1 => WalFormat::Cbor,
        2 => WalFormat::MsgPack,
        3 => WalFormat::CborZstd,
        4 => WalFormat::CborCompact,
        5 => WalFormat::CborCompactZstd,
        _ => WalFormat::Json,
    }
}

/// A tombstone: the causal [`Stamp`] of a delete plus the deleted entity's
/// `uuid`, so the deletion can be carried in a [`Delta`] and remapped by `uuid`
/// on the receiver. Serializable so the tombstone table can be
/// checkpointed to a sidecar and survive a restart.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
struct Tomb {
    stamp: Stamp,
    uuid: [u8; 16],
}

/// `uuid → receiver-local-id` resolution for a single [`NativeGraph::apply_delta`]
/// batch. Indexes the receiver's live nodes/edges and its
/// tombstones once, then stays current as new ids are minted, so every change in
/// the delta is remapped from the sender's id space into ours by `uuid`.
struct Remap {
    /// Live node `uuid → local id`.
    node: HashMap<[u8; 16], u64>,
    /// Live edge `uuid → local id`.
    edge: HashMap<[u8; 16], u64>,
    /// Deleted `uuid → its anchored [`StampTarget`]` (the local id the tombstone
    /// is keyed by), for LWW against a re-delivered or superseding write.
    tomb: HashMap<[u8; 16], StampTarget>,
}

/// A node or edge addressed by id, for the per-entity causal stamp table
/// ([`NativeGraph::stamp_of`]). Serializable so the tombstone table can be
/// checkpointed to disk.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum StampTarget {
    /// The node with this id.
    Node(u64),
    /// The edge with this id.
    Edge(u64),
}

/// The live [`Stamp`] of every node and edge, in id-indexed tables (see
/// [`crate::dense_map::DenseMap`]) - one slot per entity instead of a hash
/// table entry. A slot keeps the stamp packed ([`PackedStamp`]): the
/// replica is a number into the table's list of replicas.
#[derive(Debug, Clone, Default)]
struct StampTable {
    nodes: crate::dense_map::DenseMap<PackedStamp>,
    edges: crate::dense_map::DenseMap<PackedStamp>,
    /// Every replica a stamp names; a packed stamp keeps its place here,
    /// counted from one.
    origins: Vec<OriginId>,
}

/// A [`Stamp`] as a [`StampTable`] slot keeps it, in 16 bytes instead of
/// 32: the replica is its number in [`StampTable::origins`], counted from
/// one, so an empty slot needs no tag of its own.
#[derive(Debug, Clone, Copy)]
struct PackedStamp {
    wall_ms: i64,
    counter: u32,
    origin: std::num::NonZeroU32,
}

const _: () = assert!(std::mem::size_of::<Option<PackedStamp>>() == 16);

impl StampTable {
    fn side(&self, target: StampTarget) -> (&crate::dense_map::DenseMap<PackedStamp>, u64) {
        match target {
            StampTarget::Node(id) => (&self.nodes, id),
            StampTarget::Edge(id) => (&self.edges, id),
        }
    }

    fn side_mut(
        &mut self,
        target: StampTarget,
    ) -> (&mut crate::dense_map::DenseMap<PackedStamp>, u64) {
        match target {
            StampTarget::Node(id) => (&mut self.nodes, id),
            StampTarget::Edge(id) => (&mut self.edges, id),
        }
    }

    /// `stamp` packed, its replica added to the list if it is new.
    fn pack(&mut self, stamp: Stamp) -> PackedStamp {
        let at = match self.origins.iter().position(|o| *o == stamp.origin()) {
            Some(at) => at,
            None => {
                self.origins.push(stamp.origin());
                self.origins.len() - 1
            }
        };
        let origin = u32::try_from(at + 1)
            .ok()
            .and_then(std::num::NonZeroU32::new)
            .unwrap_or(std::num::NonZeroU32::MAX);
        PackedStamp {
            wall_ms: stamp.hlc().wall_ms(),
            counter: stamp.hlc().counter(),
            origin,
        }
    }

    fn unpack(&self, p: &PackedStamp) -> Stamp {
        let origin = self
            .origins
            .get(p.origin.get() as usize - 1)
            .copied()
            .unwrap_or_default();
        Stamp::new(Hlc::new(p.wall_ms, p.counter), origin)
    }

    fn get(&self, target: &StampTarget) -> Option<Stamp> {
        let (side, id) = self.side(*target);
        side.get(&id).map(|p| self.unpack(p))
    }

    fn insert(&mut self, target: StampTarget, stamp: Stamp) -> Option<Stamp> {
        let packed = self.pack(stamp);
        let (side, id) = self.side_mut(target);
        let old = side.insert(id, packed);
        old.map(|p| self.unpack(&p))
    }

    fn remove(&mut self, target: &StampTarget) -> Option<Stamp> {
        let (side, id) = self.side_mut(*target);
        let old = side.remove(&id);
        old.map(|p| self.unpack(&p))
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn len(&self) -> usize {
        self.nodes.len() + self.edges.len()
    }

    /// Every `(target, stamp)`: nodes, then edges.
    fn iter(&self) -> impl Iterator<Item = (StampTarget, Stamp)> + '_ {
        self.nodes
            .iter()
            .map(|(id, s)| (StampTarget::Node(id), self.unpack(s)))
            .chain(
                self.edges
                    .iter()
                    .map(|(id, s)| (StampTarget::Edge(id), self.unpack(s))),
            )
    }

    fn values(&self) -> impl Iterator<Item = Stamp> + '_ {
        self.iter().map(|(_, s)| s)
    }
}

/// Mint a fresh random replica [`OriginId`] from the random bits of a UUIDv7
/// (its last 8 bytes are host-random). Collision-safe enough to identify a
/// replica without coordination.
fn mint_origin() -> OriginId {
    let uuid = crate::model::new_uuid_v7();
    let mut tail = [0u8; 8];
    tail.copy_from_slice(&uuid[8..16]);
    OriginId(u64::from_be_bytes(tail))
}

/// The prefix of the files indexes keep next to a log (see
/// [`NativeGraph::disk_index_path`]).
#[cfg(not(target_arch = "wasm32"))]
const INDEX_FILE: &str = "index-";

/// Remove every index file next to the log at `wal_path`.
#[cfg(not(target_arch = "wasm32"))]
fn remove_index_files(wal_path: &std::path::Path) {
    let prefix = sidecar_path(wal_path, INDEX_FILE);
    let (Some(dir), Some(prefix)) = (prefix.parent(), prefix.file_name()) else {
        return;
    };
    let prefix = prefix.to_string_lossy().into_owned();
    let dir = if dir.as_os_str().is_empty() {
        std::path::Path::new(".")
    } else {
        dir
    };
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        if entry.file_name().to_string_lossy().starts_with(&prefix) {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

/// The sidecar `name` of the store whose log is `wal_path`: the log's file
/// name, a dot and `name`, next to it (`a.gbk` → `a.gbk.origin.json`), as the
/// lock (`a.gbk.lock`). Two stores whose logs share a directory therefore
/// keep their own sidecars.
///
/// ```
/// use std::path::{Path, PathBuf};
/// assert_eq!(
///     drevo_core::native::sidecar_path(Path::new("/data/a.gbk"), "origin.json"),
///     PathBuf::from("/data/a.gbk.origin.json"),
/// );
/// ```
#[must_use]
pub fn sidecar_path(wal_path: &std::path::Path, name: &str) -> std::path::PathBuf {
    let mut file = wal_path
        .file_name()
        .map(std::ffi::OsStr::to_os_string)
        .unwrap_or_default();
    file.push(".");
    file.push(name);
    wal_path.with_file_name(file)
}

/// What a store does with a sidecar under its old, fixed name (`origin.json`,
/// as earlier versions named it) in a directory that also holds other
/// stores, where it may be theirs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SharedLegacySidecar {
    /// Leave it: the store starts without it (an origin, the stamps).
    Ignore,
    /// Copy it: taking another store's file only makes this one more
    /// careful (tombstones, sequences).
    Copy,
}

/// The path to read sidecar `name` of the store whose log is `wal_path`
/// from, after bringing a sidecar under its old, fixed name in the directory
/// (`origin.json`, as earlier versions named it) to [`sidecar_path`] when
/// that is missing.
///
/// When the directory holds no other store (no other `<file>.lock` next to an
/// existing `<file>`), the old file is this store's and is renamed. Otherwise
/// it may be another store's, and `shared` decides: ignored, or copied. A
/// read-only store moves nothing: it reads the old file where renaming or
/// copying would have taken it over.
///
/// # Errors
///
/// An I/O error renaming or copying the old file.
pub fn adopt_legacy_sidecar(
    wal_path: &std::path::Path,
    name: &str,
    shared: SharedLegacySidecar,
    read_only: bool,
) -> std::io::Result<std::path::PathBuf> {
    let new = sidecar_path(wal_path, name);
    let legacy = wal_path.with_file_name(name);
    if new.exists() || !legacy.is_file() {
        return Ok(new);
    }
    let alone = !holds_other_stores(wal_path);
    match (alone, shared, read_only) {
        (true, _, true) | (false, SharedLegacySidecar::Copy, true) => Ok(legacy),
        (true, _, false) => {
            std::fs::rename(&legacy, &new)?;
            Ok(new)
        }
        (false, SharedLegacySidecar::Copy, false) => {
            std::fs::copy(&legacy, &new)?;
            Ok(new)
        }
        (false, SharedLegacySidecar::Ignore, _) => Ok(new),
    }
}

/// Whether the directory of `wal_path` holds another store: a `<file>.lock`
/// whose `<file>` exists, other than this store's.
fn holds_other_stores(wal_path: &std::path::Path) -> bool {
    let Some(dir) = wal_path.parent() else {
        return false;
    };
    let dir = if dir.as_os_str().is_empty() {
        std::path::Path::new(".")
    } else {
        dir
    };
    let mine = wal_path.file_name();
    let Ok(entries) = std::fs::read_dir(dir) else {
        return false;
    };
    entries.flatten().any(|entry| {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        name.strip_suffix(".lock").is_some_and(|log| {
            mine.is_none_or(|m| m.to_string_lossy() != log) && dir.join(log).is_file()
        })
    })
}

/// The sidecars of the engine, each with what a store does with its old copy
/// in a shared directory ([`adopt_legacy_sidecar`]).
#[cfg(not(target_arch = "wasm32"))]
const ENGINE_SIDECARS: [(&str, SharedLegacySidecar); 4] = [
    (ORIGIN_SIDECAR, SharedLegacySidecar::Ignore),
    (STAMPS_SIDECAR, SharedLegacySidecar::Ignore),
    (TOMBSTONES_SIDECAR, SharedLegacySidecar::Copy),
    (SEQUENCES_SIDECAR, SharedLegacySidecar::Copy),
];
#[cfg(not(target_arch = "wasm32"))]
const ORIGIN_SIDECAR: &str = "origin.json";
#[cfg(not(target_arch = "wasm32"))]
const STAMPS_SIDECAR: &str = "stamps.jsonl";
#[cfg(not(target_arch = "wasm32"))]
const TOMBSTONES_SIDECAR: &str = "tombstones.json";
#[cfg(not(target_arch = "wasm32"))]
const SEQUENCES_SIDECAR: &str = "sequences.json";

/// Bring the engine's sidecars from their old, fixed names to their
/// per-store names; the paths to read them from, in the order of
/// [`ENGINE_SIDECARS`].
#[cfg(not(target_arch = "wasm32"))]
fn adopt_engine_sidecars(
    wal_path: &std::path::Path,
    read_only: bool,
) -> std::io::Result<[std::path::PathBuf; 4]> {
    let mut paths: [std::path::PathBuf; 4] = Default::default();
    for (slot, (name, shared)) in paths.iter_mut().zip(ENGINE_SIDECARS) {
        *slot = adopt_legacy_sidecar(wal_path, name, shared, read_only)?;
    }
    Ok(paths)
}

/// The replica-identity sidecar path, next to the WAL file.
#[cfg(not(target_arch = "wasm32"))]
fn origin_sidecar(wal_path: &std::path::Path) -> std::path::PathBuf {
    sidecar_path(wal_path, ORIGIN_SIDECAR)
}

/// Load the persisted replica origin from `sidecar`, or mint and persist a new
/// one. A missing or unparseable file mints a fresh id (best-effort persist: a
/// write failure only means a new id on the next boot, never a hard error).
#[cfg(not(target_arch = "wasm32"))]
fn load_or_mint_origin(
    sidecar: &std::path::Path,
    key: Option<&crate::wal_format::SealKey>,
) -> OriginId {
    if let Some(id) = load_origin(sidecar, key) {
        return id;
    }
    let id = mint_origin();
    let _ = persist_origin(sidecar, id, key);
    id
}

/// The persisted replica origin in `sidecar`, if it is there and readable.
#[cfg(not(target_arch = "wasm32"))]
fn load_origin(
    sidecar: &std::path::Path,
    key: Option<&crate::wal_format::SealKey>,
) -> Option<OriginId> {
    let bytes = crate::sealed_file::read(sidecar, key, crate::sealed_file::ORIGIN).ok()??;
    let text = String::from_utf8(bytes).ok()?;
    serde_json::from_str::<OriginId>(text.trim()).ok()
}

/// Persist `origin` to `sidecar` atomically (temp file, then rename). The origin
/// is not a secret, so no restrictive mode is applied.
#[cfg(not(target_arch = "wasm32"))]
fn persist_origin(
    sidecar: &std::path::Path,
    origin: OriginId,
    key: Option<&crate::wal_format::SealKey>,
) -> std::io::Result<()> {
    // `OriginId` is a transparent newtype: it serializes as the bare u64.
    let json = origin.0.to_string();
    crate::sealed_file::write(sidecar, key, crate::sealed_file::ORIGIN, json.as_bytes())
}

/// The tombstone-checkpoint sidecar path, next to the WAL file.
#[cfg(not(target_arch = "wasm32"))]
fn tombstone_sidecar(wal_path: &std::path::Path) -> std::path::PathBuf {
    sidecar_path(wal_path, TOMBSTONES_SIDECAR)
}

/// The exclusive-open lock sidecar path: the WAL path with a `.lock` suffix
/// appended (`native.wal` → `native.wal.lock`). Derived from the *full*
/// WAL filename - not a fixed name in the directory - so two distinct stores
/// sharing one directory get distinct locks. A stable companion file that
/// `compact_wal` never renames, so the advisory lock held on it survives
/// compaction - unlike an flock on the WAL inode, which a compaction rename
/// would swap out from under the guard.
#[cfg(not(target_arch = "wasm32"))]
fn lock_sidecar(wal_path: &std::path::Path) -> std::path::PathBuf {
    let mut name = wal_path.as_os_str().to_os_string();
    name.push(".lock");
    std::path::PathBuf::from(name)
}

/// Take an exclusive, non-blocking advisory lock on `lock_path`, creating the
/// sidecar if absent, and return the held file handle. The lock guards a
/// durable store against a second `open_durable` on the same path: a contended
/// acquisition returns [`CoreError::Locked`], any other failure
/// [`CoreError::Io`]. The lock is *advisory* and tied to the open file
/// description, so it is released automatically when the handle drops or the
/// process dies - a crash never strands a stale lock that would block a restart.
#[cfg(all(unix, not(target_arch = "wasm32")))]
fn acquire_exclusive_lock(lock_path: &std::path::Path) -> Result<std::fs::File> {
    use std::os::unix::io::AsRawFd;
    let file = std::fs::OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(lock_path)?;
    // SAFETY: `flock` takes a valid open fd and the two documented flags; it
    // has no memory-safety preconditions. `file` keeps the fd alive.
    let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    if rc != 0 {
        let err = std::io::Error::last_os_error();
        // `EWOULDBLOCK` (== `EAGAIN` on Linux/macOS) means another handle holds
        // the lock - the double-open we exist to reject.
        if err.raw_os_error() == Some(libc::EWOULDBLOCK) {
            return Err(CoreError::Locked);
        }
        return Err(CoreError::Io(err));
    }
    Ok(file)
}

/// Take a shared, non-blocking advisory lock on `lock_path` for a read-only
/// handle, without creating it: read-only handles share the store, and a
/// writer's exclusive lock and this one exclude each other
/// ([`CoreError::Locked`]). `None` when there is no lock file, as on
/// read-only media where no writer can run either.
#[cfg(all(unix, not(target_arch = "wasm32")))]
fn acquire_shared_lock(lock_path: &std::path::Path) -> Result<Option<std::fs::File>> {
    use std::os::unix::io::AsRawFd;
    let file = match std::fs::File::open(lock_path) {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(CoreError::Io(e)),
    };
    // SAFETY: as in `acquire_exclusive_lock`.
    let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_SH | libc::LOCK_NB) };
    if rc != 0 {
        let err = std::io::Error::last_os_error();
        if err.raw_os_error() == Some(libc::EWOULDBLOCK) {
            return Err(CoreError::Locked);
        }
        return Err(CoreError::Io(err));
    }
    Ok(Some(file))
}

/// Windows counterpart of [`acquire_shared_lock`]: `LockFileEx` without
/// `LOCKFILE_EXCLUSIVE_LOCK` takes a shared lock.
#[cfg(all(windows, not(target_arch = "wasm32")))]
fn acquire_shared_lock(lock_path: &std::path::Path) -> Result<Option<std::fs::File>> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{LockFileEx, LOCKFILE_FAIL_IMMEDIATELY};
    use windows_sys::Win32::System::IO::OVERLAPPED;
    let file = match std::fs::File::open(lock_path) {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(CoreError::Io(e)),
    };
    // SAFETY: as in `acquire_exclusive_lock`.
    let mut overlapped: OVERLAPPED = unsafe { std::mem::zeroed() };
    let ok = unsafe {
        LockFileEx(
            file.as_raw_handle() as _,
            LOCKFILE_FAIL_IMMEDIATELY,
            0,
            u32::MAX,
            u32::MAX,
            &mut overlapped,
        )
    };
    if ok == 0 {
        return Err(CoreError::Locked);
    }
    Ok(Some(file))
}

/// Fallback for targets without an OS lock: no cross-handle guard.
#[cfg(all(not(unix), not(windows), not(target_arch = "wasm32")))]
fn acquire_shared_lock(_lock_path: &std::path::Path) -> Result<Option<std::fs::File>> {
    Ok(None)
}

/// Windows counterpart of [`acquire_exclusive_lock`] using `LockFileEx` with
/// `LOCKFILE_EXCLUSIVE_LOCK | LOCKFILE_FAIL_IMMEDIATELY`. Byte-range lock
/// over the whole file; released when the handle closes or the process exits.
#[cfg(all(windows, not(target_arch = "wasm32")))]
fn acquire_exclusive_lock(lock_path: &std::path::Path) -> Result<std::fs::File> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        LockFileEx, LOCKFILE_EXCLUSIVE_LOCK, LOCKFILE_FAIL_IMMEDIATELY,
    };
    use windows_sys::Win32::System::IO::OVERLAPPED;
    let file = std::fs::OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(lock_path)?;
    // SAFETY: zeroed `OVERLAPPED` is the documented way to lock from offset 0;
    // the handle is valid and kept alive by `file`.
    let mut overlapped: OVERLAPPED = unsafe { std::mem::zeroed() };
    let ok = unsafe {
        LockFileEx(
            file.as_raw_handle() as _,
            LOCKFILE_EXCLUSIVE_LOCK | LOCKFILE_FAIL_IMMEDIATELY,
            0,
            u32::MAX,
            u32::MAX,
            &mut overlapped,
        )
    };
    if ok == 0 {
        // Contention surfaces as `ERROR_LOCK_VIOLATION`; treat any immediate
        // failure to acquire as a locked store.
        return Err(CoreError::Locked);
    }
    Ok(file)
}

/// Fallback for the rare non-unix, non-windows, non-wasm target: open the
/// sidecar without an OS lock (best-effort, no cross-handle guard) so the
/// durable engine still builds and runs there.
#[cfg(all(not(unix), not(windows), not(target_arch = "wasm32")))]
fn acquire_exclusive_lock(lock_path: &std::path::Path) -> Result<std::fs::File> {
    Ok(std::fs::OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(lock_path)?)
}

/// Load the checkpointed tombstone table from `sidecar`, or an empty map if it
/// is missing or unparseable (best-effort: a lost checkpoint only risks a
/// resurrection on the next sync, which a full re-sync heals). Stored as a flat
/// list of pairs because a JSON object cannot key on the [`StampTarget`] enum.
#[cfg(not(target_arch = "wasm32"))]
fn load_tombstones(
    sidecar: &std::path::Path,
    key: Option<&crate::wal_format::SealKey>,
) -> HashMap<StampTarget, Tomb> {
    let mut map = HashMap::new();
    if let Ok(Some(bytes)) = crate::sealed_file::read(sidecar, key, crate::sealed_file::TOMBSTONES)
    {
        if let Ok(entries) = serde_json::from_slice::<Vec<(StampTarget, Tomb)>>(&bytes) {
            for (target, tomb) in entries {
                map.insert(target, tomb);
            }
        }
    }
    map
}

/// Persist the tombstone table to `sidecar` atomically (temp file, then rename),
/// **without** `fsync` - a best-effort checkpoint, not an acknowledged write.
#[cfg(not(target_arch = "wasm32"))]
fn persist_tombstones(
    sidecar: &std::path::Path,
    entries: &[(StampTarget, Tomb)],
    key: Option<&crate::wal_format::SealKey>,
) -> std::io::Result<()> {
    let json = serde_json::to_vec(entries).map_err(std::io::Error::other)?;
    crate::sealed_file::write(sidecar, key, crate::sealed_file::TOMBSTONES, &json)
}

/// Read the stamp log at `path`: the greatest stamp per target. A missing
/// file reads as empty and an unparseable line (a torn tail) is skipped.
#[cfg(not(target_arch = "wasm32"))]
fn load_stamp_log(
    path: &std::path::Path,
    key: Option<&crate::wal_format::SealKey>,
) -> HashMap<StampTarget, Stamp> {
    use std::io::BufRead;
    let mut map: HashMap<StampTarget, Stamp> = HashMap::new();
    let mut take = |line: &[u8]| {
        if let Ok((target, stamp)) = serde_json::from_slice::<(StampTarget, Stamp)>(line) {
            let slot = map.entry(target).or_insert(stamp);
            if stamp > *slot {
                *slot = stamp;
            }
        }
    };
    if let Some(key) = key {
        // Encrypted: sealed records of one or more lines each.
        let Ok(bytes) = std::fs::read(path) else {
            return map;
        };
        if let Ok(records) =
            crate::sealed_file::records(path, &bytes, key, crate::sealed_file::STAMPS)
        {
            for record in records {
                for line in record.split(|b| *b == b'\n').filter(|l| !l.is_empty()) {
                    take(line);
                }
            }
        }
        return map;
    }
    let Ok(file) = std::fs::File::open(path) else {
        return map;
    };
    // Line by line: the log can be tens of megabytes.
    for line in std::io::BufReader::new(file).lines() {
        let Ok(line) = line else {
            break;
        };
        take(line.as_bytes());
    }
    map
}

/// Write the stamp log's entries in its stored form: one JSON line each, or
/// for an encrypted store the sealed header and records of up to 512 lines.
#[cfg(not(target_arch = "wasm32"))]
fn write_stamp_entries<W: std::io::Write>(
    out: &mut W,
    entries: impl Iterator<Item = (StampTarget, Stamp)>,
    key: Option<&crate::wal_format::SealKey>,
) -> std::io::Result<()> {
    let Some(key) = key else {
        for entry in entries {
            serde_json::to_writer(&mut *out, &entry).map_err(std::io::Error::other)?;
            out.write_all(b"\n")?;
        }
        return Ok(());
    };
    out.write_all(crate::sealed_file::MAGIC)?;
    let mut batch = Vec::new();
    let mut lines = 0;
    for entry in entries {
        serde_json::to_writer(&mut batch, &entry).map_err(std::io::Error::other)?;
        batch.push(b'\n');
        lines += 1;
        if lines == 512 {
            out.write_all(&crate::sealed_file::record(
                key,
                crate::sealed_file::STAMPS,
                &batch,
            )?)?;
            batch.clear();
            lines = 0;
        }
    }
    if !batch.is_empty() {
        out.write_all(&crate::sealed_file::record(
            key,
            crate::sealed_file::STAMPS,
            &batch,
        )?)?;
    }
    Ok(())
}

/// The live stamp table of a reopened store: the logged stamps of the entities
/// that exist in `inner`, and the lowest stamp (`Hlc` zero, this replica's
/// `origin`) for an entity with none logged. The lowest stamp still puts the
/// entity in a delta for a fresh peer, but loses to any real write.
#[cfg(not(target_arch = "wasm32"))]
fn recover_stamps(
    inner: &Inner,
    mut logged: HashMap<StampTarget, Stamp>,
    origin: OriginId,
) -> StampTable {
    let lowest = Stamp::new(crate::hlc::Hlc::default(), origin);
    let mut stamps = StampTable::default();
    let targets = inner
        .nodes
        .keys()
        .map(StampTarget::Node)
        .chain(inner.edges.keys().map(StampTarget::Edge));
    for target in targets {
        stamps.insert(target, logged.remove(&target).unwrap_or(lowest));
    }
    stamps
}

/// The open stamp log of a durable store: its path, an append handle and the
/// number of lines it holds.
#[cfg(not(target_arch = "wasm32"))]
struct StampLog {
    path: std::path::PathBuf,
    file: std::fs::File,
    lines: usize,
    /// The key an encrypted store seals the log's records with.
    key: Option<Arc<crate::wal_format::SealKey>>,
}

#[cfg(not(target_arch = "wasm32"))]
impl StampLog {
    /// Write `stamps` to `path` as one line per entry, atomically (temp file,
    /// then rename; no `fsync`), and open it for appends.
    fn rewrite(
        path: std::path::PathBuf,
        stamps: &StampTable,
        key: Option<Arc<crate::wal_format::SealKey>>,
    ) -> std::io::Result<Self> {
        use std::io::Write;
        let tmp = path.with_extension("jsonl.tmp");
        {
            let mut out = std::io::BufWriter::new(std::fs::File::create(&tmp)?);
            write_stamp_entries(&mut out, stamps.iter(), key.as_deref())?;
            out.flush()?;
        }
        std::fs::rename(&tmp, &path)?;
        let file = std::fs::OpenOptions::new().append(true).open(&path)?;
        Ok(Self {
            path,
            file,
            lines: stamps.len(),
            key,
        })
    }

    /// Append one `[target, stamp]` line per entry, in one write.
    fn append(&mut self, written: &[(StampTarget, Stamp)]) -> std::io::Result<()> {
        use std::io::Write;
        let mut lines = Vec::with_capacity(written.len() * 96);
        for entry in written {
            serde_json::to_writer(&mut lines, entry).map_err(std::io::Error::other)?;
            lines.push(b'\n');
        }
        match self.key.as_deref() {
            None => self.file.write_all(&lines)?,
            Some(key) => self.file.write_all(&crate::sealed_file::record(
                key,
                crate::sealed_file::STAMPS,
                &lines,
            )?)?,
        }
        self.lines += written.len();
        Ok(())
    }
}

/// The in-memory tail of committed [`WalOp`]s backing [`NativeGraph`]'s
/// change-feed. `start_seq` is the sequence number *before* `ops[0]`, so the
/// change at index `i` carries sequence `start_seq + i + 1` and the current
/// head is `start_seq + ops.len()`. [`NativeGraph::trim_before`] drops
/// consumed history by advancing `start_seq` and draining `ops`.
#[derive(Default)]
struct ChangeFeed {
    start_seq: u64,
    ops: Vec<WalOp>,
}

/// A batch of change-feed entries plus the cursor to resume from.
///
/// Returned by [`NativeGraph::changes_since`]. `cursor` is the sequence number
/// of the last change in `ops` (or the caller's cursor when `ops` is empty), so
/// the next poll is `changes_since(batch.cursor)`.
#[derive(Debug, Clone)]
pub struct ChangeBatch {
    /// The resume cursor - pass to the next [`changes_since`](NativeGraph::changes_since).
    pub cursor: u64,
    /// The changes after the requested cursor, in commit order.
    pub ops: Vec<WalOp>,
    /// `true` when the requested cursor was older than the retained history, so
    /// some changes were skipped and the subscriber must re-snapshot the graph
    /// before applying `ops`. Always `false` until history trimming lands.
    pub lagged: bool,
}

/// What [`NativeGraph::log_snapshot`] captures for a backup.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) struct LogSnapshot {
    /// A read handle on the log as it was when the snapshot was taken.
    pub(crate) file: std::fs::File,
    /// The log's length then: every complete record ends at or before it.
    pub(crate) len: u64,
    /// The change-feed head then.
    pub(crate) change_head: u64,
    /// `origin.json`, as on disk.
    pub(crate) origin: Vec<u8>,
    /// `tombstones.json`, as checkpointing would write it.
    pub(crate) tombstones: Vec<u8>,
    /// `stamps.jsonl`, one line per live entity.
    pub(crate) stamps: Vec<u8>,
    /// `sequences.json`, as it stands.
    pub(crate) sequences: Vec<u8>,
    /// `<log>.ids`, the free ids and the id epoch, when a vacuum ran.
    pub(crate) ids: Option<Vec<u8>>,
}

/// The write-ahead-log file plus its path (needed so [`compact_wal`] can
/// atomically rewrite the log in place).
///
/// [`compact_wal`]: NativeGraph::compact_wal
#[cfg(not(target_arch = "wasm32"))]
struct WalSink {
    path: std::path::PathBuf,
    file: std::fs::File,
    /// The format of the log file as it is now.
    format: crate::wal_format::WalFormat,
}

/// One writer's pending durable commit: its ops, the pre-encoded WAL record
/// and the format it was encoded in, and the commit sequence that fixes its
/// order in the log.
#[cfg(not(target_arch = "wasm32"))]
struct PendingCommit {
    seq: u64,
    ops: Vec<WalOp>,
    line: Vec<u8>,
    format: crate::wal_format::WalFormat,
}

/// The place a change got in the log ([`NativeGraph::queue`]), to be waited for
/// with [`NativeGraph::wait_durable`].
#[must_use = "the change is not durable until it has been waited for"]
#[derive(Clone, Copy, PartialEq, Eq)]
#[cfg_attr(target_arch = "wasm32", allow(dead_code))]
struct Queued(u64);

impl Queued {
    /// Nothing to wait for: no log, or no change. Sequences start at 1.
    const DONE: Self = Self(0);
}

/// Group-commit queue. Concurrent durable writers enqueue here; one elected
/// leader flushes the whole pending batch with a **single** `fsync`, so N
/// concurrent acknowledged writes cost far fewer than N fsyncs. Ordering is by
/// `seq` (enqueue order), the same total order the WAL always had.
#[cfg(not(target_arch = "wasm32"))]
struct CommitQueue {
    pending: Vec<PendingCommit>,
    /// Next commit sequence to hand out. Sequences start at 1 so the initial
    /// `durable_seq = 0` means "nothing durable yet" - a writer with seq ≥ 1 is
    /// never mistaken for already-flushed before its group runs.
    next_seq: u64,
    /// Highest sequence whose WAL write + fsync has completed.
    durable_seq: u64,
    /// A leader is currently flushing; other writers wait.
    leader: bool,
    /// A flush failed: the WAL is unusable, so every in-flight and future
    /// write fails rather than silently dropping durability.
    broken: bool,
}

#[cfg(not(target_arch = "wasm32"))]
impl Default for CommitQueue {
    fn default() -> Self {
        Self {
            pending: Vec::new(),
            next_seq: 1,
            durable_seq: 0,
            leader: false,
            broken: false,
        }
    }
}

/// The group-commit coordinator. `std::sync::Condvar` has no `Default`, so this
/// wrapper carries the manual `Default` that keeps `NativeGraph`'s derive.
#[cfg(not(target_arch = "wasm32"))]
struct GroupCommit {
    queue: std::sync::Mutex<CommitQueue>,
    committed: std::sync::Condvar,
    /// Total fsyncs the WAL has performed since open - the coalescing metric
    /// ([`NativeGraph::wal_fsync_count`]). A whole group counts as one.
    fsyncs: std::sync::atomic::AtomicU64,
}

#[cfg(not(target_arch = "wasm32"))]
impl Default for GroupCommit {
    fn default() -> Self {
        Self {
            queue: std::sync::Mutex::new(CommitQueue::default()),
            committed: std::sync::Condvar::new(),
            fsyncs: std::sync::atomic::AtomicU64::new(0),
        }
    }
}

/// The error every in-flight and future durable write returns once a group
/// flush has failed - the WAL is unusable, so failing loudly beats silently
/// dropping durability.
#[cfg(not(target_arch = "wasm32"))]
fn wal_broken_err() -> CoreError {
    std::io::Error::other("durable WAL is broken: a prior group commit failed to persist").into()
}

impl NativeGraph {
    /// Create an empty in-memory engine. Ids start at 1.
    pub fn new() -> Self {
        // `Default` leaves the origin at `0`; mint a fresh ephemeral identity so
        // two in-memory graphs stamp with distinct origins (issue #389).
        Self {
            origin: mint_origin(),
            ..Self::default()
        }
    }

    /// This replica's stable [`OriginId`]. Persisted next to the
    /// WAL for a durable store, ephemeral for an in-memory one.
    pub fn origin_id(&self) -> OriginId {
        self.origin
    }

    /// Issue the next causal [`Stamp`] `(hlc, origin)`: advance the Hybrid
    /// Logical Clock and pair it with this replica's origin. Strictly
    /// increasing - a sequence of local writes is totally ordered.
    pub fn next_stamp(&self) -> Stamp {
        let hlc = self.clock.lock().unwrap_or_else(|e| e.into_inner()).now();
        Stamp::new(hlc, self.origin)
    }

    /// The causal [`Stamp`] of `target`'s last write or applied upsert, or
    /// `None` if it is absent (never written, or deleted). A durable
    /// store keeps stamps across a reopen; an entity whose stamp was never
    /// persisted reopens with the lowest stamp (see [`open_durable`]).
    ///
    /// [`open_durable`]: Self::open_durable
    pub fn stamp_of(&self, target: StampTarget) -> Option<Stamp> {
        self.stamps
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(&target)
    }

    /// Record the causal versions of `targets` after a create/update: they
    /// become live, clearing any tombstone (a fresh write resurrects a
    /// previously-deleted id). Returns the stamps, for
    /// [`persist_stamps`](Self::persist_stamps).
    ///
    /// Called with the graph locked, so stamps follow the order of the writes:
    /// an update overtaken by a delete must not mark the record live again.
    fn stamp_write(
        &self,
        targets: impl IntoIterator<Item = StampTarget>,
    ) -> Vec<(StampTarget, Stamp)> {
        // The clock is read under the table's lock: a delta never holds a
        // stamp while an earlier one is still on its way into the table,
        // which the peer would take for one it has seen.
        let mut stamps = self.stamps.write().unwrap_or_else(|e| e.into_inner());
        let mut tombstones = self.tombstones.write().unwrap_or_else(|e| e.into_inner());
        targets
            .into_iter()
            .map(|target| {
                let stamp = self.next_stamp();
                stamps.insert(target, stamp);
                tombstones.remove(&target);
                (target, stamp)
            })
            .collect()
    }

    /// Record `target`'s causal version after a delete: it moves from live into
    /// the tombstone table (tagged with the deleted entity's `uuid`), so a
    /// [`Delta`] can carry the deletion to a peer and the peer can remap it.
    /// Called with the graph locked, as [`stamp_write`](Self::stamp_write) is.
    fn stamp_tombstone(&self, target: StampTarget, uuid: [u8; 16]) {
        let mut stamps = self.stamps.write().unwrap_or_else(|e| e.into_inner());
        let stamp = self.next_stamp();
        stamps.remove(&target);
        self.tombstones
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .insert(target, Tomb { stamp, uuid });
    }

    /// Record the causal versions of a committed batch of `ops`, as the same
    /// writes made one by one do: what it wrote gets a stamp, what it deleted
    /// a tombstone. `before` is the state without the batch; a record the
    /// batch both made and deleted is not in it and leaves nothing. A store
    /// with a retention of zero merges with no peers: it is spared the
    /// stamps and only forgets those of the records it deleted.
    ///
    /// Called with the graph locked, so stamps follow the commit order. The
    /// locks taken here come after the graph's, stamps before tombstones.
    fn stamp_commit(&self, before: &Inner, ops: &[WalOp]) {
        let merges = self.tombstone_retention.get() != Some(0);
        let mut written = Vec::new();
        let mut buried = false;
        {
            let mut stamps = self.stamps.write().unwrap_or_else(|e| e.into_inner());
            let mut tombstones = self.tombstones.write().unwrap_or_else(|e| e.into_inner());
            for op in ops {
                let (target, deleted) = match op {
                    WalOp::UpsertNode(node) => (StampTarget::Node(node.id), false),
                    WalOp::UpsertEdge(edge) => (StampTarget::Edge(edge.id), false),
                    WalOp::DeleteNode(id) => (StampTarget::Node(*id), true),
                    WalOp::DeleteEdge(id) => (StampTarget::Edge(*id), true),
                    _ => continue,
                };
                if deleted {
                    stamps.remove(&target);
                }
                if !merges {
                    continue;
                }
                if !deleted {
                    let stamp = self.next_stamp();
                    stamps.insert(target, stamp);
                    written.push((target, stamp));
                    buried |= tombstones.remove(&target).is_some();
                    continue;
                }
                let uuid = match target {
                    StampTarget::Node(id) => before.get_node_arc(id).map(|n| n.uuid),
                    StampTarget::Edge(id) => before.get_edge_arc(id).map(|e| e.uuid),
                };
                if let Some(uuid) = uuid {
                    let stamp = self.next_stamp();
                    tombstones.insert(target, Tomb { stamp, uuid });
                    buried = true;
                }
            }
        }
        self.persist_stamps(&written);
        if buried {
            self.checkpoint_tombstones();
        }
    }

    /// Mark `target` live at `stamp` (an applied upsert): set its live stamp and
    /// clear any tombstone, keeping the two tables disjoint. Called with the
    /// graph locked; the caller persists the stamp.
    fn mark_live(&self, target: StampTarget, stamp: Stamp) {
        self.stamps
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .insert(target, stamp);
        self.tombstones
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&target);
    }

    /// Mark `target` deleted at `stamp` (an applied tombstone): set its tombstone
    /// and clear any live stamp. Called with the graph locked.
    fn mark_tombstoned(&self, target: StampTarget, stamp: Stamp, uuid: [u8; 16]) {
        self.tombstones
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .insert(target, Tomb { stamp, uuid });
        self.stamps
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&target);
    }

    /// Advance the local HLC past `stamp` so a subsequent local write is causally
    /// after the merged change.
    fn observe(&self, stamp: Stamp) {
        self.clock
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .observe(stamp.hlc());
    }

    /// Append new live stamps to the stamp log (durable stores only), in one
    /// write, so they survive a reopen. Best-effort and without `fsync`,
    /// like the tombstone checkpoint: a stamp lost in a crash leaves its entity
    /// with the lowest stamp after the restart, which still seeds a fresh peer
    /// and never beats a real edit. Rewrites the log to one line per live
    /// entity once it holds more than twice that many lines (at least 1024).
    ///
    /// Calls may come in any order: a reopen takes the greatest stamp per
    /// entity. Takes the log lock and then, when rewriting, the stamp table's
    /// read lock; callers must not hold the stamp table lock.
    #[cfg(not(target_arch = "wasm32"))]
    fn persist_stamps(&self, written: &[(StampTarget, Stamp)]) {
        if written.is_empty() {
            return;
        }
        let mut guard = self.stamp_log.lock().unwrap_or_else(|e| e.into_inner());
        let Some(log) = guard.as_mut() else {
            return;
        };
        if log.append(written).is_err() {
            return;
        }
        let live = self.stamps.read().unwrap_or_else(|e| e.into_inner());
        if log.lines > (2 * live.len()).max(1024) {
            if let Ok(fresh) = StampLog::rewrite(log.path.clone(), &live, log.key.clone()) {
                *log = fresh;
            }
        }
    }

    /// No stamp log on wasm (no WAL); stamps are in-memory only.
    #[cfg(target_arch = "wasm32")]
    fn persist_stamps(&self, _written: &[(StampTarget, Stamp)]) {}

    /// Best-effort checkpoint of the tombstone table to a sidecar next to the WAL
    ///, so deletes converge across a restart: without it, a
    /// restarted replica has neither a deleted entity nor its tombstone, and a
    /// peer still holding the entity would **resurrect** it on the next sync.
    ///
    /// Durable stores only (an in-memory graph has nowhere to write). No
    /// `fsync` and every I/O error is swallowed - a lost checkpoint only widens
    /// the resurrection window, which a full re-sync heals, so it is not worth a
    /// flush on the write path. Live stamps go to the stamp log instead
    /// ([`persist_stamps`](Self::persist_stamps)).
    #[cfg(not(target_arch = "wasm32"))]
    fn checkpoint_tombstones(&self) {
        self.prune_tombstones();
        if self.is_read_only() {
            return;
        }
        // Held from reading the table to the file being in place: a slower
        // writer must not put an older table over a newer one.
        let _one_writer = self
            .tombstone_file
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let Some(path) = self
            .wal
            .as_ref()
            .map(|w| w.lock().unwrap_or_else(|e| e.into_inner()).path.clone())
        else {
            return;
        };
        let entries: Vec<(StampTarget, Tomb)> = self
            .tombstones
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .map(|(target, tomb)| (*target, *tomb))
            .collect();
        let _ = persist_tombstones(
            &tombstone_sidecar(&path),
            &entries,
            self.seal_key.as_deref(),
        );
    }

    /// No durable sidecar on wasm (no WAL); tombstones are in-memory only.
    #[cfg(target_arch = "wasm32")]
    fn checkpoint_tombstones(&self) {
        self.prune_tombstones();
    }

    /// The stamp governing `target`'s current LWW state - its live stamp if the
    /// entity exists, otherwise its tombstone stamp if it was deleted, else
    /// `None`. The two tables are disjoint, so at most one is present.
    fn current_stamp(&self, target: StampTarget) -> Option<Stamp> {
        if let Some(s) = self.stamp_of(target) {
            return Some(s);
        }
        self.tombstones
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(&target)
            .map(|t| t.stamp)
    }

    /// This replica's [`VersionVector`] - the greatest causal
    /// [`Stamp`] seen per origin across every live entity
    ///. A peer hands this to [`delta_since`] to learn
    /// the minimal set of writes it is missing.
    ///
    /// Built from the stamp table, which a durable store restores on reopen, so
    /// it covers every write the replica holds.
    ///
    /// [`delta_since`]: Self::delta_since
    pub fn version_vector(&self) -> VersionVector {
        let mut vv = VersionVector::new();
        for stamp in self
            .stamps
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .values()
        {
            vv.observe(stamp);
        }
        // Tombstones are writes too: folding them in tells a peer we have already
        // seen the delete, so it never resends the upsert we have since removed.
        for tomb in self
            .tombstones
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .values()
        {
            vv.observe(tomb.stamp);
        }
        vv
    }

    /// The minimal [`Delta`] a holder of `remote` is missing: every live upsert
    /// and every tombstone whose stamp `remote` has not already observed
    ///. An empty `remote`
    /// ([`VersionVector::new`]) returns the entire state - a full bootstrap.
    ///
    /// Deletes are carried as [`StampedChange::DeleteNode`] /
    /// [`StampedChange::DeleteEdge`] tombstones, so a delta converges removals as
    /// well as upserts (see the [module docs]). The returned records are deep
    /// clones, safe to serialise and send.
    ///
    /// [module docs]: crate::delta
    pub fn delta_since(&self, remote: &VersionVector) -> Delta {
        // Snapshot the missing targets under the stamp locks, then resolve
        // records under the graph lock - never hold both at once (the write path
        // takes the graph lock first).
        // Both tables are read at one moment: a delete stamped after a write
        // must not be sent without it, or the peer takes the write as seen.
        let stamps = self.stamps.read().unwrap_or_else(|e| e.into_inner());
        let missing_live: Vec<(StampTarget, Stamp)> = stamps
            .iter()
            .filter(|(_, stamp)| !remote.dominates(*stamp))
            .collect();
        // Tombstones carry the deleted entity's uuid so the receiver can remap.
        let missing_dead: Vec<(StampTarget, Tomb)> = {
            let tombstones = self.tombstones.read().unwrap_or_else(|e| e.into_inner());
            tombstones
                .iter()
                .filter(|(_, tomb)| !remote.dominates(tomb.stamp))
                .map(|(target, tomb)| (*target, *tomb))
                .collect()
        };
        drop(stamps);
        let inner = read(&self.inner);
        let mut changes = Vec::with_capacity(missing_live.len() + missing_dead.len());
        for (target, stamp) in missing_live {
            match target {
                StampTarget::Node(id) => {
                    if let Some(node) = inner.get_node_arc(id) {
                        changes.push(StampedChange::Node((*node).clone(), stamp));
                    }
                }
                StampTarget::Edge(id) => {
                    // Resolve the endpoints to uuids so the receiver can remap
                    // them; skip an edge whose endpoints have gone missing.
                    if let Some(edge) = inner.get_edge_arc(id) {
                        let (from_uuid, to_uuid) = (
                            inner.get_node_arc(edge.from_id).map(|n| n.uuid),
                            inner.get_node_arc(edge.to_id).map(|n| n.uuid),
                        );
                        if let (Some(from_uuid), Some(to_uuid)) = (from_uuid, to_uuid) {
                            changes.push(StampedChange::Edge(StampedEdge {
                                edge: (*edge).clone(),
                                from_uuid,
                                to_uuid,
                                stamp,
                            }));
                        }
                    }
                }
            }
        }
        for (target, tomb) in missing_dead {
            changes.push(match target {
                StampTarget::Node(_) => StampedChange::DeleteNode(tomb.uuid, tomb.stamp),
                StampTarget::Edge(_) => StampedChange::DeleteEdge(tomb.uuid, tomb.stamp),
            });
        }
        Delta { changes }
    }

    /// Fold a received [`Delta`] into this replica by Last-Writer-Wins on the
    /// stamp, remapping the sender's ids into our own id space by `uuid`
    ///. Each change is installed only if its stamp
    /// beats the local one for the *same `uuid`*, and the local HLC is advanced
    /// past every stamp seen. Idempotent - re-applying a delta changes nothing.
    ///
    /// Because node/edge ids are per-replica, identity is the `uuid` each record
    /// carries: a `uuid` we already hold is merged at our local id, a new `uuid`
    /// is minted a fresh one, and an edge's endpoints are resolved from their
    /// carried uuids ([`StampedEdge`]). This makes the exchange symmetric -
    /// independent concurrent writers converge - not just a fresh-replica
    /// bootstrap.
    ///
    /// Changes apply in phase order (upsert nodes, upsert edges, delete edges,
    /// delete nodes) so endpoints exist before an edge references them and a
    /// cascading node delete runs last. Each winning change is persisted to the
    /// WAL (durable stores only; in-memory graphs skip the durable step), so a
    /// merge survives a restart. See the [module docs] for the remaining
    /// limitations.
    ///
    /// [module docs]: crate::delta
    pub fn apply_delta(&self, delta: &Delta) -> Result<ApplyStats> {
        // One merge at a time: two that bring the same new `uuid` would both
        // find it unknown and each make a record of it.
        let _one_merge = self.merging.lock().unwrap_or_else(|e| e.into_inner());
        let mut stats = ApplyStats::default();
        let mut ordered: Vec<&StampedChange> = delta.changes.iter().collect();
        ordered.sort_by_key(|c| c.apply_phase());

        // Index identity by uuid once: live records from the graph, deleted ones
        // from the tombstone table. The maps stay current as ids are minted.
        let mut remap = {
            let node;
            let edge;
            {
                let inner = read(&self.inner);
                node = inner.node_arcs().map(|n| (n.uuid, n.id)).collect();
                edge = inner.edge_arcs().map(|e| (e.uuid, e.id)).collect();
            }
            let tomb = self
                .tombstones
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .iter()
                .map(|(target, t)| (t.uuid, *target))
                .collect();
            Remap { node, edge, tomb }
        };

        // Whether any applied change mutated the tombstone table (a delete, or an
        // upsert that resurrected a tombstoned uuid) - gates the checkpoint below.
        let mut tombstones_touched = false;
        for change in ordered {
            let touches_tombstone = match change {
                StampedChange::DeleteNode(..) | StampedChange::DeleteEdge(..) => true,
                StampedChange::Node(node, _) => remap.tomb.contains_key(&node.uuid),
                StampedChange::Edge(se) => remap.tomb.contains_key(&se.edge.uuid),
            };
            let won = match change {
                StampedChange::Node(node, stamp) => {
                    self.apply_node_upsert(node, *stamp, &mut remap)?
                }
                StampedChange::Edge(se) => self.apply_edge_upsert(se, &mut remap)?,
                StampedChange::DeleteNode(uuid, stamp) => {
                    self.apply_delete(*uuid, *stamp, true, &mut remap)?
                }
                StampedChange::DeleteEdge(uuid, stamp) => {
                    self.apply_delete(*uuid, *stamp, false, &mut remap)?
                }
            };
            if won {
                stats.applied += 1;
                tombstones_touched |= touches_tombstone;
            } else {
                stats.skipped += 1;
            }
        }
        // One best-effort checkpoint per merge, only when a tombstone changed.
        if tombstones_touched {
            self.checkpoint_tombstones();
        }
        Ok(stats)
    }

    /// Merge an incoming node upsert under LWW, remapping its `uuid` to a local
    /// id (a fresh mint if unseen). Returns whether it won.
    fn apply_node_upsert(&self, node: &Node, incoming: Stamp, remap: &mut Remap) -> Result<bool> {
        let uuid = node.uuid;
        let cur_target = remap
            .node
            .get(&uuid)
            .copied()
            .map(StampTarget::Node)
            .or_else(|| {
                remap
                    .tomb
                    .get(&uuid)
                    .copied()
                    .filter(|t| matches!(t, StampTarget::Node(_)))
            });
        // Reuse the resolved local id, else mint a fresh one; rewrite the record
        // to our id space before applying.
        let mut record = node.clone();
        let (local_id, queued) = {
            let mut guard = self.write_for_commit()?;
            // Compared with the graph locked: a local write that comes in
            // between would be newer than the change applied over it.
            if let Some(t) = cur_target {
                if self.current_stamp(t).is_some_and(|local| local >= incoming) {
                    return Ok(false);
                }
            }
            let inner = Arc::make_mut(&mut guard);
            let id = match cur_target {
                Some(StampTarget::Node(id)) => id,
                _ => inner.ids.next_node(),
            };
            record.id = id;
            inner.apply_wal_op(WalOp::UpsertNode(record.clone()));
            self.note_commit(inner, ConflictSet::node(id));
            let queued = self.queue(&[WalOp::UpsertNode(record)])?;
            self.mark_live(StampTarget::Node(id), incoming);
            (id, queued)
        };
        self.wait_durable(queued)?;
        self.persist_stamps(&[(StampTarget::Node(local_id), incoming)]);
        remap.node.insert(uuid, local_id);
        remap.tomb.remove(&uuid);
        self.observe(incoming);
        Ok(true)
    }

    /// Merge an incoming edge upsert under LWW, remapping the edge and both
    /// endpoints by `uuid`. Skips (returns `false`) when an endpoint uuid is not
    /// yet known locally - the edge cannot be placed until its nodes arrive.
    fn apply_edge_upsert(&self, se: &StampedEdge, remap: &mut Remap) -> Result<bool> {
        let (Some(&from_local), Some(&to_local)) =
            (remap.node.get(&se.from_uuid), remap.node.get(&se.to_uuid))
        else {
            return Ok(false);
        };
        let uuid = se.edge.uuid;
        let cur_target = remap
            .edge
            .get(&uuid)
            .copied()
            .map(StampTarget::Edge)
            .or_else(|| {
                remap
                    .tomb
                    .get(&uuid)
                    .copied()
                    .filter(|t| matches!(t, StampTarget::Edge(_)))
            });
        let mut record = se.edge.clone();
        record.from_id = from_local;
        record.to_id = to_local;
        let (local_id, queued) = {
            let mut guard = self.write_for_commit()?;
            if let Some(t) = cur_target {
                if self.current_stamp(t).is_some_and(|local| local >= se.stamp) {
                    return Ok(false);
                }
            }
            // An endpoint deleted since the merge began.
            if !guard.nodes.contains_key(&from_local) || !guard.nodes.contains_key(&to_local) {
                return Ok(false);
            }
            let inner = Arc::make_mut(&mut guard);
            let id = match cur_target {
                Some(StampTarget::Edge(id)) => id,
                _ => inner.ids.next_edge(),
            };
            record.id = id;
            inner.apply_wal_op(WalOp::UpsertEdge(record.clone()));
            self.note_commit(inner, ConflictSet::edge(id, record.from_id, record.to_id));
            let queued = self.queue(&[WalOp::UpsertEdge(record)])?;
            self.mark_live(StampTarget::Edge(id), se.stamp);
            (id, queued)
        };
        self.wait_durable(queued)?;
        self.persist_stamps(&[(StampTarget::Edge(local_id), se.stamp)]);
        remap.edge.insert(uuid, local_id);
        remap.tomb.remove(&uuid);
        self.observe(se.stamp);
        Ok(true)
    }

    /// Merge an incoming tombstone under LWW, remapping by `uuid`. Removes the
    /// live record if we hold it (a node delete cascades to its incident edges);
    /// a delete of a `uuid` we have never seen still records a tombstone (anchored
    /// on a minted id) so a later, lesser upsert loses. Returns whether it won.
    fn apply_delete(
        &self,
        uuid: [u8; 16],
        incoming: Stamp,
        is_node: bool,
        remap: &mut Remap,
    ) -> Result<bool> {
        let live = if is_node {
            remap.node.get(&uuid).copied()
        } else {
            remap.edge.get(&uuid).copied()
        };
        let as_target = |id: u64| {
            if is_node {
                StampTarget::Node(id)
            } else {
                StampTarget::Edge(id)
            }
        };
        let tomb_target = remap.tomb.get(&uuid).copied().filter(|t| {
            if is_node {
                matches!(t, StampTarget::Node(_))
            } else {
                matches!(t, StampTarget::Edge(_))
            }
        });
        let cur_target = live.map(as_target).or(tomb_target);
        let (target, queued) = {
            let mut guard = self.write_for_commit()?;
            if let Some(t) = cur_target {
                if self.current_stamp(t).is_some_and(|local| local >= incoming) {
                    return Ok(false);
                }
            }
            let inner = Arc::make_mut(&mut guard);
            let (target, ops) = match (cur_target, live) {
                // A live entity is removed (nodes cascade to incident edges).
                (Some(t), Some(id)) if is_node => (t, inner.delete_node_ops(id)),
                (Some(t), Some(id)) => (t, vec![WalOp::DeleteEdge(id)]),
                // Known but already tombstoned: only its stamp is bumped.
                (Some(t), None) => (t, Vec::new()),
                // Never seen: mint an anchor id so a later upsert of this uuid
                // LWW-compares against the tombstone. Nothing to remove.
                (None, _) => {
                    let id = if is_node {
                        inner.ids.next_node()
                    } else {
                        inner.ids.next_edge()
                    };
                    (as_target(id), Vec::new())
                }
            };
            for op in &ops {
                inner.apply_wal_op(op.clone());
            }
            if !ops.is_empty() || cur_target.is_none() {
                // A minted anchor changes no record, but the state did: a
                // commit that touched nothing.
                self.note_commit(inner, ConflictSet::from_ops(&ops));
            }
            let queued = self.queue(&ops)?;
            self.mark_tombstoned(target, incoming, uuid);
            (target, queued)
        };
        self.wait_durable(queued)?;
        if is_node {
            remap.node.remove(&uuid);
        } else {
            remap.edge.remove(&uuid);
        }
        remap.tomb.insert(uuid, target);
        self.observe(incoming);
        Ok(true)
    }

    /// Zero-copy node fetch: returns an `Arc<Node>` handle (a refcount bump)
    /// rather than deep-cloning the record the way
    /// [`GraphEngine::get_node`] must to
    /// honour its owned-return contract. Prefer this on read-hot paths where the
    /// caller only needs to *read* the node - a node with a large body/property
    /// map costs the same here as a tiny one.
    pub fn get_node_arc(&self, id: u64) -> Option<Arc<Node>> {
        read(&self.inner).get_node_arc(id)
    }

    /// Zero-copy edge fetch - the [`get_node_arc`](Self::get_node_arc) analogue
    /// for edges.
    pub fn get_edge_arc(&self, id: u64) -> Option<Arc<Edge>> {
        read(&self.inner).get_edge_arc(id)
    }

    /// The local id of the node with this globally-unique `uuid`, or `None`.
    /// A linear scan today (the `uuid → id` map is built per merge in
    /// [`apply_delta`](Self::apply_delta), not kept persistently); use it to
    /// address an entity across replicas by its stable `uuid`.
    pub fn node_id_of_uuid(&self, uuid: [u8; 16]) -> Option<u64> {
        read(&self.inner)
            .node_arcs()
            .find(|n| n.uuid == uuid)
            .map(|n| n.id)
    }

    /// The local id of the edge with this globally-unique `uuid`, or `None` - the
    /// edge counterpart to [`node_id_of_uuid`](Self::node_id_of_uuid).
    pub fn edge_id_of_uuid(&self, uuid: [u8; 16]) -> Option<u64> {
        read(&self.inner)
            .edge_arcs()
            .find(|e| e.uuid == uuid)
            .map(|e| e.id)
    }

    /// Fetch a node by its globally-unique `uuid`.
    pub fn get_node_by_uuid(&self, uuid: [u8; 16]) -> Option<Node> {
        let inner = read(&self.inner);
        let found = inner
            .node_arcs()
            .find(|n| n.uuid == uuid)
            .map(|a| (*a).clone());
        found
    }

    /// The oldest node (lowest id) whose `title` is `title`. Titles are not
    /// unique; [`nodes_by_title`](Self::nodes_by_title) returns every match.
    pub fn get_node_by_title(&self, title: &str) -> Option<Node> {
        read(&self.inner).get_node_by_title(title)
    }

    /// Every node whose `title` is `title`, id-ascending.
    pub fn nodes_by_title(&self, title: &str) -> Vec<Node> {
        read(&self.inner).nodes_by_title(title)
    }

    /// Most-recently-updated nodes first, capped at `limit` (`updated_at`
    /// desc, then id desc).
    pub fn list_recent(&self, limit: usize) -> Vec<Node> {
        read(&self.inner).list_recent(limit)
    }

    /// Edges of `kind`, id-ascending, paginated by `limit`/`offset`.
    pub fn list_edges_by_kind(&self, kind: &str, limit: usize, offset: usize) -> Vec<Edge> {
        read(&self.inner).list_edges_by_kind(kind, limit, offset)
    }

    // ----- durable embedding store (issue #446, epic #444) -------------------
    //
    // The native counterpart of the KV `vec:` keyspace: a typed, durable
    // per-node embedding store, independent of node `properties`. Writes append
    // a `WalOp::SetEmbedding`/`DeleteEmbedding` (durable, replicated, compacted
    // like node/edge records); reads are lock-free clones.

    /// Store (or replace) `node_id`'s embedding, durably. Errors with
    /// [`CoreError::NodeNotFound`] if the node does not exist.
    ///
    /// # Errors
    /// [`CoreError::NodeNotFound`] if `node_id` is absent; propagates a WAL
    /// append/fsync failure.
    pub fn set_embedding(&self, node_id: u64, vector: Vec<f32>) -> Result<()> {
        let queued = {
            let mut guard = self.write_for_commit()?;
            let inner = Arc::make_mut(&mut guard);
            if !inner.nodes.contains_key(&node_id) {
                return Err(CoreError::NodeNotFound(node_id));
            }
            inner.apply_wal_op(WalOp::SetEmbedding(node_id, vector.clone()));
            self.note_commit(inner, ConflictSet::node(node_id));
            self.queue(&[WalOp::SetEmbedding(node_id, vector)])?
        };
        self.wait_durable(queued)
    }

    /// Store many embeddings in one durable batch (one fsync). Validates every
    /// node exists **before** applying any, so it is all-or-nothing.
    ///
    /// # Errors
    /// [`CoreError::NodeNotFound`] for the first absent node (nothing is
    /// written); propagates a WAL append/fsync failure.
    pub fn set_embeddings_batch(&self, embeddings: &[(u64, Vec<f32>)]) -> Result<()> {
        if embeddings.is_empty() {
            return Ok(());
        }
        let queued = {
            let mut guard = self.write_for_commit()?;
            let inner = Arc::make_mut(&mut guard);
            for (id, _) in embeddings {
                if !inner.nodes.contains_key(id) {
                    return Err(CoreError::NodeNotFound(*id));
                }
            }
            let mut ops = Vec::with_capacity(embeddings.len());
            for (id, vector) in embeddings {
                inner.apply_wal_op(WalOp::SetEmbedding(*id, vector.clone()));
                ops.push(WalOp::SetEmbedding(*id, vector.clone()));
            }
            self.note_commit(inner, ConflictSet::from_ops(&ops));
            self.queue(&ops)?
        };
        self.wait_durable(queued)
    }

    /// Fetch `node_id`'s embedding, or `None`.
    pub fn get_embedding(&self, node_id: u64) -> Option<Vec<f32>> {
        read(&self.inner)
            .embeddings
            .get(&node_id)
            .map(|v| (**v).clone())
    }

    /// Delete `node_id`'s embedding, durably. Idempotent (a missing embedding
    /// is not an error).
    ///
    /// # Errors
    /// Propagates a WAL append/fsync failure.
    pub fn delete_embedding(&self, node_id: u64) -> Result<()> {
        let queued = {
            let mut guard = self.write_for_commit()?;
            let inner = Arc::make_mut(&mut guard);
            inner.apply_wal_op(WalOp::DeleteEmbedding(node_id));
            self.note_commit(inner, ConflictSet::node(node_id));
            self.queue(&[WalOp::DeleteEmbedding(node_id)])?
        };
        self.wait_durable(queued)
    }

    /// The number of stored embeddings.
    pub fn embedding_count(&self) -> usize {
        read(&self.inner).embeddings.len()
    }

    /// Snapshot of all `(node_id, embedding)` pairs, id-ascending - e.g. to
    /// build a vector index. The order is deterministic.
    pub fn all_embeddings(&self) -> Vec<(u64, Vec<f32>)> {
        let inner = read(&self.inner);
        let mut out: Vec<(u64, Vec<f32>)> = inner
            .embeddings
            .iter()
            .map(|(id, v)| (*id, (**v).clone()))
            .collect();
        out.sort_by_key(|(id, _)| *id);
        out
    }

    // ----- batch create (embedded parity, #446 S3 prerequisite) --------------
    //
    // One durable boundary (one fsync) for the whole batch, all-or-nothing:
    // built on a private working copy swapped in only after the WAL append is
    // durable - so an I/O failure or a mid-batch validation error leaves the
    // live graph, log and feed untouched, exactly like `delete_nodes` (#435).

    /// Create many nodes in one durable batch.
    ///
    /// # Errors
    /// Propagates a WAL append/fsync failure; nothing is written then.
    pub fn create_nodes(&self, new_nodes: Vec<NewNode>) -> Result<Vec<Node>> {
        if new_nodes.is_empty() {
            return Ok(Vec::new());
        }
        let mut live = self.write_for_commit()?;
        let mut working = Arc::clone(&live);
        let w = Arc::make_mut(&mut working);
        let mut nodes = Vec::with_capacity(new_nodes.len());
        let mut ops = Vec::with_capacity(new_nodes.len());
        for nn in new_nodes {
            let node = w.create_node_checked(nn, true)?;
            ops.push(WalOp::UpsertNode(node.clone()));
            nodes.push(node);
        }
        self.record(&ops)?;
        self.note_commit(Arc::make_mut(&mut working), ConflictSet::from_ops(&ops));
        *live = working;
        let written = self.stamp_write(nodes.iter().map(|n| StampTarget::Node(n.id)));
        drop(live);
        self.persist_stamps(&written);
        Ok(nodes)
    }

    /// Create many edges in one durable batch. Every edge's endpoints must
    /// already exist.
    ///
    /// # Errors
    /// [`CoreError::NodeNotFound`] if an endpoint is missing (the whole batch
    /// fails, nothing written); propagates a WAL append/fsync failure.
    pub fn create_edges(&self, new_edges: Vec<NewEdge>) -> Result<Vec<Edge>> {
        if new_edges.is_empty() {
            return Ok(Vec::new());
        }
        let mut live = self.write_for_commit()?;
        let mut working = Arc::clone(&live);
        let w = Arc::make_mut(&mut working);
        let mut edges = Vec::with_capacity(new_edges.len());
        let mut ops = Vec::with_capacity(new_edges.len());
        for ne in new_edges {
            let edge = w.create_edge(ne)?;
            ops.push(WalOp::UpsertEdge(edge.clone()));
            edges.push(edge);
        }
        self.record(&ops)?;
        self.note_commit(Arc::make_mut(&mut working), ConflictSet::from_ops(&ops));
        *live = working;
        let written = self.stamp_write(edges.iter().map(|e| StampTarget::Edge(e.id)));
        drop(live);
        self.persist_stamps(&written);
        Ok(edges)
    }

    /// Distinct neighbours as zero-copy `Arc<Node>` handles - the fan-out
    /// counterpart to [`get_node_arc`](Self::get_node_arc), so expanding a
    /// high-degree node never deep-clones every neighbour's record.
    pub fn neighbors_arc(
        &self,
        node_id: u64,
        direction: Direction,
        kind: Option<&str>,
    ) -> Vec<Arc<Node>> {
        read(&self.inner).neighbors_arc(node_id, direction, kind)
    }

    /// The current change-feed head - the sequence number of the most recent
    /// committed change. A caught-up subscriber holds this as its cursor;
    /// `changes_since(change_head())` returns an empty batch.
    pub fn change_head(&self) -> u64 {
        let feed = self.feed.lock().unwrap_or_else(|e| e.into_inner());
        feed.start_seq + feed.ops.len() as u64
    }

    /// Read every committed change after `cursor`, in commit order (the
    /// change feed). The returned
    /// [`ChangeBatch`] carries the resume cursor and, if the cursor had fallen
    /// behind the retained history, a `lagged` flag telling the subscriber to
    /// re-snapshot first.
    ///
    /// Subscribers follow snapshot-then-tail: seed the index from a
    /// [`snapshot`](Self::snapshot), remember [`change_head`](Self::change_head)
    /// at that instant, then poll `changes_since(cursor)` and advance the cursor
    /// by each batch - so an FTS or vector index stays current without touching
    /// the write path.
    pub fn changes_since(&self, cursor: u64) -> ChangeBatch {
        let feed = self.feed.lock().unwrap_or_else(|e| e.into_inner());
        let head = feed.start_seq + feed.ops.len() as u64;
        if cursor < feed.start_seq {
            // The cursor predates the retained window - history was trimmed, so
            // the subscriber must re-snapshot before applying what remains.
            return ChangeBatch {
                cursor: head,
                ops: feed.ops.clone(),
                lagged: true,
            };
        }
        let from = (cursor - feed.start_seq).min(feed.ops.len() as u64) as usize;
        ChangeBatch {
            cursor: head,
            ops: feed.ops[from..].to_vec(),
            lagged: false,
        }
    }

    /// Drop change-feed history at or before `cursor`, bounding the feed's
    /// memory.
    ///
    /// The caller passes the **minimum cursor across its live subscribers**, so
    /// no subscriber that is still catching up loses a change it has not seen.
    /// After trimming, a subscriber whose cursor is below the new floor gets
    /// `lagged = true` from [`changes_since`](Self::changes_since) and must
    /// re-snapshot. `cursor` is clamped to the current head (the feed never
    /// trims a change that has not been produced). Returns the new retained
    /// floor - the sequence number before the oldest retained change.
    pub fn trim_before(&self, cursor: u64) -> u64 {
        let mut feed = self.feed.lock().unwrap_or_else(|e| e.into_inner());
        let head = feed.start_seq + feed.ops.len() as u64;
        let target = cursor.min(head);
        if target <= feed.start_seq {
            return feed.start_seq;
        }
        let drop = (target - feed.start_seq) as usize;
        feed.ops.drain(..drop);
        feed.ops.shrink_to_fit();
        feed.start_seq = target;
        feed.start_seq
    }

    /// The oldest sequence number still retained on the change-feed - the floor
    /// below which [`changes_since`](Self::changes_since) reports `lagged`. `0`
    /// until [`trim_before`](Self::trim_before) advances it.
    pub fn change_floor(&self) -> u64 {
        self.feed
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .start_seq
    }

    /// Record committed changes into the WAL (when the engine is durable) and
    /// the change-feed, in commit order. The single record point for every
    /// mutation path, so the change-feed sees exactly what the WAL persists.
    ///
    /// The WAL append happens **first**: if it fails the feed is left untouched,
    /// so the feed never advertises a change the WAL did not persist.
    ///
    /// Waits for the disk, so only a caller that keeps the graph locked until
    /// the change is durable (a transaction, a batch) uses this one; a single
    /// write calls [`queue`](Self::queue) and [`wait_durable`](Self::wait_durable).
    fn record(&self, ops: &[WalOp]) -> Result<()> {
        self.record_split(ops, ops)
    }

    /// Give `ops` their place in the log and the change-feed. Called with the
    /// graph still locked by the write that made them: a write that took its
    /// place after releasing the graph could be overtaken by a later one, and
    /// a reopened store would hold the older value. The caller releases the
    /// graph and then passes the result to [`wait_durable`](Self::wait_durable),
    /// so concurrent writers still share one fsync.
    fn queue(&self, ops: &[WalOp]) -> Result<Queued> {
        self.queue_split(ops, ops)
    }

    /// Persist `wal_ops` as one WAL record and publish `feed_ops` on the
    /// change-feed, in commit order. Ordinary writes pass the same ops for
    /// both. Two-phase commit logs a compact `Prepare` /
    /// `CommitPrepared` / `RollbackPrepared` record while the feed carries
    /// nothing (prepared state is invisible) or, on commit, the expanded write
    /// set, so indexes and in-process replicas see ordinary upserts/deletes.
    fn record_split(&self, wal_ops: &[WalOp], feed_ops: &[WalOp]) -> Result<()> {
        let queued = self.queue_split(wal_ops, feed_ops)?;
        self.wait_durable(queued)
    }

    /// [`queue`](Self::queue) with separate ops for the log and the feed, as
    /// in [`record_split`](Self::record_split).
    fn queue_split(&self, wal_ops: &[WalOp], feed_ops: &[WalOp]) -> Result<Queued> {
        if wal_ops.is_empty() && feed_ops.is_empty() {
            return Ok(Queued::DONE);
        }
        // Durable: the WAL append + feed extend go through group commit, so
        // concurrent writers share a single fsync. The feed is extended by the
        // flushing leader *after* fsync (in `flush_group`), preserving the
        // invariant that the feed never advertises a change the WAL did not
        // persist.
        #[cfg(not(target_arch = "wasm32"))]
        if self.wal.is_some() {
            return self.queue_for_log(wal_ops, feed_ops);
        }
        // In-memory (or wasm): no WAL to flush, just the change-feed.
        #[cfg(target_arch = "wasm32")]
        let _ = wal_ops;
        let mut feed = self.feed.lock().unwrap_or_else(|e| e.into_inner());
        feed.ops.extend_from_slice(feed_ops);
        Ok(Queued::DONE)
    }

    /// Encode one log record and put it at the end of the commit queue.
    #[cfg(not(target_arch = "wasm32"))]
    fn queue_for_log(&self, wal_ops: &[WalOp], feed_ops: &[WalOp]) -> Result<Queued> {
        // Encode the WAL record up front, off the queue lock, in the log's
        // current format. One record holds the whole batch (a transaction), so
        // it still recovers all-or-nothing.
        let format = wal_format_from_u8(
            self.wal_file_format
                .load(std::sync::atomic::Ordering::Acquire),
        );
        let line =
            crate::wal_format::encode_record_with(format, self.seal_key.as_deref(), wal_ops)?;
        let mut q = self.group.queue.lock().unwrap_or_else(|e| e.into_inner());
        if q.broken {
            return Err(wal_broken_err());
        }
        let seq = q.next_seq;
        q.next_seq += 1;
        q.pending.push(PendingCommit {
            seq,
            ops: feed_ops.to_vec(),
            line,
            format,
        });
        Ok(Queued(seq))
    }

    /// An in-memory engine on wasm has nothing to wait for.
    #[cfg(target_arch = "wasm32")]
    fn wait_durable(&self, _queued: Queued) -> Result<()> {
        Ok(())
    }

    /// Block until a queued change is fsynced. One
    /// elected leader flushes the whole pending batch with a single fsync
    /// (see [`flush_group`](Self::flush_group)); everyone else waits and returns
    /// once the leader has made their sequence durable. This is what turns N
    /// concurrent autocommit writes into far fewer than N fsyncs.
    #[cfg(not(target_arch = "wasm32"))]
    fn wait_durable(&self, queued: Queued) -> Result<()> {
        let Queued(my_seq) = queued;
        if queued == Queued::DONE {
            return Ok(());
        }
        let mut q = self.group.queue.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if q.durable_seq >= my_seq {
                return Ok(());
            }
            if q.broken {
                return Err(wal_broken_err());
            }
            if !q.leader {
                q.leader = true;
                // Take every currently-pending write (in seq order) and flush it
                // as one group with a single fsync.
                let batch: Vec<PendingCommit> = std::mem::take(&mut q.pending);
                drop(q);
                let result = self.flush_group(&batch);
                let mut done = self.group.queue.lock().unwrap_or_else(|e| e.into_inner());
                done.leader = false;
                match &result {
                    Ok(()) => {
                        if let Some(last) = batch.last() {
                            done.durable_seq = done.durable_seq.max(last.seq);
                        }
                    }
                    Err(_) => done.broken = true,
                }
                drop(done);
                self.group.committed.notify_all();
                return result;
            }
            // Someone else is flushing; wait for them to make progress.
            q = self
                .group
                .committed
                .wait(q)
                .unwrap_or_else(|e| e.into_inner());
        }
    }

    /// Flush one group: write every pending line, fsync **once**, then extend
    /// the change-feed with the whole batch in seq order. On any I/O failure the
    /// caller marks the WAL broken (the partial, unfsynced tail is a torn record
    /// recovery truncates - never an acknowledged write).
    #[cfg(not(target_arch = "wasm32"))]
    fn flush_group(&self, batch: &[PendingCommit]) -> Result<()> {
        use std::io::Write;
        if batch.is_empty() {
            return Ok(());
        }
        if let Some(wal) = &self.wal {
            let mut sink = wal.lock().unwrap_or_else(|e| e.into_inner());
            for pc in batch {
                if pc.format == sink.format {
                    sink.file.write_all(&pc.line)?;
                } else {
                    // Compaction switched the log's format after this record
                    // was encoded: re-encode it so the file never mixes formats.
                    let key = self.seal_key.as_deref();
                    let ops = crate::wal_format::decode_record_with(pc.format, key, &pc.line)?;
                    let line = crate::wal_format::encode_record_with(sink.format, key, &ops)?;
                    sink.file.write_all(&line)?;
                }
            }
            sink.file.sync_all()?;
            self.group
                .fsyncs
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        let mut feed = self.feed.lock().unwrap_or_else(|e| e.into_inner());
        for pc in batch {
            feed.ops.extend_from_slice(&pc.ops);
        }
        Ok(())
    }

    /// Total fsyncs the durable WAL has performed since open - the group-commit
    /// coalescing metric: a batch of N writes flushed together counts as one, so
    /// under concurrency this stays far below the write count. `0` for an
    /// in-memory engine.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn wal_fsync_count(&self) -> u64 {
        self.group.fsyncs.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Take a consistent, read-only [`GraphSnapshot`] of the current state.
    ///
    /// O(1): it is an `Arc::clone` of the live state. The returned view is
    /// **frozen** - subsequent writes to this engine copy-on-write and leave the
    /// snapshot untouched - giving snapshot isolation for reads.
    pub fn snapshot(&self) -> GraphSnapshot {
        GraphSnapshot {
            inner: Arc::clone(&read(&self.inner)),
        }
    }

    /// Begin a [`NativeTx`] - a transaction that reads a consistent snapshot of
    /// the graph as of now, buffers its writes privately, and applies them all
    /// atomically on [`commit`](NativeTx::commit).
    ///
    /// Isolation is snapshot: the transaction never sees another writer's
    /// changes made after it began. Concurrency control is optimistic - the
    /// commit succeeds only if the graph has not changed since the transaction
    /// began, otherwise it returns [`CommitError::Conflict`] and the caller
    /// retries. Dropping the transaction without committing rolls it back.
    pub fn begin(&self) -> NativeTx<'_> {
        self.begin_with(self.isolation())
    }

    /// [`Self::begin`] at the given [`Isolation`] instead of the graph's.
    pub fn begin_with(&self, isolation: Isolation) -> NativeTx<'_> {
        let base = {
            let live = read(&self.inner);
            self.hold_base(live.commit_seq);
            Arc::clone(&live)
        };
        NativeTx {
            engine: self,
            _held: HeldBase {
                graph: self,
                seq: base.commit_seq,
            },
            working: Arc::clone(&base),
            base,
            ops: Vec::new(),
            isolation,
        }
    }

    /// Begin a **registered** transaction - the executor-facing form of
    /// [`Self::begin`] for callers (a Bolt session) that keep only an id
    /// between statements: run each statement on
    /// [`Self::tx_engine`]`(id)`, then [`Self::tx_commit`] /
    /// [`Self::tx_rollback`]. Same semantics as [`NativeTx`]: buffered
    /// writes, read-your-writes, snapshot isolation, first-committer-wins
    /// conflict detection, one fsynced WAL batch at commit.
    pub fn tx_begin(&self) -> NativeTxId {
        self.tx_begin_with(self.isolation())
    }

    /// [`Self::tx_begin`] at the given [`Isolation`] instead of the graph's.
    pub fn tx_begin_with(&self, isolation: Isolation) -> NativeTxId {
        self.register_tx(isolation, true)
    }

    /// [`Self::tx_begin`] for one statement that a server runs as a
    /// transaction of its own, committed when the statement ends. The
    /// write limit of [`Self::set_max_tx_writes`], which bounds what a
    /// client's transaction holds across statements, does not apply.
    pub fn tx_begin_statement(&self) -> NativeTxId {
        self.register_tx(self.isolation(), false)
    }

    fn register_tx(&self, isolation: Isolation, limited: bool) -> NativeTxId {
        let base = {
            let live = read(&self.inner);
            self.hold_base(live.commit_seq);
            Arc::clone(&live)
        };
        let id = self
            .next_reg_tx
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
            + 1;
        self.reg_txs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(
                id,
                TxSlot {
                    working: Arc::clone(&base),
                    base,
                    ops: Vec::new(),
                    writes: 0,
                    isolation,
                    limited,
                },
            );
        NativeTxId(id)
    }

    /// The per-statement [`GraphEngine`] view of a registered transaction,
    /// or `None` once it has been committed / rolled back.
    pub fn tx_engine(&self, id: NativeTxId) -> Option<NativeTxEngine<'_>> {
        self.reg_txs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains_key(&id.0)
            .then_some(NativeTxEngine {
                graph: self,
                id: id.0,
            })
    }

    /// Whether a registered transaction has buffered any write - `false`
    /// for one that only read, and for a closed id.
    ///
    /// ```
    /// use drevo_core::engine::GraphEngine;
    /// use drevo_core::model::{NewNode, Properties};
    /// use drevo_core::native::NativeGraph;
    ///
    /// let g = NativeGraph::new();
    /// let tx = g.tx_begin();
    /// assert!(!g.tx_has_writes(tx));
    /// let node = NewNode {
    ///     kind: "note".to_string(),
    ///     title: "draft".to_string(),
    ///     body: String::new(),
    ///     body_html: String::new(),
    ///     properties: Properties::default(),
    /// };
    /// g.tx_engine(tx).unwrap().create_node(node).unwrap();
    /// assert!(g.tx_has_writes(tx));
    /// ```
    pub fn tx_has_writes(&self, id: NativeTxId) -> bool {
        self.tx_write_count(id).is_some_and(|n| n > 0)
    }

    /// How many writes registered transaction `id` buffers, or `None` for a
    /// closed id. See [`Self::set_max_tx_writes`].
    pub fn tx_write_count(&self, id: NativeTxId) -> Option<usize> {
        self.reg_txs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&id.0)
            .map(|slot| slot.writes)
    }

    /// The nodes registered transaction `id` has created, updated or deleted,
    /// when nothing was committed since it began; `None` otherwise, and for a
    /// closed id.
    ///
    /// Indexes kept over the committed graph then describe the transaction's
    /// snapshot except for these nodes, so a caller can use them for the
    /// transaction: look candidates up in the index, add these nodes, and
    /// check every candidate against the transaction's view.
    ///
    /// ```
    /// use drevo_core::engine::GraphEngine;
    /// use drevo_core::model::{NewNode, Properties};
    /// use drevo_core::native::NativeGraph;
    ///
    /// let note = |title: &str| NewNode {
    ///     kind: "note".to_string(),
    ///     title: title.to_string(),
    ///     body: String::new(),
    ///     body_html: String::new(),
    ///     properties: Properties::default(),
    /// };
    /// let g = NativeGraph::new();
    /// let tx = g.tx_begin();
    /// assert_eq!(g.tx_index_overlay(tx).map(|s| s.len()), Some(0));
    /// let draft = g.tx_engine(tx).unwrap().create_node(note("draft")).unwrap();
    /// assert!(g.tx_index_overlay(tx).unwrap().contains(&draft.id));
    /// // Another writer commits: the indexes have moved past the snapshot.
    /// g.create_node(note("elsewhere")).unwrap();
    /// assert_eq!(g.tx_index_overlay(tx), None);
    /// ```
    pub fn tx_index_overlay(&self, id: NativeTxId) -> Option<std::collections::HashSet<u64>> {
        // The live graph first, then the transaction list, one lock at a time.
        let live = Arc::clone(&read(&self.inner));
        let txs = self.reg_txs.lock().unwrap_or_else(|e| e.into_inner());
        let slot = txs.get(&id.0)?;
        if !Arc::ptr_eq(&slot.base, &live) {
            return None;
        }
        Some(
            slot.ops
                .iter()
                .filter_map(|op| match op {
                    WalOp::UpsertNode(n) => Some(n.id),
                    WalOp::DeleteNode(id) => Some(*id),
                    _ => None,
                })
                .collect(),
        )
    }

    /// Adds to `written` the nodes registered transaction `id` wrote after its
    /// first `from` writes, and returns how many writes it keeps (writes of
    /// one record in a row count once): pass that back as `from` next time
    /// to read only the newer ones. `None` when
    /// something was committed since the transaction began, and for a closed
    /// id, as with [`tx_index_overlay`](Self::tx_index_overlay), which this
    /// builds up a piece at a time.
    ///
    /// A statement that looks nodes up through indexes while it writes calls
    /// this before each lookup: its own writes so far complete the index
    /// candidates, at the cost of the writes since the previous lookup.
    ///
    /// ```
    /// use std::collections::HashSet;
    ///
    /// use drevo_core::engine::GraphEngine;
    /// use drevo_core::model::{NewNode, Properties};
    /// use drevo_core::native::NativeGraph;
    ///
    /// let note = |title: &str| NewNode {
    ///     kind: "note".to_string(),
    ///     title: title.to_string(),
    ///     body: String::new(),
    ///     body_html: String::new(),
    ///     properties: Properties::default(),
    /// };
    /// let g = NativeGraph::new();
    /// let tx = g.tx_begin();
    /// let engine = g.tx_engine(tx).unwrap();
    /// let mut written = HashSet::new();
    /// let first = engine.create_node(note("first")).unwrap();
    /// let seen = g.tx_index_overlay_since(tx, 0, &mut written).unwrap();
    /// assert_eq!(written, HashSet::from([first.id]));
    /// let second = engine.create_node(note("second")).unwrap();
    /// let seen = g.tx_index_overlay_since(tx, seen, &mut written).unwrap();
    /// assert_eq!(written, HashSet::from([first.id, second.id]));
    /// assert_eq!(seen, 2);
    /// ```
    pub fn tx_index_overlay_since(
        &self,
        id: NativeTxId,
        from: usize,
        written: &mut std::collections::HashSet<u64>,
    ) -> Option<usize> {
        // The live graph first, then the transaction list, one lock at a time.
        let live = Arc::clone(&read(&self.inner));
        let txs = self.reg_txs.lock().unwrap_or_else(|e| e.into_inner());
        let slot = txs.get(&id.0)?;
        if !Arc::ptr_eq(&slot.base, &live) {
            return None;
        }
        for op in slot.ops.get(from..).unwrap_or_default() {
            match op {
                WalOp::UpsertNode(n) => {
                    written.insert(n.id);
                }
                WalOp::DeleteNode(id) => {
                    written.insert(*id);
                }
                _ => {}
            }
        }
        Some(slot.ops.len())
    }

    /// What registered transaction `id` has changed so far: the committed and
    /// the in-transaction version of every node and relationship it created,
    /// updated or deleted, including relationships removed together with a
    /// deleted node. `None` for an unknown or closed id. Several writes to one
    /// record fold into one [`Change`]; nothing is copied.
    ///
    /// ```
    /// use drevo_core::engine::GraphEngine;
    /// use drevo_core::model::{NewNode, Properties};
    /// use drevo_core::native::NativeGraph;
    ///
    /// let g = NativeGraph::new();
    /// let tx = g.tx_begin();
    /// let node = NewNode {
    ///     kind: "Task".to_string(),
    ///     title: "write docs".to_string(),
    ///     body: String::new(),
    ///     body_html: String::new(),
    ///     properties: Properties::default(),
    /// };
    /// let created = g.tx_engine(tx).unwrap().create_node(node).unwrap();
    ///
    /// let changes = g.tx_changes(tx).unwrap();
    /// assert_eq!(changes.nodes.len(), 1);
    /// assert!(changes.nodes[0].before.is_none());
    /// assert_eq!(changes.nodes[0].after.as_deref(), Some(&created));
    /// ```
    pub fn tx_changes(&self, id: NativeTxId) -> Option<TxChanges> {
        let txs = self.reg_txs.lock().unwrap_or_else(|e| e.into_inner());
        let slot = txs.get(&id.0)?;
        let (base, working) = (&slot.base, &slot.working);
        let mut node_ids = std::collections::BTreeSet::new();
        let mut edge_ids = std::collections::BTreeSet::new();
        for op in &slot.ops {
            match op {
                WalOp::UpsertNode(n) => {
                    node_ids.insert(n.id);
                }
                WalOp::DeleteNode(node) => {
                    node_ids.insert(*node);
                    // A node's relationships go with it without ops of their own.
                    base.for_each_incident(*node, Direction::Both, |e| {
                        edge_ids.insert(e.edge_id);
                    });
                }
                WalOp::UpsertEdge(e) => {
                    edge_ids.insert(e.id);
                }
                WalOp::DeleteEdge(edge) => {
                    edge_ids.insert(*edge);
                }
                _ => {}
            }
        }
        let nodes = node_ids
            .into_iter()
            .filter_map(|n| change(base.get_node_arc(n), working.get_node_arc(n)))
            .collect();
        let edges = edge_ids
            .into_iter()
            .filter_map(|e| change(base.get_edge_arc(e), working.get_edge_arc(e)))
            .collect();
        Some(TxChanges { nodes, edges })
    }

    /// Commit a registered transaction: apply its buffered writes
    /// atomically (one fsynced WAL batch) if the graph has not changed
    /// since [`Self::tx_begin`] and the result satisfies every declared
    /// constraint. The slot is always closed - a failed commit discards
    /// the buffered writes, exactly like [`NativeTx::commit`]. A
    /// transaction that wrote nothing always commits.
    ///
    /// # Errors
    /// - [`CommitError::Conflict`] if another writer committed since begin.
    /// - [`CommitError::PreparedPending`] if it wrote while a transaction is
    ///   prepared.
    /// - [`CommitError::Constraint`] on a constraint violation.
    /// - [`CommitError::Io`] on a WAL failure, or for an unknown /
    ///   already-closed id.
    pub fn tx_commit(&self, id: NativeTxId) -> std::result::Result<(), CommitError> {
        let slot = self
            .reg_txs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&id.0)
            .ok_or_else(|| CommitError::Io("unknown or already-closed transaction".to_string()))?;
        let seq = slot.base.commit_seq;
        let outcome = self.commit_parts(slot.base, slot.working, &slot.ops, slot.isolation);
        self.release_base(seq);
        outcome
    }

    /// Discard a registered transaction's buffered writes. Returns whether
    /// the slot was still open (a second call is a `false` no-op).
    pub fn tx_rollback(&self, id: NativeTxId) -> bool {
        let slot = self
            .reg_txs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&id.0);
        match slot {
            Some(slot) => {
                self.release_base(slot.base.commit_seq);
                true
            }
            None => false,
        }
    }

    /// Two-phase commit, phase one: validate registered transaction
    /// `id` exactly as a commit would (no commit it did not see wrote what it
    /// wrote, constraints hold), durably log its write set as prepared under
    /// `gid`, and raise the write fence. The transaction is closed either
    /// way; on success it can only be finished by
    /// [`commit_prepared`](Self::commit_prepared) or
    /// [`rollback_prepared`](Self::rollback_prepared), from any handle and
    /// across restarts.
    ///
    /// Several transactions can be prepared at once. A prepare that touches
    /// what a prepared transaction wrote, or whose writes could not be
    /// committed together with it under a declared constraint, fails with
    /// [`PrepareError::PreparedPending`]; whatever is prepared can then be
    /// resolved in any order.
    ///
    /// ```
    /// use drevo_core::engine::GraphEngine;
    /// use drevo_core::model::{NewNode, Properties};
    /// use drevo_core::native::NativeGraph;
    ///
    /// let note = |title: &str| NewNode {
    ///     kind: "note".to_string(),
    ///     title: title.to_string(),
    ///     body: String::new(),
    ///     body_html: String::new(),
    ///     properties: Properties::default(),
    /// };
    /// let g = NativeGraph::new();
    /// let (a, b) = (g.tx_begin(), g.tx_begin());
    /// g.tx_engine(a).unwrap().create_node(note("from a")).unwrap();
    /// g.tx_engine(b).unwrap().create_node(note("from b")).unwrap();
    ///
    /// // Different records: both are prepared, and resolved in any order.
    /// g.tx_prepare(a, "gid-a").unwrap();
    /// g.tx_prepare(b, "gid-b").unwrap();
    /// g.commit_prepared("gid-b").unwrap();
    /// g.commit_prepared("gid-a").unwrap();
    /// assert_eq!(g.all_nodes().unwrap().len(), 2);
    /// ```
    ///
    /// While it is prepared, the fence holds back what could make its
    /// resolution fail: a transaction commit that writes a record it wrote,
    /// writes a relationship to a node it deleted, or deletes a node its
    /// relationships need, or one that would break a declared constraint once
    /// it commits, fails fast with [`CommitError::PreparedPending`]. Other
    /// transaction commits go through. Direct writes on the graph
    /// ([`GraphEngine`] methods, bulk loads) fail with
    /// [`CoreError::PreparedTransactionPending`] whatever they touch. Reads
    /// are unaffected.
    ///
    /// # Errors
    ///
    /// [`PrepareError`]; nothing is prepared and no fence is raised.
    pub fn tx_prepare(&self, id: NativeTxId, gid: &str) -> std::result::Result<(), PrepareError> {
        let slot = self
            .reg_txs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&id.0)
            .ok_or(PrepareError::UnknownTransaction)?;
        let seq = slot.base.commit_seq;
        let outcome = self.prepare_slot(slot, gid);
        self.release_base(seq);
        outcome
    }

    /// [`Self::tx_prepare`] for a slot already taken out of the open set.
    fn prepare_slot(&self, slot: TxSlot, gid: &str) -> std::result::Result<(), PrepareError> {
        let mut live = write(&self.inner);
        if self.is_read_only() {
            return Err(PrepareError::ReadOnly);
        }
        if live.prepared.contains_key(gid) {
            return Err(PrepareError::DuplicateGid(gid.to_string()));
        }
        let TxSlot {
            base,
            working,
            ops,
            isolation,
            ..
        } = slot;
        let pending =
            |live: &Inner| PrepareError::PreparedPending(live.prepared.keys().cloned().collect());
        let mine = ConflictSet::from_ops(&ops);
        // The fence, as for a commit: a transaction that touches what a
        // prepared one wrote waits until that one is resolved.
        if !live.prepared.is_empty() && mine.intersects(&prepared_set(&live)) {
            return Err(pending(&live));
        }
        if Arc::ptr_eq(&live, &base) {
            working
                .validate_constraints()
                .map_err(PrepareError::Constraint)?;
            if breaks_prepared(&working) {
                return Err(pending(&live));
            }
        } else {
            // Others committed. Did any of them touch what this one touched?
            let reason = self
                .history
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .classify(base.commit_seq, &mine);
            if reason != ConflictReason::WouldPass || isolation == Isolation::Serializable {
                self.count_conflict(reason);
                return Err(PrepareError::Conflict);
            }
            // No overlap: the write set must also hold on top of what the
            // others committed, where it will be applied at resolution. A
            // constraint the transaction broke on its own keeps its error;
            // one broken only by the combination is a conflict.
            working
                .validate_constraints()
                .map_err(PrepareError::Constraint)?;
            let mut merged = Arc::clone(&live);
            let m = Arc::make_mut(&mut merged);
            for op in &ops {
                m.apply_wal_op(op.clone());
            }
            if m.validate_constraints().is_err() {
                self.count_conflict(ConflictReason::Overlap);
                return Err(PrepareError::Conflict);
            }
            if breaks_prepared(m) {
                return Err(pending(&live));
            }
        }
        // Only the write set is kept: the fence lets through only commits and
        // prepares that touch other records, so applying `ops` at resolution
        // reproduces what this transaction wrote.
        drop(working);
        drop(base);
        let entry = PreparedEntry {
            prepared_at_ms: crate::model::now_ms(),
            ops,
        };
        let record = WalOp::Prepare {
            gid: gid.to_string(),
            prepared_at_ms: entry.prepared_at_ms,
            ops: entry.ops.clone(),
        };
        // Logged under the writer lock; the feed gets nothing (invisible).
        self.record_split(std::slice::from_ref(&record), &[])
            .map_err(|e| PrepareError::Io(e.to_string()))?;
        let inner = Arc::make_mut(&mut live);
        inner.heuristic.remove(gid);
        inner.prepared.insert(gid.to_string(), entry);
        // The fence went up; the graph itself is unchanged.
        self.note_commit(inner, ConflictSet::default());
        Ok(())
    }

    /// Two-phase commit, phase two: apply the write set prepared under
    /// `gid` and lower the fence once nothing else is prepared. Cannot
    /// conflict: the fence let through only commits that touched other
    /// records and kept every constraint satisfied with this write set
    /// applied.
    ///
    /// # Errors
    ///
    /// [`ResolveError::UnknownGid`] if nothing is prepared under `gid`;
    /// [`ResolveError::Io`] if the commit record could not be written (the
    /// transaction stays prepared - retry).
    pub fn commit_prepared(&self, gid: &str) -> std::result::Result<(), ResolveError> {
        let mut live = write(&self.inner);
        if self.is_read_only() {
            return Err(ResolveError::ReadOnly);
        }
        let Some(ops) = live.prepared.get(gid).map(|entry| entry.ops.clone()) else {
            return Err(if live.heuristic.contains(gid) {
                ResolveError::HeuristicRollback(gid.to_string())
            } else {
                ResolveError::UnknownGid(gid.to_string())
            });
        };
        let record = WalOp::CommitPrepared {
            gid: gid.to_string(),
        };
        // The WAL gets the small record; the feed the expanded write set, so
        // indexes and in-process replicas see ordinary upserts and deletes.
        self.record_split(std::slice::from_ref(&record), &ops)
            .map_err(|e| ResolveError::Io(e.to_string()))?;
        self.stamp_commit(&live, &ops);
        let inner = Arc::make_mut(&mut live);
        inner.apply_wal_op(record);
        self.note_commit(inner, ConflictSet::from_ops(&ops));
        Ok(())
    }

    /// Two-phase commit: discard the write set prepared under `gid`
    /// and lower the fence once nothing else is prepared.
    ///
    /// # Errors
    ///
    /// [`ResolveError::UnknownGid`] or [`ResolveError::Io`], as for
    /// [`commit_prepared`](Self::commit_prepared).
    pub fn rollback_prepared(&self, gid: &str) -> std::result::Result<(), ResolveError> {
        self.rollback_prepared_as(gid, false)
    }

    /// Two-phase commit: roll back the transaction prepared under
    /// `gid` **heuristically** - a server decision after the opt-in
    /// prepared-transaction timeout, not the coordinator's. The outcome is
    /// logged and remembered, so a later [`commit_prepared`](Self::commit_prepared)
    /// returns [`ResolveError::HeuristicRollback`] instead of pretending the
    /// transaction never existed (the XA heuristic-outcome model).
    ///
    /// # Errors
    ///
    /// As for [`rollback_prepared`](Self::rollback_prepared).
    pub fn heuristic_rollback_prepared(&self, gid: &str) -> std::result::Result<(), ResolveError> {
        self.rollback_prepared_as(gid, true)
    }

    fn rollback_prepared_as(
        &self,
        gid: &str,
        heuristic: bool,
    ) -> std::result::Result<(), ResolveError> {
        let mut live = write(&self.inner);
        if self.is_read_only() {
            return Err(ResolveError::ReadOnly);
        }
        if !live.prepared.contains_key(gid) {
            // Rolling back what the server already rolled back heuristically
            // agrees with the outcome.
            if !heuristic && live.heuristic.contains(gid) {
                return Ok(());
            }
            return Err(ResolveError::UnknownGid(gid.to_string()));
        }
        let record = WalOp::RollbackPrepared {
            gid: gid.to_string(),
            heuristic,
        };
        self.record_split(std::slice::from_ref(&record), &[])
            .map_err(|e| ResolveError::Io(e.to_string()))?;
        let inner = Arc::make_mut(&mut live);
        inner.apply_wal_op(record);
        self.note_commit(inner, ConflictSet::default());
        Ok(())
    }

    /// Every prepared, unresolved transaction, by ascending `gid` - for
    /// a coordinator resolving in-doubt transactions, and for operators.
    pub fn list_prepared(&self) -> Vec<PreparedInfo> {
        read(&self.inner)
            .prepared
            .iter()
            .map(|(gid, entry)| PreparedInfo {
                gid: gid.clone(),
                prepared_at_ms: entry.prepared_at_ms,
                op_count: entry.ops.len(),
            })
            .collect()
    }

    /// The shared commit tail of [`NativeTx::commit`] and
    /// [`Self::tx_commit`]: conflict check, constraint validation, one
    /// recorded (WAL + feed) batch, then the atomic swap. An empty write set
    /// commits at once.
    fn commit_parts(
        &self,
        base: Arc<Inner>,
        mut working: Arc<Inner>,
        ops: &[WalOp],
        isolation: Isolation,
    ) -> std::result::Result<(), CommitError> {
        // A transaction that wrote nothing has nothing to apply, validate or
        // log: its reads came from its own snapshot, so it commits as is,
        // even while a transaction is prepared or after another writer.
        if ops.is_empty() {
            return Ok(());
        }
        let mut live = write(&self.inner);
        if self.is_read_only() {
            return Err(CommitError::ReadOnly);
        }
        let mine = ConflictSet::from_ops(ops);
        // The two-phase-commit fence: while a transaction is prepared, a
        // commit that touches what it wrote waits until it is resolved.
        if !live.prepared.is_empty() && mine.intersects(&prepared_set(&live)) {
            return Err(prepared_pending(&live));
        }
        if Arc::ptr_eq(&live, &base) {
            // Nothing committed since the transaction began: its working copy
            // becomes the live state.
            working
                .validate_constraints()
                .map_err(CommitError::Constraint)?;
            if breaks_prepared(&working) {
                return Err(prepared_pending(&live));
            }
            self.record(ops)
                .map_err(|e| CommitError::Io(e.to_string()))?;
            self.stamp_commit(&live, ops);
            self.note_commit(Arc::make_mut(&mut working), mine);
            *live = working;
            return Ok(());
        }
        // The live state changed. When no commit came in between (only a
        // change that is not a commit, such as a compaction moving values to
        // disk), there is nothing to conflict with. Otherwise: did any of
        // the commits touch what this one touched?
        if live.commit_seq != base.commit_seq {
            let reason = self
                .history
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .classify(base.commit_seq, &mine);
            if reason != ConflictReason::WouldPass || isolation == Isolation::Serializable {
                self.count_conflict(reason);
                return Err(CommitError::Conflict);
            }
        }
        // No overlap: replay this transaction's writes on top of what the
        // others committed. A constraint the transaction broke on its own
        // keeps its error; one broken only by the combination is a conflict
        // the retry resolves (it then sees the other commit).
        working
            .validate_constraints()
            .map_err(CommitError::Constraint)?;
        let mut merged = Arc::clone(&live);
        let m = Arc::make_mut(&mut merged);
        for op in ops {
            m.apply_wal_op(op.clone());
        }
        if m.validate_constraints().is_err() {
            self.count_conflict(ConflictReason::Overlap);
            return Err(CommitError::Conflict);
        }
        if breaks_prepared(m) {
            return Err(prepared_pending(&live));
        }
        self.record(ops)
            .map_err(|e| CommitError::Io(e.to_string()))?;
        self.stamp_commit(&live, ops);
        self.note_commit(m, mine);
        self.conflicts
            .merged
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        *live = merged;
        Ok(())
    }

    /// Declare a schema [`Constraint`] the engine enforces from now on.
    ///
    /// The constraint is validated against the current data first: if existing
    /// nodes already violate it, it is **not** stored and the
    /// [`ConstraintViolation`] is returned (matching Neo4j, which refuses to
    /// create a constraint the data does not already satisfy). Declaring a
    /// constraint twice is a no-op.
    ///
    /// # Errors
    /// [`ConstraintViolation`] if the current graph already violates the
    /// constraint.
    pub fn add_constraint(
        &self,
        constraint: Constraint,
    ) -> std::result::Result<(), ConstraintViolation> {
        let mut guard = write(&self.inner);
        let g = Arc::make_mut(&mut guard);
        if g.constraints.contains(&constraint) {
            return Ok(());
        }
        g.constraints.push(constraint);
        if let Err(e) = g.validate_constraints() {
            g.constraints.pop();
            return Err(e);
        }
        g.sync_unique();
        self.note_commit(g, ConflictSet::everything());
        Ok(())
    }

    /// Remove a declared constraint; `true` if it was declared.
    pub fn remove_constraint(&self, constraint: &Constraint) -> bool {
        let mut guard = write(&self.inner);
        let g = Arc::make_mut(&mut guard);
        let before = g.constraints.len();
        g.constraints.retain(|c| c != constraint);
        g.sync_unique();
        let removed = g.constraints.len() != before;
        if removed {
            self.note_commit(g, ConflictSet::everything());
        }
        removed
    }

    /// Whether a declared constraint requires properties to be present
    /// (`PropertyExists` or `NodeKey`).
    #[must_use]
    pub fn has_existence_constraints(&self) -> bool {
        read(&self.inner)
            .constraints
            .iter()
            .any(Constraint::requires_presence)
    }

    /// The declared constraints, in declaration order.
    pub fn constraints(&self) -> Vec<Constraint> {
        read(&self.inner).constraints.clone()
    }

    /// Dump the current state as a write-ahead-log op sequence: every node then
    /// every edge as an `Upsert`, in ascending id order. This is the "snapshot" form of the log - replaying it into a
    /// fresh engine via [`replay`](Self::replay) reproduces the graph exactly,
    /// which is what lets a periodic snapshot compact/truncate the incremental
    /// WAL. Constraints are schema, not data, and are not part of the dump.
    ///
    /// On a graph whose records live on disk, a record that cannot be read
    /// back ends the dump early, so the dump holds less than the graph; use
    /// [`try_dump_wal`](Self::try_dump_wal), which reports that instead.
    pub fn dump_wal(&self) -> Vec<WalOp> {
        read(&self.inner).to_wal_ops_lossy()
    }

    /// [`dump_wal`](Self::dump_wal), or the error of a record that cannot be
    /// read back, so a caller never takes part of the graph for all of it.
    ///
    /// # Errors
    ///
    /// A record that cannot be read back from disk.
    pub fn try_dump_wal(&self) -> Result<Vec<WalOp>> {
        read(&self.inner).try_to_wal_ops()
    }

    /// Apply a batch of committed [`WalOp`]s to this engine **verbatim** -
    /// ids/uuids/timestamps preserved, in order - and thread them through this
    /// engine's own durability and change-feed (the read-replica apply path).
    /// Unlike [`apply_delta`](Self::apply_delta), which
    /// remaps ids for a peer-to-peer CRDT merge, this is faithful single-master
    /// replication: a follower applies its leader's log and becomes an exact
    /// mirror. Each op extends the change-feed (so the follower's own indexes can
    /// tail it) and, for a durable follower, is logged to its WAL.
    pub fn apply_wal_ops(&self, ops: &[WalOp]) -> Result<()> {
        if ops.is_empty() {
            return Ok(());
        }
        let queued = {
            let mut guard = self.write_unless_read_only()?;
            let inner = Arc::make_mut(&mut guard);
            for op in ops {
                inner.apply_wal_op(op.clone());
            }
            self.note_commit(inner, ConflictSet::from_ops(ops));
            self.queue(ops)?
        };
        self.wait_durable(queued)
    }

    /// Rebuild an engine by replaying a [`WalOp`] sequence in order - the
    /// recovery path: load a snapshot then replay the WAL
    /// tail, or replay a full WAL from empty. Ids/uuids/timestamps come from the
    /// logged records; the id counters advance past every replayed id so a
    /// post-recovery create never collides with a recovered node/edge.
    pub fn replay(ops: impl IntoIterator<Item = WalOp>) -> Self {
        let mut inner = Inner::default();
        for op in ops {
            inner.apply_wal_op(op);
        }
        // Seed the change-feed with the recovered state (its snapshot form),
        // exactly as `apply_dump` records what it applies: subscribers that
        // build themselves by tailing the feed (the secondary indexes, the
        // value cache) must see recovered data too, not only post-recovery
        // writes.
        let seed = inner.to_wal_ops_lossy();
        NativeGraph {
            inner: RwLock::new(Arc::new(inner)),
            #[cfg(not(target_arch = "wasm32"))]
            wal: None,
            reg_txs: std::sync::Mutex::new(HashMap::new()),
            next_reg_tx: std::sync::atomic::AtomicU64::new(0),
            feed: std::sync::Mutex::new(ChangeFeed {
                start_seq: 0,
                ops: seed,
            }),
            #[cfg(not(target_arch = "wasm32"))]
            group: GroupCommit::default(),
            origin: mint_origin(),
            clock: std::sync::Mutex::new(HlcClock::new()),
            stamps: RwLock::new(StampTable::default()),
            tombstones: RwLock::new(HashMap::new()),
            tombstone_retention: TombstoneRetention::default(),
            merging: std::sync::Mutex::new(()),
            #[cfg(not(target_arch = "wasm32"))]
            tombstone_file: std::sync::Mutex::new(()),
            #[cfg(not(target_arch = "wasm32"))]
            stamp_log: std::sync::Mutex::new(None),
            #[cfg(not(target_arch = "wasm32"))]
            _lock: None,
            sequences: crate::sequence::Sequences::in_memory(),
            #[cfg(not(target_arch = "wasm32"))]
            seal_key: None,
            #[cfg(not(target_arch = "wasm32"))]
            wal_target: crate::wal_format::WalFormat::Json,
            #[cfg(not(target_arch = "wasm32"))]
            wal_file_format: std::sync::atomic::AtomicU8::new(0),
            opened: OpenReport::default(),
            read_only: std::sync::atomic::AtomicBool::new(false),
            opened_read_only: false,
            history: std::sync::Mutex::new(CommitHistory::default()),
            active_bases: std::sync::Mutex::new(BTreeMap::new()),
            conflicts: ConflictCounters::default(),
            isolation: std::sync::atomic::AtomicU8::new(0),
            max_tx_writes: std::sync::atomic::AtomicUsize::new(0),
            storage: Storage::Memory,
            relationships: Relationships::Memory,
            batched_on_disk: false,
        }
    }

    /// Open a **durable** engine backed by a write-ahead log at `path`. If the
    /// file exists its records are replayed to
    /// reconstruct the graph; then the file is opened for append and every
    /// subsequent direct write is logged and fsynced before it returns, so a
    /// write that has returned survives a crash. Reopening the same path
    /// recovers the graph.
    ///
    /// Both direct writes and transactions ([`begin`](Self::begin)) are
    /// durable, and a committed transaction is logged as **one** record
    /// (a JSON array of its ops), so it recovers all-or-nothing: a crash
    /// that tears the batch mid-write loses the whole transaction - which
    /// was never acknowledged - never half of it.
    ///
    /// # Crash recovery
    ///
    /// An acknowledged write returns only after fsync, so a crash can only
    /// tear the **unacknowledged tail** of the log. Recovery therefore
    /// truncates a torn final record (invalid bytes with nothing after
    /// them) and opens successfully - losing only what was never
    /// acknowledged - while an invalid record that is *followed by valid
    /// data* is genuine corruption of acknowledged history and refuses to
    /// open rather than silently dropping writes.
    ///
    /// # Errors
    /// [`CoreError::Io`] on a filesystem failure or on corruption before
    /// the tail; [`CoreError::Json`] on an encode failure.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn open_durable(path: impl AsRef<std::path::Path>) -> Result<Self> {
        Self::open_durable_with(path, crate::wal_format::WalFormat::Json)
    }

    /// [`open_durable`](Self::open_durable), choosing the log's format.
    /// A new log is created in `format`. An existing log is read
    /// in whatever format it was written in and keeps being appended to in
    /// that format; [`compact_wal`](Self::compact_wal) rewrites it in
    /// `format`.
    ///
    /// # Errors
    /// As [`open_durable`](Self::open_durable); also [`CoreError::Io`] for a
    /// log in a format this build was compiled without.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn open_durable_with(
        path: impl AsRef<std::path::Path>,
        format: crate::wal_format::WalFormat,
    ) -> Result<Self> {
        Self::open_log(
            path.as_ref(),
            format,
            false,
            None,
            Storage::Memory,
            Relationships::Memory,
        )
    }

    /// [`open_durable_with`](Self::open_durable_with), choosing where the
    /// values of records are kept ([`Storage`]).
    ///
    /// # Errors
    /// As [`open_durable_with`](Self::open_durable_with).
    #[cfg(not(target_arch = "wasm32"))]
    pub fn open_durable_with_storage(
        path: impl AsRef<std::path::Path>,
        format: crate::wal_format::WalFormat,
        storage: Storage,
    ) -> Result<Self> {
        Self::open_log(
            path.as_ref(),
            format,
            false,
            None,
            storage,
            Relationships::Memory,
        )?
        .one_record_per_entity()
    }

    /// [`open_durable_with_storage`](Self::open_durable_with_storage),
    /// choosing where relationships are kept ([`Relationships`]).
    ///
    /// # Errors
    /// As [`open_durable_with_storage`](Self::open_durable_with_storage).
    #[cfg(not(target_arch = "wasm32"))]
    pub fn open_durable_with_layout(
        path: impl AsRef<std::path::Path>,
        format: crate::wal_format::WalFormat,
        storage: Storage,
        relationships: Relationships,
    ) -> Result<Self> {
        Self::open_log(path.as_ref(), format, false, None, storage, relationships)?
            .one_record_per_entity()
    }

    /// Records in shared log records after a checkpoint from which opening
    /// a store on disk compacts its log ([`Self::one_record_per_entity`]).
    #[cfg(not(target_arch = "wasm32"))]
    const BATCHED_COMPACT_ON_OPEN: u64 = 4096;

    /// On disk, a log record a commit wrote holds every record of the
    /// commit, and reading one of them decodes them all. A log with such
    /// records is compacted once on open, so each record is read alone:
    /// after a checkpoint, only once they are
    /// [`BATCHED_COMPACT_ON_OPEN`](Self::BATCHED_COMPACT_ON_OPEN) or more.
    #[cfg(not(target_arch = "wasm32"))]
    fn one_record_per_entity(self) -> Result<Self> {
        if self.batched_on_disk {
            self.compact_wal()?;
        }
        Ok(self)
    }

    /// [`open_durable_encrypted`](Self::open_durable_encrypted), choosing
    /// where the values of records are kept ([`Storage`]).
    ///
    /// # Errors
    /// As [`open_durable_encrypted`](Self::open_durable_encrypted).
    #[cfg(all(not(target_arch = "wasm32"), feature = "encryption"))]
    pub fn open_durable_encrypted_with_storage(
        path: impl AsRef<std::path::Path>,
        format: crate::wal_format::WalFormat,
        key: crate::encryption::Key,
        storage: Storage,
    ) -> Result<Self> {
        Self::open_log(
            path.as_ref(),
            format,
            false,
            Some(Arc::new(key)),
            storage,
            Relationships::Memory,
        )?
        .one_record_per_entity()
    }

    /// Call `f` with every node, id-ascending, one at a time.
    ///
    /// Unlike [`all_nodes`](crate::engine::GraphEngine::all_nodes), which
    /// returns every node together, a graph that keeps its values on disk
    /// reads each node when its turn comes and lets it go after `f`, so
    /// visiting holds one node in memory at a time. It sees the graph as of
    /// the call; writes during the visit are not seen.
    ///
    /// ```
    /// # use drevo_core::engine::GraphEngine;
    /// # use drevo_core::model::{NewNode, Properties};
    /// # use drevo_core::native::NativeGraph;
    /// let g = NativeGraph::new();
    /// for title in ["rye bread", "sourdough"] {
    ///     g.create_node(NewNode { kind: "Recipe".into(), title: title.into(),
    ///         body: String::new(), body_html: String::new(),
    ///         properties: Properties::default() }).unwrap();
    /// }
    /// let mut titles = Vec::new();
    /// g.for_each_node(|n| titles.push(n.title.clone()));
    /// assert_eq!(titles, ["rye bread", "sourdough"]);
    /// ```
    pub fn for_each_node(&self, f: impl FnMut(&Node)) {
        let inner = Arc::clone(&read(&self.inner));
        visit(&inner, inner.nodes.values(), f);
    }

    /// Call `f` with every relationship, id-ascending, one at a time, as
    /// [`for_each_node`](Self::for_each_node) does with nodes.
    pub fn for_each_edge(&self, f: impl FnMut(&Edge)) {
        let inner = Arc::clone(&read(&self.inner));
        visit(&inner, inner.edges.values(), f);
    }

    /// A file next to the log where an index of this graph may keep its
    /// data on disk, named after `name`; a new file on every call, so two
    /// indexes never share one. `None` keeps the index in memory: for a
    /// graph without a log, one that keeps its values in memory, a
    /// read-only one, or an encrypted one (an index would hold its text in
    /// the clear).
    #[must_use]
    pub fn disk_index_path(&self, name: &str) -> Option<std::path::PathBuf> {
        #[cfg(target_arch = "wasm32")]
        {
            let _ = name;
            None
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            if self.storage == Storage::Memory || self.is_read_only() || self.seal_key.is_some() {
                return None;
            }
            let wal = self.wal.as_ref()?;
            let path = wal.lock().unwrap_or_else(|e| e.into_inner()).path.clone();
            let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            Some(sidecar_path(
                &path,
                &format!("{INDEX_FILE}{name}-{}-{n}", std::process::id()),
            ))
        }
    }

    /// How this store was opened: from its checkpoint or by reading its
    /// whole log, and how much of the log came after the checkpoint.
    ///
    /// ```
    /// use drevo_core::native::NativeGraph;
    ///
    /// // A graph that was never opened from disk read no log.
    /// let report = NativeGraph::new().open_report();
    /// assert!(!report.from_checkpoint);
    /// assert_eq!(report.ops_since_checkpoint, 0);
    /// ```
    #[must_use]
    pub fn open_report(&self) -> OpenReport {
        self.opened
    }

    /// Where this graph keeps the values of its records.
    #[must_use]
    pub fn storage(&self) -> Storage {
        self.storage.clone()
    }

    /// Make the ids of deleted records reusable: every id below the last
    /// one handed out, of nodes and of relationships, that names no record
    /// and no kept tombstone. New records take them lowest first, before
    /// any new id; a live record keeps its id. Raises the id epoch, so an id
    /// kept outside the graph since an earlier epoch may name another record
    /// now. A graph hands out each id once unless this runs.
    ///
    /// It compacts the log first, then keeps the free ids and the epoch in
    /// `<log>.ids`, written durably. Runs only when no transaction is open
    /// and none is prepared. Returns how many ids became reusable and the
    /// new epoch.
    ///
    /// ```
    /// use drevo_core::engine::GraphEngine;
    /// use drevo_core::model::{NewNode, Properties};
    /// use drevo_core::native::NativeGraph;
    ///
    /// let g = NativeGraph::new();
    /// // Tombstones kept for merging with peers keep their ids taken.
    /// g.set_tombstone_retention(Some(std::time::Duration::ZERO));
    /// let task = |title: &str| NewNode {
    ///     kind: "Task".into(),
    ///     title: title.into(),
    ///     body: String::new(),
    ///     body_html: String::new(),
    ///     properties: Properties::new(),
    /// };
    /// let triage = g.create_node(task("triage")).unwrap().id;
    /// g.create_node(task("deploy")).unwrap();
    /// g.delete_node(triage).unwrap();
    /// assert_eq!(g.vacuum_ids().unwrap().node_ids, 1);
    /// assert_eq!(g.create_node(task("rollback")).unwrap().id, triage);
    /// assert_eq!(g.id_epoch(), 1);
    /// ```
    ///
    /// # Errors
    ///
    /// [`VacuumError::TransactionsOpen`] or
    /// [`VacuumError::PreparedTransactionPending`] while transactions are
    /// open or prepared; [`VacuumError::ReadOnly`]; [`VacuumError::Core`]
    /// when the log cannot be compacted or the free ids written.
    pub fn vacuum_ids(&self) -> std::result::Result<ReusableIds, VacuumError> {
        if self.is_read_only() {
            return Err(VacuumError::ReadOnly);
        }
        self.vacuum_refusal(&read(&self.inner))?;
        // Tombstones past their retention go first: their ids are free.
        self.checkpoint_tombstones();
        // The compacted log no longer mentions the records deleted, so
        // replaying it does not take their ids back.
        #[cfg(not(target_arch = "wasm32"))]
        self.compact_wal()?;
        let guard = self.write_unless_read_only()?;
        // No transaction begins while the lock is held.
        self.vacuum_refusal(&guard)?;
        let inner: &Inner = &guard;
        let tombstones = self.tombstones.read().unwrap_or_else(|e| e.into_inner());
        let (last_node, last_edge) = (inner.ids.last_node(), inner.ids.last_edge());
        // The ids below `last` that name no record (listed in one pass over
        // the records: on disk a scan reads the store in order, where a
        // lookup per id would read a page each) and no kept tombstone. The
        // last ids stay taken: the compacted log marks them (#965).
        let unused = |live: Vec<u64>, last: u64, tomb: fn(u64) -> StampTarget| {
            let mut live = live;
            live.sort_unstable();
            let mut live = live.into_iter().peekable();
            crate::free_ids::IdRanges::from_sorted((1..last).filter(|&id| {
                while live.next_if(|&l| l < id).is_some() {}
                live.next_if_eq(&id).is_none() && !tombstones.contains_key(&tomb(id))
            }))
        };
        let nodes = unused(inner.nodes.keys().collect(), last_node, StampTarget::Node);
        let edges = unused(inner.edges.keys().collect(), last_edge, StampTarget::Edge);
        drop(tombstones);
        let free = crate::free_ids::FreeIds {
            nodes,
            edges,
            epoch: inner.ids.free().epoch + 1,
        };
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(wal) = &self.wal {
            let path = wal.lock().unwrap_or_else(|e| e.into_inner()).path.clone();
            crate::free_ids::store(
                &sidecar_path(&path, crate::free_ids::SIDECAR),
                self.seal_key.as_deref(),
                &free,
            )
            .map_err(crate::error::CoreError::from)?;
        }
        let report = free.report();
        *inner.ids.free() = free;
        Ok(report)
    }

    /// Why a vacuum cannot run now, if it cannot.
    fn vacuum_refusal(&self, inner: &Inner) -> std::result::Result<(), VacuumError> {
        let open: usize = self
            .active_bases
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .sum();
        if open > 0 {
            return Err(VacuumError::TransactionsOpen(open));
        }
        if !inner.prepared.is_empty() {
            return Err(VacuumError::PreparedTransactionPending(
                inner.prepared.keys().cloned().collect(),
            ));
        }
        Ok(())
    }

    /// The ids this graph hands out again before new ones, and its id epoch
    /// ([`vacuum_ids`](Self::vacuum_ids)).
    #[must_use]
    pub fn reusable_ids(&self) -> ReusableIds {
        read(&self.inner).ids.free().report()
    }

    /// How many vacuums this graph has run: 0 for a graph that never
    /// reused an id ([`vacuum_ids`](Self::vacuum_ids)).
    #[must_use]
    pub fn id_epoch(&self) -> u64 {
        read(&self.inner).ids.free().epoch
    }

    /// Where this graph keeps its relationships.
    #[must_use]
    pub fn relationships(&self) -> Relationships {
        self.relationships
    }

    /// About how many bytes the values this graph keeps on disk take when
    /// read back, counted when it opened; 0 for [`Storage::Memory`].
    #[must_use]
    pub fn disk_value_bytes(&self) -> usize {
        read(&self.inner)
            .disk_share
            .as_ref()
            .map_or(0, |share| share.bytes())
    }

    /// The value cache of a [`Storage::Disk`] graph (shared with every
    /// graph opened with the same cache); all zero otherwise.
    #[must_use]
    pub fn value_cache_stats(&self) -> ValueCacheStats {
        match &self.storage {
            Storage::Disk(cache) => cache.stats(),
            Storage::Memory => ValueCacheStats::default(),
        }
    }

    /// Open (or create) a durable store whose log is encrypted with `key`
    /// ([`crate::encryption`]): every record is sealed, a new log starts
    /// with a key check, and a wrong key fails the open instead of reading
    /// the log as torn. A log that is not encrypted is refused.
    ///
    /// ```
    /// use drevo_core::encryption::Key;
    /// use drevo_core::native::NativeGraph;
    /// use drevo_core::wal_format::WalFormat;
    ///
    /// let dir = std::env::temp_dir().join(format!("drevo_enc_doc_{}", std::process::id()));
    /// std::fs::create_dir_all(&dir).unwrap();
    /// let wal = dir.join("native.wal");
    /// let key = Key::from_bytes([7; 32]);
    /// drop(NativeGraph::open_durable_encrypted(&wal, WalFormat::Json, key.clone()).unwrap());
    /// assert!(NativeGraph::open_durable_encrypted(&wal, WalFormat::Json, Key::from_bytes([8; 32])).is_err());
    /// assert!(NativeGraph::open_durable(&wal).is_err());
    /// # std::fs::remove_dir_all(&dir).unwrap();
    /// ```
    ///
    /// # Errors
    /// As [`open_durable_with`](Self::open_durable_with); also
    /// [`CoreError::Io`] for a wrong key, a changed record, or a log that is
    /// not encrypted.
    #[cfg(all(not(target_arch = "wasm32"), feature = "encryption"))]
    pub fn open_durable_encrypted(
        path: impl AsRef<std::path::Path>,
        format: crate::wal_format::WalFormat,
        key: crate::encryption::Key,
    ) -> Result<Self> {
        Self::open_log(
            path.as_ref(),
            format,
            false,
            Some(Arc::new(key)),
            Storage::Memory,
            Relationships::Memory,
        )
    }

    /// Rewrite the store at `path` under another key: `from` is the key it
    /// is encrypted with now (`None`: it is not encrypted) and `to` the key
    /// to encrypt it with (`None`: store it in the clear). This encrypts,
    /// decrypts and rotates keys; the log is rewritten in `format`. The
    /// store must not be open elsewhere ([`CoreError::Locked`]).
    ///
    /// Each file is replaced atomically on its own, but the files are not
    /// replaced together: back the store up first.
    ///
    /// ```
    /// use drevo_core::encryption::Key;
    /// use drevo_core::native::NativeGraph;
    /// use drevo_core::wal_format::WalFormat;
    ///
    /// let dir = std::env::temp_dir().join(format!("drevo_reenc_doc_{}", std::process::id()));
    /// std::fs::create_dir_all(&dir).unwrap();
    /// let wal = dir.join("native.wal");
    /// drop(NativeGraph::open_durable(&wal).unwrap());
    /// let key = Key::from_bytes([3; 32]);
    /// NativeGraph::reencrypt(&wal, WalFormat::Json, None, Some(key.clone())).unwrap();
    /// assert!(NativeGraph::open_durable(&wal).is_err());
    /// NativeGraph::reencrypt(&wal, WalFormat::Json, Some(key), None).unwrap();
    /// assert!(NativeGraph::open_durable(&wal).is_ok());
    /// # std::fs::remove_dir_all(&dir).unwrap();
    /// ```
    ///
    /// # Errors
    /// As [`open_durable_encrypted`](Self::open_durable_encrypted) for
    /// `from`; [`CoreError::Io`] when a file cannot be rewritten.
    #[cfg(all(not(target_arch = "wasm32"), feature = "encryption"))]
    pub fn reencrypt(
        path: impl AsRef<std::path::Path>,
        format: crate::wal_format::WalFormat,
        from: Option<crate::encryption::Key>,
        to: Option<crate::encryption::Key>,
    ) -> Result<()> {
        let path = path.as_ref();
        let mut g = Self::open_log(
            path,
            format,
            false,
            from.map(Arc::new),
            Storage::Memory,
            Relationships::Memory,
        )?;
        let to: Option<Arc<crate::wal_format::SealKey>> = to.map(Arc::new);
        g.seal_key = to.clone();
        if let Some(log) = g
            .stamp_log
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_mut()
        {
            log.key = to.clone();
        }
        // The log, and with it the stamp log.
        g.compact_wal()?;
        g.checkpoint_tombstones();
        persist_origin(&origin_sidecar(path), g.origin, to.as_deref())?;
        g.sequences
            .rewrite_sealed(to)
            .map_err(|e| CoreError::Backend(e.to_string()))?;
        Ok(())
    }

    /// [`open_read_only`](Self::open_read_only) for an encrypted store.
    ///
    /// # Errors
    /// As [`open_read_only`](Self::open_read_only) and
    /// [`open_durable_encrypted`](Self::open_durable_encrypted).
    #[cfg(all(not(target_arch = "wasm32"), feature = "encryption"))]
    pub fn open_read_only_encrypted(
        path: impl AsRef<std::path::Path>,
        key: crate::encryption::Key,
    ) -> Result<Self> {
        Self::open_log(
            path.as_ref(),
            crate::wal_format::WalFormat::Json,
            true,
            Some(Arc::new(key)),
            Storage::Memory,
            Relationships::Memory,
        )
    }

    /// Open a durable store for reading only. The log is replayed as by
    /// [`open_durable`](Self::open_durable) but never written: a torn tail
    /// stays in place, no sidecar is created or rewritten, and every write
    /// fails with [`CoreError::ReadOnly`]. The process needs no write
    /// permission on the store's directory or files.
    ///
    /// Read-only handles share the store; a writer and a read-only handle
    /// exclude each other ([`CoreError::Locked`]).
    ///
    /// ```no_run
    /// use drevo_core::native::NativeGraph;
    ///
    /// let g = NativeGraph::open_read_only("/srv/published/native.wal")?;
    /// assert!(g.is_read_only());
    /// println!("{} nodes", g.node_count());
    /// # Ok::<(), drevo_core::error::CoreError>(())
    /// ```
    ///
    /// # Errors
    /// [`CoreError::Io`] (`NotFound`) when there is no log at `path`,
    /// [`CoreError::Locked`] while a writer has the store open, and as
    /// [`open_durable`](Self::open_durable) for a corrupt log.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn open_read_only(path: impl AsRef<std::path::Path>) -> Result<Self> {
        Self::open_log(
            path.as_ref(),
            crate::wal_format::WalFormat::Json,
            true,
            None,
            Storage::Memory,
            Relationships::Memory,
        )
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn open_log(
        path: &std::path::Path,
        format: crate::wal_format::WalFormat,
        read_only: bool,
        seal_key: Option<Arc<crate::wal_format::SealKey>>,
        storage: Storage,
        relationships: Relationships,
    ) -> Result<Self> {
        use crate::wal_format::Replayed;
        // A store of relationships holds where they are in the clear: kept
        // for a graph whose values are on disk and whose log is not sealed,
        // as index files are.
        let relationships = match (&storage, &seal_key) {
            (Storage::Disk(_), None) if !read_only => relationships,
            _ => Relationships::Memory,
        };
        use std::io::Write;
        // Take the exclusive-open lock BEFORE reading/replaying the WAL (#455):
        // a second handle on the same store must be turned away up front, so two
        // writers never interleave appends into one log. The lock lives on a
        // stable `.lock` sidecar rather than on the WAL fd itself, because
        // `compact_wal` renames a fresh file over the WAL path - an flock on the
        // WAL inode would be silently defeated when the inode is swapped, letting
        // a second opener lock the new inode and slip through. The sidecar is
        // never renamed, so the guard holds across compaction.
        //
        // A read-only handle takes the same lock shared, so it and a writer
        // exclude each other; without a lock file (read-only media) it takes
        // none.
        let lock = if read_only {
            acquire_shared_lock(&lock_sidecar(path))?
        } else {
            let lock = acquire_exclusive_lock(&lock_sidecar(path))?;
            // Index files a process that stopped without closing this store
            // left behind: under the lock, no other opener uses them.
            remove_index_files(path);
            Some(lock)
        };
        // Sidecars under their old, fixed names move to their per-store
        // names (only now: under the lock, so no other opener of this log
        // races).
        let [origin_path, stamps_path, tombstones_path, sequences_path] =
            adopt_engine_sidecars(path, read_only)?;
        // The ids a vacuum freed: in place before the log is replayed, which
        // takes from them every id it mentions.
        let mut free_ids = Some(crate::free_ids::load(
            &sidecar_path(path, crate::free_ids::SIDECAR),
            seal_key.as_deref(),
        )?);
        let mut inner = Inner::default();
        if let Storage::Disk(cache) = &storage {
            inner.disk = Some(Arc::clone(&cache.0));
        }
        // Replay the log record by record, a chunk at a time, so opening a
        // store never holds the whole log in memory. On disk, each record
        // read keeps only where it is in the log, not its values.
        // Records read that share their log record with the record before
        // them.
        let mut batched = 0u64;
        // How many nodes and edges were spilled while replaying, and the
        // bytes their values take: a record written again or deleted later
        // was counted too, so the estimate of what is left is scaled by the
        // records left, nodes and edges apart (they differ in size).
        let mut spilled = [(0usize, 0usize); 2];
        let mut report = OpenReport::default();
        let replayed = if read_only || path.exists() {
            let log = std::fs::File::open(path)?;
            let mut log_file: Option<Arc<LogFile>> = None;
            // Where the log the checkpoint describes ends, and where to start
            // reading the log: after the checkpoint's records when the graph
            // is loaded from it, else from the start.
            let (mut since, mut from) = (0u64, 0u64);
            let checkpoint_path = sidecar_path(path, crate::checkpoint::SIDECAR);
            if let Some(checkpoint) = crate::checkpoint::read(
                &checkpoint_path,
                seal_key.as_deref(),
                &log,
                log.metadata()?.len(),
            ) {
                let head = &checkpoint.head;
                report.checkpoint = true;
                since = head.log_len;
                let format = wal_format_from_u8(head.format);
                let loaded = inner.disk.clone().and_then(|disk| {
                    let file = LogFile::open(path, format, seal_key.clone(), &disk).ok()?;
                    let rels = match relationships {
                        Relationships::Disk => crate::rel_store::RelStore::open(
                            &sidecar_path(path, crate::rel_store::SIDECAR),
                            &file,
                            &disk,
                            head.log_len,
                            &head.fingerprint,
                            head.edges,
                        ),
                        _ => None,
                    };
                    let adj = match relationships {
                        Relationships::Disk => crate::adj_store::AdjStore::open(
                            &sidecar_path(path, crate::adj_store::SIDECAR),
                            &disk,
                            head.log_len,
                            &head.fingerprint,
                            head.nodes,
                            head.edges,
                        ),
                        _ => None,
                    };
                    let loaded = Inner::from_checkpoint(&checkpoint, &file, &disk, rels, adj)?;
                    Some((loaded, file))
                });
                if let Some((loaded, file)) = loaded {
                    inner = loaded;
                    log_file = Some(file);
                    from = head.rest_from;
                    report.from_checkpoint = true;
                    let count = |n: u64| usize::try_from(n).unwrap_or(usize::MAX);
                    spilled = [
                        (count(head.nodes), count(head.node_bytes)),
                        (count(head.edges), count(head.edge_bytes)),
                    ];
                }
            }
            *inner.ids.free() = free_ids.take().unwrap_or_default();
            let ops_since = &mut report.ops_since_checkpoint;
            let batched = &mut batched;
            let spilled = &mut spilled;
            let mut memo = ReadMemo::default();
            crate::wal_format::replay(
                log,
                crate::wal_format::REPLAY_CHUNK,
                path,
                seal_key.as_deref(),
                from,
                |op, at| {
                    if at.offset >= since {
                        *ops_since += 1;
                    }
                    let target = match &op {
                        WalOp::UpsertNode(n) => Some(StampTarget::Node(n.id)),
                        WalOp::UpsertEdge(e) => Some(StampTarget::Edge(e.id)),
                        _ => None,
                    };
                    if let WalOp::UpsertNode(Node { id, .. }) | WalOp::DeleteNode(id) = &op {
                        inner.bring_back_node(*id, &mut memo);
                    }
                    inner.apply_wal_op(op);
                    let (Some(target), Some(disk)) = (target, &inner.disk) else {
                        return;
                    };
                    if log_file.is_none() {
                        // Unreadable: the record stays in memory whole.
                        log_file = LogFile::open(path, at.format, seal_key.clone(), disk).ok();
                    }
                    if let Some(file) = &log_file {
                        let kind = usize::from(matches!(target, StampTarget::Edge(_)));
                        let bytes =
                            inner.spill(target, Loc::new(file, at.offset, at.len, at.index));
                        spilled[kind].0 += 1;
                        spilled[kind].1 = spilled[kind].1.saturating_add(bytes);
                        *batched += u64::from(at.index > 0);
                    }
                },
            )?
        } else {
            Replayed::Empty
        };
        if let Some(free) = free_ids.take() {
            *inner.ids.free() = free;
        }
        inner.trim_adjacency();
        if let Some(disk) = &inner.disk {
            let (nodes, edges) = inner.on_disk();
            let left = |(count, bytes): (usize, usize), now: usize| match count {
                0 => 0,
                n => usize::try_from(bytes as u128 * now as u128 / n as u128).unwrap_or(usize::MAX),
            };
            let bytes = left(spilled[0], nodes).saturating_add(left(spilled[1], edges));
            inner.disk_share = Some(Arc::new(disk.share(bytes)));
        }
        let file_format = match replayed {
            // A crash while a fresh binary log was being created: nothing in
            // it was acknowledged, so start over as a new log.
            Replayed::TornHeader => {
                if !read_only {
                    std::fs::OpenOptions::new()
                        .write(true)
                        .open(path)?
                        .set_len(0)?;
                }
                None
            }
            Replayed::Empty => None,
            Replayed::Log {
                format,
                valid_end,
                torn,
                ..
            } => {
                if torn && !read_only {
                    // Drop the unacknowledged tail so the log is clean for append.
                    std::fs::OpenOptions::new()
                        .write(true)
                        .open(path)?
                        .set_len(valid_end)?;
                }
                Some(format)
            }
        };
        let mut file = if read_only {
            std::fs::File::open(path)?
        } else {
            std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(path)?
        };
        // A new (or emptied) log is created in the requested format.
        let file_format = match file_format {
            Some(f) => f,
            None if read_only => format,
            None => {
                let header = crate::wal_format::log_header(format, seal_key.as_deref())?;
                if !header.is_empty() {
                    file.write_all(&header)?;
                    file.sync_all()?;
                }
                format
            }
        };
        report.other_format = file_format != format;
        // The change feed starts empty, positioned after the recovered state:
        // a feed-tailing subscriber (an index, the value cache) starts before
        // it, finds itself lagged and builds from the graph. Seeding the feed
        // with a copy of the whole graph instead would double the memory a
        // restart needs.
        let recovered =
            (inner.nodes.len() + inner.edges.len() + inner.embeddings.len() + inner.prepared.len())
                as u64;
        // Stable replica identity persisted next to the WAL (issue #389),
        // reused across restarts so a peer's writes keep a stable provenance.
        let origin = if read_only {
            load_origin(&origin_path, seal_key.as_deref()).unwrap_or_else(mint_origin)
        } else {
            load_or_mint_origin(&origin_path, seal_key.as_deref())
        };
        // Live stamps from the stamp log (issue #612), restricted to the entities
        // that exist; an entity without one gets the lowest stamp. Then compact
        // the log and keep it open for appends (best-effort: without it, stamps
        // set from now on only live in memory).
        let stamps = recover_stamps(
            &inner,
            load_stamp_log(&stamps_path, seal_key.as_deref()),
            origin,
        );
        let stamp_log = if read_only {
            None
        } else {
            StampLog::rewrite(stamps_path, &stamps, seal_key.clone()).ok()
        };
        // Tombstones from their checkpoint, so deletes survive a restart and a
        // peer cannot resurrect a deleted entity on the next sync. The file may
        // be ahead of the log after a crash: a record the log still has was
        // not deleted.
        let mut tombstones = load_tombstones(&tombstones_path, seal_key.as_deref());
        tombstones.retain(|target, _| match target {
            StampTarget::Node(id) => !inner.nodes.contains_key(id),
            StampTarget::Edge(id) => !inner.edges.contains_key(id),
        });
        let mut clock = HlcClock::new();
        if let Some(latest) = stamps.values().max() {
            // Never issue a stamp below one already handed out.
            let _ = clock.observe(latest.hlc());
        }
        // A damaged sequence file fails the open: starting over could hand
        // out values again.
        let sequences = crate::sequence::Sequences::open_sealed(&sequences_path, seal_key.clone())
            .map_err(|e| CoreError::Backend(e.to_string()))?;
        sequences.set_read_only(read_only);
        Ok(NativeGraph {
            inner: RwLock::new(Arc::new(inner)),
            wal: Some(std::sync::Mutex::new(WalSink {
                path: path.to_path_buf(),
                file,
                format: file_format,
            })),
            reg_txs: std::sync::Mutex::new(HashMap::new()),
            next_reg_tx: std::sync::atomic::AtomicU64::new(0),
            feed: std::sync::Mutex::new(ChangeFeed {
                start_seq: recovered,
                ops: Vec::new(),
            }),
            #[cfg(not(target_arch = "wasm32"))]
            group: GroupCommit::default(),
            origin,
            clock: std::sync::Mutex::new(clock),
            stamps: RwLock::new(stamps),
            tombstones: RwLock::new(tombstones),
            tombstone_retention: TombstoneRetention::default(),
            merging: std::sync::Mutex::new(()),
            #[cfg(not(target_arch = "wasm32"))]
            tombstone_file: std::sync::Mutex::new(()),
            stamp_log: std::sync::Mutex::new(stamp_log),
            // Hold the exclusive-open lock for this handle's lifetime (#455).
            _lock: lock,
            sequences,
            seal_key,
            wal_target: format,
            wal_file_format: std::sync::atomic::AtomicU8::new(wal_format_to_u8(file_format)),
            opened: report,
            read_only: std::sync::atomic::AtomicBool::new(read_only),
            opened_read_only: read_only,
            history: std::sync::Mutex::new(CommitHistory::default()),
            active_bases: std::sync::Mutex::new(BTreeMap::new()),
            conflicts: ConflictCounters::default(),
            isolation: std::sync::atomic::AtomicU8::new(0),
            max_tx_writes: std::sync::atomic::AtomicUsize::new(0),
            storage,
            relationships,
            // After a checkpoint, a few commits are read as they are: a
            // compaction on every open would cost more than they do.
            batched_on_disk: !read_only
                && batched > 0
                && (!report.from_checkpoint || batched >= Self::BATCHED_COMPACT_ON_OPEN),
        })
    }

    /// Parse one write-ahead-log line: a bare [`WalOp`] object (direct
    /// writes, and every record of the pre-batch format) or a JSON array of
    /// ops (a transaction batch, all-or-nothing by construction). A blank
    /// line parses as zero ops. `None` means the bytes are not a complete
    /// valid record.
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn parse_wal_record(line: &[u8]) -> Option<Vec<WalOp>> {
        crate::wal_format::parse_json_line(line)
    }

    /// Compact the write-ahead log: rewrite it as the current state's snapshot
    /// form (every node/edge as one `Upsert`), discarding the superseded
    /// incremental history that has accumulated from overwrites and deletes
    ///. Bounds the log's growth without changing the
    /// recovered graph.
    ///
    /// Atomic and crash-safe: the snapshot is written to a temp file and fsynced,
    /// then `rename`d over the live log (an atomic replace on the same
    /// filesystem), then the append handle is reopened on the new file. A crash
    /// at any point leaves either the old or the new complete log - never a torn
    /// one. Writes are quiesced for the duration (the inner write lock is held).
    /// A no-op for an in-memory-only engine.
    ///
    /// Returns the on-disk [`CompactWalStats`] (bytes before/after) so a caller -
    /// e.g. the storage-panel `shrink` endpoint - can report reclaimed bytes;
    /// an in-memory engine reports all-`None`.
    ///
    /// # Errors
    /// [`CoreError::Io`] / [`CoreError::Json`] on a filesystem or encode
    /// failure.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn compact_wal(&self) -> Result<CompactWalStats> {
        use std::io::Write;
        let Some(wal) = &self.wal else {
            return Ok(CompactWalStats::default());
        };
        // Hold the write lock so no mutation appends to the log mid-compaction.
        let mut inner = self.write_unless_read_only()?;
        let mut sink = wal.lock().unwrap_or_else(|e| e.into_inner());
        let bytes_before = std::fs::metadata(&sink.path).ok().map(|m| m.len());

        let tmp = sink.path.with_extension("wal.tmp");
        let target = self.wal_target;
        // On disk, where each record lands in the new log: the records then
        // keep only that, not their values.
        let on_disk = inner.disk.is_some();
        let mut landed: Vec<(StampTarget, u64, u64)> = Vec::new();
        // The checkpoint of the new log, built as it is written.
        let mut checkpoint = crate::checkpoint::Writer::default();
        // With relationships on disk, their store, written alongside under
        // a temporary name. A store that cannot be written leaves them in
        // memory, as before.
        let rels_path = sidecar_path(&sink.path, crate::rel_store::SIDECAR);
        let rels_tmp = sidecar_path(&sink.path, "rels.tmp");
        let mut rels = match self.relationships {
            Relationships::Disk if on_disk => crate::rel_store::Writer::create(&rels_tmp).ok(),
            _ => None,
        };
        let mut rels_failed = false;
        {
            let mut f = std::io::BufWriter::new(std::fs::File::create(&tmp)?);
            let key = self.seal_key.as_deref();
            let header = crate::wal_format::log_header(target, key)?;
            f.write_all(&header)?;
            let mut pos = header.len() as u64;
            checkpoint.records_start(pos);
            let kind_ids = &inner.kind_ids;
            // One record at a time: the snapshot is never held in full.
            inner.for_each_wal_op(|op| {
                let record =
                    crate::wal_format::encode_record_with(target, key, std::slice::from_ref(&op))?;
                f.write_all(&record)?;
                let len = record.len() as u64;
                match &op {
                    WalOp::UpsertNode(n) => {
                        checkpoint.node(n, pos, len, cached_bytes(n));
                        if on_disk {
                            landed.push((StampTarget::Node(n.id), pos, len));
                        }
                    }
                    WalOp::UpsertEdge(e) => {
                        let kind = kind_ids.get(&e.kind).copied().unwrap_or(u32::MAX);
                        checkpoint.edge(e, kind, pos, len, cached_bytes(e));
                        if let Some(store) = rels.as_mut() {
                            let record = crate::rel_store::RelRecord {
                                from: e.from_id,
                                to: e.to_id,
                                offset: pos,
                                len: u32::try_from(len).unwrap_or(u32::MAX),
                                kind,
                                weight: e.weight,
                            };
                            rels_failed |= store.push(e.id, &record).is_err();
                        }
                        if on_disk {
                            landed.push((StampTarget::Edge(e.id), pos, len));
                        }
                    }
                    _ => {}
                }
                pos += len;
                Ok(())
            })?;
            for op in inner.id_marks() {
                let record =
                    crate::wal_format::encode_record_with(target, key, std::slice::from_ref(&op))?;
                f.write_all(&record)?;
            }
            f.into_inner()
                .map_err(|e| std::io::Error::other(e.to_string()))?
                .sync_all()?;
        }
        // With relationships on disk, the neighbour lists are written next,
        // before the new log replaces the old one: a list that cannot be
        // read fails the compaction while the old log is still in place.
        let adj_path = sidecar_path(&sink.path, crate::adj_store::SIDECAR);
        let adj_tmp = sidecar_path(&sink.path, "adj.tmp");
        let adj_written = match self.relationships {
            Relationships::Disk if on_disk => {
                let written = Self::write_adj(&inner, &tmp, &adj_tmp);
                if written.is_err() {
                    let _ = crate::adj_store::remove(&adj_tmp);
                }
                Some(written?)
            }
            _ => None,
        };
        // The free ids as they stand, before the new log replaces the old
        // one: the new log no longer mentions the ids taken from them since
        // the last time, so it could not take them from the file again.
        crate::free_ids::store(
            &sidecar_path(&sink.path, crate::free_ids::SIDECAR),
            self.seal_key.as_deref(),
            &inner.ids.free(),
        )?;
        // The old checkpoint goes first: a crash before the new one is in
        // place leaves no checkpoint, never one of another log.
        let checkpoint_path = sidecar_path(&sink.path, crate::checkpoint::SIDECAR);
        crate::checkpoint::remove(&checkpoint_path)?;
        crate::rel_store::remove(&rels_path)?;
        crate::adj_store::remove(&adj_path)?;
        std::fs::rename(&tmp, &sink.path)?;
        // Not in place: the lists stay as they are, in memory or in the
        // store the graph read them from, which stays open.
        let adj = adj_written.and_then(|(len, fingerprint)| {
            std::fs::rename(&adj_tmp, &adj_path).ok()?;
            crate::adj_store::AdjStore::open(
                &adj_path,
                inner.disk.as_ref()?,
                len,
                &fingerprint,
                inner.nodes.len() as u64,
                inner.edges.len() as u64,
            )
        });
        let _ = crate::adj_store::remove(&adj_tmp);
        // Without a checkpoint the store opens by reading its whole log, as
        // before: a failure to write one does not fail the compaction.
        let _ = self.write_checkpoint(&inner, checkpoint, &checkpoint_path, &sink.path, target);
        if on_disk {
            // Unreadable: the records stay as they are, in memory or in the
            // old log, which stays open while they point into it.
            let opened = match &inner.disk {
                Some(disk) => LogFile::open(&sink.path, target, self.seal_key.clone(), disk).ok(),
                None => None,
            };
            if let Some(file) = opened {
                let store = match (rels.take().filter(|_| !rels_failed), &inner.disk) {
                    (Some(writer), Some(disk)) => {
                        let edges = inner.edges.len() as u64;
                        let at = (rels_tmp.as_path(), rels_path.as_path(), sink.path.as_path());
                        Self::write_rels(writer, at, &file, disk, edges)
                    }
                    _ => None,
                };
                let state = Arc::make_mut(&mut inner);
                let in_store = store.is_some();
                if let Some(store) = store {
                    state.edges = crate::edge_table::EdgeTable::with_base(store);
                }
                for (rec, offset, len) in landed {
                    if in_store && matches!(rec, StampTarget::Edge(_)) {
                        continue;
                    }
                    state.spill(rec, Loc::new(&file, offset, len, 0));
                }
            }
        }
        // A store not used is not left behind.
        if rels.is_some() || rels_failed {
            let _ = crate::rel_store::remove(&rels_tmp);
        }
        if let Some(store) = adj {
            let state = Arc::make_mut(&mut inner);
            state.out_adj = AdjTable::with_base(Arc::clone(&store), crate::adj_store::Way::Out);
            state.in_adj = AdjTable::with_base(store, crate::adj_store::Way::In);
        }
        sink.file = std::fs::OpenOptions::new().append(true).open(&sink.path)?;
        // From here on the log is in the target format.
        sink.format = target;
        self.wal_file_format.store(
            wal_format_to_u8(target),
            std::sync::atomic::Ordering::Release,
        );
        let bytes_after = std::fs::metadata(&sink.path).ok().map(|m| m.len());
        drop(sink);
        drop(inner);
        // Tombstones past the retention go with the history they answer.
        self.checkpoint_tombstones();
        // Compact the stamp log alongside (best-effort, as on open).
        let mut log = self.stamp_log.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(current) = log.as_mut() {
            let live = self.stamps.read().unwrap_or_else(|e| e.into_inner());
            if let Ok(fresh) = StampLog::rewrite(current.path.clone(), &live, current.key.clone()) {
                *current = fresh;
            }
        }
        Ok(CompactWalStats {
            bytes_before,
            bytes_after,
        })
    }

    /// Write the neighbour lists of `inner` to `path` for the compacted log
    /// at `log`, not yet in place. Returns the log's length and fingerprint,
    /// which the store is tied to.
    ///
    /// # Errors
    /// [`CoreError::Io`] when the file cannot be written, or a list cannot
    /// be read from the store the graph has now.
    #[cfg(not(target_arch = "wasm32"))]
    fn write_adj(
        inner: &Inner,
        log: &std::path::Path,
        path: &std::path::Path,
    ) -> Result<(u64, [u8; 32])> {
        if inner.out_adj.lost() || inner.in_adj.lost() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "a neighbour list changed whose stored copy could not be read",
            )
            .into());
        }
        let mut ids: Vec<u64> = inner.nodes.keys().collect();
        ids.sort_unstable();
        let last = ids.last().copied().unwrap_or(0);
        let mut writer = crate::adj_store::Writer::create(path, last)?;
        let (mut out_memo, mut in_memo) = Default::default();
        for id in ids {
            let out = inner
                .out_adj
                .try_get_in_pass(&id, &mut out_memo)
                .map_err(unreadable_list_page)?;
            let inc = inner
                .in_adj
                .try_get_in_pass(&id, &mut in_memo)
                .map_err(unreadable_list_page)?;
            writer.push(
                id,
                out.as_deref().unwrap_or(&[]),
                inc.as_deref().unwrap_or(&[]),
            )?;
        }
        let log = std::fs::File::open(log)?;
        let len = log.metadata()?.len();
        let fingerprint = crate::checkpoint::fingerprint(&log, len)?;
        writer.finish(len, fingerprint)?;
        Ok((len, fingerprint))
    }

    /// Finish the relationship store `writer` of the log just compacted at
    /// `log` (the third of `at`) under its temporary name (the first), put
    /// it in place (the second) and open it, its records pointing into
    /// `file`. `None`, and no store left, when that fails.
    #[cfg(not(target_arch = "wasm32"))]
    fn write_rels(
        writer: crate::rel_store::Writer,
        (tmp, path, log): (&std::path::Path, &std::path::Path, &std::path::Path),
        file: &Arc<LogFile>,
        disk: &Arc<DiskValues>,
        edges: u64,
    ) -> Option<Arc<crate::rel_store::RelStore>> {
        let opened = (|| {
            let log = std::fs::File::open(log)?;
            let len = log.metadata()?.len();
            let fingerprint = crate::checkpoint::fingerprint(&log, len)?;
            writer.finish(len, fingerprint)?;
            std::fs::rename(tmp, path)?;
            crate::rel_store::RelStore::open(path, file, disk, len, &fingerprint, edges).ok_or_else(
                || std::io::Error::other("the relationship store just written does not open"),
            )
        })();
        if opened.is_err() {
            let _ = crate::rel_store::remove(tmp);
            let _ = crate::rel_store::remove(path);
        }
        opened.ok()
    }

    /// Write `checkpoint` of the log just compacted at `log` to `path`.
    #[cfg(not(target_arch = "wasm32"))]
    fn write_checkpoint(
        &self,
        inner: &Inner,
        checkpoint: crate::checkpoint::Writer,
        path: &std::path::Path,
        log: &std::path::Path,
        format: crate::wal_format::WalFormat,
    ) -> std::io::Result<()> {
        let file = std::fs::File::open(log)?;
        let len = file.metadata()?.len();
        let mut kinds: Vec<(u32, String)> = inner
            .kind_ids
            .iter()
            .map(|(k, id)| (*id, k.clone()))
            .collect();
        kinds.sort_unstable();
        let result = checkpoint.finish(
            path,
            &file,
            len,
            wal_format_to_u8(format),
            (
                inner.ids.last_node(),
                inner.ids.last_edge(),
                inner.last_updated_at,
            ),
            kinds.into_iter().map(|(_, k)| k).collect(),
            self.seal_key.as_deref(),
        );
        if result.is_err() {
            let _ = crate::checkpoint::remove(path);
        }
        result
    }

    /// The log and its sidecars at a commit boundary, for a backup: an open
    /// handle on the log, the length every complete record fits in, and the
    /// sidecars as of that moment. The locks are held only while the handle is
    /// opened and the small tables are copied; the log bytes are read from
    /// the handle afterwards (the log only grows, and a compaction renames a
    /// new file over the path, leaving this handle on the old one). `None`
    /// for an in-memory engine.
    ///
    /// # Errors
    /// [`CoreError::Io`] / [`CoreError::Json`] when the log cannot be opened
    /// or a sidecar encoded.
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn log_snapshot(&self) -> Result<Option<LogSnapshot>> {
        let Some(wal) = &self.wal else {
            return Ok(None);
        };
        // The same order as compaction: no mutation is half-applied while
        // both are held, so the log and the in-memory sidecars agree.
        let inner = write(&self.inner);
        // Writes that are queued but not yet in the log have their stamps
        // already: let them reach it, no new one comes in meanwhile. When the
        // log cannot be written, the backup takes what it has.
        let last = {
            let queue = self.group.queue.lock().unwrap_or_else(|e| e.into_inner());
            Queued(queue.next_seq - 1)
        };
        let _ = self.wait_durable(last);
        let sink = wal.lock().unwrap_or_else(|e| e.into_inner());
        let file = std::fs::File::open(&sink.path)?;
        let len = file.metadata()?.len();
        let origin = std::fs::read(origin_sidecar(&sink.path)).unwrap_or_default();
        let tombstones: Vec<(StampTarget, Tomb)> = self
            .tombstones
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .map(|(t, tomb)| (*t, *tomb))
            .collect();
        let free_ids = inner.ids.free().clone();
        let stamps: Vec<(StampTarget, Stamp)> = self
            .stamps
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .collect();
        drop(sink);
        drop(inner);
        let change_head = self.change_head();
        let key = self.seal_key.as_deref();
        let mut stamp_lines = Vec::with_capacity(stamps.len() * 64);
        write_stamp_entries(&mut stamp_lines, stamps.into_iter(), key)?;
        let tombstones = crate::sealed_file::encode(
            key,
            crate::sealed_file::TOMBSTONES,
            &serde_json::to_vec(&tombstones)?,
        )?;
        let ids = if free_ids.is_blank() {
            None
        } else {
            Some(crate::sealed_file::encode(
                key,
                crate::sealed_file::FREE_IDS,
                &free_ids.to_bytes(),
            )?)
        };
        Ok(Some(LogSnapshot {
            file,
            len,
            change_head,
            origin,
            tombstones,
            stamps: stamp_lines,
            sequences: self.sequences.snapshot_bytes(),
            ids,
        }))
    }

    /// Physical on-disk size of the write-ahead log in bytes, or `None` for an
    /// in-memory engine (nothing on disk). The storage panel's "file bytes".
    #[cfg(not(target_arch = "wasm32"))]
    #[must_use]
    pub fn wal_bytes(&self) -> Option<u64> {
        let wal = self.wal.as_ref()?;
        let path = wal.lock().unwrap_or_else(|e| e.into_inner()).path.clone();
        std::fs::metadata(path).ok().map(|m| m.len())
    }

    /// The byte size a freshly-compacted WAL would occupy - the serialized
    /// current state, one upsert per live node/edge (newline-terminated). The
    /// irreducible logical footprint; `wal_bytes / this` is the reclaimable-bloat
    /// ratio the append-only log accumulates from superseded upserts, tombstones
    /// and old versions.
    #[must_use]
    pub fn wal_compacted_bytes(&self) -> u64 {
        let records: u64 = read(&self.inner)
            .to_wal_ops_lossy()
            .iter()
            .map(|op| self.record_bytes(op))
            .sum();
        #[cfg(not(target_arch = "wasm32"))]
        let records = records + self.wal_target.header().len() as u64;
        records
    }

    /// The bytes one op takes as a compacted log record, in the format
    /// compaction writes (JSON Lines for an in-memory engine).
    fn record_bytes(&self, op: &WalOp) -> u64 {
        #[cfg(not(target_arch = "wasm32"))]
        let encoded = self.wal_target.encode_record(std::slice::from_ref(op));
        #[cfg(target_arch = "wasm32")]
        let encoded = crate::wal_format::WalFormat::Json.encode_record(std::slice::from_ref(op));
        // An encrypted record also carries its frame, nonce and tag.
        #[cfg(not(target_arch = "wasm32"))]
        let sealing = if self.seal_key.is_some() { 48 } else { 0 };
        #[cfg(target_arch = "wasm32")]
        let sealing = 0;
        encoded.map(|b| b.len() as u64 + sealing).unwrap_or(0)
    }

    /// Per-structure breakdown of the live index stack for the storage panel's
    /// "Keyspaces" table. The durable WAL holds only records on disk
    /// (indexes are rebuilt on load), so this reports the in-memory structures:
    /// node/edge records plus the adjacency (`out`/`in`), `title` and `kind`
    /// indexes. Each tuple is `(label, rows, content_bytes)`, where
    /// `content_bytes` is the structural in-memory footprint, not an on-disk
    /// size. Full-text and vector indexes live outside the engine and are not
    /// reported here.
    #[must_use]
    pub fn keyspace_stats(&self) -> Vec<(&'static str, u64, u64)> {
        let inner = read(&self.inner);
        let adj_entry = std::mem::size_of::<AdjEntry>() as u64;

        // Record footprint: the serialized upsert bytes, split node vs edge
        // (same accounting as `wal_compacted_bytes`, the logical denominator).
        let mut node_bytes = 0u64;
        let mut edge_bytes = 0u64;
        let mut embedding_bytes = 0u64;
        for op in inner.to_wal_ops_lossy() {
            let bytes = self.record_bytes(&op);
            match op {
                WalOp::UpsertNode(_) => node_bytes += bytes,
                WalOp::UpsertEdge(_) => edge_bytes += bytes,
                WalOp::SetEmbedding(..) => embedding_bytes += bytes,
                // `to_wal_ops` snapshots only upserts (plus unresolved
                // prepares, which hold no live rows), never deletes.
                WalOp::DeleteNode(_)
                | WalOp::DeleteEdge(_)
                | WalOp::DeleteEmbedding(_)
                | WalOp::Prepare { .. }
                | WalOp::CommitPrepared { .. }
                | WalOp::RollbackPrepared { .. } => {}
            }
        }

        let out_rows: u64 = inner.out_adj.rows();
        let in_rows: u64 = inner.in_adj.rows();
        let title_bytes: u64 = inner
            .titles
            .iter()
            .map(|(k, ids)| k.len() as u64 + ids.len() as u64 * 8)
            .sum();
        let kind_rows: u64 = inner.kind_index.values().map(|s| s.len() as u64).sum();
        let kind_bytes: u64 = inner
            .kind_index
            .iter()
            .map(|(k, s)| k.len() as u64 + s.len() as u64 * 8)
            .sum();

        vec![
            ("node", inner.nodes.len() as u64, node_bytes),
            ("edge", inner.edges.len() as u64, edge_bytes),
            ("out", out_rows, out_rows * adj_entry),
            ("in", in_rows, in_rows * adj_entry),
            ("title", inner.titles.len() as u64, title_bytes),
            ("kind", kind_rows, kind_bytes),
            ("embedding", inner.embeddings.len() as u64, embedding_bytes),
        ]
    }

    /// Number of node records currently stored.
    #[must_use]
    pub fn node_count(&self) -> u64 {
        read(&self.inner).nodes.len() as u64
    }

    /// Number of edge records currently stored.
    #[must_use]
    pub fn edge_count(&self) -> u64 {
        read(&self.inner).edges.len() as u64
    }

    /// The next node id the allocator will hand out (monotonic; never reused).
    #[must_use]
    pub fn next_node_id(&self) -> u64 {
        read(&self.inner).ids.last_node() + 1
    }

    /// The next edge id the allocator will hand out (monotonic; never reused).
    #[must_use]
    pub fn next_edge_id(&self) -> u64 {
        read(&self.inner).ids.last_edge() + 1
    }
}

/// On-disk bytes before and after a [`NativeGraph::compact_wal`] - the storage
/// panel's reclaimed-bytes report. `None` fields for an in-memory engine.
#[cfg(not(target_arch = "wasm32"))]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CompactWalStats {
    /// WAL size before compaction, or `None` for an in-memory engine.
    pub bytes_before: Option<u64>,
    /// WAL size after compaction, or `None` for an in-memory engine.
    pub bytes_after: Option<u64>,
}

#[cfg(not(target_arch = "wasm32"))]
impl CompactWalStats {
    /// Bytes reclaimed (`before - after`, saturating), or `0` when unmeasurable.
    #[must_use]
    pub fn reclaimed(&self) -> u64 {
        match (self.bytes_before, self.bytes_after) {
            (Some(b), Some(a)) => b.saturating_sub(a),
            _ => 0,
        }
    }
}

/// One registered transaction's private state - the same triple
/// [`NativeTx`] holds, parked inside the engine so a session can reference
/// it by id across statements.
struct TxSlot {
    /// The snapshot the transaction began from (commit-time conflict check).
    base: Arc<Inner>,
    /// The private working copy (copy-on-write on first mutation).
    working: Arc<Inner>,
    /// The WAL ops produced so far, in causal order; see [`TxSlot::push`].
    ops: Vec<WalOp>,
    /// Every write made so far, including the ones folded into the op
    /// before them.
    writes: usize,
    /// When it may commit after others committed.
    isolation: Isolation,
    /// Whether [`NativeGraph::set_max_tx_writes`] applies.
    limited: bool,
}

impl TxSlot {
    /// Record one write. A new version of the node or relationship the
    /// previous op wrote replaces that op: each version is the whole record,
    /// so the latest alone commits the same graph, and the items of one
    /// `SET n.a = .., n.b = ..` keep one copy of the record instead of one
    /// per item until the commit.
    fn push(&mut self, op: WalOp) {
        self.writes += 1;
        match (self.ops.last_mut(), op) {
            (Some(WalOp::UpsertNode(last)), WalOp::UpsertNode(node)) if last.id == node.id => {
                *last = node;
            }
            (Some(WalOp::UpsertEdge(last)), WalOp::UpsertEdge(edge)) if last.id == edge.id => {
                *last = edge;
            }
            (_, op) => self.ops.push(op),
        }
    }

    /// Record the ops of one write that takes several (a node deleted with
    /// its relationships).
    fn extend(&mut self, ops: Vec<WalOp>) {
        self.writes += 1;
        self.ops.extend(ops);
    }
}

/// Handle to a registered (session-owned) transaction - see
/// [`NativeGraph::tx_begin`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct NativeTxId(u64);

/// One record a transaction changed: its committed version (`before`, `None`
/// if the transaction created it) and its version in the transaction
/// (`after`, `None` if the transaction deleted it). Both are the stored
/// records, shared rather than copied.
#[derive(Debug, Clone, PartialEq)]
pub struct Change<T> {
    /// The record as committed before the transaction began.
    pub before: Option<Arc<T>>,
    /// The record as the transaction leaves it.
    pub after: Option<Arc<T>>,
}

/// Everything a registered transaction has changed so far - see
/// [`NativeGraph::tx_changes`]. Each list is in id order and holds one entry
/// per record whose `before` and `after` differ; a record created and deleted
/// within the transaction does not appear.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct TxChanges {
    /// Changed nodes.
    pub nodes: Vec<Change<Node>>,
    /// Changed relationships, including those removed with a deleted node.
    pub edges: Vec<Change<Edge>>,
}

/// The [`Change`] between two versions of a record, or `None` when they are
/// the same (both absent, or equal).
fn change<T: PartialEq>(before: Option<Arc<T>>, after: Option<Arc<T>>) -> Option<Change<T>> {
    let same = match (&before, &after) {
        (None, None) => true,
        (Some(b), Some(a)) => Arc::ptr_eq(b, a) || b == a,
        _ => false,
    };
    (!same).then_some(Change { before, after })
}

impl TxChanges {
    /// Whether the transaction has changed nothing.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.nodes.is_empty() && self.edges.is_empty()
    }
}

/// A per-statement [`GraphEngine`] view of one registered transaction:
/// reads serve the transaction's working copy (read-your-writes), writes
/// buffer onto it - nothing touches the live graph until
/// [`NativeGraph::tx_commit`]. Derived fresh for each statement via
/// [`NativeGraph::tx_engine`], so a session never holds a borrow across
/// statements. Every operation locks the slot table briefly; concurrent
/// statements in different transactions serialize per operation, not per
/// statement.
pub struct NativeTxEngine<'a> {
    graph: &'a NativeGraph,
    id: u64,
}

impl NativeTxEngine<'_> {
    /// Run `f` on this transaction's slot; a closed slot (committed /
    /// rolled back) surfaces as a backend error rather than a panic.
    fn with_slot<R>(&self, f: impl FnOnce(&mut TxSlot) -> Result<R>) -> Result<R> {
        let mut slots = self.graph.reg_txs.lock().unwrap_or_else(|e| e.into_inner());
        let slot = slots.get_mut(&self.id).ok_or_else(|| {
            CoreError::Backend("the transaction has already been closed".to_string())
        })?;
        f(slot)
    }
}

impl GraphEngine for NativeTxEngine<'_> {
    fn create_node(&self, new_node: NewNode) -> Result<Node> {
        self.with_slot(|slot| {
            if slot.limited {
                self.graph.check_tx_room(slot.writes)?;
            }
            let node = Arc::make_mut(&mut slot.working).create_node(new_node)?;
            slot.push(WalOp::UpsertNode(node.clone()));
            Ok(node)
        })
    }

    fn get_node(&self, id: u64) -> Result<Option<Arc<Node>>> {
        self.with_slot(|slot| Ok(slot.working.get_node_arc(id)))
    }

    fn update_node(&self, id: u64, patch: NodePatch) -> Result<Node> {
        self.with_slot(|slot| {
            if slot.limited {
                self.graph.check_tx_room(slot.writes)?;
            }
            let node = Arc::make_mut(&mut slot.working).update_node(id, patch)?;
            slot.push(WalOp::UpsertNode(node.clone()));
            Ok(node)
        })
    }

    fn delete_node(&self, id: u64) -> Result<()> {
        self.with_slot(|slot| {
            if slot.limited {
                self.graph.check_tx_room(slot.writes)?;
            }
            let ops = slot.working.delete_node_ops(id);
            Arc::make_mut(&mut slot.working).delete_node(id)?;
            slot.extend(ops);
            Ok(())
        })
    }

    fn create_edge(&self, new_edge: NewEdge) -> Result<Edge> {
        self.with_slot(|slot| {
            if slot.limited {
                self.graph.check_tx_room(slot.writes)?;
            }
            let edge = Arc::make_mut(&mut slot.working).create_edge(new_edge)?;
            slot.push(WalOp::UpsertEdge(edge.clone()));
            Ok(edge)
        })
    }

    fn get_edge(&self, id: u64) -> Result<Option<Edge>> {
        self.with_slot(|slot| Ok(slot.working.get_edge(id)))
    }

    fn update_edge(&self, id: u64, patch: EdgePatch) -> Result<Edge> {
        self.with_slot(|slot| {
            if slot.limited {
                self.graph.check_tx_room(slot.writes)?;
            }
            let edge = Arc::make_mut(&mut slot.working).update_edge(id, patch)?;
            slot.push(WalOp::UpsertEdge(edge.clone()));
            Ok(edge)
        })
    }

    fn delete_edge(&self, id: u64) -> Result<()> {
        self.with_slot(|slot| {
            if slot.limited {
                self.graph.check_tx_room(slot.writes)?;
            }
            Arc::make_mut(&mut slot.working).delete_edge(id)?;
            slot.push(WalOp::DeleteEdge(id));
            Ok(())
        })
    }

    fn neighbor_ids(
        &self,
        node_id: u64,
        direction: Direction,
        kind: Option<&str>,
    ) -> Result<Vec<u64>> {
        self.with_slot(|slot| Ok(slot.working.neighbor_ids(node_id, direction, kind)))
    }

    fn neighbors(
        &self,
        node_id: u64,
        direction: Direction,
        kind: Option<&str>,
    ) -> Result<Vec<Arc<Node>>> {
        self.with_slot(|slot| Ok(slot.working.neighbors_arc(node_id, direction, kind)))
    }

    fn edges_of(&self, node_id: u64, direction: Direction) -> Result<Vec<Edge>> {
        self.with_slot(|slot| Ok(slot.working.edges_of(node_id, direction)))
    }

    fn for_each_edge_of(
        &self,
        node_id: u64,
        direction: Direction,
        f: &mut dyn FnMut(&Edge),
    ) -> Result<()> {
        // The transaction's view, without holding its slot while `f` runs.
        let working = self.with_slot(|slot| Ok(Arc::clone(&slot.working)))?;
        working.for_each_edge_of(node_id, direction, f);
        Ok(())
    }

    fn all_nodes(&self) -> Result<Vec<Arc<Node>>> {
        self.with_slot(|slot| Ok(slot.working.all_nodes_arc()))
    }

    fn all_edges(&self) -> Result<Vec<Edge>> {
        self.with_slot(|slot| Ok(slot.working.all_edges()))
    }

    fn nodes_by_kind(&self, kind: &str, limit: usize, offset: usize) -> Result<Vec<Arc<Node>>> {
        self.with_slot(|slot| Ok(slot.working.nodes_by_kind_arc(kind, limit, offset)))
    }

    fn export_dump(&self) -> Result<Dump> {
        Err(CoreError::Backend(
            "export is not available inside a transaction".to_string(),
        ))
    }

    fn apply_dump(&self, _dump: Dump) -> Result<ImportReport> {
        Err(CoreError::Backend(
            "bulk import is not available inside a transaction".to_string(),
        ))
    }
}

/// A transaction over a [`NativeGraph`]: reads a consistent snapshot taken at
/// [`begin`](NativeGraph::begin), buffers writes on a private working copy, and
/// applies them atomically at [`commit`](Self::commit) (or discards them on
/// [`rollback`](Self::rollback) / drop). Reads reflect the transaction's own
/// buffered writes (read-your-writes). See [`NativeGraph::begin`].
pub struct NativeTx<'a> {
    engine: &'a NativeGraph,
    /// Keeps the commits after this transaction began in the history until
    /// it ends (commit, rollback or drop).
    _held: HeldBase<'a>,
    /// The snapshot the transaction began from - used to detect, at commit, a
    /// concurrent change (the live `Arc` pointer will differ).
    base: Arc<Inner>,
    /// The private working copy; starts shared with `base` and copy-on-writes
    /// on the first mutation.
    working: Arc<Inner>,
    /// The write-ahead-log ops this transaction produced, in causal order,
    /// flushed to the engine's WAL as one atomic batch at commit (durable
    /// engine only).
    ops: Vec<WalOp>,
    /// When it may commit after others committed.
    isolation: Isolation,
}

/// The mark of an open [`NativeTx`] in its graph's set of open
/// transactions, released when the transaction ends.
struct HeldBase<'a> {
    graph: &'a NativeGraph,
    seq: u64,
}

impl Drop for HeldBase<'_> {
    fn drop(&mut self) {
        self.graph.release_base(self.seq);
    }
}

impl NativeTx<'_> {
    /// Commit the buffered writes atomically. Succeeds only if (a) the graph
    /// has not changed since [`begin`](NativeGraph::begin) and (b) the resulting
    /// state satisfies every declared [`Constraint`]; otherwise the writes are
    /// discarded and the reason is returned for the caller to handle.
    ///
    /// # Errors
    /// - [`CommitError::Conflict`] if another writer committed since this
    ///   transaction began.
    /// - [`CommitError::Constraint`] if the transaction's writes would violate a
    ///   declared constraint.
    pub fn commit(self) -> std::result::Result<(), CommitError> {
        // Durability + change-feed: the shared commit tail records the whole
        // transaction as one fsynced batch *before* the swap, so the commit
        // is all-or-nothing - an I/O failure leaves the graph, the log, and
        // the feed untouched. On a non-durable engine the WAL step is a
        // no-op and only the feed advances.
        self.engine
            .commit_parts(self.base, self.working, &self.ops, self.isolation)
    }

    /// Discard the transaction's buffered writes. Equivalent to dropping it.
    pub fn rollback(self) {}

    // ----- reads (reflect the transaction's own buffered writes) -------------

    /// Fetch a node by id within the transaction.
    pub fn get_node(&self, id: u64) -> Option<Node> {
        self.working.get_node(id)
    }

    /// Fetch an edge by id within the transaction.
    pub fn get_edge(&self, id: u64) -> Option<Edge> {
        self.working.get_edge(id)
    }

    /// Distinct neighbour ids within the transaction.
    pub fn neighbor_ids(&self, node_id: u64, direction: Direction, kind: Option<&str>) -> Vec<u64> {
        self.working.neighbor_ids(node_id, direction, kind)
    }

    /// Every node visible within the transaction.
    pub fn all_nodes(&self) -> Vec<Node> {
        self.working.all_nodes()
    }

    /// Every edge visible within the transaction.
    pub fn all_edges(&self) -> Vec<Edge> {
        self.working.all_edges()
    }

    // ----- writes (buffered on the private working copy) ---------------------

    /// Create a node within the transaction. Mirrors
    /// [`GraphEngine::create_node`].
    ///
    /// # Errors
    /// None today; the `Result` matches [`GraphEngine::create_node`].
    pub fn create_node(&mut self, new_node: NewNode) -> Result<Node> {
        self.engine.check_tx_room(self.ops.len())?;
        let node = Arc::make_mut(&mut self.working).create_node(new_node)?;
        self.ops.push(WalOp::UpsertNode(node.clone()));
        Ok(node)
    }

    /// Update a node within the transaction.
    ///
    /// # Errors
    /// Propagates any [`CoreError`] from the update.
    pub fn update_node(&mut self, id: u64, patch: NodePatch) -> Result<Node> {
        self.engine.check_tx_room(self.ops.len())?;
        let node = Arc::make_mut(&mut self.working).update_node(id, patch)?;
        self.ops.push(WalOp::UpsertNode(node.clone()));
        Ok(node)
    }

    /// Delete a node (and its incident edges) within the transaction.
    ///
    /// # Errors
    /// [`CoreError::NodeNotFound`] if
    /// absent in the transaction's view.
    pub fn delete_node(&mut self, id: u64) -> Result<()> {
        self.engine.check_tx_room(self.ops.len())?;
        let ops = self.working.delete_node_ops(id);
        Arc::make_mut(&mut self.working).delete_node(id)?;
        self.ops.extend(ops);
        Ok(())
    }

    /// Create an edge within the transaction.
    ///
    /// # Errors
    /// Propagates any [`CoreError`] from the create.
    pub fn create_edge(&mut self, new_edge: NewEdge) -> Result<Edge> {
        self.engine.check_tx_room(self.ops.len())?;
        let edge = Arc::make_mut(&mut self.working).create_edge(new_edge)?;
        self.ops.push(WalOp::UpsertEdge(edge.clone()));
        Ok(edge)
    }

    /// Update an edge within the transaction.
    ///
    /// # Errors
    /// Propagates any [`CoreError`] from the update.
    pub fn update_edge(&mut self, id: u64, patch: EdgePatch) -> Result<Edge> {
        self.engine.check_tx_room(self.ops.len())?;
        let edge = Arc::make_mut(&mut self.working).update_edge(id, patch)?;
        self.ops.push(WalOp::UpsertEdge(edge.clone()));
        Ok(edge)
    }

    /// Delete an edge within the transaction.
    ///
    /// # Errors
    /// [`CoreError::EdgeNotFound`] if
    /// absent in the transaction's view.
    pub fn delete_edge(&mut self, id: u64) -> Result<()> {
        self.engine.check_tx_room(self.ops.len())?;
        Arc::make_mut(&mut self.working).delete_edge(id)?;
        self.ops.push(WalOp::DeleteEdge(id));
        Ok(())
    }
}

/// Everything the prepared transactions of `live` wrote, deleted and depend
/// on: a commit that intersects it waits for them to be resolved.
fn prepared_set(live: &Inner) -> ConflictSet {
    let mut set = ConflictSet::default();
    for entry in live.prepared.values() {
        set.extend(ConflictSet::from_ops(&entry.ops));
    }
    set
}

/// Whether committing the prepared transactions on top of `state` would
/// break a declared constraint, for example a second node with a value that
/// a prepared transaction claimed under a UNIQUE constraint. A commit that
/// leads to such a state waits, so that resolving a prepared transaction
/// can never fail.
fn breaks_prepared(state: &Inner) -> bool {
    if state.prepared.is_empty() || state.constraints.is_empty() {
        return false;
    }
    let mut after = state.clone();
    for entry in state.prepared.values() {
        for op in &entry.ops {
            after.apply_wal_op(op.clone());
        }
    }
    after.validate_constraints().is_err()
}

/// The error of a commit the two-phase-commit fence holds back.
fn prepared_pending(live: &Inner) -> CommitError {
    CommitError::PreparedPending(live.prepared.keys().cloned().collect())
}

/// Recover a poisoned lock rather than propagating the panic - matches the
/// library-wide policy (no `unwrap`/`expect` in non-test code; a poisoned
/// graph lock still holds valid data).
/// Call `f` with each of `records` of `inner`, reading one kept on disk
/// when its turn comes, past the cache, and letting it go after `f`.
fn visit<T: Stored + Clone, R: std::borrow::Borrow<Rec<T>>>(
    inner: &Inner,
    records: impl Iterator<Item = R>,
    mut f: impl FnMut(&T),
) {
    let mut memo = ReadMemo::default();
    for rec in records {
        let rec = rec.borrow();
        match rec {
            Rec::Mem(record) => f(record),
            Rec::Disk(..) => {
                if let Some(record) = inner.load_uncached(rec, &mut memo) {
                    f(&record);
                }
            }
        }
    }
}

fn read(inner: &RwLock<Arc<Inner>>) -> std::sync::RwLockReadGuard<'_, Arc<Inner>> {
    inner.read().unwrap_or_else(|e| e.into_inner())
}

fn write(inner: &RwLock<Arc<Inner>>) -> std::sync::RwLockWriteGuard<'_, Arc<Inner>> {
    inner.write().unwrap_or_else(|e| e.into_inner())
}

impl NativeGraph {
    /// The writer lock, refused on a read-only store. Checked under the lock,
    /// so a write that passes runs before [`set_read_only`](Self::set_read_only)
    /// returns.
    fn write_unless_read_only(&self) -> Result<std::sync::RwLockWriteGuard<'_, Arc<Inner>>> {
        let guard = write(&self.inner);
        if self.is_read_only() {
            return Err(CoreError::ReadOnly);
        }
        Ok(guard)
    }

    /// Whether every write is refused: the store was opened with
    /// [`open_read_only`](Self::open_read_only) or switched with
    /// [`set_read_only`](Self::set_read_only). Reads, search and backups work.
    pub fn is_read_only(&self) -> bool {
        self.read_only.load(std::sync::atomic::Ordering::Acquire)
    }

    /// Refuse every write from now on (`true`), or accept them again
    /// (`false`). Writes already past the check finish first. Not persisted:
    /// the store opens writable again unless opened read-only.
    ///
    /// ```
    /// use drevo_core::engine::GraphEngine;
    /// use drevo_core::error::CoreError;
    /// use drevo_core::model::{NewNode, Properties};
    /// use drevo_core::native::NativeGraph;
    ///
    /// let g = NativeGraph::new();
    /// let task = || NewNode {
    ///     kind: "Task".into(),
    ///     title: "BUG-1".into(),
    ///     body: String::new(),
    ///     body_html: String::new(),
    ///     properties: Properties::default(),
    /// };
    /// g.set_read_only(true)?;
    /// assert!(matches!(g.create_node(task()), Err(CoreError::ReadOnly)));
    /// g.set_read_only(false)?;
    /// g.create_node(task())?;
    /// # Ok::<(), CoreError>(())
    /// ```
    ///
    /// # Errors
    /// [`CoreError::ReadOnly`] to make a store opened with
    /// [`open_read_only`](Self::open_read_only) writable.
    pub fn set_read_only(&self, on: bool) -> Result<()> {
        if !on && self.opened_read_only {
            return Err(CoreError::ReadOnly);
        }
        let _guard = write(&self.inner);
        self.read_only
            .store(on, std::sync::atomic::Ordering::Release);
        self.sequences.set_read_only(on);
        Ok(())
    }

    /// This store's named sequences: unique, increasing numbers handed out
    /// outside transactions, never handed out twice - not after a rollback
    /// (the value is skipped) and not after a restart.
    ///
    /// ```
    /// use drevo_core::native::NativeGraph;
    ///
    /// let g = NativeGraph::new();
    /// g.sequences().create("bug", 1000, 1).unwrap();
    /// assert_eq!(g.sequence_next("bug").unwrap(), 1000);
    /// assert_eq!(g.sequence_next("bug").unwrap(), 1001);
    /// ```
    pub fn sequences(&self) -> &crate::sequence::Sequences {
        &self.sequences
    }

    /// The next value of sequence `name` - see [`Self::sequences`].
    ///
    /// # Errors
    ///
    /// [`crate::sequence::SequenceError`]: no such sequence, exhausted,
    /// read-only, or the next block could not be reserved.
    pub fn sequence_next(
        &self,
        name: &str,
    ) -> std::result::Result<i64, crate::sequence::SequenceError> {
        self.sequences.next(name)
    }

    /// The writer lock for an ordinary write - refused while a transaction is
    /// prepared (the two-phase-commit fence). The check runs *after*
    /// taking the lock, and `tx_prepare` raises the fence under the same lock,
    /// so no write can slip in between a prepare and its resolution. Reads,
    /// replica application, constraint declaration, compaction and the 2PC
    /// resolvers take the plain lock.
    fn write_for_commit(&self) -> Result<std::sync::RwLockWriteGuard<'_, Arc<Inner>>> {
        let guard = self.write_unless_read_only()?;
        if !guard.prepared.is_empty() {
            return Err(CoreError::PreparedTransactionPending(
                guard.prepared.keys().cloned().collect(),
            ));
        }
        Ok(guard)
    }
}

impl NativeGraph {
    /// Record one commit on the live state `inner`: advance its commit
    /// sequence and remember what the commit touched, so a transaction that
    /// began earlier can be told whether it overlapped with it. Every path
    /// that changes the live state calls this once, inside the writer lock,
    /// after the change and (for the batched paths) after the WAL append.
    fn note_commit(&self, inner: &mut Inner, touched: ConflictSet) {
        inner.commit_seq += 1;
        let floor = self.history_floor(inner.commit_seq);
        let mut history = self.history.lock().unwrap_or_else(|e| e.into_inner());
        history.push(inner.commit_seq, touched);
        history.forget_through(floor);
    }

    /// The newest commit no open transaction can be asked about: the
    /// commit sequence the oldest open transaction began at, or `head` when
    /// none is open.
    fn history_floor(&self, head: u64) -> u64 {
        self.active_bases
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .keys()
            .next()
            .copied()
            .unwrap_or(head)
    }

    /// Note a transaction that began at commit `seq`. Called while the read
    /// lock on the state is held, so no commit lands between the snapshot
    /// and this note.
    fn hold_base(&self, seq: u64) {
        *self
            .active_bases
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entry(seq)
            .or_default() += 1;
    }

    /// A transaction that began at commit `seq` ended: forget the commits
    /// no open transaction can be asked about any more.
    fn release_base(&self, seq: u64) {
        let head = read(&self.inner).commit_seq;
        {
            let mut bases = self.active_bases.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(n) = bases.get_mut(&seq) {
                *n -= 1;
                if *n == 0 {
                    bases.remove(&seq);
                }
            }
        }
        let floor = self.history_floor(head);
        self.history
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .forget_through(floor);
    }

    fn count_conflict(&self, reason: ConflictReason) {
        let counter = match reason {
            ConflictReason::Overlap => &self.conflicts.overlap,
            ConflictReason::WouldPass => &self.conflicts.would_pass,
            ConflictReason::History => &self.conflicts.history,
        };
        counter.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }

    /// The [`Isolation`] of transactions that do not ask for one
    /// ([`Isolation::Snapshot`] unless set).
    pub fn isolation(&self) -> Isolation {
        Isolation::from_u8(self.isolation.load(std::sync::atomic::Ordering::Relaxed))
    }

    /// Set the [`Isolation`] of transactions begun from now on without asking
    /// for one.
    pub fn set_isolation(&self, isolation: Isolation) {
        self.isolation
            .store(isolation.to_u8(), std::sync::atomic::Ordering::Relaxed);
    }

    /// How many writes an explicit transaction may buffer before it commits,
    /// or `None` for no limit (the default).
    pub fn max_tx_writes(&self) -> Option<usize> {
        match self
            .max_tx_writes
            .load(std::sync::atomic::Ordering::Relaxed)
        {
            0 => None,
            n => Some(n),
        }
    }

    /// Cap the writes an explicit transaction may buffer before it commits;
    /// `None` or `Some(0)` removes the cap. It applies to open transactions
    /// from their next write. Auto-commit writes are not limited.
    ///
    /// A transaction keeps every write in memory until it commits, so the
    /// cap bounds what one runaway transaction can hold. The write that
    /// would go over it fails with [`CoreError::TransactionTooLarge`] and
    /// changes nothing.
    ///
    /// ```
    /// use drevo_core::engine::GraphEngine;
    /// use drevo_core::error::CoreError;
    /// use drevo_core::model::{NewNode, Properties};
    /// use drevo_core::native::NativeGraph;
    ///
    /// let g = NativeGraph::new();
    /// g.set_max_tx_writes(Some(1));
    /// let mut tx = g.begin();
    /// let node = |t: &str| NewNode {
    ///     kind: "note".into(),
    ///     title: t.into(),
    ///     body: String::new(),
    ///     body_html: String::new(),
    ///     properties: Properties::default(),
    /// };
    /// tx.create_node(node("a")).unwrap();
    /// let err = tx.create_node(node("b")).unwrap_err();
    /// assert!(matches!(err, CoreError::TransactionTooLarge { limit: 1 }));
    /// ```
    pub fn set_max_tx_writes(&self, limit: Option<usize>) {
        self.max_tx_writes
            .store(limit.unwrap_or(0), std::sync::atomic::Ordering::Relaxed);
    }

    /// Fail with [`CoreError::TransactionTooLarge`] when a transaction that
    /// buffers `buffered` writes may not buffer one more.
    fn check_tx_room(&self, buffered: usize) -> Result<()> {
        match self.max_tx_writes() {
            Some(limit) if buffered >= limit => Err(CoreError::TransactionTooLarge { limit }),
            _ => Ok(()),
        }
    }

    /// How many commits the live state has seen since the engine was opened.
    pub fn commit_seq(&self) -> u64 {
        read(&self.inner).commit_seq
    }

    /// Rejected commits by reason since the engine was opened:
    /// the ones a per-entity rule would also reject, the ones it would let
    /// through, and the ones that outlived the conflict history.
    pub fn conflict_stats(&self) -> ConflictStats {
        use std::sync::atomic::Ordering::Relaxed;
        ConflictStats {
            overlap: self.conflicts.overlap.load(Relaxed),
            would_pass: self.conflicts.would_pass.load(Relaxed),
            history: self.conflicts.history.load(Relaxed),
            merged: self.conflicts.merged.load(Relaxed),
        }
    }

    /// How long the tombstone of a deleted node or relationship is kept:
    /// `None` keeps it for ever (the default), `Some(d)` forgets a tombstone
    /// once its stamp is older than `d`, now and whenever tombstones are
    /// written down (after a delete, a merge or a WAL compaction).
    ///
    /// A tombstone is what [`delta_since`](Self::delta_since) sends a peer so
    /// that the peer deletes the record too. Forgetting it is safe for every
    /// peer that merged within the retention; one that merges later may send
    /// the deleted record back as an older write, and it is written again,
    /// as with Cassandra's `gc_grace_seconds`. A store that never merges with
    /// peers (log-shipping replicas do not need tombstones) can keep none:
    /// `Some(Duration::ZERO)`. What its transactions write is not stamped
    /// either, so [`delta_since`](Self::delta_since) does not send it.
    ///
    /// ```
    /// # use std::time::Duration;
    /// # use drevo_core::delta::VersionVector;
    /// # use drevo_core::engine::GraphEngine;
    /// # use drevo_core::model::{NewNode, Properties};
    /// # use drevo_core::native::NativeGraph;
    /// let g = NativeGraph::new();
    /// g.set_tombstone_retention(Some(Duration::ZERO));
    /// let n = g.create_node(NewNode { kind: "Note".into(), title: "draft".into(),
    ///     body: String::new(), body_html: String::new(),
    ///     properties: Properties::default() }).unwrap();
    /// g.delete_node(n.id).unwrap();
    /// assert!(g.delta_since(&VersionVector::new()).changes.is_empty());
    /// ```
    pub fn set_tombstone_retention(&self, keep: Option<std::time::Duration>) {
        self.tombstone_retention.set(keep);
        self.checkpoint_tombstones();
    }

    /// How long tombstones are kept
    /// ([`set_tombstone_retention`](Self::set_tombstone_retention)); `None`
    /// for ever.
    #[must_use]
    pub fn tombstone_retention(&self) -> Option<std::time::Duration> {
        self.tombstone_retention
            .get()
            .map(|ms| std::time::Duration::from_millis(ms.unsigned_abs()))
    }

    /// Forget the tombstones older than the retention; whether any went.
    fn prune_tombstones(&self) -> bool {
        let Some(keep) = self.tombstone_retention.get() else {
            return false;
        };
        let cutoff = crate::model::now_ms().saturating_sub(keep);
        let mut tombstones = self.tombstones.write().unwrap_or_else(|e| e.into_inner());
        let before = tombstones.len();
        tombstones.retain(|_, tomb| tomb.stamp.hlc().wall_ms() > cutoff);
        if tombstones.capacity() > 2 * tombstones.len() + 16 {
            tombstones.shrink_to_fit();
        }
        tombstones.len() != before
    }

    /// Keep at most the conflict sets of the newest `commits` commits
    /// (default [`crate::conflict::DEFAULT_HISTORY`]). Only the commits made
    /// since the oldest open transaction began are kept, and none when no
    /// transaction is open. A transaction that began before the oldest kept
    /// commit is counted as [`ConflictReason::History`] when it is rejected.
    pub fn set_conflict_history(&self, commits: usize) {
        self.history
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .set_capacity(commits);
    }

    /// How many commits the conflict history holds right now.
    pub fn conflict_history_len(&self) -> usize {
        self.history.lock().unwrap_or_else(|e| e.into_inner()).len()
    }

    /// How many commits the conflict history keeps.
    pub fn conflict_history_capacity(&self) -> usize {
        self.history
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .capacity()
    }
}

impl GraphEngine for NativeGraph {
    fn create_node(&self, new_node: NewNode) -> Result<Node> {
        let (node, queued, stamped) = {
            let mut guard = self.write_for_commit()?;
            let inner = Arc::make_mut(&mut guard);
            let node = inner.create_node_checked(new_node, true)?;
            self.note_commit(inner, ConflictSet::node(node.id));
            let queued = self.queue(&[WalOp::UpsertNode(node.clone())])?;
            let stamped = self.stamp_write([StampTarget::Node(node.id)]);
            (node, queued, stamped)
        };
        self.wait_durable(queued)?;
        self.persist_stamps(&stamped);
        Ok(node)
    }

    fn get_node(&self, id: u64) -> Result<Option<Arc<Node>>> {
        // Zero-copy: an `Arc` handle to the stored record (refcount bump).
        Ok(read(&self.inner).get_node_arc(id))
    }

    fn update_node(&self, id: u64, patch: NodePatch) -> Result<Node> {
        let (node, queued, stamped) = {
            let mut guard = self.write_for_commit()?;
            let inner = Arc::make_mut(&mut guard);
            let node = inner.update_node_checked(id, patch, true)?;
            self.note_commit(inner, ConflictSet::node(node.id));
            let queued = self.queue(&[WalOp::UpsertNode(node.clone())])?;
            let stamped = self.stamp_write([StampTarget::Node(node.id)]);
            (node, queued, stamped)
        };
        self.wait_durable(queued)?;
        self.persist_stamps(&stamped);
        Ok(node)
    }

    fn delete_node(&self, id: u64) -> Result<()> {
        let queued = {
            let mut guard = self.write_for_commit()?;
            let inner = Arc::make_mut(&mut guard);
            // Capture the uuid before removal so the tombstone can be remapped
            // by a peer.
            let uuid = inner.get_node_arc(id).map(|n| n.uuid);
            let ops = inner.delete_node_ops(id);
            inner.delete_node(id)?;
            self.note_commit(inner, ConflictSet::deleted_node(id));
            let queued = self.queue(&ops)?;
            if let Some(uuid) = uuid {
                self.stamp_tombstone(StampTarget::Node(id), uuid);
            }
            queued
        };
        self.wait_durable(queued)?;
        self.checkpoint_tombstones();
        Ok(())
    }

    fn delete_nodes(&self, ids: &[u64]) -> Result<usize> {
        // Batched delete under a single durability boundary (issue #435):
        // deleting a subtree of `N` nodes costs one fsync, not `N`. Mirrors the
        // per-node effects of `delete_node` - incident edges + index entries
        // dropped (the `DeleteNode` op cascades on replay), a durable tombstone
        // stamped per node (issue #389) - and skips ids that are already absent.
        //
        // Built on a private working copy that is swapped in only *after* the
        // WAL append is durable, so an I/O failure leaves the live graph, the
        // log and the feed untouched (all-or-nothing), exactly like a committed
        // transaction. One `record` call flushes the whole batch via group
        // commit (one fsync).
        let mut live = self.write_for_commit()?;
        let mut working = Arc::clone(&live);
        let w = Arc::make_mut(&mut working);
        let mut ops: Vec<WalOp> = Vec::with_capacity(ids.len());
        let mut tombs: Vec<(StampTarget, [u8; 16])> = Vec::with_capacity(ids.len());
        for &id in ids {
            let Some(uuid) = w.get_node_arc(id).map(|n| n.uuid) else {
                continue; // already absent - skip, not an error
            };
            ops.extend(w.delete_node_ops(id));
            w.delete_node(id)?;
            tombs.push((StampTarget::Node(id), uuid));
        }
        if ops.is_empty() {
            return Ok(0);
        }
        self.record(&ops)?;
        self.note_commit(Arc::make_mut(&mut working), ConflictSet::from_ops(&ops));
        *live = working;
        for (target, uuid) in &tombs {
            self.stamp_tombstone(*target, *uuid);
        }
        drop(live);
        self.checkpoint_tombstones();
        Ok(tombs.len())
    }

    fn create_edge(&self, new_edge: NewEdge) -> Result<Edge> {
        let (edge, queued, stamped) = {
            let mut guard = self.write_for_commit()?;
            let inner = Arc::make_mut(&mut guard);
            let edge = inner.create_edge(new_edge)?;
            self.note_commit(inner, ConflictSet::edge(edge.id, edge.from_id, edge.to_id));
            let queued = self.queue(&[WalOp::UpsertEdge(edge.clone())])?;
            let stamped = self.stamp_write([StampTarget::Edge(edge.id)]);
            (edge, queued, stamped)
        };
        self.wait_durable(queued)?;
        self.persist_stamps(&stamped);
        Ok(edge)
    }

    fn get_edge(&self, id: u64) -> Result<Option<Edge>> {
        Ok(read(&self.inner).get_edge(id))
    }

    fn update_edge(&self, id: u64, patch: EdgePatch) -> Result<Edge> {
        let (edge, queued, stamped) = {
            let mut guard = self.write_for_commit()?;
            let inner = Arc::make_mut(&mut guard);
            let edge = inner.update_edge(id, patch)?;
            self.note_commit(inner, ConflictSet::edge(edge.id, edge.from_id, edge.to_id));
            let queued = self.queue(&[WalOp::UpsertEdge(edge.clone())])?;
            let stamped = self.stamp_write([StampTarget::Edge(edge.id)]);
            (edge, queued, stamped)
        };
        self.wait_durable(queued)?;
        self.persist_stamps(&stamped);
        Ok(edge)
    }

    fn delete_edge(&self, id: u64) -> Result<()> {
        let queued = {
            let mut guard = self.write_for_commit()?;
            let inner = Arc::make_mut(&mut guard);
            let uuid = inner.get_edge_arc(id).map(|e| e.uuid);
            inner.delete_edge(id)?;
            self.note_commit(inner, ConflictSet::deleted_edge(id));
            let queued = self.queue(&[WalOp::DeleteEdge(id)])?;
            if let Some(uuid) = uuid {
                self.stamp_tombstone(StampTarget::Edge(id), uuid);
            }
            queued
        };
        self.wait_durable(queued)?;
        self.checkpoint_tombstones();
        Ok(())
    }

    fn neighbor_ids(
        &self,
        node_id: u64,
        direction: Direction,
        kind: Option<&str>,
    ) -> Result<Vec<u64>> {
        Ok(read(&self.inner).neighbor_ids(node_id, direction, kind))
    }

    fn neighbors(
        &self,
        node_id: u64,
        direction: Direction,
        kind: Option<&str>,
    ) -> Result<Vec<Arc<Node>>> {
        Ok(read(&self.inner).neighbors_arc(node_id, direction, kind))
    }

    fn edges_of(&self, node_id: u64, direction: Direction) -> Result<Vec<Edge>> {
        Ok(read(&self.inner).edges_of(node_id, direction))
    }

    fn for_each_edge_of(
        &self,
        node_id: u64,
        direction: Direction,
        f: &mut dyn FnMut(&Edge),
    ) -> Result<()> {
        // A snapshot, so no lock is held while `f` runs.
        let inner = Arc::clone(&read(&self.inner));
        inner.for_each_edge_of(node_id, direction, f);
        Ok(())
    }

    fn all_nodes(&self) -> Result<Vec<Arc<Node>>> {
        Ok(read(&self.inner).all_nodes_arc())
    }

    fn scan_nodes(&self, f: &mut dyn FnMut(Arc<Node>) -> bool) -> Result<()> {
        let inner = Arc::clone(&read(&self.inner));
        for node in inner.node_arcs() {
            if !f(node) {
                break;
            }
        }
        Ok(())
    }

    fn node_ids_by_kind(&self, kind: &str) -> Result<Vec<u64>> {
        Ok(read(&self.inner)
            .kind_index
            .get(kind)
            .map(|ids| ids.iter().copied().collect())
            .unwrap_or_default())
    }

    fn count_nodes(&self) -> Result<u64> {
        Ok(read(&self.inner).nodes.len() as u64)
    }

    fn count_nodes_by_kind(&self, kind: &str) -> Result<u64> {
        Ok(read(&self.inner)
            .kind_index
            .get(kind)
            .map_or(0, |ids| ids.len()) as u64)
    }

    fn all_edges(&self) -> Result<Vec<Edge>> {
        Ok(read(&self.inner).all_edges())
    }

    fn nodes_by_kind(&self, kind: &str, limit: usize, offset: usize) -> Result<Vec<Arc<Node>>> {
        Ok(read(&self.inner).nodes_by_kind_arc(kind, limit, offset))
    }

    fn export_dump(&self) -> Result<Dump> {
        let g = read(&self.inner);
        let nodes = g.all_nodes();
        let edges = g.all_edges();
        // Derive the counters from the live max id (`max + 1`), matching
        // `Drevo::build_dump` byte-for-byte so a dump is engine-independent.
        let next_node_id = nodes.iter().map(|n| n.id).max().map_or(1, |m| m + 1);
        let next_edge_id = edges.iter().map(|e| e.id).max().map_or(1, |m| m + 1);
        Ok(Dump {
            format: FORMAT_V1.to_string(),
            exported_at: now_ms(),
            next_node_id,
            next_edge_id,
            nodes,
            edges,
        })
    }

    fn apply_dump(&self, dump: Dump) -> Result<ImportReport> {
        let mut report = ImportReport::default();
        // Buffer the ops that actually land so they can be journaled in one
        // fsync after the in-memory apply succeeds (durability parity with the
        // live write paths).
        let mut applied: Vec<WalOp> = Vec::with_capacity(dump.nodes.len() + dump.edges.len());
        let queued = {
            let mut guard = self.write_for_commit()?;
            let g = Arc::make_mut(&mut guard);

            // --- Nodes: skip byte-equal, reject id-collision, else upsert ---
            for node in &dump.nodes {
                match g.get_node(node.id) {
                    Some(existing) if existing == *node => {
                        report.nodes_skipped += 1;
                        continue;
                    }
                    Some(_) => {
                        return Err(DumpError::IdCollision(format!(
                            "node id {} already exists with different content",
                            node.id
                        ))
                        .into());
                    }
                    None => {}
                }
                g.apply_wal_op(WalOp::UpsertNode(node.clone()));
                applied.push(WalOp::UpsertNode(node.clone()));
                report.nodes_imported += 1;
            }

            // --- Edges: endpoints must resolve (nodes are already applied) ---
            for edge in &dump.edges {
                match g.get_edge(edge.id) {
                    Some(existing) if existing == *edge => {
                        report.edges_skipped += 1;
                        continue;
                    }
                    Some(_) => {
                        return Err(DumpError::IdCollision(format!(
                            "edge id {} already exists with different content",
                            edge.id
                        ))
                        .into());
                    }
                    None => {}
                }
                if g.get_node(edge.from_id).is_none() {
                    return Err(CoreError::NodeNotFound(edge.from_id));
                }
                if g.get_node(edge.to_id).is_none() {
                    return Err(CoreError::NodeNotFound(edge.to_id));
                }
                g.apply_wal_op(WalOp::UpsertEdge(edge.clone()));
                applied.push(WalOp::UpsertEdge(edge.clone()));
                report.edges_imported += 1;
            }

            // Clamp id counters above every imported id so a post-migration
            // create never reuses one (`apply_wal_op` already raised them to
            // the max imported id; honour a higher producer counter too).
            g.ids.observe_node(dump.next_node_id.saturating_sub(1));
            g.ids.observe_edge(dump.next_edge_id.saturating_sub(1));
            if !applied.is_empty() {
                self.note_commit(g, ConflictSet::from_ops(&applied));
                // Under the lock: a delete that follows must not be stamped
                // before the import it deletes from.
                self.stamp_commit(g, &applied);
            }
            self.queue(&applied)?
        };
        self.wait_durable(queued)?;

        Ok(report)
    }
}

/// A frozen, read-only view of a [`NativeGraph`] at the instant
/// [`NativeGraph::snapshot`] was called. Reads are
/// served from the captured [`Arc`] and are unaffected by later writes to the
/// engine, so a whole traversal sees one consistent version of the graph.
#[derive(Clone)]
pub struct GraphSnapshot {
    inner: Arc<Inner>,
}

impl GraphSnapshot {
    /// Fetch a node by id, or `None` if absent in this snapshot.
    pub fn get_node(&self, id: u64) -> Option<Node> {
        self.inner.get_node(id)
    }

    /// Fetch an edge by id, or `None` if absent in this snapshot.
    pub fn get_edge(&self, id: u64) -> Option<Edge> {
        self.inner.get_edge(id)
    }

    /// Zero-copy node fetch within the snapshot - an `Arc<Node>` handle instead
    /// of a deep clone (see [`NativeGraph::get_node_arc`]).
    pub fn get_node_arc(&self, id: u64) -> Option<Arc<Node>> {
        self.inner.get_node_arc(id)
    }

    /// Zero-copy edge fetch within the snapshot (see
    /// [`NativeGraph::get_edge_arc`]).
    pub fn get_edge_arc(&self, id: u64) -> Option<Arc<Edge>> {
        self.inner.get_edge_arc(id)
    }

    /// Distinct neighbour ids in `direction`, optionally kind-filtered.
    pub fn neighbor_ids(&self, node_id: u64, direction: Direction, kind: Option<&str>) -> Vec<u64> {
        self.inner.neighbor_ids(node_id, direction, kind)
    }

    /// Distinct neighbours as zero-copy `Arc<Node>` handles (see
    /// [`NativeGraph::neighbors_arc`]).
    pub fn neighbors_arc(
        &self,
        node_id: u64,
        direction: Direction,
        kind: Option<&str>,
    ) -> Vec<Arc<Node>> {
        self.inner.neighbors_arc(node_id, direction, kind)
    }

    /// Adjacent nodes in `direction`, optionally kind-filtered.
    pub fn neighbors(&self, node_id: u64, direction: Direction, kind: Option<&str>) -> Vec<Node> {
        self.inner.neighbors(node_id, direction, kind)
    }

    /// Full edge records incident to `node_id` in `direction`.
    pub fn edges_of(&self, node_id: u64, direction: Direction) -> Vec<Edge> {
        self.inner.edges_of(node_id, direction)
    }

    /// Call `f` with each relationship of `node_id` in `direction`, by
    /// reference, in [`edges_of`](Self::edges_of) order - no record is
    /// copied.
    pub fn for_each_edge_of(&self, node_id: u64, direction: Direction, mut f: impl FnMut(&Edge)) {
        self.inner.for_each_edge_of(node_id, direction, &mut f);
    }

    /// Every node in this snapshot.
    pub fn all_nodes(&self) -> Vec<Node> {
        self.inner.all_nodes()
    }

    /// Hand `f` each node in this snapshot, id-ascending, until it returns
    /// `false`. A node kept on disk is read when its turn comes, so the
    /// nodes are not all in memory at once.
    ///
    /// ```
    /// use drevo_core::engine::GraphEngine;
    /// use drevo_core::model::NewNode;
    /// use drevo_core::native::NativeGraph;
    ///
    /// let g = NativeGraph::new();
    /// for title in ["a", "b", "c"] {
    ///     g.create_node(NewNode { kind: "note".into(), title: title.into(),
    ///         body: String::new(), body_html: String::new(),
    ///         properties: Default::default() }).unwrap();
    /// }
    /// let mut titles = Vec::new();
    /// g.snapshot().for_each_node(|n| {
    ///     titles.push(n.title.clone());
    ///     titles.len() < 2
    /// });
    /// assert_eq!(titles, ["a", "b"]);
    /// ```
    pub fn for_each_node(&self, mut f: impl FnMut(Arc<Node>) -> bool) {
        for node in self.inner.node_arcs() {
            if !f(node) {
                break;
            }
        }
    }

    /// The ids of the nodes of `kind` in this snapshot, ascending.
    pub fn node_ids_by_kind(&self, kind: &str) -> Vec<u64> {
        self.inner
            .kind_index
            .get(kind)
            .map(|ids| ids.iter().copied().collect())
            .unwrap_or_default()
    }

    /// Every edge in this snapshot.
    pub fn all_edges(&self) -> Vec<Edge> {
        self.inner.all_edges()
    }

    /// Nodes of `kind`, paginated by `limit`/`offset`.
    pub fn nodes_by_kind(&self, kind: &str, limit: usize, offset: usize) -> Vec<Node> {
        self.inner.nodes_by_kind(kind, limit, offset)
    }

    /// A Compressed-Sparse-Row view of this snapshot's **out**-adjacency
    /// ([`CsrAdjacency`]) - the cache-friendly, lock-free substrate for
    /// whole-graph parallel scans and algorithms. Vertices are the
    /// snapshot's node ids in ascending order; each vertex's neighbours are its
    /// distinct out-neighbours (as in [`neighbor_ids`](Self::neighbor_ids) with
    /// no kind filter). Built by flattening the frozen snapshot, so it is a
    /// consistent one-version view with no locking.
    #[must_use]
    pub fn csr_out(&self) -> CsrAdjacency {
        let mut vertices: Vec<u64> = self.inner.nodes.keys().collect();
        vertices.sort_unstable();
        CsrAdjacency::from_out_neighbors(vertices, |id| {
            self.inner.neighbor_ids(id, Direction::Outgoing, None)
        })
    }

    /// A Compressed-Sparse-Row view of this snapshot's **in**-adjacency - the
    /// reverse of [`csr_out`](Self::csr_out): each vertex's "neighbours" are its
    /// distinct **predecessors** (nodes with an edge *into* it). Same
    /// [`CsrAdjacency`] type and dense-index layout, so reverse traversal and
    /// pull-style algorithms (reverse reachability, in-degree, reverse PageRank)
    /// run over it exactly as forward ones run over `csr_out`.
    #[must_use]
    pub fn csr_in(&self) -> CsrAdjacency {
        let mut vertices: Vec<u64> = self.inner.nodes.keys().collect();
        vertices.sort_unstable();
        CsrAdjacency::from_out_neighbors(vertices, |id| {
            self.inner.neighbor_ids(id, Direction::Incoming, None)
        })
    }
}

#[cfg(test)]
mod kind_index_tests {
    //! The private node-kind index must always equal the ground truth derived
    //! from the live node set - the definitive guard that every node-map
    //! mutation site (create / update / delete / WAL replay) keeps it in sync.
    use super::*;
    use std::collections::BTreeSet;

    fn nn(kind: &str, title: &str) -> NewNode {
        NewNode {
            kind: kind.into(),
            title: title.into(),
            body: String::new(),
            body_html: String::new(),
            properties: Default::default(),
        }
    }

    /// The kind index recomputed from scratch off `nodes` - what any correct
    /// incremental maintenance must converge to.
    /// The kind index as plain sets.
    fn kinds(inner: &Inner) -> HashMap<String, BTreeSet<u64>> {
        inner
            .kind_index
            .iter()
            .map(|(k, v)| (k.clone(), (**v).clone()))
            .collect()
    }

    fn ground_truth(inner: &Inner) -> HashMap<String, BTreeSet<u64>> {
        let mut truth: HashMap<String, BTreeSet<u64>> = HashMap::new();
        for node in inner.node_arcs() {
            truth.entry(node.kind.clone()).or_default().insert(node.id);
        }
        truth
    }

    #[test]
    fn index_matches_ground_truth_after_mixed_workload() {
        let mut inner = Inner::default();
        let a = inner.create_node(nn("person", "a")).unwrap();
        let b = inner.create_node(nn("person", "b")).unwrap();
        let _c = inner.create_node(nn("city", "c")).unwrap();
        assert_eq!(kinds(&inner), ground_truth(&inner));

        // Re-kind b (person -> city): must move buckets.
        inner
            .update_node(
                b.id,
                NodePatch {
                    kind: Some("city".into()),
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(kinds(&inner), ground_truth(&inner));

        // Delete a: person bucket empties and is dropped (no empty bucket left).
        inner.delete_node(a.id).unwrap();
        assert_eq!(kinds(&inner), ground_truth(&inner));
        assert!(!inner.kind_index.contains_key("person"));

        // A replacing WAL upsert that changes an existing node's kind must
        // unindex the old kind and index the new one.
        let mut c_rekind = inner.get_node(_c.id).unwrap();
        c_rekind.kind = "town".into();
        inner.apply_wal_op(WalOp::UpsertNode(c_rekind));
        assert_eq!(kinds(&inner), ground_truth(&inner));
        // c left `city` for `town`; b (re-kinded to city earlier) still holds it.
        assert_eq!(*inner.kind_index["town"], BTreeSet::from([_c.id]));
        assert_eq!(*inner.kind_index["city"], BTreeSet::from([b.id]));

        // A WAL delete removes its id from the index.
        inner.apply_wal_op(WalOp::DeleteNode(_c.id));
        assert_eq!(kinds(&inner), ground_truth(&inner));
    }
}

#[cfg(test)]
mod deleted_record_memory_tests {
    //! A deleted record leaves nothing behind in the engine's maps: its
    //! adjacency entries go with it, and a stretch of ids that are all gone
    //! gives its slots back. Without this a store whose data is deleted and
    //! written again grows with every round.
    use super::*;

    fn stop(title: &str) -> NewNode {
        NewNode {
            kind: "Stop".into(),
            title: title.into(),
            body: String::new(),
            body_html: String::new(),
            properties: Default::default(),
        }
    }

    fn hop(from: u64, to: u64) -> NewEdge {
        NewEdge {
            from_id: from,
            to_id: to,
            kind: "HOP".into(),
            weight: 1.0,
            properties: Default::default(),
        }
    }

    #[test]
    fn deleting_a_node_drops_its_adjacency_entries() {
        let mut inner = Inner::default();
        let a = inner.create_node(stop("a")).unwrap();
        let b = inner.create_node(stop("b")).unwrap();
        let c = inner.create_node(stop("c")).unwrap();
        inner.create_edge(hop(a.id, b.id)).unwrap();
        inner.create_edge(hop(b.id, c.id)).unwrap();
        inner.create_edge(hop(c.id, a.id)).unwrap();

        inner.delete_node(b.id).unwrap();
        assert!(inner.out_adj.get(&b.id).is_none(), "out-list of b kept");
        assert!(inner.in_adj.get(&b.id).is_none(), "in-list of b kept");

        inner.delete_node(a.id).unwrap();
        inner.delete_node(c.id).unwrap();
        assert_eq!(inner.out_adj.len(), 0);
        assert_eq!(inner.in_adj.len(), 0);
    }

    #[test]
    fn a_replayed_node_delete_drops_its_adjacency_entries() {
        let mut inner = Inner::default();
        let a = inner.create_node(stop("a")).unwrap();
        let b = inner.create_node(stop("b")).unwrap();
        inner.create_edge(hop(a.id, b.id)).unwrap();
        inner.apply_wal_op(WalOp::DeleteNode(a.id));
        inner.apply_wal_op(WalOp::DeleteNode(b.id));
        assert_eq!(inner.out_adj.len(), 0);
        assert_eq!(inner.in_adj.len(), 0);
    }

    #[test]
    fn deleting_every_record_gives_the_slots_back() {
        let mut inner = Inner::default();
        let ids: Vec<u64> = (0..1_000)
            .map(|i| inner.create_node(stop(&i.to_string())).unwrap().id)
            .collect();
        for (i, from) in ids.iter().enumerate() {
            for step in 1..=3 {
                inner
                    .create_edge(hop(*from, ids[(i + step) % ids.len()]))
                    .unwrap();
            }
        }
        for id in &ids {
            inner.delete_node(*id).unwrap();
        }
        assert_eq!(inner.nodes.allocated_chunks(), 0, "node slots");
        assert_eq!(inner.edges.allocated_chunks(), 0, "relationship slots");
        assert_eq!(inner.out_adj.allocated_chunks(), 0, "out-list slots");
        assert_eq!(inner.in_adj.allocated_chunks(), 0, "in-list slots");
    }
}

#[cfg(test)]
mod adjacency_kind_sort_tests {
    //! Adjacency lists are kept sorted by `(kind_id, neighbor_id, edge_id)` so a
    //! kind-filtered fan-out can binary-search the run for a relationship type
    //! instead of scanning the whole list.
    //! These pin the invariant at every mutation site and prove the kind-run
    //! fast path returns exactly what a full linear filter would.
    use super::*;

    fn nn(kind: &str, title: &str) -> NewNode {
        NewNode {
            kind: kind.into(),
            title: title.into(),
            body: String::new(),
            body_html: String::new(),
            properties: Default::default(),
        }
    }

    fn ne(from: u64, to: u64, kind: &str) -> NewEdge {
        NewEdge {
            from_id: from,
            to_id: to,
            kind: kind.into(),
            weight: 1.0,
            properties: Default::default(),
        }
    }

    /// The invariant key an adjacency list must be ordered by.
    fn key(e: &AdjEntry) -> (u32, u64, u64) {
        (e.kind_id, e.neighbor_id, e.edge_id)
    }

    fn is_sorted(v: &[AdjEntry]) -> bool {
        v.windows(2).all(|w| key(&w[0]) <= key(&w[1]))
    }

    fn assert_all_adjacency_sorted(inner: &Inner) {
        for (n, v) in inner.out_adj.iter() {
            assert!(is_sorted(v), "out_adj[{n}] not kind-sorted: {v:?}");
        }
        for (n, v) in inner.in_adj.iter() {
            assert!(is_sorted(v), "in_adj[{n}] not kind-sorted: {v:?}");
        }
    }

    /// Build a small hub whose out-edges are inserted in an order that is NOT
    /// already `(kind_id, neighbor_id)` sorted, across several kinds.
    fn hub_graph() -> (Inner, u64, Vec<u64>) {
        let mut inner = Inner::default();
        let hub = inner.create_node(nn("n", "hub")).unwrap().id;
        let mut leaves = Vec::new();
        for i in 0..6 {
            leaves.push(inner.create_node(nn("n", &format!("l{i}"))).unwrap().id);
        }
        // Interleave kinds and neighbours so insertion order != sorted order.
        // kinds get interned in first-seen order: b=0, a=1, c=2.
        inner.create_edge(ne(hub, leaves[3], "b")).unwrap();
        inner.create_edge(ne(hub, leaves[0], "a")).unwrap();
        inner.create_edge(ne(hub, leaves[5], "c")).unwrap();
        inner.create_edge(ne(hub, leaves[1], "a")).unwrap();
        inner.create_edge(ne(hub, leaves[2], "b")).unwrap();
        inner.create_edge(ne(hub, leaves[4], "a")).unwrap();
        (inner, hub, leaves)
    }

    #[test]
    fn adjacency_is_kind_sorted_after_interleaved_inserts() {
        let (inner, _hub, _) = hub_graph();
        assert_all_adjacency_sorted(&inner);
    }

    #[test]
    fn adjacency_stays_sorted_after_kind_update() {
        let (mut inner, hub, _) = hub_graph();
        // Re-kind the very first out-edge (edge id 1, kind "b") to "a": its slot
        // must migrate so the list stays `(kind_id, …)` ordered.
        inner
            .update_edge(
                1,
                EdgePatch {
                    kind: Some("a".into()),
                    ..Default::default()
                },
            )
            .unwrap();
        assert_all_adjacency_sorted(&inner);
        // And the incoming side of that edge's target too.
        let _ = hub;
    }

    #[test]
    fn adjacency_stays_sorted_after_delete_and_wal_upsert() {
        let (mut inner, hub, leaves) = hub_graph();
        inner.delete_edge(2).unwrap(); // remove one "a" edge
        assert_all_adjacency_sorted(&inner);
        // A replacing WAL upsert (kind change) must re-land sorted too.
        inner.apply_wal_op(WalOp::UpsertEdge(Edge {
            id: 3,
            uuid: [0u8; 16],
            from_id: hub,
            to_id: leaves[5],
            kind: "a".into(),
            weight: 1.0,
            created_at: 0,
            properties: Default::default(),
        }));
        assert_all_adjacency_sorted(&inner);
    }

    #[test]
    fn kind_run_fast_path_matches_full_linear_filter() {
        let (inner, hub, _) = hub_graph();
        for kind in ["a", "b", "c", "missing"] {
            let want = inner.kind_id_of(kind);
            // Brute-force reference: every incident out-entry whose kind matches.
            let mut expect: Vec<u64> = Vec::new();
            inner.for_each_incident(hub, Direction::Outgoing, |e| {
                if want.is_some_and(|k| k == e.kind_id) {
                    expect.push(e.neighbor_id);
                }
            });
            expect.sort_unstable();
            let mut got = inner.neighbor_ids(hub, Direction::Outgoing, Some(kind));
            got.sort_unstable();
            assert_eq!(got, expect, "kind={kind}");
        }
    }

    // ── Causal write stamping (issue #389) ──────────────────────────────────

    fn stamp_edge(from: u64, to: u64) -> NewEdge {
        NewEdge {
            from_id: from,
            to_id: to,
            kind: "links".into(),
            weight: 1.0,
            properties: Default::default(),
        }
    }

    #[test]
    fn writes_are_stamped_and_strictly_increasing() {
        let g = NativeGraph::new();
        let a = g.create_node(nn("n", "a")).unwrap();
        let b = g.create_node(nn("n", "b")).unwrap();
        let sa = g.stamp_of(StampTarget::Node(a.id)).expect("a stamped");
        let sb = g.stamp_of(StampTarget::Node(b.id)).expect("b stamped");
        assert!(sb > sa, "later write must have a greater stamp");
        // Every stamp carries this replica's origin.
        assert_eq!(sa.origin(), g.origin_id());

        // An update bumps the node's stamp past its previous one.
        g.update_node(
            a.id,
            NodePatch {
                title: Some("a2".into()),
                ..Default::default()
            },
        )
        .unwrap();
        let sa2 = g.stamp_of(StampTarget::Node(a.id)).unwrap();
        assert!(sa2 > sb, "update must advance past all prior stamps");

        // Edges are stamped too.
        let e = g.create_edge(stamp_edge(a.id, b.id)).unwrap();
        let se = g.stamp_of(StampTarget::Edge(e.id)).expect("edge stamped");
        assert!(se > sa2);
    }

    #[test]
    fn delete_tombstones_the_stamp() {
        let g = NativeGraph::new();
        let a = g.create_node(nn("n", "a")).unwrap();
        let live = g.stamp_of(StampTarget::Node(a.id)).expect("a stamped");
        g.delete_node(a.id).unwrap();
        // No live stamp - but the delete leaves a tombstone with a *later* stamp,
        // still folded into the version vector so a peer learns of the removal.
        assert!(
            g.stamp_of(StampTarget::Node(a.id)).is_none(),
            "a deleted entity has no live stamp"
        );
        let tomb = g
            .version_vector()
            .get(g.origin_id())
            .expect("tombstone kept in the version vector");
        assert!(tomb > live.hlc(), "the delete stamps later than the create");
    }

    #[test]
    fn absent_entity_has_no_stamp() {
        let g = NativeGraph::new();
        assert!(g.stamp_of(StampTarget::Node(999)).is_none());
        assert!(g.stamp_of(StampTarget::Edge(999)).is_none());
    }

    #[test]
    fn distinct_in_memory_graphs_get_distinct_origins() {
        assert_ne!(
            NativeGraph::new().origin_id(),
            NativeGraph::new().origin_id()
        );
    }

    #[test]
    fn delta_bootstraps_a_fresh_replica() {
        let a = NativeGraph::new();
        let n1 = a.create_node(nn("n", "a")).unwrap();
        let n2 = a.create_node(nn("n", "b")).unwrap();
        let e = a.create_edge(stamp_edge(n1.id, n2.id)).unwrap();

        // A fresh replica has observed nothing, so the delta is A's whole state.
        let c = NativeGraph::new();
        assert!(c.version_vector().is_empty());
        let delta = a.delta_since(&c.version_vector());
        assert_eq!(delta.len(), 3, "2 nodes + 1 edge");

        let stats = c.apply_delta(&delta).unwrap();
        assert_eq!(stats.applied, 3);
        assert_eq!(stats.skipped, 0);

        // C now mirrors A's live records and stamps. Identity is the uuid: C
        // remaps A's ids into its own space, so compare by uuid, not by id.
        let cn1 = c.node_id_of_uuid(n1.uuid).expect("n1 on c");
        let cn2 = c.node_id_of_uuid(n2.uuid).expect("n2 on c");
        assert_eq!(c.get_node(cn1).unwrap().unwrap().title, "a");
        assert_eq!(c.get_node(cn2).unwrap().unwrap().title, "b");
        assert_eq!(c.get_node(cn1).unwrap().unwrap().uuid, n1.uuid);

        // The remapped edge connects the remapped endpoints.
        let ce = c.edge_id_of_uuid(e.uuid).expect("edge on c");
        let ce_rec = c.get_edge(ce).unwrap().unwrap();
        assert_eq!(ce_rec.from_id, cn1);
        assert_eq!(ce_rec.to_id, cn2);

        // Stamps carry across (keyed by C's local id but the same value).
        assert_eq!(
            c.stamp_of(StampTarget::Node(cn1)),
            a.stamp_of(StampTarget::Node(n1.id))
        );
        assert_eq!(c.version_vector(), a.version_vector());
    }

    #[test]
    fn delta_is_idempotent_and_incremental() {
        let a = NativeGraph::new();
        a.create_node(nn("n", "a")).unwrap();
        let c = NativeGraph::new();

        let d1 = a.delta_since(&c.version_vector());
        assert_eq!(c.apply_delta(&d1).unwrap().applied, 1);

        // Re-applying the same delta changes nothing (idempotent LWW).
        let again = c.apply_delta(&d1).unwrap();
        assert_eq!(again.applied, 0);
        assert_eq!(again.skipped, 1);

        // C is now caught up on A: nothing left to send.
        assert!(a.delta_since(&c.version_vector()).is_empty());

        // One more write on A reaches C incrementally - just that entity.
        a.create_node(nn("n", "b")).unwrap();
        let d2 = a.delta_since(&c.version_vector());
        assert_eq!(d2.len(), 1);
        assert_eq!(c.apply_delta(&d2).unwrap().applied, 1);
        assert_eq!(a.version_vector(), c.version_vector());
    }

    #[test]
    fn later_stamp_wins_and_stale_change_is_skipped() {
        let a = NativeGraph::new();
        let n = a.create_node(nn("n", "v1")).unwrap();
        let c = NativeGraph::new();

        // Capture the v1 delta, then update the node so A holds a higher stamp.
        let d_v1 = a.delta_since(&c.version_vector());
        a.update_node(
            n.id,
            NodePatch {
                title: Some("v2".into()),
                ..Default::default()
            },
        )
        .unwrap();
        let d_v2 = a.delta_since(&c.version_vector());

        // The newer write wins on C (found by uuid - C remaps the id).
        assert_eq!(c.apply_delta(&d_v2).unwrap().applied, 1);
        let cn = c.node_id_of_uuid(n.uuid).expect("n on c");
        assert_eq!(c.get_node(cn).unwrap().unwrap().title, "v2");

        // Replaying the stale v1 delta loses on stamp order - no regression.
        let stats = c.apply_delta(&d_v1).unwrap();
        assert_eq!(stats.applied, 0);
        assert_eq!(stats.skipped, 1);
        assert_eq!(c.get_node(cn).unwrap().unwrap().title, "v2");
    }

    #[test]
    fn delete_converges_via_tombstone() {
        // A and C converge on a node, then A deletes it; the delta carries the
        // tombstone and C removes its copy.
        let a = NativeGraph::new();
        let n = a.create_node(nn("n", "gone")).unwrap();
        let c = NativeGraph::new();
        c.apply_delta(&a.delta_since(&c.version_vector())).unwrap();
        let cn = c.node_id_of_uuid(n.uuid).expect("C has the node first");

        a.delete_node(n.id).unwrap();
        let delta = a.delta_since(&c.version_vector());
        assert_eq!(delta.len(), 1, "just the tombstone");
        let stats = c.apply_delta(&delta).unwrap();
        assert_eq!(stats.applied, 1);

        assert!(c.get_node(cn).unwrap().is_none(), "C removed the node");
        assert!(c.node_id_of_uuid(n.uuid).is_none(), "no live node by uuid");
        // Both replicas agree, and the delete is idempotent.
        assert_eq!(a.version_vector(), c.version_vector());
        assert_eq!(c.apply_delta(&delta).unwrap().applied, 0);
    }

    #[test]
    fn delete_cascades_to_incident_edges_on_the_receiver() {
        let a = NativeGraph::new();
        let x = a.create_node(nn("n", "x")).unwrap();
        let y = a.create_node(nn("n", "y")).unwrap();
        let e = a.create_edge(stamp_edge(x.id, y.id)).unwrap();
        let c = NativeGraph::new();
        c.apply_delta(&a.delta_since(&c.version_vector())).unwrap();
        assert!(c.edge_id_of_uuid(e.uuid).is_some());

        // Deleting the endpoint on A drops its incident edge; the delta ships the
        // node tombstone (the edge delete rides A's own cascade) and applying it
        // on C - nodes-then-edges, node-delete last - removes both.
        a.delete_node(x.id).unwrap();
        c.apply_delta(&a.delta_since(&c.version_vector())).unwrap();
        assert!(c.node_id_of_uuid(x.uuid).is_none());
        assert!(
            c.edge_id_of_uuid(e.uuid).is_none(),
            "edge cascaded away on C"
        );
        // The surviving endpoint y is untouched.
        assert!(c.node_id_of_uuid(y.uuid).is_some(), "y survives");
        assert_eq!(a.version_vector(), c.version_vector());
    }

    #[test]
    fn newer_upsert_resurrects_a_tombstoned_entity() {
        // An upsert of a tombstoned id at a strictly-later stamp wins over the
        // tombstone and brings the record back - LWW on one shared timeline.
        let a = NativeGraph::new();
        let n = a.create_node(nn("n", "v1")).unwrap();
        a.delete_node(n.id).unwrap();
        assert!(a.get_node(n.id).unwrap().is_none(), "tombstoned first");

        // A fresh stamp is later than the delete's (the HLC only advances).
        let later = a.next_stamp();
        let resurrect = Delta {
            changes: vec![StampedChange::Node(n.clone(), later)],
        };
        assert_eq!(a.apply_delta(&resurrect).unwrap().applied, 1);
        assert_eq!(a.get_node(n.id).unwrap().expect("resurrected").title, "v1");

        // It is genuinely live again: a fresh peer receives it as an upsert, and
        // the tombstone no longer shadows it.
        let peer = NativeGraph::new();
        let d = a.delta_since(&peer.version_vector());
        assert_eq!(d.len(), 1);
        assert!(matches!(d.changes[0], StampedChange::Node(..)));
    }

    #[test]
    fn stale_delete_loses_to_a_newer_live_write() {
        // A tombstone whose stamp is dominated by the local live stamp must not
        // remove the record. Capture the create-era stamp, let a later update
        // raise the live stamp, then replay a delete carrying the *old* stamp:
        // built on one origin so the two stamps are totally ordered (no flaky
        // cross-origin tie).
        let a = NativeGraph::new();
        let n = a.create_node(nn("n", "v1")).unwrap();
        let s1 = a.stamp_of(StampTarget::Node(n.id)).expect("v1 stamped");
        a.update_node(
            n.id,
            NodePatch {
                title: Some("v2".into()),
                ..Default::default()
            },
        )
        .unwrap();
        let s2 = a.stamp_of(StampTarget::Node(n.id)).unwrap();
        assert!(s2 > s1, "update raised the live stamp");

        // A delete carrying the stale s1 loses to the live s2 - skipped, v2 kept.
        let stale_delete = Delta {
            changes: vec![StampedChange::DeleteNode(n.uuid, s1)],
        };
        let stats = a.apply_delta(&stale_delete).unwrap();
        assert_eq!(stats.applied, 0);
        assert_eq!(stats.skipped, 1);
        assert_eq!(a.get_node(n.id).unwrap().unwrap().title, "v2");
    }

    #[test]
    fn concurrent_writers_converge_without_id_collision() {
        // A and B each mint local id 1 for *different* entities. A merge by id
        // would clobber; a merge by uuid keeps both.
        let a = NativeGraph::new();
        let na = a.create_node(nn("n", "from_a")).unwrap();
        let b = NativeGraph::new();
        let nb = b.create_node(nn("n", "from_b")).unwrap();
        assert_eq!(na.id, nb.id, "both replicas minted the same local id");

        // Exchange deltas in both directions.
        let a_to_b = a.delta_since(&b.version_vector());
        let b_to_a = b.delta_since(&a.version_vector());
        assert_eq!(b.apply_delta(&a_to_b).unwrap().applied, 1);
        assert_eq!(a.apply_delta(&b_to_a).unwrap().applied, 1);

        // Both hold both nodes; on each replica the incoming node got a fresh id
        // rather than overwriting the local one.
        for g in [&a, &b] {
            let ida = g.node_id_of_uuid(na.uuid).expect("has A's node");
            let idb = g.node_id_of_uuid(nb.uuid).expect("has B's node");
            assert_ne!(ida, idb, "distinct local ids for distinct uuids");
            assert_eq!(g.get_node(ida).unwrap().unwrap().title, "from_a");
            assert_eq!(g.get_node(idb).unwrap().unwrap().title, "from_b");
        }
        // Fully converged: identical version vectors.
        assert_eq!(a.version_vector(), b.version_vector());
    }

    #[test]
    fn edge_endpoints_are_remapped_by_uuid_across_id_spaces() {
        // A builds x-[e]->y. B holds a filler node occupying id 1, so A's ids do
        // not line up with B's. Merging must wire the edge to the *remapped*
        // endpoints, never to B's coincidentally-numbered filler.
        let a = NativeGraph::new();
        let x = a.create_node(nn("n", "x")).unwrap();
        let y = a.create_node(nn("n", "y")).unwrap();
        let e = a.create_edge(stamp_edge(x.id, y.id)).unwrap();

        let b = NativeGraph::new();
        let filler = b.create_node(nn("n", "filler")).unwrap();
        assert_eq!(filler.id, x.id, "filler squats on A's x id");

        assert_eq!(
            b.apply_delta(&a.delta_since(&b.version_vector()))
                .unwrap()
                .applied,
            3
        );
        let bx = b.node_id_of_uuid(x.uuid).unwrap();
        let by = b.node_id_of_uuid(y.uuid).unwrap();
        let bf = b.node_id_of_uuid(filler.uuid).unwrap();
        let be_rec = b
            .get_edge(b.edge_id_of_uuid(e.uuid).unwrap())
            .unwrap()
            .unwrap();
        assert_eq!(be_rec.from_id, bx);
        assert_eq!(be_rec.to_id, by);
        assert_ne!(be_rec.from_id, bf, "edge must not point at the filler");
    }

    #[test]
    fn delete_converges_across_distinct_id_spaces() {
        // The deleted node lives under different local ids on the two replicas;
        // the tombstone is keyed by uuid, so it removes the right node on B.
        let a = NativeGraph::new();
        let n = a.create_node(nn("n", "doomed")).unwrap();
        let b = NativeGraph::new();
        let filler = b.create_node(nn("n", "filler")).unwrap();
        b.apply_delta(&a.delta_since(&b.version_vector())).unwrap();
        let bn = b.node_id_of_uuid(n.uuid).unwrap();
        assert_ne!(bn, filler.id, "n has a different id on B than on A");

        a.delete_node(n.id).unwrap();
        let del = a.delta_since(&b.version_vector());
        assert_eq!(del.len(), 1);
        assert_eq!(b.apply_delta(&del).unwrap().applied, 1);

        assert!(b.node_id_of_uuid(n.uuid).is_none(), "n removed on B");
        assert!(
            b.node_id_of_uuid(filler.uuid).is_some(),
            "filler untouched by the remapped delete"
        );
    }

    #[test]
    fn csr_out_matches_neighbor_ids_oracle() {
        // Build a small multi-kind graph with a fan-out, a back-edge and an
        // isolated node, then check the CSR out-adjacency against the existing
        // neighbor_ids() on every vertex (the oracle).
        let g = NativeGraph::new();
        let a = g.create_node(nn("n", "a")).unwrap();
        let b = g.create_node(nn("n", "b")).unwrap();
        let c = g.create_node(nn("n", "c")).unwrap();
        let _iso = g.create_node(nn("n", "iso")).unwrap();
        g.create_edge(stamp_edge(a.id, b.id)).unwrap();
        g.create_edge(stamp_edge(a.id, c.id)).unwrap();
        g.create_edge(stamp_edge(b.id, c.id)).unwrap();
        g.create_edge(stamp_edge(c.id, a.id)).unwrap();
        // A parallel edge a->b must collapse to one distinct neighbour.
        g.create_edge(stamp_edge(a.id, b.id)).unwrap();

        let snap = g.snapshot();
        let csr = snap.csr_out();
        assert_eq!(csr.vertex_count(), 4);

        for i in 0..csr.vertex_count() {
            let node_id = csr.node_id(i).unwrap();
            // Map the CSR dense neighbour indices back to node ids.
            let mut got: Vec<u64> = csr
                .neighbors_of(i)
                .iter()
                .map(|&j| csr.node_id(j as usize).unwrap())
                .collect();
            got.sort_unstable();
            let mut want = snap.neighbor_ids(node_id, Direction::Outgoing, None);
            want.sort_unstable();
            assert_eq!(
                got, want,
                "csr neighbours of node {node_id} match the oracle"
            );
        }
        // 3 distinct fan-out edges (a->b once, a->c, b->c, c->a) = 4 total.
        assert_eq!(csr.edge_count(), 4);
        assert_eq!(csr.out_degree(csr.index_of(a.id).unwrap()), 2);
    }

    #[test]
    fn csr_in_matches_incoming_neighbor_ids_oracle() {
        // Same graph as the out-adjacency oracle; check csr_in's predecessors
        // against neighbor_ids(.., Incoming, None) on every vertex.
        let g = NativeGraph::new();
        let a = g.create_node(nn("n", "a")).unwrap();
        let b = g.create_node(nn("n", "b")).unwrap();
        let c = g.create_node(nn("n", "c")).unwrap();
        let _iso = g.create_node(nn("n", "iso")).unwrap();
        g.create_edge(stamp_edge(a.id, b.id)).unwrap();
        g.create_edge(stamp_edge(a.id, c.id)).unwrap();
        g.create_edge(stamp_edge(b.id, c.id)).unwrap();
        g.create_edge(stamp_edge(c.id, a.id)).unwrap();
        g.create_edge(stamp_edge(a.id, b.id)).unwrap(); // parallel a->b collapses

        let snap = g.snapshot();
        let csr = snap.csr_in();
        assert_eq!(csr.vertex_count(), 4);
        for i in 0..csr.vertex_count() {
            let node_id = csr.node_id(i).unwrap();
            let mut got: Vec<u64> = csr
                .neighbors_of(i)
                .iter()
                .map(|&j| csr.node_id(j as usize).unwrap())
                .collect();
            got.sort_unstable();
            let mut want = snap.neighbor_ids(node_id, Direction::Incoming, None);
            want.sort_unstable();
            assert_eq!(
                got, want,
                "csr_in predecessors of node {node_id} match oracle"
            );
        }
        // c has two predecessors (a, b); a has one (c); b has one (a); iso none.
        assert_eq!(csr.out_degree(csr.index_of(c.id).unwrap()), 2);
        assert_eq!(csr.edge_count(), 4);
    }

    #[test]
    fn edge_with_unknown_endpoints_is_skipped() {
        // An edge whose endpoint uuids the receiver has never seen cannot be
        // placed, so apply skips it rather than dropping it onto wrong ids.
        let c = NativeGraph::new();
        let stamp = NativeGraph::new().next_stamp();
        let se = StampedEdge {
            edge: Edge {
                id: 1,
                uuid: [7u8; 16],
                from_id: 1,
                to_id: 2,
                kind: "links".into(),
                weight: 1.0,
                created_at: 0,
                properties: Default::default(),
            },
            from_uuid: [1u8; 16],
            to_uuid: [2u8; 16],
            stamp,
        };
        let d = Delta {
            changes: vec![StampedChange::Edge(se)],
        };
        let stats = c.apply_delta(&d).unwrap();
        assert_eq!(stats.applied, 0);
        assert_eq!(stats.skipped, 1);
        assert!(c.edge_id_of_uuid([7u8; 16]).is_none());
    }
}
