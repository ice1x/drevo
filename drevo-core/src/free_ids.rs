//! Ids handed out again on request: the free ids a vacuum leaves
//! ([`crate::native::NativeGraph::vacuum_ids`]).
//!
//! A graph hands out each id once unless told otherwise: a vacuum
//! takes the ids of deleted records below the last id handed out, keeps them
//! as ranges, and new records take them lowest first before any new id. Each
//! vacuum raises the graph's id epoch, so an application that keeps ids
//! outside the graph can tell an id from before the vacuum.
//!
//! A store with a log keeps its free ids and epoch in `<log>.ids`, written
//! durably by the vacuum and by every compaction. The log stays the source
//! of truth: opening a store drops from its free ids every id the log
//! mentions, so an id taken after the file was written, and freed again
//! before the next one, is not handed out a second time.

use std::collections::BTreeMap;

/// The ids a graph hands out again, lowest first, and its id epoch.
///
/// ```
/// use drevo_core::engine::GraphEngine;
/// use drevo_core::model::{NewNode, Properties};
/// use drevo_core::native::NativeGraph;
///
/// let g = NativeGraph::new();
/// g.set_tombstone_retention(Some(std::time::Duration::ZERO));
/// let task = |title: &str| NewNode {
///     kind: "Task".into(),
///     title: title.into(),
///     body: String::new(),
///     body_html: String::new(),
///     properties: Properties::new(),
/// };
/// let first = g.create_node(task("triage")).unwrap().id;
/// g.create_node(task("deploy")).unwrap();
/// g.delete_node(first).unwrap();
/// let freed = g.vacuum_ids().unwrap();
/// assert_eq!((freed.node_ids, freed.epoch), (1, 1));
/// assert_eq!(g.create_node(task("rollback")).unwrap().id, first);
/// ```
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct ReusableIds {
    /// Node ids that new nodes take before any new one.
    pub node_ids: u64,
    /// Relationship ids that new relationships take before any new one.
    pub relationship_ids: u64,
    /// How many vacuums the graph has run: an id kept from an earlier epoch
    /// may name another record now.
    pub epoch: u64,
}

/// Why a vacuum did not run.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum VacuumError {
    /// Transactions are open: one may hold an id it took and has not
    /// written, or see a record about to be deleted. Retry when they end.
    #[error(
        "{0} transaction(s) are open; the ids of deleted records are reused only when none is"
    )]
    TransactionsOpen(usize),
    /// Transactions are prepared and wait for their coordinator.
    #[error("prepared transactions are pending: {0:?}; resolve them first")]
    PreparedTransactionPending(Vec<String>),
    /// The graph is open for reading only.
    #[error("the graph is open for reading only")]
    ReadOnly,
    /// The graph could not be compacted or its free ids written.
    #[error(transparent)]
    Core(#[from] crate::error::CoreError),
}

/// Ids kept as ranges, `start → end` (end not included), none touching.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct IdRanges(BTreeMap<u64, u64>);

impl IdRanges {
    /// The ids of `ids`, ascending, as ranges.
    pub(crate) fn from_sorted(ids: impl IntoIterator<Item = u64>) -> Self {
        let mut ranges = BTreeMap::new();
        let mut open: Option<(u64, u64)> = None;
        for id in ids {
            match &mut open {
                Some((_, end)) if *end == id => *end += 1,
                _ => {
                    if let Some((s, e)) = open.take() {
                        ranges.insert(s, e);
                    }
                    open = Some((id, id + 1));
                }
            }
        }
        if let Some((s, e)) = open {
            ranges.insert(s, e);
        }
        IdRanges(ranges)
    }

    /// How many ids.
    pub(crate) fn count(&self) -> u64 {
        self.0.iter().map(|(s, e)| e - s).sum()
    }

    /// Take the lowest id.
    pub(crate) fn pop_first(&mut self) -> Option<u64> {
        let (start, end) = self.0.pop_first()?;
        if start + 1 < end {
            self.0.insert(start + 1, end);
        }
        Some(start)
    }

    /// Drop `id`, if it is one.
    pub(crate) fn remove(&mut self, id: u64) {
        let Some((&start, &end)) = self.0.range(..=id).next_back() else {
            return;
        };
        if id >= end {
            return;
        }
        self.0.remove(&start);
        if start < id {
            self.0.insert(start, id);
        }
        if id + 1 < end {
            self.0.insert(id + 1, end);
        }
    }

    #[cfg_attr(target_arch = "wasm32", allow(dead_code))] // no file there
    fn pairs(&self) -> Vec<[u64; 2]> {
        self.0.iter().map(|(s, e)| [*s, *e]).collect()
    }

    #[cfg_attr(target_arch = "wasm32", allow(dead_code))] // no file there
    fn from_pairs(pairs: &[[u64; 2]]) -> Option<Self> {
        let mut ranges = BTreeMap::new();
        let mut last_end = 0;
        for &[s, e] in pairs {
            // Ascending, not touching, not empty, never id 0.
            if s == 0 || s >= e || s <= last_end {
                return None;
            }
            ranges.insert(s, e);
            last_end = e;
        }
        Some(IdRanges(ranges))
    }
}

/// The free ids of a graph and its id epoch.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct FreeIds {
    pub(crate) nodes: IdRanges,
    pub(crate) edges: IdRanges,
    pub(crate) epoch: u64,
}

/// What `<log>.ids` holds.
#[derive(serde::Serialize, serde::Deserialize)]
#[cfg_attr(target_arch = "wasm32", allow(dead_code))] // no file there
struct IdsFile {
    epoch: u64,
    nodes: Vec<[u64; 2]>,
    relationships: Vec<[u64; 2]>,
}

impl FreeIds {
    /// What a caller is told.
    pub(crate) fn report(&self) -> ReusableIds {
        ReusableIds {
            node_ids: self.nodes.count(),
            relationship_ids: self.edges.count(),
            epoch: self.epoch,
        }
    }

    /// Whether there is anything to keep: a graph that never vacuumed has
    /// no file.
    #[cfg_attr(target_arch = "wasm32", allow(dead_code))] // no file there
    pub(crate) fn is_blank(&self) -> bool {
        self.epoch == 0 && self.nodes.0.is_empty() && self.edges.0.is_empty()
    }

    /// The file's contents.
    #[cfg_attr(target_arch = "wasm32", allow(dead_code))] // no file there
    pub(crate) fn to_bytes(&self) -> Vec<u8> {
        let file = IdsFile {
            epoch: self.epoch,
            nodes: self.nodes.pairs(),
            relationships: self.edges.pairs(),
        };
        serde_json::to_vec(&file).unwrap_or_default()
    }

    /// The free ids `bytes` hold, or `None` when they do not read as such.
    #[cfg_attr(target_arch = "wasm32", allow(dead_code))] // no file there
    pub(crate) fn from_bytes(bytes: &[u8]) -> Option<Self> {
        let file: IdsFile = serde_json::from_slice(bytes).ok()?;
        Some(FreeIds {
            nodes: IdRanges::from_pairs(&file.nodes)?,
            edges: IdRanges::from_pairs(&file.relationships)?,
            epoch: file.epoch,
        })
    }
}

/// The sidecar name.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) const SIDECAR: &str = "ids";

/// The free ids kept at `path`, blank when there is no file.
///
/// # Errors
/// A file that cannot be read, decrypted or parsed: opening on without it
/// could hand an id out twice or lower the epoch.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn load(
    path: &std::path::Path,
    key: Option<&crate::wal_format::SealKey>,
) -> std::io::Result<FreeIds> {
    match crate::sealed_file::read(path, key, crate::sealed_file::FREE_IDS)? {
        None => Ok(FreeIds::default()),
        Some(bytes) => FreeIds::from_bytes(&bytes).ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("{}: not a file of free ids", path.display()),
            )
        }),
    }
}

/// Write `free` to `path` durably: a temporary file made durable, renamed
/// over the old one, and the directory made durable. A blank `free` removes
/// the file.
///
/// # Errors
/// A write, sync or rename failure.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn store(
    path: &std::path::Path,
    key: Option<&crate::wal_format::SealKey>,
    free: &FreeIds,
) -> std::io::Result<()> {
    use std::io::Write;
    if free.is_blank() {
        return match std::fs::remove_file(path) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        };
    }
    let data = crate::sealed_file::encode(key, crate::sealed_file::FREE_IDS, &free.to_bytes())?;
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".tmp");
    let tmp = std::path::PathBuf::from(tmp);
    {
        let mut file = std::fs::File::create(&tmp)?;
        file.write_all(&data)?;
        file.sync_all()?;
    }
    std::fs::rename(&tmp, path)?;
    if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
        // Not every platform opens a directory to sync it.
        if let Ok(dir) = std::fs::File::open(dir) {
            let _ = dir.sync_all();
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ranges_hand_out_the_lowest_id_and_drop_any() {
        let mut r = IdRanges::from_sorted([2, 3, 4, 7, 9, 10]);
        assert_eq!(r.count(), 6);
        r.remove(3);
        r.remove(8);
        r.remove(10);
        assert_eq!(r.pairs(), [[2, 3], [4, 5], [7, 8], [9, 10]]);
        assert_eq!(r.pop_first(), Some(2));
        assert_eq!(r.pop_first(), Some(4));
        assert_eq!(r.count(), 2);
    }

    #[test]
    fn free_ids_read_back_and_bad_ones_do_not() {
        let free = FreeIds {
            nodes: IdRanges::from_sorted([3, 4]),
            edges: IdRanges::from_sorted([2, 3, 4, 7]),
            epoch: 2,
        };
        assert_eq!(FreeIds::from_bytes(&free.to_bytes()), Some(free));
        for bad in [
            &br#"{"epoch":1,"nodes":[[4,3]],"relationships":[]}"#[..],
            br#"{"epoch":1,"nodes":[[0,3]],"relationships":[]}"#,
            br#"{"epoch":1,"nodes":[[2,5],[5,6]],"relationships":[]}"#,
            b"{not json",
        ] {
            assert_eq!(FreeIds::from_bytes(bad), None);
        }
    }
}
