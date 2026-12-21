//! An in-memory **property-value** index over a
//! [`NativeGraph`], kept current from its change
//! feed.
//!
//! Maps every indexable `(property key, property value)` pair a node carries to
//! the ids that hold it, so a Cypher equality pattern such as
//! `MATCH (n {status: "open"})` resolves through an `O(matches)` lookup instead
//! of an `O(N)` full-node scan. Numeric values are additionally kept in ordered
//! maps so an inequality (`WHERE n.age > 30`) range-scans through `range_ids`
//! rather than scanning every node.
//! Like the full-text and secondary-label indexes, it lives off the core graph
//! and stays current by **tailing the change-feed** (see
//! [`NativeGraph::changes_since`](crate::native::NativeGraph::changes_since)).
//!
//! # Which values are indexed
//!
//! Only **strings, booleans, and integers** are indexed, and only those are
//! looked up. This is deliberate: the executor turns a pattern value back into
//! JSON to probe the index, and that round-trip is byte-exact only for these
//! types. Restricting both the index and the probe to them guarantees the index
//! is a true **superset** of the matches (never a false negative) - floats,
//! lists, maps, and null fall back to the full scan, and the executor's exact
//! per-candidate check runs regardless. The reserved `_labels` property is
//! skipped (the [`NativeLabelIndex`](crate::native_label_index::NativeLabelIndex)
//! owns it).
//!
//! # Usage
//!
//! Snapshot-then-tail: build the index, then
//! [`sync`](crate::native_property_index::NativePropertyIndex::sync) after each
//! batch of writes; a feed trimmed past the cursor triggers a transparent
//! rebuild.
//!
//! ```
//! use drevo_core::native::NativeGraph;
//! use drevo_core::native_property_index::NativePropertyIndex;
//! use drevo_core::engine::GraphEngine; // brings `create_node` into scope
//! use drevo_core::model::{NewNode, Properties};
//! use std::collections::HashMap;
//!
//! # fn main() -> drevo_core::error::Result<()> {
//! let g = NativeGraph::new();
//! let props = Properties::from(HashMap::from([(
//!     "status".to_string(),
//!     serde_json::json!("open"),
//! )]));
//! let n = g.create_node(NewNode { kind: "task".into(), title: "t".into(),
//!     body: String::new(), body_html: String::new(), properties: props })?;
//!
//! let mut idx = NativePropertyIndex::new();
//! idx.sync(&g);
//! assert_eq!(idx.node_ids("status", &serde_json::json!("open")), vec![n.id]);
//! assert!(idx.node_ids("status", &serde_json::json!("closed")).is_empty());
//! # Ok(())
//! # }
//! ```

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;

use crate::id_set::IdSet;
use crate::map_room::shrink_if_sparse;
use std::ops::Bound;

use serde_json::Value as JsonValue;

use crate::model::Node;

/// What a packed list of numbers indexes as: a list, which blocks range
/// scans on its property like any other list.
static BLOCKED_LIST: JsonValue = JsonValue::Array(Vec::new());
use crate::native::{NativeGraph, WalOp};
use crate::value_encoding::encode_value;

/// Reserved property key holding a node's secondary Cypher labels - owned by the
/// [`NativeLabelIndex`](crate::native_label_index::NativeLabelIndex), so this
/// index skips it.
const SECONDARY_LABELS_KEY: &str = "_labels";

/// Whether `value` is one of the types this index stores and can be probed for
/// with a byte-exact round-trip (string, bool, or an `i64` integer).
///
/// The executor uses this to decide which inline pattern properties may narrow
/// candidates through the index: a non-indexable value (float, list, map, null)
/// must be skipped rather than looked up, since its empty posting would wrongly
/// drop real matches instead of falling through to the exact per-candidate
/// check.
pub fn is_indexable(value: &JsonValue) -> bool {
    match value {
        JsonValue::String(_) | JsonValue::Bool(_) => true,
        JsonValue::Number(n) => n.is_i64(),
        _ => false,
    }
}

/// A total-order wrapper over `f64` so floats can key an ordered map. Ordering is
/// `f64::total_cmp` (which is a total order and puts `-0.0 < 0.0`); equality is
/// defined by that same order so `Ord`/`Eq` stay consistent. Only finite values
/// are ever stored.
#[derive(Clone, Copy)]
struct TotalF64(f64);

impl PartialEq for TotalF64 {
    fn eq(&self, other: &Self) -> bool {
        self.0.total_cmp(&other.0) == Ordering::Equal
    }
}
impl Eq for TotalF64 {}
impl PartialOrd for TotalF64 {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for TotalF64 {
    fn cmp(&self, other: &Self) -> Ordering {
        self.0.total_cmp(&other.0)
    }
}

/// A range (inequality) comparison operator for
/// [`NativePropertyIndex::range_ids`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RangeOp {
    /// `>`.
    Gt,
    /// `>=`.
    Ge,
    /// `<`.
    Lt,
    /// `<=`.
    Le,
}

/// One value a node was indexed under, kept so it can be removed later: the
/// forward index. A string or boolean keeps its encoded bytes, shared with
/// the posting they key; a number keeps itself, from which its posting is
/// found again.
///
/// A string, boolean, list or map blocks range scans on its key: ordering a
/// number against one is a type error in drevo. `null` is not indexed and
/// does not block: `null <op> n` is `null` (the row filters out) rather than
/// an error, so leaving it out never diverges.
#[derive(Clone)]
enum Indexed {
    /// A string or boolean: an equality posting, and it blocks range scans.
    Exact(Arc<[u8]>),
    /// An integer: served for equality and ranges by the integer map.
    Int(i64),
    /// A float: served for ranges by the float map.
    Float(TotalF64),
    /// A list or map: only blocks range scans on its key.
    Blocked,
}

/// A property-value index maintained by tailing a [`NativeGraph`]'s change-feed.
/// See the module docs.
///
/// Each value a node holds is kept once in a posting and once in the node's
/// forward entry, under an interned key number; an integer is looked up for
/// equality in the same ordered map that serves its ranges.
#[derive(Default)]
pub struct NativePropertyIndex {
    /// Property key → its number in the maps below.
    key_ids: HashMap<String, u32>,
    /// `key → (encoded string / bool value → ids carrying it, ascending)`.
    postings: HashMap<u32, HashMap<Arc<[u8]>, IdSet>>,
    /// node id → the `(key, value)` entries it was indexed under (the forward
    /// index, so a node can be removed or re-indexed cheaply).
    docs: HashMap<u64, Box<[(u32, Indexed)]>>,
    /// How many nodes in `docs` hold a value an equality lookup can find (a
    /// string, boolean or integer): [`len`](Self::len).
    findable: usize,
    /// `key → (integer value → ids)`, ordered, for range scans and equality
    /// lookups over integer property values.
    numeric_int: HashMap<u32, BTreeMap<i64, IdSet>>,
    /// `key → (float value → ids)`, ordered, for range scans over floating-point
    /// property values.
    numeric_float: HashMap<u32, BTreeMap<TotalF64, IdSet>>,
    /// `key → count of nodes holding a **non-numeric, non-null** value` there
    /// (string / bool / list / map). A range scan is refused for any such key:
    /// in drevo, ordering a number against one of those raises a type error, and
    /// serving the range from the numeric maps would silently *exclude* the
    /// offending node instead - turning an error into a wrong success. Only a
    /// purely numeric (plus optionally null) key is range-served.
    range_blocked: HashMap<u32, u64>,
    /// The change-feed cursor this index has consumed up to.
    cursor: u64,
}

impl NativePropertyIndex {
    /// Create an empty index positioned before any change.
    pub fn new() -> Self {
        Self::default()
    }

    /// The change-feed cursor this index has consumed up to.
    pub fn cursor(&self) -> u64 {
        self.cursor
    }

    /// The number of nodes that carry at least one indexable property.
    pub fn len(&self) -> usize {
        self.findable
    }

    /// Whether no node carries an indexable property.
    pub fn is_empty(&self) -> bool {
        self.findable == 0
    }

    /// Node ids whose `key` property equals `value`, ascending. Empty when none
    /// match or when `value` is not an indexable type (the caller then falls
    /// back to a full scan, so this can only ever be a superset gap the exact
    /// per-candidate check would close anyway).
    pub fn node_ids(&self, key: &str, value: &JsonValue) -> Vec<u64> {
        if !is_indexable(value) {
            return Vec::new();
        }
        let Some(key) = self.key_ids.get(key) else {
            return Vec::new();
        };
        let ids = match value.as_i64() {
            Some(i) => self.numeric_int.get(key).and_then(|map| map.get(&i)),
            None => {
                let Ok(bytes) = encode_value(value) else {
                    return Vec::new();
                };
                self.postings
                    .get(key)
                    .and_then(|by_val| by_val.get(bytes.as_slice()))
            }
        };
        ids.map(|ids| ids.iter().copied().collect())
            .unwrap_or_default()
    }

    /// Node ids whose `key` property satisfies `value OP bound` for a **numeric**
    /// `bound`, as a *superset* of the real matches (the caller's exact check
    /// trims false positives). Returns `None` when `bound` is not a number - a
    /// numeric range never matches a non-numeric property (Cypher compares them
    /// as `null`), and a string/other bound is simply not served here, so the
    /// caller falls back to a full scan.
    ///
    /// Both the integer and float ordered maps are scanned and unioned, so every
    /// numeric value of `key` is covered regardless of how it was stored. Integer
    /// bounds probe the integer map exactly and widen the float map by one; float
    /// bounds probe the float map exactly and widen the integer map to the
    /// enclosing integers. All widening is outward, so the result can only ever
    /// be a superset.
    pub fn range_ids(&self, key: &str, op: RangeOp, bound: &JsonValue) -> Option<BTreeSet<u64>> {
        let (int_bound, float_bound) = numeric_bound(bound)?;

        // A key that also holds a non-numeric value cannot be range-served
        // without diverging from drevo's type-error semantics (see the field
        // docs) - leave the whole predicate to the exact filter.
        let Some(key) = self.key_ids.get(key) else {
            return Some(BTreeSet::new());
        };
        if self.range_blocked.get(key).copied().unwrap_or(0) > 0 {
            return None;
        }

        let mut out = BTreeSet::new();
        if let Some(map) = self.numeric_int.get(key) {
            for (_, ids) in map.range(int_map_bounds(int_bound, float_bound, op)) {
                out.extend(ids.iter().copied());
            }
        }
        if let Some(map) = self.numeric_float.get(key) {
            for (_, ids) in map.range(float_map_bounds(int_bound, float_bound, op)) {
                out.extend(ids.iter().copied());
            }
        }
        Some(out)
    }

    /// Node ids whose `key` property satisfies both `value LOWER_OP lower` and
    /// `value UPPER_OP upper`, in one bounded scan.
    ///
    /// The answer is the intersection of [`range_ids`](Self::range_ids) for
    /// each bound, with the same superset rules and the same `None` cases,
    /// but it is read from the part of the ordered maps between the two
    /// bounds only, so its cost follows the values in the range. `lower`
    /// takes `Gt` or `Ge` and `upper` `Lt` or `Le`; other operators are
    /// answered by intersecting the two one-sided scans.
    ///
    /// ```
    /// # use drevo_core::engine::GraphEngine;
    /// # use drevo_core::model::{NewNode, Properties};
    /// # use drevo_core::native::NativeGraph;
    /// use drevo_core::native_property_index::{NativePropertyIndex, RangeOp};
    /// use serde_json::json;
    ///
    /// let g = NativeGraph::new();
    /// for age in [17, 25, 31, 44] {
    ///     let mut properties = Properties::default();
    ///     properties.insert("age", json!(age));
    ///     g.create_node(NewNode { kind: "User".into(), title: String::new(), body: String::new(),
    ///         body_html: String::new(), properties }).unwrap();
    /// }
    /// let mut index = NativePropertyIndex::new();
    /// index.sync(&g);
    /// // 18 <= age < 40
    /// let ids = index
    ///     .range_ids_between("age", (RangeOp::Ge, &json!(18)), (RangeOp::Lt, &json!(40)))
    ///     .unwrap();
    /// assert_eq!(ids.len(), 2);
    /// ```
    pub fn range_ids_between(
        &self,
        key: &str,
        lower: (RangeOp, &JsonValue),
        upper: (RangeOp, &JsonValue),
    ) -> Option<BTreeSet<u64>> {
        let ((lower_op, lower), (upper_op, upper)) = (lower, upper);
        if !matches!(lower_op, RangeOp::Gt | RangeOp::Ge)
            || !matches!(upper_op, RangeOp::Lt | RangeOp::Le)
        {
            let a = self.range_ids(key, lower_op, lower)?;
            let b = self.range_ids(key, upper_op, upper)?;
            return Some(a.intersection(&b).copied().collect());
        }
        let (lo_int, lo_float) = numeric_bound(lower)?;
        let (hi_int, hi_float) = numeric_bound(upper)?;
        let Some(key) = self.key_ids.get(key) else {
            return Some(BTreeSet::new());
        };
        if self.range_blocked.get(key).copied().unwrap_or(0) > 0 {
            return None;
        }

        let mut out = BTreeSet::new();
        if let Some(map) = self.numeric_int.get(key) {
            let (start, _) = int_map_bounds(lo_int, lo_float, lower_op);
            let (_, end) = int_map_bounds(hi_int, hi_float, upper_op);
            if let Some(range) = nonempty_range(start, end) {
                for (_, ids) in map.range(range) {
                    out.extend(ids.iter().copied());
                }
            }
        }
        if let Some(map) = self.numeric_float.get(key) {
            let (start, _) = float_map_bounds(lo_int, lo_float, lower_op);
            let (_, end) = float_map_bounds(hi_int, hi_float, upper_op);
            if let Some(range) = nonempty_range(start, end) {
                for (_, ids) in map.range(range) {
                    out.extend(ids.iter().copied());
                }
            }
        }
        Some(out)
    }

    /// Bring the index up to date with `graph` by consuming its change-feed
    /// since the last [`cursor`](Self::cursor). A feed trimmed past the cursor
    /// (a `lagged` batch) triggers a rebuild from a fresh snapshot.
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
                // Edge properties are not indexed here; embeddings are a separate store.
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

    // ----- maintenance -------------------------------------------------------

    /// Discard everything and re-index every node in `graph`.
    fn rebuild_from(&mut self, graph: &NativeGraph) {
        self.clear();
        graph.for_each_node(|node| self.index_node(node));
    }

    /// Insert or replace a node's property postings - exact (string / bool /
    /// integer) and ordered numeric (integer / float) - so it can be found by an
    /// equality lookup or a range scan. A node with no such property is untracked.
    fn index_node(&mut self, node: &Node) {
        self.remove_node(node.id);
        // The executor surfaces the model `title` / `body` fields as ordinary
        // Cypher properties (aliases, overridden by an explicit properties
        // entry of the same name). Index the *effective* property set the same
        // way, or `MATCH (n {title: ...})` through this index would wrongly
        // drop every node whose title lives only in the model field - a false
        // negative, which the superset contract forbids.
        let title_alias = (!node.title.is_empty() && !node.properties.contains_key("title"))
            .then(|| JsonValue::String(node.title.clone()));
        let body_alias = (!node.body.is_empty() && !node.properties.contains_key("body"))
            .then(|| JsonValue::String(node.body.clone()));
        let entries = title_alias
            .as_ref()
            .map(|v| ("title".to_string(), v))
            .into_iter()
            .chain(body_alias.as_ref().map(|v| ("body".to_string(), v)))
            .chain(
                node.properties
                    .iter_ref()
                    .filter(|(k, _)| *k != SECONDARY_LABELS_KEY)
                    // A list is never indexed: any list blocks the same.
                    .map(|(k, v)| (k.to_string(), v.as_json().unwrap_or(&BLOCKED_LIST))),
            );
        self.insert_entries(node.id, entries);
    }

    /// Discard every posting, ready for a rebuild.
    pub(crate) fn clear(&mut self) {
        // Fresh maps, not `clear()`: a cleared map keeps its old room.
        *self = NativePropertyIndex {
            cursor: self.cursor,
            ..NativePropertyIndex::default()
        };
    }

    /// Index `(key, value)` pairs for node `id`, which must currently have no
    /// postings (call [`remove_node`](Self::remove_node) first). Shared with
    /// [`NativePathIndex`](crate::native_path_index::NativePathIndex), whose
    /// keys are encoded property paths.
    pub(crate) fn insert_entries<'v>(
        &mut self,
        id: u64,
        entries: impl IntoIterator<Item = (String, &'v JsonValue)>,
    ) {
        let mut indexed: Vec<(u32, Indexed)> = Vec::new();
        for (key, value) in entries {
            let entry = match value {
                JsonValue::String(_) | JsonValue::Bool(_) => match encode_value(value) {
                    Ok(bytes) => Indexed::Exact(bytes.into()),
                    Err(_) => Indexed::Blocked,
                },
                JsonValue::Number(n) => match (n.as_i64(), n.as_f64()) {
                    (Some(i), _) => Indexed::Int(i),
                    (None, Some(f)) if f.is_finite() => Indexed::Float(TotalF64(f)),
                    _ => continue,
                },
                JsonValue::Array(_) | JsonValue::Object(_) => Indexed::Blocked,
                JsonValue::Null => continue,
            };
            let key = self.key_id(&key);
            match &entry {
                Indexed::Exact(bytes) => {
                    let by_val = self.postings.entry(key).or_default();
                    // One copy of the bytes, shared by every node holding them.
                    let bytes = match by_val.get_key_value(&**bytes) {
                        Some((shared, _)) => Arc::clone(shared),
                        None => Arc::clone(bytes),
                    };
                    by_val.entry(Arc::clone(&bytes)).or_default().insert(id);
                    *self.range_blocked.entry(key).or_default() += 1;
                    indexed.push((key, Indexed::Exact(bytes)));
                    continue;
                }
                Indexed::Int(i) => {
                    self.numeric_int
                        .entry(key)
                        .or_default()
                        .entry(*i)
                        .or_default()
                        .insert(id);
                }
                Indexed::Float(f) => {
                    self.numeric_float
                        .entry(key)
                        .or_default()
                        .entry(*f)
                        .or_default()
                        .insert(id);
                }
                Indexed::Blocked => *self.range_blocked.entry(key).or_default() += 1,
            }
            indexed.push((key, entry));
        }
        if indexed.is_empty() {
            return;
        }
        if indexed
            .iter()
            .any(|(_, e)| matches!(e, Indexed::Exact(_) | Indexed::Int(_)))
        {
            self.findable += 1;
        }
        self.docs.insert(id, indexed.into_boxed_slice());
    }

    /// The number of `key` in the maps, given it the first time.
    fn key_id(&mut self, key: &str) -> u32 {
        if let Some(&n) = self.key_ids.get(key) {
            return n;
        }
        let n = u32::try_from(self.key_ids.len()).unwrap_or(u32::MAX);
        self.key_ids.insert(key.to_string(), n);
        n
    }

    /// Remove a node's postings (exact and numeric), dropping any bucket / map
    /// entry that empties.
    pub(crate) fn remove_node(&mut self, id: u64) {
        let Some(entries) = self.docs.remove(&id) else {
            return;
        };
        if entries
            .iter()
            .any(|(_, e)| matches!(e, Indexed::Exact(_) | Indexed::Int(_)))
        {
            self.findable -= 1;
        }
        for (key, entry) in entries.iter() {
            match entry {
                Indexed::Exact(bytes) => {
                    if let Some(by_val) = self.postings.get_mut(key) {
                        if let Some(ids) = by_val.get_mut(&**bytes) {
                            ids.remove(&id);
                            if ids.is_empty() {
                                by_val.remove(&**bytes);
                                shrink_if_sparse(by_val);
                            }
                        }
                        if by_val.is_empty() {
                            self.postings.remove(key);
                        }
                    }
                    unblock(&mut self.range_blocked, *key);
                }
                Indexed::Int(i) => remove_from_ordered(&mut self.numeric_int, *key, i, id),
                Indexed::Float(f) => remove_from_ordered(&mut self.numeric_float, *key, f, id),
                Indexed::Blocked => unblock(&mut self.range_blocked, *key),
            }
        }
        shrink_if_sparse(&mut self.docs);
    }
}

/// One fewer node blocks range scans on `key`.
fn unblock(range_blocked: &mut HashMap<u32, u64>, key: u32) {
    if let Some(count) = range_blocked.get_mut(&key) {
        *count -= 1;
        if *count == 0 {
            range_blocked.remove(&key);
        }
    }
}

/// Remove `id` from `maps[key][value]`, dropping the value entry and then the
/// key's map when they empty.
fn remove_from_ordered<K: Ord>(
    maps: &mut HashMap<u32, BTreeMap<K, IdSet>>,
    key: u32,
    value: &K,
    id: u64,
) {
    if let Some(map) = maps.get_mut(&key) {
        if let Some(ids) = map.get_mut(value) {
            ids.remove(&id);
            if ids.is_empty() {
                map.remove(value);
            }
        }
        if map.is_empty() {
            maps.remove(&key);
        }
    }
}

/// A numeric range bound: the integer when it is one, and its value as a
/// float; `None` for anything else, a non-finite float included.
fn numeric_bound(bound: &JsonValue) -> Option<(Option<i64>, f64)> {
    let JsonValue::Number(n) = bound else {
        return None;
    };
    if let Some(i) = n.as_i64() {
        return Some((Some(i), i as f64));
    }
    let f = n.as_f64()?;
    f.is_finite().then_some((None, f))
}

/// `(start, end)` as a range [`BTreeMap::range`] accepts, or `None` when it
/// holds no key: the start above the end, or both on one key with an
/// excluded end (`range` panics on the first and on two excluded ends).
fn nonempty_range<K: Ord>(start: Bound<K>, end: Bound<K>) -> Option<(Bound<K>, Bound<K>)> {
    let nonempty = match (&start, &end) {
        (Bound::Included(a) | Bound::Excluded(a), Bound::Included(b) | Bound::Excluded(b)) => {
            a < b || (a == b && matches!((&start, &end), (Bound::Included(_), Bound::Included(_))))
        }
        _ => true,
    };
    nonempty.then_some((start, end))
}

/// Bounds selecting the integer map keys that satisfy `OP bound`. An integer
/// bound is exact; a float bound widens outward to the enclosing integers
/// (`floor` for a lower bound, `ceil` for an upper) so the result is a superset.
fn int_map_bounds(
    int_bound: Option<i64>,
    float_bound: f64,
    op: RangeOp,
) -> (Bound<i64>, Bound<i64>) {
    match int_bound {
        Some(i) => match op {
            RangeOp::Gt => (Bound::Excluded(i), Bound::Unbounded),
            RangeOp::Ge => (Bound::Included(i), Bound::Unbounded),
            RangeOp::Lt => (Bound::Unbounded, Bound::Excluded(i)),
            RangeOp::Le => (Bound::Unbounded, Bound::Included(i)),
        },
        None => match op {
            // `i > f` / `i >= f`: any integer ≥ floor(f) is a safe superset.
            RangeOp::Gt | RangeOp::Ge => (
                Bound::Included(float_bound.floor() as i64),
                Bound::Unbounded,
            ),
            // `i < f` / `i <= f`: any integer ≤ ceil(f) is a safe superset.
            RangeOp::Lt | RangeOp::Le => {
                (Bound::Unbounded, Bound::Included(float_bound.ceil() as i64))
            }
        },
    }
}

/// Bounds selecting the float map keys that satisfy `OP bound`. A float bound is
/// exact; an integer bound widens outward by one whole unit (`i-1` for a lower
/// bound, `i+1` for an upper) so lossy `i as f64` rounding can never drop a match.
fn float_map_bounds(
    int_bound: Option<i64>,
    float_bound: f64,
    op: RangeOp,
) -> (Bound<TotalF64>, Bound<TotalF64>) {
    match int_bound {
        Some(i) => match op {
            RangeOp::Gt | RangeOp::Ge => (
                Bound::Included(TotalF64(i.saturating_sub(1) as f64)),
                Bound::Unbounded,
            ),
            RangeOp::Lt | RangeOp::Le => (
                Bound::Unbounded,
                Bound::Included(TotalF64(i.saturating_add(1) as f64)),
            ),
        },
        None => {
            let b = TotalF64(float_bound);
            match op {
                RangeOp::Gt => (Bound::Excluded(b), Bound::Unbounded),
                RangeOp::Ge => (Bound::Included(b), Bound::Unbounded),
                RangeOp::Lt => (Bound::Unbounded, Bound::Excluded(b)),
                RangeOp::Le => (Bound::Unbounded, Bound::Included(b)),
            }
        }
    }
}

#[cfg(test)]
mod alias_tests {
    use super::*;
    use crate::engine::GraphEngine;
    use crate::model::{NewNode, Properties};

    fn node(title: &str, body: &str, props: Properties) -> NativeGraph {
        let g = NativeGraph::new();
        g.create_node(NewNode {
            kind: "doc".into(),
            title: title.into(),
            body: body.into(),
            body_html: String::new(),
            properties: props,
        })
        .expect("create");
        g
    }

    fn synced(g: &NativeGraph) -> NativePropertyIndex {
        let mut idx = NativePropertyIndex::new();
        idx.sync(g);
        idx
    }

    #[test]
    fn model_title_and_body_are_indexed_as_alias_properties() {
        // The executor surfaces `title` / `body` as ordinary Cypher
        // properties, so `MATCH (n {title: 'ada'})` probes the index under
        // the "title" key - the model fields must be indexed there or the
        // probe returns a false negative (found by the differential corpus).
        let g = node("ada", "hello", Properties::default());
        let idx = synced(&g);
        assert_eq!(idx.node_ids("title", &serde_json::json!("ada")), vec![1]);
        assert_eq!(idx.node_ids("body", &serde_json::json!("hello")), vec![1]);
        assert!(idx.node_ids("title", &serde_json::json!("bob")).is_empty());
    }

    #[test]
    fn an_explicit_title_property_overrides_the_model_alias() {
        // `node_to_value` lets an explicit properties entry shadow the model
        // field; the index must agree on which value wins.
        let props = Properties::from(std::collections::HashMap::from([(
            "title".to_string(),
            serde_json::json!("shadow"),
        )]));
        let g = node("model-title", "", props);
        let idx = synced(&g);
        assert_eq!(idx.node_ids("title", &serde_json::json!("shadow")), vec![1]);
        assert!(idx
            .node_ids("title", &serde_json::json!("model-title"))
            .is_empty());
    }

    #[test]
    fn empty_model_fields_are_not_indexed() {
        // node_to_value omits empty title/body from the property map, so the
        // index must not create postings for them either.
        let g = node("", "", Properties::default());
        let idx = synced(&g);
        assert!(idx.node_ids("title", &serde_json::json!("")).is_empty());
        assert!(idx.node_ids("body", &serde_json::json!("")).is_empty());
    }

    #[test]
    fn title_update_moves_the_alias_posting() {
        use crate::model::NodePatch;
        let g = node("before", "", Properties::default());
        g.update_node(
            1,
            NodePatch {
                title: Some("after".into()),
                ..Default::default()
            },
        )
        .expect("update");
        let idx = synced(&g);
        assert_eq!(idx.node_ids("title", &serde_json::json!("after")), vec![1]);
        assert!(idx
            .node_ids("title", &serde_json::json!("before"))
            .is_empty());
    }
}

#[cfg(test)]
mod freed_capacity_tests {
    //! An index whose nodes are deleted gives the room they took back: a map
    //! keeps its peak capacity when entries are removed.
    use super::*;
    use crate::engine::GraphEngine;
    use crate::model::{NewNode, Properties};

    #[test]
    fn deleting_every_node_gives_the_property_index_its_room_back() {
        let g = NativeGraph::new();
        let ids: Vec<u64> = (0..4_000i64)
            .map(|i| {
                let mut props = Properties::default();
                props.insert("stop", JsonValue::from(i));
                props.insert("name", JsonValue::from(format!("stop {i}")));
                g.create_node(NewNode {
                    kind: "Stop".into(),
                    title: String::new(),
                    body: String::new(),
                    body_html: String::new(),
                    properties: props,
                })
                .expect("node")
                .id
            })
            .collect();
        let mut idx = NativePropertyIndex::new();
        idx.sync(&g);
        assert_eq!(idx.len(), ids.len());
        g.delete_nodes(&ids[..ids.len() - 1]).expect("delete");
        idx.sync(&g);
        assert_eq!(idx.len(), 1);
        assert_eq!(
            idx.node_ids("stop", &JsonValue::from(3_999)),
            vec![ids[3_999]]
        );
        assert!(
            idx.docs.capacity() < 64,
            "docs keep room for {} nodes",
            idx.docs.capacity()
        );
    }

    #[test]
    fn a_rebuild_after_the_feed_moved_on_gives_the_room_back() {
        let g = NativeGraph::new();
        let ids: Vec<u64> = (0..4_000i64)
            .map(|i| {
                let mut props = Properties::default();
                props.insert("stop", JsonValue::from(i));
                g.create_node(NewNode {
                    kind: "Stop".into(),
                    title: String::new(),
                    body: String::new(),
                    body_html: String::new(),
                    properties: props,
                })
                .expect("node")
                .id
            })
            .collect();
        let mut idx = NativePropertyIndex::new();
        idx.sync(&g);
        g.delete_nodes(&ids).expect("delete");
        g.trim_before(g.change_head());
        idx.sync(&g);
        assert!(idx.is_empty());
        assert!(
            idx.docs.capacity() < 64,
            "after the rebuild docs keep room for {} nodes",
            idx.docs.capacity()
        );
    }
}
