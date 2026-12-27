//! The neighbour lists of a graph's state, one table per direction.
//!
//! Every list is kept sorted by [`adj_sort_key`]. Without a store, every
//! list is held in an id-indexed table ([`DenseMap`]). With a neighbour
//! store ([`AdjStore`], a graph that keeps its relationships on disk), the
//! lists of the last compaction are read from the store, and the table
//! holds only the lists changed since: a list is copied in whole the first
//! time it changes. Cloning a table, as a snapshot or a transaction does,
//! shares the store and the chunks of the table.

use std::borrow::Cow;
use std::sync::Arc;

use crate::dense_map::DenseMap;

#[cfg(not(target_arch = "wasm32"))]
use crate::adj_store::{AdjStore, Way};

#[cfg(target_arch = "wasm32")]
use no_store::{AdjStore, Way};

/// No neighbour store without a file system: a type with no values.
#[cfg(target_arch = "wasm32")]
mod no_store {
    // Stands in for the store's types, which nothing builds here.
    #![allow(dead_code)]

    use super::AdjEntry;

    #[derive(Debug, Clone, Copy)]
    pub(crate) enum Way {
        Out,
        In,
    }

    #[derive(Debug)]
    pub(crate) enum AdjStore {}

    impl AdjStore {
        pub(crate) fn list(&self, _node: u64, _way: Way) -> Result<Option<Vec<AdjEntry>>, u64> {
            match *self {}
        }
        pub(crate) fn note_read_error(&self) {
            match *self {}
        }
        pub(crate) fn entries(&self, _way: Way) -> u64 {
            match *self {}
        }
    }
}

/// A denormalized adjacency entry: the incident edge, the node at its other
/// end, and that edge's kind interned to a `u32`. Storing the neighbour id and
/// kind inline is what lets a fan-out avoid a second map lookup per edge.
///
/// Packed to 4-byte alignment: 20 bytes instead of 24, in two lists per
/// edge. Fields are read by value, never by reference.
#[derive(Clone, Copy, Debug)]
#[repr(C, packed(4))]
pub(crate) struct AdjEntry {
    pub(crate) edge_id: u64,
    pub(crate) neighbor_id: u64,
    pub(crate) kind_id: u32,
}

const _: () = assert!(std::mem::size_of::<AdjEntry>() == 20);

/// The total order every adjacency list is kept in: interned kind first - so a
/// relationship-type filter is one contiguous run - then neighbour id, then
/// edge id as a stable tie-break. Maintaining this lets a kind-filtered fan-out
/// binary-search its run instead of scanning every incident edge.
pub(crate) fn adj_sort_key(e: &AdjEntry) -> (u32, u64, u64) {
    (e.kind_id, e.neighbor_id, e.edge_id)
}

/// Insert `entry` into a kind-sorted adjacency list at the position that keeps
/// [`adj_sort_key`] ordering. Degrees are small, so the `insert` shift is cheap.
pub(crate) fn insert_adj_sorted(v: &mut Vec<AdjEntry>, entry: AdjEntry) {
    let key = adj_sort_key(&entry);
    let pos = v.partition_point(|e| adj_sort_key(e) < key);
    v.insert(pos, entry);
}

/// The contiguous sub-slice of a kind-sorted adjacency list whose entries have
/// `kind_id == kind`, located by two binary searches (`O(log n)` to the run).
pub(crate) fn kind_run(v: &[AdjEntry], kind: u32) -> &[AdjEntry] {
    let start = v.partition_point(|e| e.kind_id < kind);
    let end = v.partition_point(|e| e.kind_id <= kind);
    &v[start..end]
}

/// The neighbour lists of one direction.
#[derive(Clone, Default)]
pub(crate) struct AdjTable {
    over: DenseMap<Vec<AdjEntry>>,
    /// The store the lists of the last compaction are read from, and which
    /// of a node's two lists this table is.
    base: Option<(Arc<AdjStore>, Way)>,
    /// A list was changed whose copy in the store could not be read: the
    /// table no longer holds all of it, and a compaction must not write it.
    lost: bool,
}

impl AdjTable {
    /// The lists of `way` in `store`, none changed since.
    #[cfg_attr(target_arch = "wasm32", allow(dead_code))] // no file system there
    pub(crate) fn with_base(store: Arc<AdjStore>, way: Way) -> Self {
        AdjTable {
            over: DenseMap::default(),
            base: Some((store, way)),
            lost: false,
        }
    }

    /// The list of `id` in the store; `Err` with the page number of a page
    /// that cannot be read.
    fn in_store(&self, id: u64) -> Result<Option<Vec<AdjEntry>>, u64> {
        match &self.base {
            Some((store, way)) => store.list(id, *way),
            None => Ok(None),
        }
    }

    /// The list of `id`, [`get`](Self::get) as a result: `Err` with the
    /// page number of a page of the store that cannot be read.
    pub(crate) fn try_get(&self, id: &u64) -> Result<Option<Cow<'_, [AdjEntry]>>, u64> {
        match self.over.get(id) {
            Some(list) => Ok(Some(Cow::Borrowed(list.as_slice()))),
            None => Ok(self.in_store(*id)?.map(Cow::Owned)),
        }
    }

    /// [`try_get`](Self::try_get) for a pass over every node: the store is
    /// read without the cache, its last page kept in `memo`.
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn try_get_in_pass(
        &self,
        id: &u64,
        memo: &mut crate::adj_store::PageMemo,
    ) -> Result<Option<Cow<'_, [AdjEntry]>>, u64> {
        match (self.over.get(id), &self.base) {
            (Some(list), _) => Ok(Some(Cow::Borrowed(list.as_slice()))),
            (None, Some((store, way))) => Ok(store.list_in_pass(*id, *way, memo)?.map(Cow::Owned)),
            (None, None) => Ok(None),
        }
    }

    /// The list of `id`. A list in a page of the store that cannot be read
    /// is missing (counted), as a record whose values cannot be read is.
    pub(crate) fn get(&self, id: &u64) -> Option<Cow<'_, [AdjEntry]>> {
        self.try_get(id).unwrap_or_else(|_| {
            if let Some((store, _)) = &self.base {
                store.note_read_error();
            }
            None
        })
    }

    /// Copy the list of `id` from the store into the table, if it is there
    /// and not yet copied.
    fn bring_in(&mut self, id: u64) {
        if self.base.is_none() || self.over.contains_key(&id) {
            return;
        }
        match self.in_store(id) {
            Ok(Some(list)) => {
                self.over.insert(id, list);
            }
            Ok(None) => {}
            Err(_) => {
                self.lost = true;
                if let Some((store, _)) = &self.base {
                    store.note_read_error();
                }
            }
        }
    }

    /// Whether a list changed whose copy in the store could not be read.
    #[cfg_attr(target_arch = "wasm32", allow(dead_code))] // no file system there
    pub(crate) fn lost(&self) -> bool {
        self.lost
    }

    /// The list of `id` to change, if it has one.
    pub(crate) fn get_mut(&mut self, id: &u64) -> Option<&mut Vec<AdjEntry>> {
        self.bring_in(*id);
        self.over.get_mut(id)
    }

    /// The list of `id` to change, empty if it has none.
    pub(crate) fn entry_or_default(&mut self, id: u64) -> &mut Vec<AdjEntry> {
        self.bring_in(id);
        self.over.entry_or_default(id)
    }

    /// Drop the list of `id`.
    pub(crate) fn remove(&mut self, id: &u64) {
        // A list the store holds is overridden by an empty one.
        match self.in_store(*id) {
            Ok(Some(_)) => {
                self.over.insert(*id, Vec::new());
            }
            Ok(None) => {
                self.over.remove(id);
            }
            Err(_) => {
                self.lost = true;
                self.over.insert(*id, Vec::new());
            }
        }
    }

    /// Change every list held in the table.
    #[cfg_attr(target_arch = "wasm32", allow(dead_code))] // no file system there
    pub(crate) fn for_each_mut(&mut self, f: impl FnMut(&mut Vec<AdjEntry>)) {
        self.over.for_each_mut(f);
    }

    /// The entries of every list. With a store, it reads the store's lists
    /// that the table overrides.
    pub(crate) fn rows(&self) -> u64 {
        let held: u64 = self.over.values().map(|v| v.len() as u64).sum();
        match &self.base {
            None => held,
            Some((store, way)) => {
                let replaced: u64 = self
                    .over
                    .keys()
                    .map(|id| match store.list(id, *way) {
                        Ok(Some(list)) => list.len() as u64,
                        _ => 0,
                    })
                    .sum();
                (store.entries(*way) + held).saturating_sub(replaced)
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.over.len()
    }

    #[cfg(test)]
    pub(crate) fn iter(&self) -> impl Iterator<Item = (u64, &Vec<AdjEntry>)> {
        self.over.iter()
    }

    #[cfg(test)]
    pub(crate) fn allocated_chunks(&self) -> usize {
        self.over.allocated_chunks()
    }
}
