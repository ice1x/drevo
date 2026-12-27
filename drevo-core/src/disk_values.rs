//! Keeping record values on disk: [`Storage::Disk`] and its [`ValueCache`].

use std::sync::Arc;

/// Where a durable [`NativeGraph`](crate::native::NativeGraph) keeps the
/// values of its records: properties, titles and bodies.
///
/// ```
/// use drevo_core::native::{Storage, ValueCache};
///
/// assert_eq!(Storage::default(), Storage::Memory);
/// // One cache of 64 MB, shared by every graph opened with it.
/// let cache = ValueCache::new(64 << 20);
/// let small_host = Storage::Disk(cache.clone());
/// assert_eq!(small_host, Storage::Disk(cache));
/// assert_ne!(small_host, Storage::Memory);
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum Storage {
    /// Every record is held in memory whole. Reads never touch the disk.
    #[default]
    Memory,
    /// A record keeps in memory its id, kind and links; its values stay in
    /// the write-ahead log and are read back through the cache. Values
    /// written since the last compaction stay in memory until the next one.
    Disk(ValueCache),
}

/// Where a durable graph opened with [`Storage::Disk`] keeps its
/// relationships.
///
/// With [`Relationships::Disk`], a compaction writes two store files next
/// to the log: every relationship to `<log>.rels`, one record of fixed size
/// per relationship id, with its two ends, its kind and where its values
/// are; and the neighbour lists of every node to `<log>.adj`, each node's
/// outgoing and incoming lists behind an index by node id. The graph reads
/// both in pages through its [`ValueCache`], and keeps in memory only the
/// relationships written and the lists changed since the last compaction.
/// What stays in memory for a relationship is its version stamp.
///
/// It takes effect for a graph with a log, opened with [`Storage::Disk`]
/// and not encrypted; any other graph keeps its relationships in memory.
///
/// ```
/// use drevo_core::native::{NativeGraph, Relationships, Storage, ValueCache};
/// use drevo_core::wal_format::WalFormat;
///
/// let dir = std::env::temp_dir().join(format!("drevo_rels_doc_{}", std::process::id()));
/// std::fs::create_dir_all(&dir).unwrap();
/// let g = NativeGraph::open_durable_with_layout(
///     dir.join("tracker.wal"),
///     WalFormat::Json,
///     Storage::Disk(ValueCache::new(64 << 20)),
///     Relationships::Disk,
/// )
/// .unwrap();
/// assert_eq!(g.relationships(), Relationships::Disk);
/// # drop(g);
/// # std::fs::remove_dir_all(&dir).unwrap();
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[non_exhaustive]
pub enum Relationships {
    /// Every relationship's place in the graph is held in memory.
    #[default]
    Memory,
    /// Relationships written and neighbour lists changed before the last
    /// compaction are read from the store files next to the log.
    Disk,
}

/// A cache of record values read back from disk, within a byte budget.
/// When it is full, a record not read since the last time the eviction
/// passed it goes out first (the CLOCK approximation of least recently
/// used), so a read of a cached record only marks it. Cloning it shares it:
/// graphs opened with the same cache share one budget.
#[derive(Clone)]
pub struct ValueCache(pub(crate) Arc<DiskValues>);

impl ValueCache {
    /// A cache that holds at most `capacity_bytes` of records, by estimate.
    #[must_use]
    pub fn new(capacity_bytes: usize) -> Self {
        ValueCache(Arc::new(DiskValues::new(capacity_bytes)))
    }

    /// A cache whose budget follows the data: `percent` of the values of
    /// the graphs open with it, never below `floor_bytes`.
    ///
    /// A graph opened with it counts its values as it opens and adds its
    /// share to the budget; it gives the share back when it and its last
    /// snapshot are dropped. Disk storage is there to keep memory down, so
    /// the share should be a part of the values: a cache that holds all of
    /// them takes what [`Storage::Memory`] takes.
    ///
    /// ```
    /// use drevo_core::native::ValueCache;
    ///
    /// let cache = ValueCache::sized_to_data(64 << 20, 25);
    /// // No graph is open yet: the budget is the floor.
    /// assert_eq!(cache.stats().capacity, 64 << 20);
    /// ```
    #[must_use]
    pub fn sized_to_data(floor_bytes: usize, percent: u8) -> Self {
        ValueCache(Arc::new(DiskValues::sized(floor_bytes, Some(percent))))
    }

    /// What the cache holds and how often it served a read.
    #[must_use]
    pub fn stats(&self) -> ValueCacheStats {
        self.0.stats()
    }
}

impl PartialEq for ValueCache {
    /// The same cache, not an equal one.
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl Eq for ValueCache {}

impl std::fmt::Debug for ValueCache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("ValueCache").field(&self.0.stats()).finish()
    }
}

/// What a [`ValueCache`] holds and how often it served a read.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ValueCacheStats {
    /// The configured budget in bytes.
    pub capacity: usize,
    /// The bytes the cached records take, by estimate.
    pub bytes: usize,
    /// The records in the cache.
    pub entries: usize,
    /// Reads served from the cache.
    pub hits: u64,
    /// Reads that went to disk.
    pub misses: u64,
    /// Reads that failed (the bytes on disk could not be read or decoded).
    pub read_errors: u64,
}

pub(crate) use on_disk::*;

mod on_disk {
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    use super::ValueCacheStats;
    use crate::model::{Edge, Node};
    use crate::native::WalOp;
    use crate::wal_format::{SealKey, WalFormat};

    /// Numbers the log files of every graph, so cache keys never collide.
    #[cfg_attr(target_arch = "wasm32", allow(dead_code))] // no file system there
    static NEXT_FILE: AtomicU64 = AtomicU64::new(1);

    /// A new number for a file whose records are cached.
    #[cfg_attr(target_arch = "wasm32", allow(dead_code))] // no file system there
    pub(crate) fn next_file_id() -> u64 {
        NEXT_FILE.fetch_add(1, Ordering::Relaxed)
    }

    /// A log file that records point into: a read handle on it, kept open
    /// while any record refers to it. A compaction renames a new log over
    /// the path; the old file stays readable through this handle until the
    /// last record that points into it is gone.
    pub(crate) struct LogFile {
        id: u64,
        file: std::fs::File,
        format: WalFormat,
        key: Option<Arc<SealKey>>,
        /// The cache its records are read through: once no record points
        /// into this file any more, its records leave the cache.
        cache: std::sync::Weak<DiskValues>,
    }

    impl LogFile {
        /// Open `path` for reading records of `format`, sealed with `key`,
        /// through `cache`.
        #[cfg_attr(target_arch = "wasm32", allow(dead_code))] // no file system there
        pub(crate) fn open(
            path: &std::path::Path,
            format: WalFormat,
            key: Option<Arc<SealKey>>,
            cache: &Arc<DiskValues>,
        ) -> std::io::Result<Arc<Self>> {
            Ok(Arc::new(LogFile {
                id: next_file_id(),
                file: std::fs::File::open(path)?,
                format,
                key,
                cache: Arc::downgrade(cache),
            }))
        }

        fn read(&self, offset: u64, len: u32) -> std::io::Result<Vec<u8>> {
            let mut buf = vec![0u8; len as usize];
            read_exact_at(&self.file, &mut buf, offset)?;
            Ok(buf)
        }

        /// Every op of the record at `at`.
        fn ops(&self, at: &Loc) -> Option<Vec<WalOp>> {
            let bytes = self.read(at.offset, at.len).ok()?;
            crate::wal_format::decode_record_with(self.format, self.key.as_deref(), &bytes).ok()
        }

        /// The op at `index` of the record at `at`.
        fn op(&self, at: &Loc) -> Option<WalOp> {
            let mut ops = self.ops(at)?;
            let i = at.index as usize;
            (i < ops.len()).then(|| ops.swap_remove(i))
        }
    }

    impl Drop for LogFile {
        fn drop(&mut self) {
            if let Some(cache) = self.cache.upgrade() {
                cache.forget_file(self.id);
            }
        }
    }

    #[cfg(unix)]
    pub(crate) fn read_exact_at(
        file: &std::fs::File,
        buf: &mut [u8],
        offset: u64,
    ) -> std::io::Result<()> {
        std::os::unix::fs::FileExt::read_exact_at(file, buf, offset)
    }

    #[cfg(not(any(unix, windows)))]
    pub(crate) fn read_exact_at(
        _file: &std::fs::File,
        _buf: &mut [u8],
        _offset: u64,
    ) -> std::io::Result<()> {
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "records on disk are not read on this platform",
        ))
    }

    #[cfg(windows)]
    pub(crate) fn read_exact_at(
        file: &std::fs::File,
        mut buf: &mut [u8],
        mut offset: u64,
    ) -> std::io::Result<()> {
        while !buf.is_empty() {
            match std::os::windows::fs::FileExt::seek_read(file, buf, offset) {
                Ok(0) => {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::UnexpectedEof,
                        "the record ends past the end of the log",
                    ))
                }
                Ok(n) => {
                    buf = &mut buf[n..];
                    offset += n as u64;
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }

    /// Where a record's values are: the op at `index` of the log record of
    /// `len` bytes at `offset` in `file`.
    #[derive(Clone)]
    pub(crate) struct Loc {
        pub(crate) file: Arc<LogFile>,
        pub(crate) offset: u64,
        pub(crate) len: u32,
        pub(crate) index: u32,
    }

    impl Loc {
        /// The op at `index` of the record of `len` bytes at `offset`.
        #[cfg_attr(target_arch = "wasm32", allow(dead_code))] // no file system there
        pub(crate) fn new(file: &Arc<LogFile>, offset: u64, len: u64, index: usize) -> Self {
            Loc {
                file: Arc::clone(file),
                offset,
                len: u32::try_from(len).unwrap_or(u32::MAX),
                index: u32::try_from(index).unwrap_or(u32::MAX),
            }
        }

        fn key(&self) -> (u64, u64, u32) {
            (self.file.id, self.offset, self.index)
        }
    }

    /// A record kind whose values can live on disk.
    pub(crate) trait Stored: Sized {
        /// What stays in memory next to the location: what the graph needs
        /// without reading the record (the node an edge starts from; where
        /// it ends is in that node's neighbour list).
        type Pin: Copy;
        fn pin(&self) -> Self::Pin;
        fn from_op(op: WalOp) -> Option<Self>;
        fn from_cached(c: &Cached) -> Option<Arc<Self>>;
        fn heap_bytes(&self) -> usize;
    }

    impl Stored for Node {
        type Pin = ();
        fn pin(&self) {}
        fn from_op(op: WalOp) -> Option<Self> {
            match op {
                WalOp::UpsertNode(n) => Some(n),
                _ => None,
            }
        }
        fn from_cached(c: &Cached) -> Option<Arc<Self>> {
            match c {
                Cached::Node(n) => Some(Arc::clone(n)),
                Cached::Edge(_) | Cached::Page(_) => None,
            }
        }
        fn heap_bytes(&self) -> usize {
            std::mem::size_of::<Node>()
                + self.kind.capacity()
                + self.title.capacity()
                + self.body.capacity()
                + self.body_html.capacity()
                + properties_bytes(&self.properties)
        }
    }

    impl Stored for Edge {
        type Pin = u64;
        fn pin(&self) -> u64 {
            self.from_id
        }
        fn from_op(op: WalOp) -> Option<Self> {
            match op {
                WalOp::UpsertEdge(e) => Some(e),
                _ => None,
            }
        }
        fn from_cached(c: &Cached) -> Option<Arc<Self>> {
            match c {
                Cached::Edge(e) => Some(Arc::clone(e)),
                Cached::Node(_) | Cached::Page(_) => None,
            }
        }
        fn heap_bytes(&self) -> usize {
            std::mem::size_of::<Edge>() + self.kind.capacity() + properties_bytes(&self.properties)
        }
    }

    fn properties_bytes(p: &crate::model::Properties) -> usize {
        p.heap_bytes()
    }

    /// A record in the graph: whole in memory, or its location on disk.
    pub(crate) enum Rec<T: Stored> {
        Mem(Arc<T>),
        #[cfg_attr(target_arch = "wasm32", allow(dead_code))] // no file system there
        Disk(Loc, T::Pin),
    }

    impl<T: Stored> Clone for Rec<T> {
        fn clone(&self) -> Self {
            match self {
                Rec::Mem(a) => Rec::Mem(Arc::clone(a)),
                Rec::Disk(loc, pin) => Rec::Disk(loc.clone(), *pin),
            }
        }
    }

    impl<T: Stored> Rec<T> {
        /// What stays in memory for the record, without reading it.
        pub(crate) fn pin(&self) -> T::Pin {
            match self {
                Rec::Mem(a) => a.pin(),
                Rec::Disk(_, pin) => *pin,
            }
        }
    }

    /// The last log record a pass over every record decoded
    /// ([`DiskValues::read`]).
    #[derive(Default)]
    pub(crate) struct ReadMemo {
        key: Option<(u64, u64)>,
        ops: Vec<Option<WalOp>>,
    }

    /// A cached record, or a page of a store file.
    pub(crate) enum Cached {
        Node(Arc<Node>),
        Edge(Arc<Edge>),
        Page(Arc<[u8]>),
    }

    impl Cached {
        fn from_op(op: WalOp) -> Option<Self> {
            match op {
                WalOp::UpsertNode(n) => Some(Cached::Node(Arc::new(n))),
                WalOp::UpsertEdge(e) => Some(Cached::Edge(Arc::new(e))),
                _ => None,
            }
        }

        fn heap_bytes(&self) -> usize {
            match self {
                Cached::Node(n) => n.heap_bytes(),
                Cached::Edge(e) => e.heap_bytes(),
                Cached::Page(p) => p.len(),
            }
        }
    }

    struct Entry {
        value: Cached,
        bytes: usize,
        /// Its place on the [`Lru::ring`].
        slot: usize,
        /// Read since the eviction last passed it.
        used: bool,
    }

    type Key = (u64, u64, u32);

    /// What the cache spends to keep one record, next to the record: its
    /// slot in the lookup table and in the recency order, and the `Arc`.
    const ENTRY_OVERHEAD: usize = 128;

    /// The cached records and the ring the eviction goes round (CLOCK): a
    /// read marks a record used; the eviction clears the mark of a used
    /// record and passes on, and takes out the first one it finds unmarked.
    /// A read so costs a lookup and a flag, with nothing to reorder.
    #[derive(Default)]
    struct Lru {
        entries: HashMap<Key, Entry>,
        /// The key in each slot; `None` for a free slot.
        ring: Vec<Option<Key>>,
        /// Free slots of `ring`.
        free: Vec<usize>,
        /// The next slot the eviction looks at.
        hand: usize,
        bytes: usize,
    }

    impl Lru {
        /// Keep `value` under `key`, replacing what was there.
        fn insert(&mut self, key: Key, value: Cached, bytes: usize, used: bool) {
            if let Some(entry) = self.entries.get_mut(&key) {
                self.bytes = self.bytes - entry.bytes + bytes;
                entry.value = value;
                entry.bytes = bytes;
                entry.used |= used;
                return;
            }
            let slot = match self.free.pop() {
                Some(slot) => {
                    self.ring[slot] = Some(key);
                    slot
                }
                None => {
                    self.ring.push(Some(key));
                    self.ring.len() - 1
                }
            };
            self.entries.insert(
                key,
                Entry {
                    value,
                    bytes,
                    slot,
                    used,
                },
            );
            self.bytes += bytes;
        }

        /// Take out records until they take at most `capacity` bytes.
        fn evict_to(&mut self, capacity: usize) {
            while self.bytes > capacity && !self.entries.is_empty() {
                if self.hand >= self.ring.len() {
                    self.hand = 0;
                }
                let slot = self.hand;
                self.hand += 1;
                let Some(key) = self.ring[slot] else {
                    continue;
                };
                let Some(entry) = self.entries.get_mut(&key) else {
                    continue;
                };
                if entry.used {
                    entry.used = false;
                    continue;
                }
                let bytes = entry.bytes;
                self.entries.remove(&key);
                self.ring[slot] = None;
                self.free.push(slot);
                self.bytes -= bytes;
            }
        }

        /// Give back the room of a ring that lost most of its records:
        /// the records left take the first slots, in the order they had.
        fn compact(&mut self) {
            crate::map_room::shrink_if_sparse(&mut self.entries);
            let len = self.ring.len();
            if len <= 1024 || self.free.len() < len * 3 / 4 {
                return;
            }
            let mut ring = Vec::with_capacity(self.entries.len());
            for key in self.ring.iter().flatten() {
                if let Some(entry) = self.entries.get_mut(key) {
                    entry.slot = ring.len();
                    ring.push(Some(*key));
                }
            }
            self.ring = ring;
            self.free = Vec::new();
            self.hand = 0;
        }
    }

    /// The values of one open graph counted in the budget of a cache sized
    /// to the data; dropping it takes them out again.
    pub(crate) struct DataShare {
        values: Arc<DiskValues>,
        bytes: usize,
    }

    impl DataShare {
        pub(crate) fn bytes(&self) -> usize {
            self.bytes
        }
    }

    impl Drop for DataShare {
        fn drop(&mut self) {
            self.values.data.fetch_sub(self.bytes, Ordering::Relaxed);
        }
    }

    /// The bytes a record takes in the cache, by estimate.
    #[cfg_attr(target_arch = "wasm32", allow(dead_code))] // no file system there
    pub(crate) fn cached_bytes<T: Stored>(record: &T) -> usize {
        record.heap_bytes() + ENTRY_OVERHEAD
    }

    /// The records of a [`super::Storage::Disk`] graph read back from disk,
    /// within a byte budget (see [`Lru`]).
    pub(crate) struct DiskValues {
        /// The budget, or with `percent` the least it is.
        floor: usize,
        /// The share of `data` the budget grows to; `None` for a fixed
        /// budget.
        percent: Option<u8>,
        /// The bytes the values of the graphs open with this cache take,
        /// by estimate (see [`DataShare`]).
        data: AtomicUsize,
        lru: Mutex<Lru>,
        hits: AtomicU64,
        misses: AtomicU64,
        read_errors: AtomicU64,
    }

    impl DiskValues {
        pub(crate) fn new(capacity: usize) -> Self {
            Self::sized(capacity, None)
        }

        pub(crate) fn sized(floor: usize, percent: Option<u8>) -> Self {
            DiskValues {
                floor,
                percent,
                data: AtomicUsize::new(0),
                lru: Mutex::new(Lru::default()),
                hits: AtomicU64::new(0),
                misses: AtomicU64::new(0),
                read_errors: AtomicU64::new(0),
            }
        }

        /// The budget now: the floor, or the share of the data when that is
        /// larger.
        pub(crate) fn capacity(&self) -> usize {
            let Some(percent) = self.percent else {
                return self.floor;
            };
            let data = self.data.load(Ordering::Relaxed) as u128;
            let share = usize::try_from(data * u128::from(percent) / 100).unwrap_or(usize::MAX);
            self.floor.max(share)
        }

        /// Count `bytes` of values of a graph that opened with this cache
        /// until the share is dropped.
        #[cfg_attr(target_arch = "wasm32", allow(dead_code))] // no file system there
        pub(crate) fn share(self: &Arc<Self>, bytes: usize) -> DataShare {
            self.data.fetch_add(bytes, Ordering::Relaxed);
            DataShare {
                values: Arc::clone(self),
                bytes,
            }
        }

        /// The record at `loc`, from the cache or from disk. `None` only
        /// when the bytes cannot be read or decoded (counted).
        ///
        /// A log record written by one commit holds many records; reading
        /// one decodes them all, so they all go into the cache (as the
        /// budget allows): the next read of a neighbour is a hit.
        pub(crate) fn get<T: Stored>(&self, loc: &Loc) -> Option<Arc<T>> {
            let key = loc.key();
            {
                let mut lru = self.lru.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(entry) = lru.entries.get_mut(&key) {
                    let found = T::from_cached(&entry.value);
                    entry.used = true;
                    if found.is_some() {
                        self.hits.fetch_add(1, Ordering::Relaxed);
                        return found;
                    }
                }
            }
            self.misses.fetch_add(1, Ordering::Relaxed);
            let Some(ops) = loc.file.ops(loc) else {
                self.read_errors.fetch_add(1, Ordering::Relaxed);
                return None;
            };
            let wanted = loc.index as usize;
            let capacity = self.capacity();
            let mut found = None;
            let mut lru = self.lru.lock().unwrap_or_else(|e| e.into_inner());
            // The wanted record last and marked used: the eviction takes
            // its neighbours, which no one asked for yet, before it.
            let mut records: Vec<(usize, Cached)> = ops
                .into_iter()
                .enumerate()
                .filter_map(|(i, op)| Cached::from_op(op).map(|c| (i, c)))
                .collect();
            if let Some(at) = records.iter().position(|(i, _)| *i == wanted) {
                let last = records.len() - 1;
                records.swap(at, last);
            }
            for (i, record) in records {
                if i == wanted {
                    found = T::from_cached(&record);
                }
                let bytes = record.heap_bytes() + ENTRY_OVERHEAD;
                if bytes > capacity {
                    continue;
                }
                lru.insert((key.0, key.1, i as u32), record, bytes, i == wanted);
                lru.evict_to(capacity);
            }
            lru.compact();
            drop(lru);
            if found.is_none() {
                self.read_errors.fetch_add(1, Ordering::Relaxed);
            }
            found
        }

        /// The record at `loc` read from disk, not cached: for a pass over
        /// every record (a compaction) that would only push out what readers
        /// use. `memo` keeps the last log record decoded, so a pass in id
        /// order decodes a log record that holds many entities once.
        pub(crate) fn read<T: Stored>(&self, loc: &Loc, memo: &mut ReadMemo) -> Option<T> {
            let key = (loc.file.id, loc.offset);
            if memo.key != Some(key) {
                memo.ops = loc.file.ops(loc)?.into_iter().map(Some).collect();
                memo.key = Some(key);
            }
            let op = match memo.ops.get_mut(loc.index as usize) {
                Some(slot) => slot.take(),
                None => None,
            };
            // Asked for twice: decode again.
            let op = match op {
                Some(op) => Some(op),
                None => loc.file.op(loc),
            };
            op.and_then(T::from_op)
        }

        /// Page `page` of the store file numbered `file`, from the cache or
        /// read by `load`. `None` when `load` finds no page that checks
        /// (counted).
        #[cfg_attr(target_arch = "wasm32", allow(dead_code))] // no file system there
        pub(crate) fn page(
            &self,
            file: u64,
            page: u64,
            load: impl FnOnce() -> Option<Vec<u8>>,
        ) -> Option<Arc<[u8]>> {
            // A page is keyed past every op index of a log record.
            let key = (file, page, u32::MAX);
            {
                let mut lru = self.lru.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(entry) = lru.entries.get_mut(&key) {
                    if let Cached::Page(p) = &entry.value {
                        entry.used = true;
                        self.hits.fetch_add(1, Ordering::Relaxed);
                        return Some(Arc::clone(p));
                    }
                }
            }
            self.misses.fetch_add(1, Ordering::Relaxed);
            let Some(bytes) = load() else {
                self.read_errors.fetch_add(1, Ordering::Relaxed);
                return None;
            };
            let found: Arc<[u8]> = Arc::from(bytes);
            let bytes = found.len() + ENTRY_OVERHEAD;
            let capacity = self.capacity();
            if bytes <= capacity {
                let mut lru = self.lru.lock().unwrap_or_else(|e| e.into_inner());
                lru.insert(key, Cached::Page(Arc::clone(&found)), bytes, true);
                lru.evict_to(capacity);
            }
            Some(found)
        }

        /// Drop every record read from log file `file`: nothing points
        /// into it any more.
        pub(crate) fn forget_file(&self, file: u64) {
            let mut lru = self.lru.lock().unwrap_or_else(|e| e.into_inner());
            let Lru {
                entries,
                ring,
                free,
                bytes,
                ..
            } = &mut *lru;
            entries.retain(|key, entry| {
                let keep = key.0 != file;
                if !keep {
                    ring[entry.slot] = None;
                    free.push(entry.slot);
                    *bytes -= entry.bytes;
                }
                keep
            });
            lru.compact();
        }

        /// Count a read that failed.
        pub(crate) fn note_read_error(&self) {
            self.read_errors.fetch_add(1, Ordering::Relaxed);
        }

        pub(crate) fn stats(&self) -> ValueCacheStats {
            let lru = self.lru.lock().unwrap_or_else(|e| e.into_inner());
            ValueCacheStats {
                capacity: self.capacity(),
                bytes: lru.bytes,
                entries: lru.entries.len(),
                hits: self.hits.load(Ordering::Relaxed),
                misses: self.misses.load(Ordering::Relaxed),
                read_errors: self.read_errors.load(Ordering::Relaxed),
            }
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use crate::model::{Node, Properties};

        fn node(id: u64) -> Cached {
            Cached::Node(Arc::new(Node {
                id,
                uuid: [0; 16],
                kind: "N".into(),
                title: String::new(),
                body: String::new(),
                body_html: String::new(),
                created_at: 0,
                updated_at: 0,
                properties: Properties::new(),
            }))
        }

        fn key(i: u64) -> Key {
            (1, i, 0)
        }

        fn held(lru: &Lru) -> Vec<u64> {
            let mut ids: Vec<u64> = lru.entries.keys().map(|k| k.1).collect();
            ids.sort_unstable();
            ids
        }

        /// Every entry sits in the slot it names, and the free slots are
        /// the empty ones.
        fn consistent(lru: &Lru) {
            for (k, e) in &lru.entries {
                assert_eq!(lru.ring[e.slot], Some(*k));
            }
            let taken = lru.ring.iter().filter(|s| s.is_some()).count();
            assert_eq!(taken, lru.entries.len());
            assert_eq!(taken + lru.free.len(), lru.ring.len());
            assert_eq!(
                lru.bytes,
                lru.entries.values().map(|e| e.bytes).sum::<usize>()
            );
        }

        #[test]
        fn a_record_read_since_the_eviction_passed_stays() {
            let mut lru = Lru::default();
            for i in 0..4 {
                lru.insert(key(i), node(i), 10, false);
            }
            lru.entries.get_mut(&key(0)).unwrap().used = true;
            lru.insert(key(4), node(4), 10, false);
            lru.evict_to(40);
            assert_eq!(held(&lru), [0, 2, 3, 4]);
            consistent(&lru);
        }

        #[test]
        fn when_every_record_was_read_the_eviction_goes_round_once() {
            let mut lru = Lru::default();
            for i in 0..4 {
                lru.insert(key(i), node(i), 10, true);
            }
            lru.evict_to(30);
            assert_eq!(held(&lru), [1, 2, 3]);
            assert!(lru.entries.values().all(|e| !e.used));
            consistent(&lru);
        }

        #[test]
        fn the_records_stay_within_the_budget_and_reuse_free_slots() {
            let mut lru = Lru::default();
            for i in 0..1_000 {
                lru.insert(key(i), node(i), 10, i % 3 == 0);
                lru.evict_to(100);
                assert!(lru.bytes <= 100);
            }
            assert_eq!(lru.entries.len(), 10);
            assert!(lru.ring.len() <= 11, "{} slots", lru.ring.len());
            consistent(&lru);
        }

        #[test]
        fn writing_a_record_again_replaces_it_in_place() {
            let mut lru = Lru::default();
            lru.insert(key(1), node(1), 10, false);
            lru.insert(key(1), node(1), 25, true);
            assert_eq!(lru.entries.len(), 1);
            assert_eq!(lru.bytes, 25);
            assert!(lru.entries[&key(1)].used);
            consistent(&lru);
        }

        #[test]
        fn a_ring_that_lost_most_of_its_records_gives_the_room_back() {
            let mut lru = Lru::default();
            for i in 0..4_000 {
                lru.insert(key(i), node(i), 10, false);
            }
            lru.evict_to(10 * 100);
            lru.compact();
            assert_eq!(lru.entries.len(), 100);
            assert_eq!(lru.ring.len(), 100);
            assert!(lru.free.is_empty());
            consistent(&lru);
            lru.evict_to(10 * 50);
            assert_eq!(lru.entries.len(), 50);
            consistent(&lru);
        }
    }
}
