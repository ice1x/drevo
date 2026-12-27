//! The neighbour store a compaction leaves next to a store's log
//! (`<log>.adj`), for a graph that keeps its relationships on disk
//! ([`crate::native::Relationships::Disk`]).
//!
//! For each node, its outgoing list then its incoming list, in the order the
//! graph keeps them ([`crate::adjacency::adj_sort_key`]): 20-byte entries
//! (the relationship, the node at its other end, its kind) packed one after
//! another in pages. An index of 16-byte records addressed by node id says
//! where a node's lists start and how long each is, so reading the lists of
//! a node reads its index page and the pages its lists are in, usually one.
//! Every page ends with a SHA-256 of its contents; a page never written stays
//! a hole. Page 0 is the head: the length and fingerprint of the compacted
//! log, the nodes, the relationships, the last node id and the size of the
//! index.
//!
//! The file is written once, by a compaction, and never changed, as the
//! relationship store ([`crate::rel_store`]) is.

use std::io::{Seek, SeekFrom, Write};
use std::path::Path;
use std::sync::{Arc, Weak};

use sha2::{Digest, Sha256};

use crate::adjacency::AdjEntry;
use crate::disk_values::{read_exact_at, DiskValues};
use crate::rel_store::{page_checks, seal_page, PAGE, SUM_AT};

/// The sidecar name.
pub(crate) const SIDECAR: &str = "adj";

const MAGIC: &[u8; 8] = b"DRVADJS1";

/// The layout this code writes and reads.
const VERSION: u32 = 1;

/// The bytes of an entry, and the entries in a page.
const ENTRY: usize = 20;
const ENTRIES: u64 = (SUM_AT / ENTRY) as u64;

/// The bytes of an index record, and the records in a page.
const INDEX: usize = 16;
const INDEXES: u64 = (SUM_AT / INDEX) as u64;

const _: () = assert!(ENTRIES as usize * ENTRY == SUM_AT && INDEXES as usize * INDEX == SUM_AT);

/// The largest file a store may grow to: node ids far beyond the nodes in
/// use would leave an index of holes as large as their range.
const MAX_FILE: u64 = 1 << 40;

/// Which of a node's two lists.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Way {
    /// The relationships it starts.
    Out,
    /// The relationships it ends.
    In,
}

fn u64_at(b: &[u8], at: usize) -> u64 {
    let mut x = [0u8; 8];
    x.copy_from_slice(&b[at..at + 8]);
    u64::from_le_bytes(x)
}

fn u32_at(b: &[u8], at: usize) -> u32 {
    let mut x = [0u8; 4];
    x.copy_from_slice(&b[at..at + 4]);
    u32::from_le_bytes(x)
}

fn encode_entry(e: &AdjEntry, out: &mut [u8]) {
    let (edge, neighbor, kind) = (e.edge_id, e.neighbor_id, e.kind_id);
    out[0..8].copy_from_slice(&edge.to_le_bytes());
    out[8..16].copy_from_slice(&neighbor.to_le_bytes());
    out[16..20].copy_from_slice(&kind.to_le_bytes());
}

fn decode_entry(b: &[u8]) -> AdjEntry {
    AdjEntry {
        edge_id: u64_at(b, 0),
        neighbor_id: u64_at(b, 8),
        kind_id: u32_at(b, 16),
    }
}

/// The last page of the index and the last page of lists a pass read, so a
/// pass in node order reads each page once without going through the
/// cache: a node's list is found through an index page and then read from a
/// page of lists, one after the other.
#[derive(Default)]
pub(crate) struct PageMemo {
    index: Option<(u64, Arc<[u8]>)>,
    lists: Option<(u64, Arc<[u8]>)>,
}

/// An open neighbour store.
pub(crate) struct AdjStore {
    /// Its number among the files records are cached from.
    id: u64,
    file: std::fs::File,
    /// Pages of the index, after the head.
    index_pages: u64,
    /// Every page of the file, the head included.
    pages: u64,
    /// Relationships: entries in each way.
    edges: u64,
    last_node: u64,
    cache: Weak<DiskValues>,
    /// Pages read from the file.
    reads: std::sync::atomic::AtomicU64,
}

impl std::fmt::Debug for AdjStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AdjStore")
            .field("edges", &self.edges)
            .field("last_node", &self.last_node)
            .finish_non_exhaustive()
    }
}

impl AdjStore {
    /// The store at `path`, if it checks and describes the compacted log of
    /// `log_len` bytes with `fingerprint`, `nodes` nodes and `edges`
    /// relationships. Its pages are cached in `cache`.
    pub(crate) fn open(
        path: &Path,
        cache: &Arc<DiskValues>,
        log_len: u64,
        fingerprint: &[u8; 32],
        nodes: u64,
        edges: u64,
    ) -> Option<Arc<Self>> {
        let file = std::fs::File::open(path).ok()?;
        let size = file.metadata().ok()?.len();
        let mut head = vec![0u8; PAGE];
        read_exact_at(&file, &mut head, 0).ok()?;
        let head = Head::decode(&head)?;
        let pages = size / PAGE as u64;
        let matches = size % PAGE as u64 == 0
            && head.log_len == log_len
            && head.fingerprint == *fingerprint
            && head.nodes == nodes
            && head.edges == edges
            && head.index_pages == index_pages(head.last_node)
            && pages >= data_from(head.index_pages) + (2 * head.edges).div_ceil(ENTRIES);
        matches.then(|| {
            Arc::new(AdjStore {
                id: crate::disk_values::next_file_id(),
                file,
                index_pages: head.index_pages,
                pages,
                edges: head.edges,
                last_node: head.last_node,
                cache: Arc::downgrade(cache),
                reads: std::sync::atomic::AtomicU64::new(0),
            })
        })
    }

    /// Pages read from the file since it was opened.
    #[cfg(test)]
    pub(crate) fn pages_read(&self) -> u64 {
        self.reads.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// The entries of every list of `way`: one per relationship.
    pub(crate) fn entries(&self, _way: Way) -> u64 {
        self.edges
    }

    /// Page `n` read from the file, if it checks.
    fn read_page(&self, n: u64) -> Option<Vec<u8>> {
        if n >= self.pages {
            return None;
        }
        let mut page = vec![0u8; PAGE];
        self.reads
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        read_exact_at(&self.file, &mut page, n * PAGE as u64).ok()?;
        page_checks(&page).then_some(page)
    }

    /// Page `n` through the cache.
    fn cached_page(&self, n: u64) -> Option<Arc<[u8]>> {
        match self.cache.upgrade() {
            Some(cache) => cache.page(self.id, n, || self.read_page(n)),
            None => self.read_page(n).map(Arc::from),
        }
    }

    /// The list of `node` in `way`, read through the cache; `None` for a
    /// node with no such list, `Err` with the number of a page that cannot
    /// be read.
    pub(crate) fn list(&self, node: u64, way: Way) -> Result<Option<Vec<AdjEntry>>, u64> {
        self.list_with(node, way, &mut |n| self.cached_page(n))
    }

    /// [`list`](Self::list) for a pass over every node: pages are read from
    /// the file, not through the cache, the last one kept in `memo`.
    pub(crate) fn list_in_pass(
        &self,
        node: u64,
        way: Way,
        memo: &mut PageMemo,
    ) -> Result<Option<Vec<AdjEntry>>, u64> {
        let first_list_page = data_from(self.index_pages);
        self.list_with(node, way, &mut |n| {
            let slot = if n < first_list_page {
                &mut memo.index
            } else {
                &mut memo.lists
            };
            if let Some((at, page)) = slot {
                if *at == n {
                    return Some(Arc::clone(page));
                }
            }
            let page: Arc<[u8]> = Arc::from(self.read_page(n)?);
            *slot = Some((n, Arc::clone(&page)));
            Some(page)
        })
    }

    fn list_with(
        &self,
        node: u64,
        way: Way,
        page: &mut dyn FnMut(u64) -> Option<Arc<[u8]>>,
    ) -> Result<Option<Vec<AdjEntry>>, u64> {
        if node > self.last_node {
            return Ok(None);
        }
        let n = 1 + node / INDEXES;
        let at = (node % INDEXES) as usize * INDEX;
        let index = page(n).ok_or(n)?;
        let start = u64_at(&index, at);
        let (out, inc) = (
            u64::from(u32_at(&index, at + 8)),
            u64::from(u32_at(&index, at + 12)),
        );
        let (from, len) = match way {
            Way::Out => (start, out),
            Way::In => (start + out, inc),
        };
        if len == 0 {
            return Ok(None);
        }
        let mut list = Vec::with_capacity(usize::try_from(len).unwrap_or(0));
        let first = data_from(self.index_pages);
        let mut k = from;
        while k < from + len {
            let n = first + k / ENTRIES;
            let bytes = page(n).ok_or(n)?;
            let in_page = (from + len).min((k / ENTRIES + 1) * ENTRIES);
            for j in k..in_page {
                let at = (j % ENTRIES) as usize * ENTRY;
                list.push(decode_entry(&bytes[at..at + ENTRY]));
            }
            k = in_page;
        }
        Ok(Some(list))
    }

    /// Count a read that failed.
    pub(crate) fn note_read_error(&self) {
        if let Some(cache) = self.cache.upgrade() {
            cache.note_read_error();
        }
    }
}

impl Drop for AdjStore {
    fn drop(&mut self) {
        if let Some(cache) = self.cache.upgrade() {
            cache.forget_file(self.id);
        }
    }
}

/// The index pages for node ids up to `last_node`.
fn index_pages(last_node: u64) -> u64 {
    1 + last_node / INDEXES
}

/// The first page of entries after an index of `index_pages`.
fn data_from(index_pages: u64) -> u64 {
    1 + index_pages
}

/// What page 0 says.
struct Head {
    log_len: u64,
    fingerprint: [u8; 32],
    nodes: u64,
    edges: u64,
    last_node: u64,
    index_pages: u64,
}

impl Head {
    fn encode(&self) -> Vec<u8> {
        let mut page = vec![0u8; PAGE];
        page[0..8].copy_from_slice(MAGIC);
        page[8..12].copy_from_slice(&VERSION.to_le_bytes());
        page[12..16].copy_from_slice(&(PAGE as u32).to_le_bytes());
        page[16..20].copy_from_slice(&(ENTRY as u32).to_le_bytes());
        page[20..24].copy_from_slice(&(INDEX as u32).to_le_bytes());
        page[24..32].copy_from_slice(&self.log_len.to_le_bytes());
        page[32..64].copy_from_slice(&self.fingerprint);
        page[64..72].copy_from_slice(&self.nodes.to_le_bytes());
        page[72..80].copy_from_slice(&self.edges.to_le_bytes());
        page[80..88].copy_from_slice(&self.last_node.to_le_bytes());
        page[88..96].copy_from_slice(&self.index_pages.to_le_bytes());
        seal_page(&mut page);
        page
    }

    fn decode(page: &[u8]) -> Option<Self> {
        let sum: [u8; 32] = Sha256::digest(&page[..SUM_AT]).into();
        let ok = page[SUM_AT..] == sum
            && &page[0..8] == MAGIC
            && u32_at(page, 8) == VERSION
            && u32_at(page, 12) as usize == PAGE
            && u32_at(page, 16) as usize == ENTRY
            && u32_at(page, 20) as usize == INDEX;
        ok.then(|| {
            let mut fingerprint = [0u8; 32];
            fingerprint.copy_from_slice(&page[32..64]);
            Head {
                log_len: u64_at(page, 24),
                fingerprint,
                nodes: u64_at(page, 64),
                edges: u64_at(page, 72),
                last_node: u64_at(page, 80),
                index_pages: u64_at(page, 88),
            }
        })
    }
}

/// Writes a store while a compaction runs: nodes come in ascending id
/// order, each with its two lists.
pub(crate) struct Writer {
    file: std::fs::File,
    index_pages: u64,
    last_node: u64,
    /// The index page being filled and its number; 0 for none yet.
    index: Vec<u8>,
    index_at: u64,
    /// The entry page being filled; entries written so far.
    data: Vec<u8>,
    written: u64,
    nodes: u64,
    edges: [u64; 2],
    /// The last node added, and whether one was.
    last: Option<u64>,
}

impl Writer {
    /// A store written to `path`, created anew, for node ids up to
    /// `last_node`.
    pub(crate) fn create(path: &Path, last_node: u64) -> std::io::Result<Self> {
        let index_pages = index_pages(last_node);
        if (data_from(index_pages)).saturating_mul(PAGE as u64) > MAX_FILE {
            return Err(std::io::Error::other(
                "node ids too far past the others for a neighbour store",
            ));
        }
        Ok(Writer {
            file: std::fs::File::create(path)?,
            index_pages,
            last_node,
            index: vec![0u8; PAGE],
            index_at: 0,
            data: vec![0u8; PAGE],
            written: 0,
            nodes: 0,
            edges: [0; 2],
            last: None,
        })
    }

    fn write_page(&mut self, n: u64, data: bool) -> std::io::Result<()> {
        let page = if data {
            &mut self.data
        } else {
            &mut self.index
        };
        seal_page(page);
        self.file.seek(SeekFrom::Start(n * PAGE as u64))?;
        self.file.write_all(page)?;
        page.fill(0);
        Ok(())
    }

    /// Add `node`, higher than every node added before, with its lists.
    pub(crate) fn push(
        &mut self,
        node: u64,
        out: &[AdjEntry],
        inc: &[AdjEntry],
    ) -> std::io::Result<()> {
        if node > self.last_node || self.last.is_some_and(|last| node <= last) {
            return Err(std::io::Error::other("node ids out of order"));
        }
        let (Ok(o), Ok(i)) = (u32::try_from(out.len()), u32::try_from(inc.len())) else {
            return Err(std::io::Error::other("a neighbour list too long"));
        };
        self.last = Some(node);
        self.nodes += 1;
        self.edges[0] += u64::from(o);
        self.edges[1] += u64::from(i);
        if o == 0 && i == 0 {
            return Ok(());
        }
        let n = 1 + node / INDEXES;
        if n != self.index_at {
            if self.index_at != 0 {
                self.write_page(self.index_at, false)?;
            }
            self.index_at = n;
        }
        let at = (node % INDEXES) as usize * INDEX;
        self.index[at..at + 8].copy_from_slice(&self.written.to_le_bytes());
        self.index[at + 8..at + 12].copy_from_slice(&o.to_le_bytes());
        self.index[at + 12..at + 16].copy_from_slice(&i.to_le_bytes());
        for e in out.iter().chain(inc) {
            let at = (self.written % ENTRIES) as usize * ENTRY;
            encode_entry(e, &mut self.data[at..at + ENTRY]);
            self.written += 1;
            if self.written % ENTRIES == 0 {
                let n = data_from(self.index_pages) + self.written / ENTRIES - 1;
                self.write_page(n, true)?;
            }
        }
        Ok(())
    }

    /// Write the head for the compacted log of `log_len` bytes with
    /// `fingerprint`, and make the file durable.
    pub(crate) fn finish(mut self, log_len: u64, fingerprint: [u8; 32]) -> std::io::Result<()> {
        if self.edges[0] != self.edges[1] {
            return Err(std::io::Error::other(
                "the outgoing and incoming lists do not hold the same relationships",
            ));
        }
        if self.index_at != 0 {
            self.write_page(self.index_at, false)?;
        }
        let first = data_from(self.index_pages);
        if self.written % ENTRIES != 0 {
            self.write_page(first + self.written / ENTRIES, true)?;
        }
        let head = Head {
            log_len,
            fingerprint,
            nodes: self.nodes,
            edges: self.edges[0],
            last_node: self.last_node,
            index_pages: self.index_pages,
        };
        self.file.seek(SeekFrom::Start(0))?;
        self.file.write_all(&head.encode())?;
        // Pages not written stay holes up to the end.
        let pages = first + self.written.div_ceil(ENTRIES);
        self.file.set_len(pages * PAGE as u64)?;
        self.file.sync_all()
    }
}

/// Remove the store at `path`; a missing one is fine.
pub(crate) fn remove(path: &Path) -> std::io::Result<()> {
    crate::rel_store::remove(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(i: u64) -> AdjEntry {
        AdjEntry {
            edge_id: i,
            neighbor_id: i * 7,
            kind_id: (i % 4) as u32,
        }
    }

    fn same(a: &[AdjEntry], b: &[AdjEntry]) -> bool {
        a.len() == b.len()
            && a.iter().zip(b).all(|(x, y)| {
                let (x, y) = (*x, *y);
                (x.edge_id, x.neighbor_id, x.kind_id) == (y.edge_id, y.neighbor_id, y.kind_id)
            })
    }

    #[test]
    fn lists_read_back_across_pages_and_empty_nodes_have_none() {
        let dir = std::env::temp_dir().join(format!("drevo_adj_store_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("t.adj");
        // Node 3 has a list longer than a page; node 600 is on the second
        // index page; node 4 has no relationships.
        let long: Vec<AdjEntry> = (0..900).map(entry).collect();
        let short: Vec<AdjEntry> = (1000..1003).map(entry).collect();
        let mut w = Writer::create(&path, 600).unwrap();
        w.push(3, &long, &short).unwrap();
        w.push(4, &[], &[]).unwrap();
        w.push(600, &short, &long).unwrap();
        assert!(w.push(5, &[], &[]).is_err(), "out of order");
        w.finish(77, [5; 32]).unwrap();
        let cache = Arc::new(DiskValues::new(1 << 20));
        assert!(
            AdjStore::open(&path, &cache, 77, &[5; 32], 2, 903).is_none(),
            "node count"
        );
        let s = AdjStore::open(&path, &cache, 77, &[5; 32], 3, 903).unwrap();
        assert!(same(&s.list(3, Way::Out).unwrap().unwrap(), &long));
        assert!(same(&s.list(3, Way::In).unwrap().unwrap(), &short));
        assert!(same(&s.list(600, Way::Out).unwrap().unwrap(), &short));
        assert!(same(&s.list(600, Way::In).unwrap().unwrap(), &long));
        assert_eq!(s.list(4, Way::Out).unwrap().map(|l| l.len()), None);
        assert_eq!(s.list(9_000, Way::In).unwrap().map(|l| l.len()), None);
        let mut memo = PageMemo::default();
        assert!(same(
            &s.list_in_pass(600, Way::In, &mut memo).unwrap().unwrap(),
            &long
        ));
        drop(s);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A compaction writes the neighbour lists of every node, in node
    /// order, one way at a time: reading them from the store, it reads each
    /// page about once, not a page of the index and a page of lists again
    /// for every node.
    #[test]
    fn a_pass_in_node_order_reads_each_page_about_once() {
        let dir = std::env::temp_dir().join(format!("drevo_adj_pass_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("t.adj");
        // An issue tracker: 3,000 issues, each blocking three and blocked
        // by three.
        let nodes = 3_000u64;
        let mut w = Writer::create(&path, nodes).unwrap();
        for id in 1..=nodes {
            let out: Vec<AdjEntry> = (0..3).map(|k| entry(id * 10 + k)).collect();
            let inc: Vec<AdjEntry> = (5..8).map(|k| entry(id * 10 + k)).collect();
            w.push(id, &out, &inc).unwrap();
        }
        w.finish(77, [5; 32]).unwrap();
        let cache = Arc::new(DiskValues::new(1 << 20));
        let s = AdjStore::open(&path, &cache, 77, &[5; 32], nodes, 3 * nodes).unwrap();
        let (mut out_memo, mut in_memo) = (PageMemo::default(), PageMemo::default());
        for id in 1..=nodes {
            assert_eq!(
                s.list_in_pass(id, Way::Out, &mut out_memo)
                    .unwrap()
                    .unwrap()
                    .len(),
                3
            );
            assert_eq!(
                s.list_in_pass(id, Way::In, &mut in_memo)
                    .unwrap()
                    .unwrap()
                    .len(),
                3
            );
        }
        // Each way reads the index and the lists once: twice the file.
        let pages = s.pages;
        assert!(
            s.pages_read() <= 2 * pages,
            "{} pages read for a file of {pages}",
            s.pages_read()
        );
        drop(s);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_head_reads_back_and_a_changed_byte_fails_it() {
        let head = Head {
            log_len: 9,
            fingerprint: [1; 32],
            nodes: 2,
            edges: 3,
            last_node: 4,
            index_pages: 1,
        };
        let mut page = head.encode();
        assert!(Head::decode(&page).is_some());
        page[90] ^= 1;
        assert!(Head::decode(&page).is_none());
    }
}
