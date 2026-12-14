//! The relationships of a graph's state: id → record.
//!
//! Without a store, every record is held in an id-indexed table
//! ([`DenseMap`]). With a relationship store ([`RelStore`], a graph that
//! keeps its relationships on disk), the records of the last compaction are
//! read from the store, and the table holds only what was written since:
//! a record created or changed, or the mark of a record deleted. Cloning
//! the table, as a snapshot or a transaction does, shares the store and the
//! chunks of the table.

use std::sync::Arc;

use crate::dense_map::DenseMap;
use crate::disk_values::Rec;
use crate::model::Edge;

#[cfg(not(target_arch = "wasm32"))]
use crate::rel_store::{Lookup, RelStore};

#[cfg(target_arch = "wasm32")]
use no_store::{Lookup, RelStore};

/// No relationship store without a file system: a type with no values.
#[cfg(target_arch = "wasm32")]
mod no_store {
    // Stands in for the store's types, which nothing builds here.
    #![allow(dead_code)]

    use crate::disk_values::Rec;
    use crate::model::Edge;

    pub(crate) enum Lookup {
        Found(Record),
        Absent,
        Unreadable,
    }

    pub(crate) enum Record {}

    #[derive(Debug)]
    pub(crate) enum RelStore {}

    impl RelStore {
        pub(crate) fn get(&self, _id: u64) -> Lookup {
            match *self {}
        }
        pub(crate) fn rec(&self, r: &Record) -> Rec<Edge> {
            match *r {}
        }
        pub(crate) fn edges(&self) -> u64 {
            match *self {}
        }
        pub(crate) fn note_read_error(&self) {
            match *self {}
        }
        pub(crate) fn scan(&self) -> std::iter::Empty<Result<(u64, Record), u64>> {
            match *self {}
        }
    }
}

/// What the table holds for an id.
#[derive(Clone)]
pub(crate) enum Slot {
    Live(Rec<Edge>),
    /// Deleted since the store was written.
    Gone,
}

/// The relationships of a graph's state.
#[derive(Clone, Default)]
pub(crate) struct EdgeTable {
    over: DenseMap<Slot>,
    base: Option<Arc<RelStore>>,
    /// Live relationships.
    len: usize,
    /// Live relationships read from the store, not the table.
    in_base: usize,
}

impl EdgeTable {
    /// The relationships of `store`, nothing written since.
    #[cfg_attr(target_arch = "wasm32", allow(dead_code))] // no file system there
    pub(crate) fn with_base(store: Arc<RelStore>) -> Self {
        let n = usize::try_from(store.edges()).unwrap_or(usize::MAX);
        EdgeTable {
            over: DenseMap::default(),
            base: Some(store),
            len: n,
            in_base: n,
        }
    }

    /// The store the relationships of the last compaction are read from.
    #[cfg_attr(target_arch = "wasm32", allow(dead_code))] // no file system there
    pub(crate) fn base(&self) -> Option<&Arc<RelStore>> {
        self.base.as_ref()
    }

    pub(crate) fn len(&self) -> usize {
        self.len
    }

    /// The record of `id` in the store, whether or not the table overrides
    /// it.
    fn in_store(&self, id: u64) -> Option<Rec<Edge>> {
        let base = self.base.as_ref()?;
        match base.get(id) {
            Lookup::Found(r) => Some(base.rec(&r)),
            Lookup::Absent => None,
            // Counted by the cache; read as missing, as a record whose
            // values cannot be read is.
            Lookup::Unreadable => None,
        }
    }

    pub(crate) fn get(&self, id: &u64) -> Option<Rec<Edge>> {
        match self.over.get(id) {
            Some(Slot::Live(rec)) => Some(rec.clone()),
            Some(Slot::Gone) => None,
            None => self.in_store(*id),
        }
    }

    pub(crate) fn contains_key(&self, id: &u64) -> bool {
        match self.over.get(id) {
            Some(Slot::Live(_)) => true,
            Some(Slot::Gone) => false,
            None => self.in_store(*id).is_some(),
        }
    }

    /// Keep `rec` as the record of `id`, new or replacing the one there.
    pub(crate) fn insert(&mut self, id: u64, rec: Rec<Edge>) {
        match self.over.get(&id) {
            Some(Slot::Live(_)) => {}
            Some(Slot::Gone) => self.len += 1,
            None => {
                if self.in_store(id).is_some() {
                    self.in_base -= 1;
                } else {
                    self.len += 1;
                }
            }
        }
        self.over.insert(id, Slot::Live(rec));
    }

    /// Take out the record of `id`.
    pub(crate) fn remove(&mut self, id: &u64) -> Option<Rec<Edge>> {
        let in_store = self.in_store(*id);
        let old = match self.over.get(id) {
            Some(Slot::Live(rec)) => rec.clone(),
            Some(Slot::Gone) => return None,
            None => {
                let rec = in_store.clone()?;
                self.in_base -= 1;
                rec
            }
        };
        if in_store.is_some() {
            self.over.insert(*id, Slot::Gone);
        } else {
            self.over.remove(id);
        }
        self.len -= 1;
        Some(old)
    }

    /// Every `(id, record)`, ascending by id for ids in the table's vector
    /// (see [`DenseMap`]); with a store, every id ascending. Records whose
    /// page in the store cannot be read are left out (counted).
    pub(crate) fn iter(&self) -> impl Iterator<Item = (u64, Rec<Edge>)> + '_ {
        self.try_iter().filter_map(|r| match r {
            Ok(r) => Some(r),
            Err(_) => {
                if let Some(base) = &self.base {
                    base.note_read_error();
                }
                None
            }
        })
    }

    /// [`iter`](Self::iter), giving `Err` with the page number for a page
    /// of the store that cannot be read.
    pub(crate) fn try_iter(&self) -> Merge<'_> {
        match &self.base {
            None => Merge::Table(Box::new(self.over.iter())),
            Some(base) => {
                let mut over: Vec<(u64, &Slot)> = self.over.iter().collect();
                over.sort_unstable_by_key(|(id, _)| *id);
                Merge::Store {
                    store: base,
                    base: (Box::new(base.scan()) as StoreScan<'_>).peekable(),
                    over: over.into_iter().peekable(),
                }
            }
        }
    }

    pub(crate) fn keys(&self) -> impl Iterator<Item = u64> + '_ {
        self.iter().map(|(id, _)| id)
    }

    pub(crate) fn values(&self) -> impl Iterator<Item = Rec<Edge>> + '_ {
        self.iter().map(|(_, rec)| rec)
    }

    /// The relationships kept on disk: in the store, or in the log after it.
    #[cfg_attr(target_arch = "wasm32", allow(dead_code))] // no file system there
    pub(crate) fn on_disk(&self) -> usize {
        let written = self
            .over
            .values()
            .filter(|s| matches!(s, Slot::Live(Rec::Disk(..))))
            .count();
        self.in_base + written
    }

    #[cfg(test)]
    pub(crate) fn allocated_chunks(&self) -> usize {
        self.over.allocated_chunks()
    }
}

#[cfg(not(target_arch = "wasm32"))]
type StoreRecord = crate::rel_store::RelRecord;
#[cfg(target_arch = "wasm32")]
type StoreRecord = no_store::Record;

type StoreScan<'a> = Box<dyn Iterator<Item = Result<(u64, StoreRecord), u64>> + 'a>;

/// [`EdgeTable::try_iter`].
pub(crate) enum Merge<'a> {
    Table(Box<dyn Iterator<Item = (u64, &'a Slot)> + 'a>),
    Store {
        store: &'a RelStore,
        base: std::iter::Peekable<StoreScan<'a>>,
        over: std::iter::Peekable<std::vec::IntoIter<(u64, &'a Slot)>>,
    },
}

impl Iterator for Merge<'_> {
    type Item = Result<(u64, Rec<Edge>), u64>;

    fn next(&mut self) -> Option<Self::Item> {
        match self {
            Merge::Table(it) => loop {
                match it.next()? {
                    (id, Slot::Live(rec)) => return Some(Ok((id, rec.clone()))),
                    (_, Slot::Gone) => {}
                }
            },
            Merge::Store { store, base, over } => loop {
                let next_base = match base.peek() {
                    Some(Err(n)) => {
                        let n = *n;
                        base.next();
                        return Some(Err(n));
                    }
                    Some(Ok((id, _))) => Some(*id),
                    None => None,
                };
                let from_base = match (next_base, over.peek().map(|(id, _)| *id)) {
                    (None, None) => return None,
                    (Some(_), None) => true,
                    (None, Some(_)) => false,
                    (Some(b), Some(o)) => {
                        // The table overrides the store's record of an id.
                        if b == o {
                            base.next();
                        }
                        b < o
                    }
                };
                if from_base {
                    if let Some(Ok((id, r))) = base.next() {
                        return Some(Ok((id, store.rec(&r))));
                    }
                } else if let Some((id, Slot::Live(rec))) = over.next() {
                    return Some(Ok((id, rec.clone())));
                }
            },
        }
    }
}
