//! In-memory BM25 full-text search over a
//! [`NativeGraph`], kept current from its change
//! feed.
//!
//! The graph engine keeps only the core graph (nodes, edges, adjacency);
//! secondary indexes live off it and stay current by **tailing the change-feed**
//! rather than coupling to the write path (see
//! [`NativeGraph::changes_since`](crate::native::NativeGraph::changes_since)).
//! [`NativeFtsIndex`] indexes each node's
//! title, body and string properties as character trigrams and ranks matches
//! with Okapi BM25 (`k1 = 1.2`, `b = 0.75`, IDF
//! `ln(1 + (N − df + 0.5) / (df + 0.5))`);
//! [`NativeFtsRelIndex`] does the same
//! for edges.
//!
//! # Usage
//!
//! Snapshot-then-tail: build the index, then
//! [`sync`](crate::native_fts::NativeFtsIndex::sync) periodically (or after each
//! batch of writes). `sync` applies every change
//! since the last cursor; if the feed was trimmed past the cursor it transparently
//! rebuilds from a fresh snapshot.
//!
//! ```
//! use drevo_core::native::NativeGraph;
//! use drevo_core::native_fts::NativeFtsIndex;
//! use drevo_core::engine::GraphEngine; // brings `create_node` into scope
//! use drevo_core::model::NewNode;
//!
//! # fn main() -> drevo_core::error::Result<()> {
//! let g = NativeGraph::new();
//! g.create_node(NewNode { kind: "doc".into(), title: "the quick brown fox".into(),
//!     body: String::new(), body_html: String::new(), properties: Default::default() })?;
//!
//! let mut fts = NativeFtsIndex::new();
//! fts.sync(&g);
//! let hits = fts.search("quick", 10);
//! assert_eq!(hits.len(), 1);
//! # Ok(())
//! # }
//! ```

use std::collections::HashMap;

use crate::engine::GraphEngine;
use crate::fts_store::{ChangedDoc, TrigramStore};
use crate::model::{Edge, Node, Properties};
use crate::native::{Change, NativeGraph, WalOp};
use crate::tokenizer;

/// Which documents a query selects.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FtsMatch {
    /// A document holding all of the query.
    #[default]
    All,
    /// A document holding any word of the query.
    Any,
}

/// A trigram BM25 full-text index maintained by tailing a [`NativeGraph`]'s
/// change-feed. See the module docs.
#[derive(Default)]
pub struct NativeFtsIndex {
    /// Every node's trigram frequencies and length, in memory or on disk.
    store: TrigramStore,
    /// The change-feed cursor this index has consumed up to.
    cursor: u64,
    /// A node carrying one of these labels is left out
    /// ([`without_labels`](Self::without_labels)).
    skipped_labels: Vec<String>,
}

impl NativeFtsIndex {
    /// Create an empty index positioned before any change.
    pub fn new() -> Self {
        Self::default()
    }

    /// Create an empty index that leaves out every node carrying one of
    /// `labels`, as its [`kind`](Node::kind) or as a
    /// [secondary label](crate::labels::secondary_labels).
    ///
    /// Such a node is never a hit and does not count towards the corpus
    /// statistics, so the other nodes rank exactly as if it were not in the
    /// graph. Use it to keep an application's bookkeeping records (job
    /// queues, audit trails) out of its search.
    ///
    /// ```
    /// # use drevo_core::engine::GraphEngine;
    /// # use drevo_core::model::{NewNode, Properties};
    /// # use drevo_core::native::NativeGraph;
    /// # use drevo_core::native_fts::NativeFtsIndex;
    /// # fn node(kind: &str, title: &str) -> NewNode {
    /// #     NewNode { kind: kind.into(), title: title.into(), body: String::new(),
    /// #               body_html: String::new(), properties: Properties::default() }
    /// # }
    /// let graph = NativeGraph::new();
    /// let recipe = graph.create_node(node("Recipe", "rye bread")).unwrap();
    /// graph.create_node(node("ImportJob", "import of rye bread")).unwrap();
    ///
    /// let mut fts = NativeFtsIndex::without_labels(["ImportJob"]);
    /// fts.sync(&graph);
    /// let hits = fts.search("rye", 10);
    /// assert_eq!(hits.len(), 1);
    /// assert_eq!(hits[0].0, recipe.id);
    /// ```
    pub fn without_labels<I, S>(labels: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        Self {
            skipped_labels: labels.into_iter().map(Into::into).collect(),
            ..Self::default()
        }
    }

    /// Keep the postings in a file at `path` instead of in memory (see
    /// [`NativeGraph::disk_index_path`]).
    ///
    /// # Errors
    ///
    /// When the file cannot be created.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn on_disk(mut self, path: impl Into<std::path::PathBuf>) -> std::io::Result<Self> {
        self.store = TrigramStore::on_disk(path.into())?;
        Ok(self)
    }

    /// Whether `node` carries a label this index leaves out.
    fn skips(&self, node: &Node) -> bool {
        !self.skipped_labels.is_empty()
            && (self.skipped_labels.contains(&node.kind)
                || crate::labels::secondary_labels(node)
                    .iter()
                    .any(|label| self.skipped_labels.contains(label)))
    }

    /// The change-feed cursor this index has consumed up to.
    pub fn cursor(&self) -> u64 {
        self.cursor
    }

    /// The number of nodes currently indexed.
    pub fn len(&self) -> usize {
        self.store.len()
    }

    /// Whether the index holds no documents.
    pub fn is_empty(&self) -> bool {
        self.store.len() == 0
    }

    /// The number of indexed documents (corpus `N`) - the IDF denominator for
    /// keyword extraction (`drevo.keywords`).
    pub fn doc_count(&self) -> u64 {
        self.store.len() as u64
    }

    /// Estimate a term's document frequency from its trigrams: the number of
    /// indexed docs containing **all** of them, as keyword extraction needs.
    /// An empty
    /// trigram set, or any trigram absent from the corpus, yields 0.
    pub fn trigram_df(&self, term_trigrams: &[String]) -> u64 {
        self.store.trigram_df(term_trigrams)
    }

    /// Bring the index up to date with `graph` by consuming its change-feed
    /// since the last [`cursor`](Self::cursor).
    ///
    /// If the feed was trimmed past this index's cursor (a `lagged` batch), the
    /// index is rebuilt from a fresh snapshot of every node - the standard
    /// re-snapshot recovery for a consumer that fell behind the retention window.
    pub fn sync(&mut self, graph: &NativeGraph) {
        let batch = graph.changes_since(self.cursor);
        if batch.lagged {
            // `batch.cursor` is the head before the rebuild's snapshot, which
            // holds every change up to it; a later change is replayed next.
            self.rebuild_from(graph);
            self.cursor = batch.cursor;
            return;
        }
        for op in batch.ops {
            match op {
                WalOp::UpsertNode(node) => self.index_node(&node),
                WalOp::DeleteNode(id) => self.remove_node(id),
                // Edges carry no full-text content; embeddings are a separate store.
                WalOp::UpsertEdge(_)
                | WalOp::DeleteEdge(_)
                | WalOp::SetEmbedding(..)
                | WalOp::DeleteEmbedding(_)
                // Two-phase commit records (#556) never reach the feed as
                // such: a commit publishes its expanded write set, and only
                // the open-time seed can carry an unresolved `Prepare`, which
                // is invisible state.
                | WalOp::Prepare { .. }
                | WalOp::CommitPrepared { .. }
                | WalOp::RollbackPrepared { .. } => {}
            }
        }
        self.cursor = batch.cursor;
    }

    /// Search for `query`, returning up to `limit` `(node_id, score)` pairs
    /// ranked by descending BM25 score.
    ///
    /// The query is trigram-tokenised the same way documents are, and each
    /// query trigram contributes its BM25 weight to every node whose text
    /// contains it - so a longer, more specific query concentrates score on the
    /// nodes that match the most of it.
    pub fn search(&self, query: &str, limit: usize) -> Vec<(u64, f32)> {
        self.store
            .rank(query, limit, FtsMatch::All, &HashMap::new())
    }

    /// [`search`](Self::search) as it will answer once `changes` are
    /// committed and indexed: the hits and scores a transaction sees for its
    /// own view, before it commits.
    ///
    /// `changes` are the nodes the transaction has created, updated or
    /// deleted so far ([`NativeGraph::tx_changes`]). A created or updated
    /// node is matched and ranked by its text in the transaction, a deleted
    /// node is left out, and the corpus statistics count each of them once,
    /// as they will after the commit. With no changes this is
    /// [`search`](Self::search).
    ///
    /// ```
    /// use drevo_core::engine::GraphEngine;
    /// use drevo_core::model::{NewNode, Properties};
    /// use drevo_core::native::NativeGraph;
    /// use drevo_core::native_fts::NativeFtsIndex;
    ///
    /// let note = |title: &str| NewNode {
    ///     kind: "note".to_string(),
    ///     title: title.to_string(),
    ///     body: String::new(),
    ///     body_html: String::new(),
    ///     properties: Properties::default(),
    /// };
    /// let g = NativeGraph::new();
    /// g.create_node(note("sourdough bread")).unwrap();
    /// let mut fts = NativeFtsIndex::new();
    /// fts.sync(&g);
    ///
    /// let tx = g.tx_begin();
    /// let rye = g.tx_engine(tx).unwrap().create_node(note("rye bread")).unwrap();
    /// // The index holds committed nodes only …
    /// assert_eq!(fts.search("rye", 10), vec![]);
    /// // … and the transaction's changes complete it.
    /// let changes = g.tx_changes(tx).unwrap();
    /// let hits = fts.search_with_changes("rye", 10, &changes.nodes);
    /// assert_eq!(hits.len(), 1);
    /// assert_eq!(hits[0].0, rye.id);
    /// ```
    pub fn search_with_changes(
        &self,
        query: &str,
        limit: usize,
        changes: &[Change<Node>],
    ) -> Vec<(u64, f32)> {
        let changed = changed_docs(changes, |n| n.id, |n| !self.skips(n), Self::node_trigrams);
        self.store.rank(query, limit, FtsMatch::All, &changed)
    }

    /// [`search`](Self::search) with the choice of which nodes match:
    /// [`FtsMatch::All`] is `search`; [`FtsMatch::Any`] takes a node holding
    /// any word of `query` and ranks it by the BM25 weight of the words it
    /// holds, so the node sharing more, and rarer, words comes first. Use
    /// it for a natural-language question, which no node holds in full.
    ///
    /// A word counts when the node holds every trigram of it; a word of
    /// fewer than three characters has none and is ignored.
    ///
    /// ```
    /// # use drevo_core::engine::GraphEngine;
    /// # use drevo_core::model::{NewNode, Properties};
    /// # use drevo_core::native::NativeGraph;
    /// # use drevo_core::native_fts::{FtsMatch, NativeFtsIndex};
    /// # fn chapter(title: &str) -> NewNode {
    /// #     NewNode { kind: "Chapter".into(), title: title.into(), body: String::new(),
    /// #               body_html: String::new(), properties: Properties::default() }
    /// # }
    /// let graph = NativeGraph::new();
    /// let storm = graph
    ///     .create_node(chapter("The lighthouse keeper watched the storm"))
    ///     .unwrap();
    /// graph.create_node(chapter("Prices at the harbour market")).unwrap();
    /// let mut fts = NativeFtsIndex::new();
    /// fts.sync(&graph);
    ///
    /// let question = "who watched the storm from the lighthouse";
    /// assert!(fts.search(question, 5).is_empty());
    /// let hits = fts.search_matching(question, 5, FtsMatch::Any);
    /// assert_eq!(hits[0].0, storm.id);
    /// ```
    pub fn search_matching(&self, query: &str, limit: usize, mode: FtsMatch) -> Vec<(u64, f32)> {
        self.store.rank(query, limit, mode, &HashMap::new())
    }

    /// [`search_with_changes`](Self::search_with_changes) with the choice of
    /// which nodes match, as in [`search_matching`](Self::search_matching).
    pub fn search_matching_with_changes(
        &self,
        query: &str,
        limit: usize,
        mode: FtsMatch,
        changes: &[Change<Node>],
    ) -> Vec<(u64, f32)> {
        let changed = changed_docs(changes, |n| n.id, |n| !self.skips(n), Self::node_trigrams);
        self.store.rank(query, limit, mode, &changed)
    }

    // ----- maintenance -------------------------------------------------------

    /// Discard everything and re-index every node in `graph`.
    fn rebuild_from(&mut self, graph: &NativeGraph) {
        self.store.emptied();
        if let Ok(nodes) = graph.all_nodes() {
            for node in &nodes {
                self.index_node(node);
            }
        }
    }

    /// The full-text fields of a node: title, body, and every string property
    /// value.
    fn node_trigrams(node: &Node) -> Vec<String> {
        let mut fields: Vec<&str> = vec![node.title.as_str(), node.body.as_str()];
        for value in node.properties.values() {
            if let Some(s) = value.as_str() {
                fields.push(s);
            }
        }
        tokenizer::extract_raw_trigrams_fields(&fields)
    }

    /// Insert or replace a node's postings (create and update both route here).
    fn index_node(&mut self, node: &Node) {
        if self.skips(node) {
            self.store.remove(node.id);
            return;
        }
        let trigrams = Self::node_trigrams(node);
        self.store.insert(node.id, term_frequencies(&trigrams));
    }

    /// Remove a node's postings, if present.
    fn remove_node(&mut self, id: u64) {
        self.store.remove(id);
    }
}

/// A trigram BM25 full-text index over **relationships**, maintained by tailing
/// a [`NativeGraph`]'s change-feed. The edge companion of [`NativeFtsIndex`]:
/// an edge's
/// full-text document is its **string property values** (and the string
/// elements of any array-valued property), so `fts.searchRelationships` can be
/// answered on the native engine. Edges carry no title/body, so - unlike nodes -
/// only properties contribute.
#[derive(Default)]
pub struct NativeFtsRelIndex {
    /// Every relationship's trigram frequencies and length, in memory or
    /// on disk.
    store: TrigramStore,
    /// The change-feed cursor this index has consumed up to.
    cursor: u64,
}

impl NativeFtsRelIndex {
    /// Create an empty index positioned before any change.
    pub fn new() -> Self {
        Self::default()
    }

    /// Keep the postings in a file at `path` instead of in memory (see
    /// [`NativeGraph::disk_index_path`]).
    ///
    /// # Errors
    ///
    /// When the file cannot be created.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn on_disk(mut self, path: impl Into<std::path::PathBuf>) -> std::io::Result<Self> {
        self.store = TrigramStore::on_disk(path.into())?;
        Ok(self)
    }

    /// The change-feed cursor this index has consumed up to.
    pub fn cursor(&self) -> u64 {
        self.cursor
    }

    /// The number of relationships currently indexed.
    pub fn len(&self) -> usize {
        self.store.len()
    }

    /// Whether the index holds no relationships.
    pub fn is_empty(&self) -> bool {
        self.store.len() == 0
    }

    /// Bring the index up to date with `graph` by consuming its change-feed
    /// since the last [`cursor`](Self::cursor); re-snapshots on a lagged batch,
    /// exactly like [`NativeFtsIndex::sync`].
    pub fn sync(&mut self, graph: &NativeGraph) {
        let batch = graph.changes_since(self.cursor);
        if batch.lagged {
            // `batch.cursor` is the head before the rebuild's snapshot, which
            // holds every change up to it; a later change is replayed next.
            self.rebuild_from(graph);
            self.cursor = batch.cursor;
            return;
        }
        for op in batch.ops {
            match op {
                WalOp::UpsertEdge(edge) => self.index_edge(&edge),
                WalOp::DeleteEdge(id) => self.remove_edge(id),
                // Nodes and embeddings are indexed elsewhere.
                WalOp::UpsertNode(_)
                | WalOp::DeleteNode(_)
                | WalOp::SetEmbedding(..)
                | WalOp::DeleteEmbedding(_)
                // Two-phase commit records (#556) never reach the feed as
                // such: a commit publishes its expanded write set, and only
                // the open-time seed can carry an unresolved `Prepare`, which
                // is invisible state.
                | WalOp::Prepare { .. }
                | WalOp::CommitPrepared { .. }
                | WalOp::RollbackPrepared { .. } => {}
            }
        }
        self.cursor = batch.cursor;
    }

    /// Search for `query`, returning up to `limit` `(edge_id, score)` pairs
    /// ranked by descending BM25 score. Identical ranking to
    /// [`NativeFtsIndex::search`], over the edge corpus.
    pub fn search(&self, query: &str, limit: usize) -> Vec<(u64, f32)> {
        self.store
            .rank(query, limit, FtsMatch::All, &HashMap::new())
    }

    /// [`search`](Self::search) as it will answer once `changes` are
    /// committed and indexed - the relationship twin of
    /// [`NativeFtsIndex::search_with_changes`]. `changes` are the
    /// relationships the transaction has created, updated or deleted so far
    /// ([`NativeGraph::tx_changes`]), those removed with a deleted node
    /// included.
    pub fn search_with_changes(
        &self,
        query: &str,
        limit: usize,
        changes: &[Change<Edge>],
    ) -> Vec<(u64, f32)> {
        let changed = changed_docs(changes, |e| e.id, |_| true, Self::edge_trigrams);
        self.store.rank(query, limit, FtsMatch::All, &changed)
    }

    /// [`search`](Self::search) with the choice of which relationships
    /// match, as in [`NativeFtsIndex::search_matching`].
    pub fn search_matching(&self, query: &str, limit: usize, mode: FtsMatch) -> Vec<(u64, f32)> {
        self.store.rank(query, limit, mode, &HashMap::new())
    }

    /// [`search_with_changes`](Self::search_with_changes) with the choice of
    /// which relationships match, as in
    /// [`NativeFtsIndex::search_matching`].
    pub fn search_matching_with_changes(
        &self,
        query: &str,
        limit: usize,
        mode: FtsMatch,
        changes: &[Change<Edge>],
    ) -> Vec<(u64, f32)> {
        let changed = changed_docs(changes, |e| e.id, |_| true, Self::edge_trigrams);
        self.store.rank(query, limit, mode, &changed)
    }

    // ----- maintenance -------------------------------------------------------

    /// Discard everything and re-index every edge in `graph`.
    fn rebuild_from(&mut self, graph: &NativeGraph) {
        self.store.emptied();
        if let Ok(edges) = graph.all_edges() {
            for edge in &edges {
                self.index_edge(edge);
            }
        }
    }

    /// The full-text fields of an edge: its string property values and the
    /// string elements of any array-valued property, in key order. Edges have
    /// no title/body.
    fn edge_trigrams(edge: &Edge) -> Vec<String> {
        let text = collect_edge_property_text(&edge.properties);
        let fields: Vec<&str> = text.iter().map(String::as_str).collect();
        tokenizer::extract_raw_trigrams_fields(&fields)
    }

    /// Insert or replace an edge's postings (create and update both route here).
    fn index_edge(&mut self, edge: &Edge) {
        let trigrams = Self::edge_trigrams(edge);
        self.store.insert(edge.id, term_frequencies(&trigrams));
    }

    /// Remove an edge's postings, if present.
    fn remove_edge(&mut self, id: u64) {
        self.store.remove(id);
    }
}

/// Each trigram's number of occurrences in a document, and the document's
/// length (every occurrence counted).
fn term_frequencies(trigrams: &[String]) -> (HashMap<String, u32>, u32) {
    let mut freqs: HashMap<String, u32> = HashMap::new();
    for t in trigrams {
        *freqs.entry(t.clone()).or_insert(0) += 1;
    }
    (freqs, trigrams.len() as u32)
}

/// The documents of the records in `changes`, by record id.
fn changed_docs<T>(
    changes: &[Change<T>],
    id: impl Fn(&T) -> u64,
    indexed: impl Fn(&T) -> bool,
    trigrams: impl Fn(&T) -> Vec<String>,
) -> HashMap<u64, ChangedDoc> {
    let mut changed = HashMap::with_capacity(changes.len());
    for change in changes {
        match (&change.after, &change.before) {
            (Some(record), _) if indexed(record) => {
                changed.insert(id(record), Some(term_frequencies(&trigrams(record))));
            }
            // A record the index leaves out is, to a search, a deleted one.
            (Some(record), _) => {
                changed.insert(id(record), None);
            }
            (None, Some(record)) => {
                changed.insert(id(record), None);
            }
            (None, None) => {}
        }
    }
    changed
}

/// Gather an edge's full-text source strings: string property values plus the
/// string elements of array-valued properties, in sorted-key order, so the
/// same edge always yields the same document.
fn collect_edge_property_text(properties: &Properties) -> Vec<String> {
    // Keys come in sorted order.
    let mut out = Vec::new();
    for key in properties.keys() {
        match properties.get(key) {
            Some(serde_json::Value::String(s)) => out.push(s.clone()),
            Some(serde_json::Value::Array(items)) => {
                for item in items {
                    if let serde_json::Value::String(s) = item {
                        out.push(s.clone());
                    }
                }
            }
            _ => {}
        }
    }
    out
}

#[cfg(test)]
mod rel_tests {
    use super::NativeFtsRelIndex;
    use crate::engine::GraphEngine;
    use crate::model::{NewEdge, NewNode, Properties};
    use crate::native::NativeGraph;

    fn node(g: &NativeGraph, title: &str) -> u64 {
        g.create_node(NewNode {
            kind: "n".into(),
            title: title.into(),
            body: String::new(),
            body_html: String::new(),
            properties: Properties::default(),
        })
        .expect("node")
        .id
    }

    fn edge(g: &NativeGraph, from: u64, to: u64, note: &str) -> u64 {
        let mut props = std::collections::HashMap::new();
        props.insert("note".to_string(), serde_json::Value::String(note.into()));
        g.create_edge(NewEdge {
            from_id: from,
            to_id: to,
            kind: "MENTIONS".into(),
            weight: 1.0,
            properties: Properties::from(props),
        })
        .expect("edge")
        .id
    }

    #[test]
    fn indexes_edge_string_properties_and_ranks_by_bm25() {
        let g = NativeGraph::new();
        let a = node(&g, "a");
        let b = node(&g, "b");
        let zebra = edge(&g, a, b, "the quick brown zebra");
        let _dog = edge(&g, a, b, "a lazy dog sleeps");

        let mut fts = NativeFtsRelIndex::new();
        fts.sync(&g);
        assert_eq!(fts.len(), 2, "both edges indexed");

        let hits = fts.search("zebra", 10);
        assert_eq!(hits.len(), 1, "only the zebra edge matches");
        assert_eq!(hits[0].0, zebra);
        assert!(hits[0].1 > 0.0, "positive BM25 score");
    }

    #[test]
    fn edges_carry_no_title_or_body_only_properties() {
        // The edge kind ("MENTIONS") is NOT full-text; a query for it finds
        // nothing, matching the KV edge index (properties only).
        let g = NativeGraph::new();
        let a = node(&g, "a");
        let b = node(&g, "b");
        edge(&g, a, b, "hello world");

        let mut fts = NativeFtsRelIndex::new();
        fts.sync(&g);
        assert!(fts.search("mentions", 10).is_empty(), "kind is not indexed");
        assert_eq!(fts.search("hello", 10).len(), 1, "property text is indexed");
    }

    #[test]
    fn a_deleted_edge_leaves_the_index() {
        let g = NativeGraph::new();
        let a = node(&g, "a");
        let b = node(&g, "b");
        let e = edge(&g, a, b, "unique zebra");

        let mut fts = NativeFtsRelIndex::new();
        fts.sync(&g);
        assert_eq!(fts.search("zebra", 10).len(), 1);

        GraphEngine::delete_edge(&g, e).expect("delete");
        fts.sync(&g);
        assert!(fts.search("zebra", 10).is_empty(), "removed after delete");
    }
}

#[cfg(test)]
mod freed_capacity_tests {
    //! An index whose records are deleted gives the room they took back: a
    //! map keeps its peak capacity when entries are removed, so without this
    //! an index stays as large as the most it ever held.
    use super::{NativeFtsIndex, NativeFtsRelIndex};
    use crate::engine::GraphEngine;
    use crate::model::{NewEdge, NewNode, Properties};
    use crate::native::NativeGraph;

    const N: u64 = 4_000;

    fn nodes(g: &NativeGraph) -> Vec<u64> {
        (0..N)
            .map(|i| {
                g.create_node(NewNode {
                    kind: "n".into(),
                    title: format!("stop number {i}"),
                    body: String::new(),
                    body_html: String::new(),
                    properties: Properties::default(),
                })
                .expect("node")
                .id
            })
            .collect()
    }

    #[test]
    fn deleting_every_node_gives_the_node_index_its_room_back() {
        let g = NativeGraph::new();
        let ids = nodes(&g);
        let mut fts = NativeFtsIndex::new();
        fts.sync(&g);
        assert_eq!(fts.len(), ids.len());
        g.delete_nodes(&ids).expect("delete");
        fts.sync(&g);
        assert!(fts.is_empty());
        assert!(
            fts.store.room().0 < 64 && fts.store.room().1 < 64,
            "docs keep room for {} and doc_len for {} nodes",
            fts.store.room().0,
            fts.store.room().1
        );
    }

    #[test]
    fn deleting_every_relationship_gives_the_relationship_index_its_room_back() {
        let g = NativeGraph::new();
        let ids = nodes(&g);
        let edges: Vec<u64> = ids
            .windows(2)
            .enumerate()
            .map(|(i, w)| {
                let mut props = Properties::default();
                if i % 2 == 0 {
                    props.insert("note", serde_json::Value::String(format!("hop {i}")));
                }
                g.create_edge(NewEdge {
                    from_id: w[0],
                    to_id: w[1],
                    kind: "HOP".into(),
                    weight: 1.0,
                    properties: props,
                })
                .expect("edge")
                .id
            })
            .collect();
        let mut fts = NativeFtsRelIndex::new();
        fts.sync(&g);
        assert_eq!(fts.len(), edges.len());
        for id in edges {
            g.delete_edge(id).expect("delete");
        }
        fts.sync(&g);
        assert!(fts.is_empty());
        assert!(
            fts.store.room().0 < 64 && fts.store.room().1 < 64,
            "docs keep room for {} and doc_len for {} relationships",
            fts.store.room().0,
            fts.store.room().1
        );
    }

    #[test]
    fn a_rebuild_after_the_feed_moved_on_gives_the_room_back() {
        // A batch larger than the change feed keeps makes the index rebuild
        // from the graph instead of replaying the deletes.
        let g = NativeGraph::new();
        let ids = nodes(&g);
        let edges: Vec<u64> = ids
            .windows(2)
            .map(|w| {
                g.create_edge(NewEdge {
                    from_id: w[0],
                    to_id: w[1],
                    kind: "HOP".into(),
                    weight: 1.0,
                    properties: Properties::default(),
                })
                .expect("edge")
                .id
            })
            .collect();
        let mut by_node = NativeFtsIndex::new();
        let mut by_rel = NativeFtsRelIndex::new();
        by_node.sync(&g);
        by_rel.sync(&g);
        assert_eq!(by_rel.len(), edges.len());
        g.delete_nodes(&ids).expect("delete");
        g.trim_before(g.change_head());
        by_node.sync(&g);
        by_rel.sync(&g);
        assert!(by_node.is_empty() && by_rel.is_empty());
        assert!(
            by_node.store.room().0 < 64 && by_rel.store.room().0 < 64,
            "after the rebuild docs keep room for {} nodes and {} relationships",
            by_node.store.room().0,
            by_rel.store.room().0
        );
    }

    #[test]
    fn a_shrunk_index_still_finds_what_is_left() {
        let g = NativeGraph::new();
        let ids = nodes(&g);
        let mut fts = NativeFtsIndex::new();
        fts.sync(&g);
        g.delete_nodes(&ids[..ids.len() - 3]).expect("delete");
        fts.sync(&g);
        assert_eq!(fts.len(), 3);
        let hits = fts.search("number 3998", 10);
        assert_eq!(hits.first().map(|h| h.0), Some(ids[3998]));
    }
}
