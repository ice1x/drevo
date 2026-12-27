//! [`GraphEngine`] - the graph operations, as a
//! trait.
//!
//! It expresses storage in **graph terms** - nodes, edges, adjacency - and is
//! what drevo's query layers (Cypher executor, traversal, planner) are written
//! against. [`NativeGraph`](crate::native::NativeGraph) implements it, and so
//! does each open transaction, so the same code runs inside or outside one.
//! The trait is **object-safe** (`&dyn GraphEngine` works) so call sites can
//! be generic over the engine without monomorphising the whole executor.
//!
//! The method set mirrors the core of a store's inherent API - node/edge CRUD
//! plus adjacency expansion, and the [`crate::engine::GraphEngine::export_dump`]
//! / [`crate::engine::GraphEngine::apply_dump`] migration seam. Secondary concerns
//! (FTS, vectors, transactions, statistics) are intentionally out of scope and
//! layered on above the seam.
//!
//! Every method returns [`crate::error::Result`] (i.e. [`crate::error::CoreError`]).

use crate::dump::{Dump, ImportReport};
use crate::error::Result;
use std::sync::Arc;

use crate::model::{Direction, Edge, EdgePatch, NewEdge, NewNode, Node, NodePatch};

/// Graph-level storage and traversal, expressed in graph terms: nodes, edges
/// and adjacency.
///
/// Implemented by [`crate::native::NativeGraph`] and by its open transactions,
/// so code written against the trait runs the same inside or outside a
/// transaction.
pub trait GraphEngine {
    /// Create a node, allocating its id/uuid/timestamps.
    ///
    /// # Errors
    /// Propagates any [`crate::error::CoreError`] from the underlying store
    /// (e.g. a write-ahead-log failure).
    fn create_node(&self, new_node: NewNode) -> Result<Node>;

    /// Fetch a node by id, or `Ok(None)` if absent.
    ///
    /// # Errors
    /// Propagates any [`crate::error::CoreError`] from the underlying store.
    fn get_node(&self, id: u64) -> Result<Option<Arc<Node>>>;

    /// Apply a partial update to a node.
    ///
    /// # Errors
    /// Propagates any [`crate::error::CoreError`] from the underlying store
    /// (e.g. the node not existing).
    fn update_node(&self, id: u64, patch: NodePatch) -> Result<Node>;

    /// Delete a node (and its incident edges/indexes).
    ///
    /// # Errors
    /// Propagates any [`crate::error::CoreError`] from the underlying store.
    fn delete_node(&self, id: u64) -> Result<()>;

    /// Delete many nodes in one batch, returning how many were actually
    /// removed. Each node is dropped with its incident edges and index
    /// entries exactly as [`delete_node`](Self::delete_node); ids that are
    /// already absent are skipped rather than erroring.
    ///
    /// The default implementation deletes one at a time (one durable write per
    /// node). An engine that can batch - the native WAL engine - overrides this
    /// to flush the whole batch under a **single fsync**, so deleting a subtree
    /// costs one flush, not `N`.
    ///
    /// # Errors
    /// Propagates any [`crate::error::CoreError`] other than a
    /// [`NodeNotFound`](crate::error::CoreError::NodeNotFound) for an
    /// already-absent id.
    fn delete_nodes(&self, ids: &[u64]) -> Result<usize> {
        let mut deleted = 0;
        for &id in ids {
            match self.delete_node(id) {
                Ok(()) => deleted += 1,
                Err(crate::error::CoreError::NodeNotFound(_)) => {}
                Err(e) => return Err(e),
            }
        }
        Ok(deleted)
    }

    /// Create an edge between two existing nodes.
    ///
    /// # Errors
    /// Propagates any [`crate::error::CoreError`] from the underlying store.
    fn create_edge(&self, new_edge: NewEdge) -> Result<Edge>;

    /// Fetch an edge by id, or `Ok(None)` if absent.
    ///
    /// # Errors
    /// Propagates any [`crate::error::CoreError`] from the underlying store.
    fn get_edge(&self, id: u64) -> Result<Option<Edge>>;

    /// Apply a partial update to an edge (kind / weight / properties).
    ///
    /// # Errors
    /// Propagates any [`crate::error::CoreError`] from the underlying store
    /// (e.g. the edge not existing, or a non-finite weight).
    fn update_edge(&self, id: u64, patch: EdgePatch) -> Result<Edge>;

    /// Delete an edge (and its adjacency/index entries).
    ///
    /// # Errors
    /// Propagates any [`crate::error::CoreError`] from the underlying store.
    fn delete_edge(&self, id: u64) -> Result<()>;

    /// Return the **distinct** node ids adjacent to `node_id` in `direction`,
    /// optionally restricted to edges of `kind` - the id-only fan-out that reads
    /// straight from the adjacency index.
    ///
    /// # Errors
    /// Propagates any [`crate::error::CoreError`] from the underlying store.
    fn neighbor_ids(
        &self,
        node_id: u64,
        direction: Direction,
        kind: Option<&str>,
    ) -> Result<Vec<u64>>;

    /// Return the adjacent **nodes** (loaded once each) in `direction`,
    /// optionally restricted to edges of `kind`.
    ///
    /// # Errors
    /// Propagates any [`crate::error::CoreError`] from the underlying store.
    fn neighbors(
        &self,
        node_id: u64,
        direction: Direction,
        kind: Option<&str>,
    ) -> Result<Vec<Arc<Node>>>;

    /// Return the full [`Edge`] records incident to `node_id` in `direction`
    /// (the weighted/full-edge expansion, which loads each edge record - unlike
    /// [`neighbor_ids`](Self::neighbor_ids)).
    ///
    /// # Errors
    /// Propagates any [`crate::error::CoreError`] from the underlying store.
    fn edges_of(&self, node_id: u64, direction: Direction) -> Result<Vec<Edge>>;

    /// Call `f` with each relationship of `node_id` in `direction`, by
    /// reference - for a loop that reads a few fields of many relationships
    /// and should not copy every record, such as a path search. Same
    /// relationships and order as [`edges_of`](Self::edges_of), which the
    /// default calls.
    ///
    /// # Errors
    /// Propagates any [`crate::error::CoreError`] from the underlying store.
    fn for_each_edge_of(
        &self,
        node_id: u64,
        direction: Direction,
        f: &mut dyn FnMut(&Edge),
    ) -> Result<()> {
        for edge in self.edges_of(node_id, direction)? {
            f(&edge);
        }
        Ok(())
    }

    /// Return **every** node in the store (a full scan - the label-less
    /// `MATCH (n)`).
    ///
    /// # Errors
    /// Propagates any [`crate::error::CoreError`] from the underlying store.
    fn all_nodes(&self) -> Result<Vec<Arc<Node>>>;

    /// Call `f` with every node, id-ascending, until it returns `false` -
    /// the same nodes as [`all_nodes`](Self::all_nodes), handed over one at
    /// a time, so a scan that keeps few of them never holds them all.
    ///
    /// The default walks an [`all_nodes`](Self::all_nodes) scan; an engine
    /// that keeps its values on disk overrides it to read each node when its
    /// turn comes.
    ///
    /// # Errors
    /// Propagates any [`crate::error::CoreError`] from the underlying store.
    fn scan_nodes(&self, f: &mut dyn FnMut(Arc<Node>) -> bool) -> Result<()> {
        for node in self.all_nodes()? {
            if !f(node) {
                break;
            }
        }
        Ok(())
    }

    /// The number of nodes in the store - the `MATCH (n) RETURN count(*)`
    /// pushdown target: a bare count needs no record materialisation at all.
    ///
    /// The default counts a full [`crate::engine::GraphEngine::all_nodes`]
    /// scan, which is correct for any engine; implementations with a cheap
    /// cardinality (such as [`crate::native::NativeGraph`]'s node map)
    /// override it.
    ///
    /// # Errors
    /// Propagates any [`crate::error::CoreError`] from the underlying store.
    fn count_nodes(&self) -> Result<u64> {
        Ok(self.all_nodes()?.len() as u64)
    }

    /// The number of nodes whose **primary kind** equals `kind` - the
    /// kind half of the labelled-count pushdown (secondary `_labels`
    /// matches are the label index's business, not the engine's).
    ///
    /// The default counts a full
    /// [`crate::engine::GraphEngine::nodes_by_kind`] page; engines with a
    /// kind index override it with the bucket's cardinality.
    ///
    /// # Errors
    /// Propagates any [`crate::error::CoreError`] from the underlying store.
    fn count_nodes_by_kind(&self, kind: &str) -> Result<u64> {
        Ok(self.nodes_by_kind(kind, usize::MAX, 0)?.len() as u64)
    }

    /// Return **every** edge in the store (a full scan - the anonymous
    /// `MATCH ()-[r]->()`).
    ///
    /// # Errors
    /// Propagates any [`crate::error::CoreError`] from the underlying store.
    fn all_edges(&self) -> Result<Vec<Edge>>;

    /// Return nodes of a given `kind` (label scan), paginated by `limit` /
    /// `offset`.
    ///
    /// # Errors
    /// Propagates any [`crate::error::CoreError`] from the underlying store.
    fn nodes_by_kind(&self, kind: &str, limit: usize, offset: usize) -> Result<Vec<Arc<Node>>>;

    /// The ids of the nodes of a given `kind`, in
    /// [`nodes_by_kind`](Self::nodes_by_kind) order, without reading the
    /// nodes themselves where the engine can.
    ///
    /// # Errors
    /// Propagates any [`crate::error::CoreError`] from the underlying store.
    fn node_ids_by_kind(&self, kind: &str) -> Result<Vec<u64>> {
        Ok(self
            .nodes_by_kind(kind, usize::MAX, 0)?
            .iter()
            .map(|n| n.id)
            .collect())
    }

    /// Export the entire graph as a `drevo-json-v1` [`Dump`] - every node and
    /// edge plus the id-allocation counters - the interchange format used for
    /// backup, JSON/GraphML round-trips, and cross-engine migration.
    ///
    /// This is the read half of the migration seam:
    /// `dst.apply_dump(src.export_dump()?)` moves a live graph between any two
    /// engines.
    ///
    /// # Errors
    /// Propagates any [`crate::error::CoreError`] from the underlying store.
    fn export_dump(&self) -> Result<Dump>;

    /// Bulk-load a [`Dump`] into this engine **verbatim**, preserving every
    /// node/edge id (so edges stay connected) and clamping the id counters above
    /// every imported id. Nodes/edges already present byte-for-byte are skipped
    /// (idempotent re-import); an id that collides with *different* content, or
    /// an edge whose endpoint is missing, is an error.
    ///
    /// This is the write half of the migration seam. The counts in the returned
    /// [`ImportReport`] separate freshly-inserted from skipped rows.
    ///
    /// # Errors
    /// * [`crate::error::CoreError::NodeNotFound`] - an edge references an
    ///   endpoint that neither exists nor is supplied by the dump.
    /// * Other [`crate::error::CoreError`] variants - an id collision against
    ///   different content, or a backend failure.
    fn apply_dump(&self, dump: Dump) -> Result<ImportReport>;
}
