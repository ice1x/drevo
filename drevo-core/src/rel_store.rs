//! The relationship store a compaction leaves next to a store's log
//! (`<log>.rels`), for a graph that keeps its relationships on disk
//! ([`crate::native::Relationships::Disk`]).
//!
//! One record of [`RECORD`] bytes per relationship id: the node it starts
//! from, the node it ends at, where its values are in the compacted log,
//! its kind (interned), its weight and whether the id is in use. The record
//! of id `n` is at a place computed from `n`, so no map from id to place is
//! kept in memory. Records are kept in pages of [`PAGE`] bytes, each ending
//! with a SHA-256 of its records; a page with no relationship in it is never
//! written and stays a hole in the file. Page 0 is the head: the length and
//! fingerprint of the compacted log the records point into, the number of
//! relationships and the last id.
//!
//! The file is written once, by a compaction, and never changed: a graph
//! and its snapshots read it through the value cache while a later
//! compaction writes the next one under another name and renames it over
//! this one.

use std::io::{Seek, SeekFrom, Write};
use std::path::Path;
use std::sync::{Arc, Weak};

use sha2::{Digest, Sha256};

use crate::disk_values::{read_exact_at, DiskValues, Loc, LogFile, Rec};
use crate::model::Edge;

/// The sidecar name.
pub(crate) const SIDECAR: &str = "rels";

const MAGIC: &[u8; 8] = b"DRVRELS1";

/// The layout this code writes and reads.
const VERSION: u32 = 1;

/// The bytes of a page, as read and cached.
pub(crate) const PAGE: usize = 8192;

/// The bytes of a record.
pub(crate) const RECORD: usize = 40;

/// Records in a page.
const PER_PAGE: u64 = 204;

/// Where a page's checksum starts: after its records.
pub(crate) const SUM_AT: usize = PER_PAGE as usize * RECORD;

const _: () = assert!(SUM_AT + 32 == PAGE);

/// The largest file a store may grow to: ids far beyond the relationships
/// in use would leave a file of holes as large as their range.
const MAX_FILE: u64 = 1 << 40;

/// A record's flag: the id names a relationship.
const IN_USE: u32 = 1;

/// One relationship as its record keeps it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct RelRecord {
    pub(crate) from: u64,
    pub(crate) to: u64,
    /// Where its values are in the compacted log, and how long they are.
    pub(crate) offset: u64,
    pub(crate) len: u32,
    pub(crate) kind: u32,
    pub(crate) weight: f32,
}

impl RelRecord {
    fn encode(&self, out: &mut [u8]) {
        out[0..8].copy_from_slice(&self.from.to_le_bytes());
        out[8..16].copy_from_slice(&self.to.to_le_bytes());
        out[16..24].copy_from_slice(&self.offset.to_le_bytes());
        out[24..28].copy_from_slice(&self.len.to_le_bytes());
        out[28..32].copy_from_slice(&self.kind.to_le_bytes());
        out[32..36].copy_from_slice(&self.weight.to_bits().to_le_bytes());
        out[36..40].copy_from_slice(&IN_USE.to_le_bytes());
    }

    /// The record in `bytes`; `None` for an id not in use.
    fn decode(bytes: &[u8]) -> Option<Self> {
        let u64_at = |at: usize| {
            let mut b = [0u8; 8];
            b.copy_from_slice(&bytes[at..at + 8]);
            u64::from_le_bytes(b)
        };
        let u32_at = |at: usize| {
            let mut b = [0u8; 4];
            b.copy_from_slice(&bytes[at..at + 4]);
            u32::from_le_bytes(b)
        };
        (u32_at(36) & IN_USE != 0).then(|| RelRecord {
            from: u64_at(0),
            to: u64_at(8),
            offset: u64_at(16),
            len: u32_at(24),
            kind: u32_at(28),
            weight: f32::from_bits(u32_at(32)),
        })
    }
}

/// The page that holds the record of `id`, and the record's place in it.
fn place(id: u64) -> (u64, usize) {
    (1 + id / PER_PAGE, (id % PER_PAGE) as usize * RECORD)
}

/// Whether `page` holds records that check: its checksum is the SHA-256 of
/// its records, or it is all zeros (a page never written).
pub(crate) fn page_checks(page: &[u8]) -> bool {
    let sum: [u8; 32] = Sha256::digest(&page[..SUM_AT]).into();
    page[SUM_AT..] == sum || page.iter().all(|b| *b == 0)
}

/// Put the SHA-256 of `page`'s records at its end.
pub(crate) fn seal_page(page: &mut [u8]) {
    let sum: [u8; 32] = Sha256::digest(&page[..SUM_AT]).into();
    page[SUM_AT..].copy_from_slice(&sum);
}

/// What the store says about one id.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum Lookup {
    Found(RelRecord),
    Absent,
    /// Its page could not be read, or does not check.
    Unreadable,
}

/// An open relationship store.
pub(crate) struct RelStore {
    /// Its number among the files records are cached from.
    id: u64,
    file: std::fs::File,
    /// The compacted log the records point into.
    log: Arc<LogFile>,
    /// Pages after the head.
    pages: u64,
    edges: u64,
    last_id: u64,
    cache: Weak<DiskValues>,
}

impl std::fmt::Debug for RelStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RelStore")
            .field("edges", &self.edges)
            .field("last_id", &self.last_id)
            .finish_non_exhaustive()
    }
}

impl RelStore {
    /// The store at `path`, if it checks and describes the compacted log
    /// of `log_len` bytes with `fingerprint` and `edges` relationships.
    /// Its records point into `log`; its pages are cached in `cache`.
    pub(crate) fn open(
        path: &Path,
        log: &Arc<LogFile>,
        cache: &Arc<DiskValues>,
        log_len: u64,
        fingerprint: &[u8; 32],
        edges: u64,
    ) -> Option<Arc<Self>> {
        let file = std::fs::File::open(path).ok()?;
        let size = file.metadata().ok()?.len();
        let mut head = vec![0u8; PAGE];
        read_exact_at(&file, &mut head, 0).ok()?;
        let head = Head::decode(&head)?;
        let fits = size % PAGE as u64 == 0 && size >= PAGE as u64;
        let matches = head.log_len == log_len
            && head.fingerprint == *fingerprint
            && head.edges == edges
            && (head.edges == 0 || place(head.last_id).0 < size / PAGE as u64);
        (fits && matches).then(|| {
            Arc::new(RelStore {
                id: crate::disk_values::next_file_id(),
                file,
                log: Arc::clone(log),
                pages: size / PAGE as u64 - 1,
                edges: head.edges,
                last_id: head.last_id,
                cache: Arc::downgrade(cache),
            })
        })
    }

    /// The relationships the store holds.
    pub(crate) fn edges(&self) -> u64 {
        self.edges
    }

    /// Page `n` read from the file, if it checks.
    fn read_page(&self, n: u64) -> Option<Vec<u8>> {
        let mut page = vec![0u8; PAGE];
        read_exact_at(&self.file, &mut page, n * PAGE as u64).ok()?;
        page_checks(&page).then_some(page)
    }

    /// The record of `id`, read through the cache.
    pub(crate) fn get(&self, id: u64) -> Lookup {
        if id > self.last_id {
            return Lookup::Absent;
        }
        let (n, at) = place(id);
        if n > self.pages {
            return Lookup::Absent;
        }
        let page = match self.cache.upgrade() {
            Some(cache) => cache.page(self.id, n, || self.read_page(n)),
            None => self.read_page(n).map(Arc::from),
        };
        match page {
            Some(page) => match RelRecord::decode(&page[at..at + RECORD]) {
                Some(r) => Lookup::Found(r),
                None => Lookup::Absent,
            },
            None => Lookup::Unreadable,
        }
    }

    /// The graph's record of a relationship in this store.
    pub(crate) fn rec(&self, r: &RelRecord) -> Rec<Edge> {
        Rec::Disk(Loc::new(&self.log, r.offset, u64::from(r.len), 0), r.from)
    }

    /// Every record, id-ascending, read from the file and not through the
    /// cache: a pass over every relationship would only push out what
    /// readers use. A page that cannot be read gives `Err` with its number.
    pub(crate) fn scan(&self) -> Scan<'_> {
        Scan {
            store: self,
            page: 1,
            records: Vec::new(),
        }
    }

    /// Count a read that failed.
    pub(crate) fn note_read_error(&self) {
        if let Some(cache) = self.cache.upgrade() {
            cache.note_read_error();
        }
    }
}

impl Drop for RelStore {
    fn drop(&mut self) {
        if let Some(cache) = self.cache.upgrade() {
            cache.forget_file(self.id);
        }
    }
}

/// [`RelStore::scan`].
pub(crate) struct Scan<'a> {
    store: &'a RelStore,
    /// The next page to read.
    page: u64,
    /// The records of the page read last, highest id first.
    records: Vec<(u64, RelRecord)>,
}

impl Iterator for Scan<'_> {
    type Item = Result<(u64, RelRecord), u64>;

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            if let Some(r) = self.records.pop() {
                return Some(Ok(r));
            }
            if self.page > self.store.pages {
                return None;
            }
            let n = self.page;
            self.page += 1;
            let Some(page) = self.store.read_page(n) else {
                return Some(Err(n));
            };
            let first = (n - 1) * PER_PAGE;
            for slot in (0..PER_PAGE).rev() {
                let at = slot as usize * RECORD;
                if let Some(r) = RelRecord::decode(&page[at..at + RECORD]) {
                    self.records.push((first + slot, r));
                }
            }
        }
    }
}

/// What page 0 says.
struct Head {
    log_len: u64,
    fingerprint: [u8; 32],
    edges: u64,
    last_id: u64,
}

impl Head {
    fn encode(&self) -> Vec<u8> {
        let mut page = vec![0u8; PAGE];
        page[0..8].copy_from_slice(MAGIC);
        page[8..12].copy_from_slice(&VERSION.to_le_bytes());
        page[12..16].copy_from_slice(&(PAGE as u32).to_le_bytes());
        page[16..20].copy_from_slice(&(RECORD as u32).to_le_bytes());
        page[24..32].copy_from_slice(&self.log_len.to_le_bytes());
        page[32..64].copy_from_slice(&self.fingerprint);
        page[64..72].copy_from_slice(&self.edges.to_le_bytes());
        page[72..80].copy_from_slice(&self.last_id.to_le_bytes());
        seal_page(&mut page);
        page
    }

    fn decode(page: &[u8]) -> Option<Self> {
        let sum: [u8; 32] = Sha256::digest(&page[..SUM_AT]).into();
        let u32_at = |at: usize| {
            let mut b = [0u8; 4];
            b.copy_from_slice(&page[at..at + 4]);
            u32::from_le_bytes(b)
        };
        let u64_at = |at: usize| {
            let mut b = [0u8; 8];
            b.copy_from_slice(&page[at..at + 8]);
            u64::from_le_bytes(b)
        };
        let ok = page[SUM_AT..] == sum
            && &page[0..8] == MAGIC
            && u32_at(8) == VERSION
            && u32_at(12) as usize == PAGE
            && u32_at(16) as usize == RECORD;
        ok.then(|| {
            let mut fingerprint = [0u8; 32];
            fingerprint.copy_from_slice(&page[32..64]);
            Head {
                log_len: u64_at(24),
                fingerprint,
                edges: u64_at(64),
                last_id: u64_at(72),
            }
        })
    }
}

/// Writes a store while a compaction writes the log: records come in
/// ascending id order, a page is written once it is full or the next id
/// is on a later page.
pub(crate) struct Writer {
    file: std::fs::File,
    /// The page being filled and its number; 0 for none yet.
    page: Vec<u8>,
    at: u64,
    edges: u64,
    last_id: u64,
}

impl Writer {
    /// A store written to `path`, created anew.
    pub(crate) fn create(path: &Path) -> std::io::Result<Self> {
        Ok(Writer {
            file: std::fs::File::create(path)?,
            page: vec![0u8; PAGE],
            at: 0,
            edges: 0,
            last_id: 0,
        })
    }

    /// Add the record of `id`, which is higher than every id added before.
    pub(crate) fn push(&mut self, id: u64, record: &RelRecord) -> std::io::Result<()> {
        let (n, at) = place(id);
        if id < self.last_id || (self.edges > 0 && id == self.last_id) {
            return Err(std::io::Error::other("relationship ids out of order"));
        }
        if n.saturating_add(1).saturating_mul(PAGE as u64) > MAX_FILE {
            return Err(std::io::Error::other(
                "relationship id too far past the others for a store",
            ));
        }
        if n != self.at {
            self.flush()?;
            self.at = n;
        }
        record.encode(&mut self.page[at..at + RECORD]);
        self.edges += 1;
        self.last_id = id;
        Ok(())
    }

    /// Write the page being filled, if any.
    fn flush(&mut self) -> std::io::Result<()> {
        if self.at == 0 {
            return Ok(());
        }
        seal_page(&mut self.page);
        self.file.seek(SeekFrom::Start(self.at * PAGE as u64))?;
        self.file.write_all(&self.page)?;
        self.page.fill(0);
        self.at = 0;
        Ok(())
    }

    /// Write the head for the compacted log of `log_len` bytes with
    /// `fingerprint`, and make the file durable.
    pub(crate) fn finish(mut self, log_len: u64, fingerprint: [u8; 32]) -> std::io::Result<()> {
        self.flush()?;
        let pages = 1 + if self.edges == 0 {
            0
        } else {
            place(self.last_id).0
        };
        let head = Head {
            log_len,
            fingerprint,
            edges: self.edges,
            last_id: self.last_id,
        };
        self.file.seek(SeekFrom::Start(0))?;
        self.file.write_all(&head.encode())?;
        // Pages past the last one written stay holes up to the end.
        self.file.set_len(pages * PAGE as u64)?;
        self.file.sync_all()
    }
}

/// Remove the store at `path`; a missing one is fine.
pub(crate) fn remove(path: &Path) -> std::io::Result<()> {
    match std::fs::remove_file(path) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(i: u64) -> RelRecord {
        RelRecord {
            from: i,
            to: i * 3,
            offset: i * 100,
            len: 90 + i as u32,
            kind: (i % 3) as u32,
            weight: i as f32 / 2.0,
        }
    }

    #[test]
    fn a_record_reads_back_as_written_and_an_empty_slot_is_absent() {
        let mut bytes = [0u8; RECORD];
        assert_eq!(RelRecord::decode(&bytes), None);
        record(7).encode(&mut bytes);
        assert_eq!(RelRecord::decode(&bytes), Some(record(7)));
    }

    #[test]
    fn records_are_placed_by_id_in_pages_after_the_head() {
        assert_eq!(place(0), (1, 0));
        assert_eq!(place(1), (1, RECORD));
        assert_eq!(place(PER_PAGE - 1), (1, (PER_PAGE as usize - 1) * RECORD));
        assert_eq!(place(PER_PAGE), (2, 0));
    }

    #[test]
    fn a_page_checks_only_with_its_sum_or_when_never_written() {
        let mut page = vec![0u8; PAGE];
        assert!(page_checks(&page));
        record(3).encode(&mut page[RECORD..2 * RECORD]);
        assert!(!page_checks(&page));
        let sum: [u8; 32] = Sha256::digest(&page[..SUM_AT]).into();
        page[SUM_AT..].copy_from_slice(&sum);
        assert!(page_checks(&page));
        page[RECORD + 5] ^= 1;
        assert!(!page_checks(&page));
    }

    #[test]
    fn a_head_reads_back_and_a_changed_byte_fails_it() {
        let head = Head {
            log_len: 12_345,
            fingerprint: [9; 32],
            edges: 77,
            last_id: 801,
        };
        let mut page = head.encode();
        let back = Head::decode(&page).unwrap();
        assert_eq!(
            (back.log_len, back.fingerprint, back.edges, back.last_id),
            (12_345, [9; 32], 77, 801)
        );
        page[70] ^= 1;
        assert!(Head::decode(&page).is_none());
    }

    #[test]
    fn ids_must_come_in_order() {
        let dir = std::env::temp_dir().join(format!("drevo_rel_store_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut w = Writer::create(&dir.join("order.rels")).unwrap();
        w.push(5, &record(5)).unwrap();
        assert!(w.push(5, &record(5)).is_err());
        assert!(w.push(4, &record(4)).is_err());
        assert!(w.push(u64::MAX / 2, &record(1)).is_err(), "far id accepted");
        drop(w);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
