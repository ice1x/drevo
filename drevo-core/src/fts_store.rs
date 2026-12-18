//! Where a full-text index keeps its postings: in memory, or in a file next
//! to the log of the graph it follows.
//!
//! Both keep the same documents: for every record, its trigrams with their
//! frequencies and its length. In memory they are hash maps. On disk they
//! are a segment, every trigram's postings sorted by record and written one
//! after another, plus the records changed since the segment was written,
//! held in memory up to a budget and then merged into a new segment.
//! Ranking reads both the same way, through [`Base`], so a search answers
//! the same wherever the postings are.

use std::collections::HashMap;

use crate::bm25::bm25_idf;
use crate::map_room::shrink_if_sparse;
use crate::native_fts::FtsMatch;
use crate::tokenizer;

/// BM25 term-frequency saturation, as in [`FtsRanking::default`](crate::model::FtsRanking::default).
const K1: f32 = 1.2;
/// BM25 length-normalisation, as in [`FtsRanking::default`](crate::model::FtsRanking::default).
const B: f32 = 0.75;

/// A document's trigram frequencies and its length (every occurrence
/// counted).
pub(crate) type Doc = (HashMap<String, u32>, u32);

/// A document as a transaction left it, or `None` once deleted.
pub(crate) type ChangedDoc = Option<Doc>;

/// The postings of one trigram.
pub(crate) enum Posting<'a> {
    /// Record id to term frequency, as the memory store keeps them.
    Map(&'a HashMap<u64, u32>),
    /// `(record id, term frequency, document length)`, sorted by id.
    #[cfg_attr(target_arch = "wasm32", allow(dead_code))] // no disk there
    Sorted(Vec<(u64, u32, u32)>),
}

impl Posting<'_> {
    fn len(&self) -> usize {
        match self {
            Posting::Map(m) => m.len(),
            Posting::Sorted(v) => v.len(),
        }
    }

    fn find(v: &[(u64, u32, u32)], id: u64) -> Option<&(u64, u32, u32)> {
        v.binary_search_by_key(&id, |e| e.0).ok().map(|i| &v[i])
    }

    fn contains(&self, id: u64) -> bool {
        match self {
            Posting::Map(m) => m.contains_key(&id),
            Posting::Sorted(v) => Self::find(v, id).is_some(),
        }
    }

    /// The term frequency of `id`.
    fn tf(&self, id: u64) -> Option<u32> {
        match self {
            Posting::Map(m) => m.get(&id).copied(),
            Posting::Sorted(v) => Self::find(v, id).map(|e| e.1),
        }
    }

    /// The document length of `id`, when the postings carry it.
    fn dl(&self, id: u64) -> Option<u32> {
        match self {
            Posting::Map(_) => None,
            Posting::Sorted(v) => Self::find(v, id).map(|e| e.2),
        }
    }

    fn ids(&self) -> Box<dyn Iterator<Item = u64> + '_> {
        match self {
            Posting::Map(m) => Box::new(m.keys().copied()),
            Posting::Sorted(v) => Box::new(v.iter().map(|e| e.0)),
        }
    }
}

/// The indexed documents, as ranking reads them.
pub(crate) trait Base {
    /// The number of documents.
    fn n(&self) -> u64;
    /// The sum of every document length.
    fn total_len(&self) -> u64;
    /// The length of document `id`, or `None` when it is not indexed.
    fn doc_len(&self, id: u64) -> Option<u32>;
    /// The postings of `trigram`, or `None` when no document holds it.
    fn posting(&self, trigram: &str) -> Option<Posting<'_>>;
}

/// The postings, in memory or on disk.
pub(crate) enum TrigramStore {
    Memory(MemStore),
    #[cfg(not(target_arch = "wasm32"))]
    Disk(on_disk::DiskStore),
}

impl Default for TrigramStore {
    fn default() -> Self {
        TrigramStore::Memory(MemStore::default())
    }
}

impl TrigramStore {
    /// Postings in a file at `path`.
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn on_disk(path: std::path::PathBuf) -> std::io::Result<Self> {
        Ok(TrigramStore::Disk(on_disk::DiskStore::new(path)?))
    }

    /// The same kind of store, empty.
    pub(crate) fn emptied(&mut self) {
        match self {
            TrigramStore::Memory(m) => *m = MemStore::default(),
            #[cfg(not(target_arch = "wasm32"))]
            TrigramStore::Disk(d) => d.clear(),
        }
    }

    /// Index document `id`, replacing what it held before.
    pub(crate) fn insert(&mut self, id: u64, doc: Doc) {
        match self {
            TrigramStore::Memory(m) => m.insert(id, doc),
            #[cfg(not(target_arch = "wasm32"))]
            TrigramStore::Disk(d) => d.insert(id, Some(doc)),
        }
    }

    /// Drop document `id`, if indexed.
    pub(crate) fn remove(&mut self, id: u64) {
        match self {
            TrigramStore::Memory(m) => m.remove(id),
            #[cfg(not(target_arch = "wasm32"))]
            TrigramStore::Disk(d) => d.insert(id, None),
        }
    }

    /// The room the memory store keeps for documents and lengths.
    #[cfg(test)]
    pub(crate) fn room(&self) -> (usize, usize) {
        match self {
            TrigramStore::Memory(m) => (m.docs.capacity(), m.doc_len.capacity()),
            #[cfg(not(target_arch = "wasm32"))]
            TrigramStore::Disk(_) => (0, 0),
        }
    }

    fn base(&self) -> &dyn Base {
        match self {
            TrigramStore::Memory(m) => m,
            #[cfg(not(target_arch = "wasm32"))]
            TrigramStore::Disk(d) => d,
        }
    }

    /// The number of indexed documents.
    pub(crate) fn len(&self) -> usize {
        usize::try_from(self.base().n()).unwrap_or(usize::MAX)
    }

    /// The number of indexed documents holding every one of `trigrams`.
    pub(crate) fn trigram_df(&self, trigrams: &[String]) -> u64 {
        if trigrams.is_empty() {
            return 0;
        }
        let base = self.base();
        let mut lists = Vec::with_capacity(trigrams.len());
        for t in trigrams {
            match base.posting(t) {
                Some(list) => lists.push(list),
                None => return 0,
            }
        }
        lists.sort_by_key(Posting::len);
        let Some((first, rest)) = lists.split_first() else {
            return 0;
        };
        first
            .ids()
            .filter(|id| rest.iter().all(|l| l.contains(*id)))
            .count() as u64
    }

    /// Up to `limit` `(id, score)` pairs for `query`, by descending BM25
    /// score, with every document in `changed` replaced by its entry (or
    /// removed, for `None`).
    ///
    /// With [`FtsMatch::All`] a document matches only if it contains every
    /// query trigram, which approximates substring matching; each query
    /// trigram then adds its BM25 weight. With [`FtsMatch::Any`] the same
    /// rule applies to each word of the query on its own, and a document
    /// scores the sum over the words it matches.
    pub(crate) fn rank(
        &self,
        query: &str,
        limit: usize,
        mode: FtsMatch,
        changed: &HashMap<u64, ChangedDoc>,
    ) -> Vec<(u64, f32)> {
        rank(self.base(), query, limit, mode, changed)
    }
}

fn rank(
    base: &dyn Base,
    query: &str,
    limit: usize,
    mode: FtsMatch,
    changed: &HashMap<u64, ChangedDoc>,
) -> Vec<(u64, f32)> {
    if limit == 0 {
        return Vec::new();
    }
    // Corpus size and total length, each changed document counted as the
    // transaction left it.
    let mut n = base.n();
    let mut total_len = base.total_len();
    for (id, doc) in changed {
        if let Some(dl) = base.doc_len(*id) {
            n -= 1;
            total_len -= u64::from(dl);
        }
        if let Some((_, dl)) = doc {
            n += 1;
            total_len += u64::from(*dl);
        }
    }
    if n == 0 {
        return Vec::new();
    }
    let avgdl = total_len as f32 / n as f32;

    // Query trigrams, normalised and deduped as documents are: one set for
    // the whole query, or one per distinct word.
    let terms: Vec<Vec<String>> = match mode {
        FtsMatch::All => vec![tokenizer::extract_trigrams(query, "")],
        FtsMatch::Any => {
            let mut words = tokenizer::words(query);
            words.sort_unstable();
            words.dedup();
            words.iter().map(|w| tokenizer::trigrams(w)).collect()
        }
    };
    let mut scores: HashMap<u64, f32> = HashMap::new();
    for q_trigrams in terms.iter().filter(|t| !t.is_empty()) {
        score(base, q_trigrams, n, avgdl, changed, &mut scores);
    }

    let mut ranked: Vec<(u64, f32)> = scores.into_iter().collect();
    // Highest score first; ties broken by ascending id for determinism.
    ranked.sort_by(|a, b| {
        b.1.partial_cmp(&a.1)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then(a.0.cmp(&b.0))
    });
    ranked.truncate(limit);
    ranked
}

/// Add to `scores` the BM25 weight of `q_trigrams` for every document that
/// holds all of them, in a corpus of `n` documents of average length
/// `avgdl` (both counted with `changed` applied).
fn score(
    base: &dyn Base,
    q_trigrams: &[String],
    n: u64,
    avgdl: f32,
    changed: &HashMap<u64, ChangedDoc>,
    scores: &mut HashMap<u64, f32>,
) {
    let postings: Vec<Option<Posting<'_>>> = q_trigrams.iter().map(|t| base.posting(t)).collect();

    // Candidates: the indexed documents holding every query trigram (the
    // intersection of the posting lists; a trigram with no list leaves none),
    // less the changed ones, plus the changed documents that hold every query
    // trigram.
    let indexed: Option<Vec<&Posting<'_>>> = postings.iter().map(Option::as_ref).collect();
    let mut candidates: Vec<u64> = match indexed {
        Some(mut lists) if !lists.is_empty() => {
            lists.sort_by_key(|l| l.len());
            let (first, rest) = lists.split_at(1);
            first[0]
                .ids()
                .filter(|id| rest.iter().all(|list| list.contains(*id)))
                .filter(|id| !changed.contains_key(id))
                .collect()
        }
        _ => Vec::new(),
    };
    candidates.extend(changed.iter().filter_map(|(id, doc)| {
        let (freqs, _) = doc.as_ref()?;
        q_trigrams
            .iter()
            .all(|t| freqs.contains_key(t))
            .then_some(*id)
    }));
    if candidates.is_empty() {
        return;
    }

    // BM25 over the candidates, summing each query trigram's weight.
    for (trigram, posting) in q_trigrams.iter().zip(&postings) {
        // Documents holding the trigram: the indexed ones that did not
        // change, plus the changed ones that hold it now.
        let mut df = posting.as_ref().map_or(0, |list| list.len() as u64);
        for (id, doc) in changed {
            if posting.as_ref().is_some_and(|list| list.contains(*id)) {
                df -= 1;
            }
            if doc
                .as_ref()
                .is_some_and(|(freqs, _)| freqs.contains_key(trigram))
            {
                df += 1;
            }
        }
        let idf = bm25_idf(n, df);
        for &id in &candidates {
            let (tf, dl) = match changed.get(&id) {
                Some(Some((freqs, dl))) => (freqs.get(trigram).copied().unwrap_or(0), *dl),
                _ => {
                    let list = posting.as_ref();
                    (
                        list.and_then(|l| l.tf(id)).unwrap_or(0),
                        list.and_then(|l| l.dl(id))
                            .or_else(|| base.doc_len(id))
                            .unwrap_or(0),
                    )
                }
            };
            let (tf, dl) = (tf as f32, dl as f32);
            let denom = tf + K1 * (1.0 - B + B * dl / avgdl.max(f32::MIN_POSITIVE));
            let contribution = idf * (tf * (K1 + 1.0)) / denom.max(f32::MIN_POSITIVE);
            *scores.entry(id).or_insert(0.0) += contribution;
        }
    }
}

/// The postings in hash maps.
#[derive(Default)]
pub(crate) struct MemStore {
    /// trigram → (record id → term frequency in that record).
    postings: HashMap<String, HashMap<u64, u32>>,
    /// record id → its trigram frequencies (the forward index, so a record
    /// can be removed or re-indexed without scanning every posting list).
    docs: HashMap<u64, HashMap<String, u32>>,
    /// record id → document length, for BM25.
    doc_len: HashMap<u64, u32>,
    /// Sum of every document length.
    total_len: u64,
}

impl MemStore {
    fn insert(&mut self, id: u64, (freqs, dl): Doc) {
        self.remove(id);
        for (t, &tf) in &freqs {
            self.postings.entry(t.clone()).or_default().insert(id, tf);
        }
        self.total_len += u64::from(dl);
        self.doc_len.insert(id, dl);
        self.docs.insert(id, freqs);
    }

    fn remove(&mut self, id: u64) {
        let Some(freqs) = self.docs.remove(&id) else {
            return;
        };
        for trigram in freqs.keys() {
            if let Some(posting) = self.postings.get_mut(trigram) {
                posting.remove(&id);
                if posting.is_empty() {
                    self.postings.remove(trigram);
                } else {
                    shrink_if_sparse(posting);
                }
            }
        }
        if let Some(dl) = self.doc_len.remove(&id) {
            self.total_len -= u64::from(dl);
        }
        shrink_if_sparse(&mut self.docs);
        shrink_if_sparse(&mut self.doc_len);
        shrink_if_sparse(&mut self.postings);
    }
}

impl Base for MemStore {
    fn n(&self) -> u64 {
        self.docs.len() as u64
    }

    fn total_len(&self) -> u64 {
        self.total_len
    }

    fn doc_len(&self, id: u64) -> Option<u32> {
        self.doc_len.get(&id).copied()
    }

    fn posting(&self, trigram: &str) -> Option<Posting<'_>> {
        self.postings.get(trigram).map(Posting::Map)
    }
}

#[cfg(not(target_arch = "wasm32"))]
pub(crate) mod on_disk {
    //! The postings in a segment file, and the changes since it was written.

    use std::collections::{BTreeMap, HashMap};
    use std::fs::{File, OpenOptions};
    use std::io::{BufWriter, Write};
    use std::path::PathBuf;

    use super::{Base, ChangedDoc, Posting};

    /// How much memory the changes not yet merged may take before they are
    /// written into a new segment, at least.
    const CHANGES_BUDGET: usize = 1 << 20;
    /// A merge rewrites the whole segment, so the changes may also take this
    /// share of the segment file: each merge is paid for by changes
    /// proportional to what it rewrites, and the bytes written stay linear in
    /// the data.
    const SEGMENT_SHARE: u64 = 16;
    /// What one changed document costs next to its trigrams.
    const DOC_COST: usize = 96;
    /// What one trigram of a changed document costs.
    const TRIGRAM_COST: usize = 72;
    /// One posting in the file: record id, term frequency, document length.
    const POSTING: usize = 16;
    /// One document in the file: record id, document length.
    const DOC: usize = 12;
    /// How many entries a merge reads from the old segment at a time.
    const READ_CHUNK: usize = 4096;

    /// The postings written to a file.
    #[derive(Default)]
    struct Segment {
        /// Every trigram, sorted, with where its postings start in the file
        /// and how many there are.
        dir: Vec<(Box<str>, u64, u32)>,
        /// Where the documents start in the file, sorted by id.
        docs_at: u64,
        /// How many documents the segment holds.
        docs: u64,
        /// The largest id in the segment, so a new record skips the lookup.
        max_id: u64,
        /// The sum of their lengths.
        total_len: u64,
    }

    /// A segment file and the changes since it was written.
    pub(crate) struct DiskStore {
        path: PathBuf,
        file: File,
        seg: Segment,
        /// Documents changed since the segment was written: the new
        /// document, or `None` for one deleted.
        changes: HashMap<u64, ChangedDoc>,
        /// What `changes` takes, roughly.
        changes_bytes: usize,
        /// Documents, counting the changes.
        n: u64,
        /// Sum of document lengths, counting the changes.
        total_len: u64,
        /// The smallest budget for the changes, [`CHANGES_BUDGET`] but in
        /// tests.
        min_budget: usize,
        /// Bytes written into segments since the store was made.
        #[cfg(test)]
        written: u64,
    }

    fn read_at(file: &File, buf: &mut [u8], offset: u64) -> std::io::Result<()> {
        crate::disk_values::read_exact_at(file, buf, offset)
    }

    impl DiskStore {
        pub(crate) fn new(path: PathBuf) -> std::io::Result<Self> {
            let file = OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(true)
                .open(&path)?;
            Ok(DiskStore {
                path,
                file,
                seg: Segment::default(),
                changes: HashMap::new(),
                changes_bytes: 0,
                n: 0,
                total_len: 0,
                min_budget: CHANGES_BUDGET,
                #[cfg(test)]
                written: 0,
            })
        }

        /// Drop every document.
        pub(crate) fn clear(&mut self) {
            self.seg = Segment::default();
            self.changes = HashMap::new();
            self.changes_bytes = 0;
            self.n = 0;
            self.total_len = 0;
            let _ = self.file.set_len(0);
        }

        /// The length of `id` in the segment, if it holds it.
        fn seg_doc_len(&self, id: u64) -> Option<u32> {
            if self.seg.docs == 0 || id > self.seg.max_id {
                return None;
            }
            let (mut lo, mut hi) = (0u64, self.seg.docs);
            let mut entry = [0u8; DOC];
            while lo < hi {
                let mid = lo + (hi - lo) / 2;
                read_at(&self.file, &mut entry, self.seg.docs_at + mid * DOC as u64).ok()?;
                let (at, dl) = decode_doc(&entry);
                match at.cmp(&id) {
                    std::cmp::Ordering::Equal => return Some(dl),
                    std::cmp::Ordering::Less => lo = mid + 1,
                    std::cmp::Ordering::Greater => hi = mid,
                }
            }
            None
        }

        /// The postings of the segment for directory entry `i`.
        fn seg_posting(&self, i: usize) -> Vec<(u64, u32, u32)> {
            let (_, at, count) = &self.seg.dir[i];
            let mut buf = vec![0u8; *count as usize * POSTING];
            if read_at(&self.file, &mut buf, *at).is_err() {
                return Vec::new();
            }
            buf.chunks_exact(POSTING).map(decode_posting).collect()
        }

        fn seg_find(&self, trigram: &str) -> Option<usize> {
            self.seg.dir.binary_search_by(|e| (*e.0).cmp(trigram)).ok()
        }

        /// The length `id` has now, counting the changes.
        fn current_len(&self, id: u64) -> Option<u32> {
            match self.changes.get(&id) {
                Some(Some((_, dl))) => Some(*dl),
                Some(None) => None,
                None => self.seg_doc_len(id),
            }
        }

        /// Replace document `id` with `doc`, or drop it for `None`.
        pub(crate) fn insert(&mut self, id: u64, doc: ChangedDoc) {
            if let Some(dl) = self.current_len(id) {
                self.n -= 1;
                self.total_len -= u64::from(dl);
            }
            if let Some((_, dl)) = &doc {
                self.n += 1;
                self.total_len += u64::from(*dl);
            }
            let in_segment = self.seg_doc_len(id).is_some();
            let cost =
                |d: &ChangedDoc| DOC_COST + d.as_ref().map_or(0, |(f, _)| f.len() * TRIGRAM_COST);
            if let Some(old) = self.changes.get(&id) {
                self.changes_bytes -= cost(old);
            }
            if doc.is_none() && !in_segment {
                // Never written: forgetting it is enough.
                self.changes.remove(&id);
                shrink_if_sparse(&mut self.changes);
            } else {
                self.changes_bytes += cost(&doc);
                self.changes.insert(id, doc);
            }
            if self.changes_bytes > self.budget() {
                // A failed merge keeps the changes in memory; the next one
                // tries again.
                let _ = self.merge();
            }
        }

        /// How much memory the changes may take before a merge: the larger of
        /// the smallest budget and a [`SEGMENT_SHARE`]th of the segment file.
        fn budget(&self) -> usize {
            let segment = self.seg.docs_at + self.seg.docs * DOC as u64;
            self.min_budget
                .max(usize::try_from(segment / SEGMENT_SHARE).unwrap_or(usize::MAX))
        }

        /// Write the segment and the changes into a new segment, and drop
        /// the changes.
        fn merge(&mut self) -> std::io::Result<()> {
            let next_path = {
                let mut p = self.path.clone().into_os_string();
                p.push(".next");
                PathBuf::from(p)
            };
            let next = OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(true)
                .open(&next_path)?;
            let result = self.write_merged(&next);
            let seg = match result {
                Ok(seg) => seg,
                Err(e) => {
                    let _ = std::fs::remove_file(&next_path);
                    return Err(e);
                }
            };
            std::fs::rename(&next_path, &self.path)?;
            #[cfg(test)]
            {
                self.written += next.metadata()?.len();
            }
            self.file = next;
            self.seg = seg;
            self.changes = HashMap::new();
            self.changes_bytes = 0;
            Ok(())
        }

        fn write_merged(&self, next: &File) -> std::io::Result<Segment> {
            // The changed documents' postings, by trigram, sorted by id.
            let mut added: BTreeMap<&str, Vec<(u64, u32, u32)>> = BTreeMap::new();
            for (id, doc) in &self.changes {
                if let Some((freqs, dl)) = doc {
                    for (t, tf) in freqs {
                        added.entry(t.as_str()).or_default().push((*id, *tf, *dl));
                    }
                }
            }
            for list in added.values_mut() {
                list.sort_unstable_by_key(|e| e.0);
            }

            let mut out = BufWriter::with_capacity(1 << 16, next);
            let mut seg = Segment::default();
            let mut at = 0u64;
            let mut write_list = |trigram: &str,
                                  list: &[(u64, u32, u32)],
                                  out: &mut BufWriter<&File>,
                                  seg: &mut Segment|
             -> std::io::Result<()> {
                if list.is_empty() {
                    return Ok(());
                }
                for e in list {
                    out.write_all(&encode_posting(*e))?;
                }
                seg.dir.push((trigram.into(), at, list.len() as u32));
                at += (list.len() * POSTING) as u64;
                Ok(())
            };

            // Merge the old directory and the added trigrams, both sorted.
            let mut old = 0usize;
            let mut new = added.iter().peekable();
            loop {
                let take_old = match (self.seg.dir.get(old), new.peek()) {
                    (None, None) => break,
                    (Some(_), None) => Some(true),
                    (None, Some(_)) => Some(false),
                    (Some(o), Some((t, _))) => match (*o.0).cmp(*t) {
                        std::cmp::Ordering::Less => Some(true),
                        std::cmp::Ordering::Greater => Some(false),
                        std::cmp::Ordering::Equal => None,
                    },
                };
                match take_old {
                    Some(true) => {
                        let kept = self.kept(old);
                        write_list(&self.seg.dir[old].0, &kept, &mut out, &mut seg)?;
                        old += 1;
                    }
                    Some(false) => {
                        if let Some((t, list)) = new.next() {
                            write_list(t, list, &mut out, &mut seg)?;
                        }
                    }
                    None => {
                        let kept = self.kept(old);
                        if let Some((t, list)) = new.next() {
                            let merged = merge_sorted(&kept, list);
                            write_list(t, &merged, &mut out, &mut seg)?;
                        }
                        old += 1;
                    }
                }
            }

            // The documents: the old ones not changed, and the changed ones
            // still there, by id.
            seg.docs_at = at;
            let mut fresh: Vec<(u64, u32)> = self
                .changes
                .iter()
                .filter_map(|(id, d)| d.as_ref().map(|(_, dl)| (*id, *dl)))
                .collect();
            fresh.sort_unstable_by_key(|e| e.0);
            let mut fresh = fresh.into_iter().peekable();
            let emit = |id: u64, dl: u32, out: &mut BufWriter<&File>, seg: &mut Segment| {
                seg.docs += 1;
                seg.max_id = seg.max_id.max(id);
                seg.total_len += u64::from(dl);
                out.write_all(&encode_doc(id, dl))
            };
            let mut start = 0u64;
            let mut buf = vec![0u8; READ_CHUNK * DOC];
            while start < self.seg.docs {
                let count = (self.seg.docs - start).min(READ_CHUNK as u64) as usize;
                let chunk = &mut buf[..count * DOC];
                read_at(&self.file, chunk, self.seg.docs_at + start * DOC as u64)?;
                for entry in chunk.chunks_exact(DOC) {
                    let (id, dl) = decode_doc(entry);
                    while let Some(&(fid, fdl)) = fresh.peek() {
                        if fid >= id {
                            break;
                        }
                        emit(fid, fdl, &mut out, &mut seg)?;
                        fresh.next();
                    }
                    if !self.changes.contains_key(&id) {
                        emit(id, dl, &mut out, &mut seg)?;
                    }
                }
                start += count as u64;
            }
            for (fid, fdl) in fresh {
                emit(fid, fdl, &mut out, &mut seg)?;
            }
            out.flush()?;
            seg.dir.shrink_to_fit();
            Ok(seg)
        }

        /// The segment's postings for directory entry `i`, less the changed
        /// documents.
        fn kept(&self, i: usize) -> Vec<(u64, u32, u32)> {
            let mut list = self.seg_posting(i);
            if !self.changes.is_empty() {
                list.retain(|e| !self.changes.contains_key(&e.0));
            }
            list
        }
    }

    impl Drop for DiskStore {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.path);
        }
    }

    impl Base for DiskStore {
        fn n(&self) -> u64 {
            self.n
        }

        fn total_len(&self) -> u64 {
            self.total_len
        }

        fn doc_len(&self, id: u64) -> Option<u32> {
            self.current_len(id)
        }

        fn posting(&self, trigram: &str) -> Option<Posting<'_>> {
            let mut list = match self.seg_find(trigram) {
                Some(i) => self.kept(i),
                None => Vec::new(),
            };
            let before = list.len();
            for (id, doc) in &self.changes {
                if let Some((freqs, dl)) = doc {
                    if let Some(tf) = freqs.get(trigram) {
                        list.push((*id, *tf, *dl));
                    }
                }
            }
            if list.len() > before {
                list.sort_unstable_by_key(|e| e.0);
            }
            (!list.is_empty()).then_some(Posting::Sorted(list))
        }
    }

    use crate::map_room::shrink_if_sparse;

    fn merge_sorted(a: &[(u64, u32, u32)], b: &[(u64, u32, u32)]) -> Vec<(u64, u32, u32)> {
        let mut out = Vec::with_capacity(a.len() + b.len());
        let (mut i, mut j) = (0, 0);
        while i < a.len() && j < b.len() {
            if a[i].0 <= b[j].0 {
                out.push(a[i]);
                i += 1;
            } else {
                out.push(b[j]);
                j += 1;
            }
        }
        out.extend_from_slice(&a[i..]);
        out.extend_from_slice(&b[j..]);
        out
    }

    fn encode_posting((id, tf, dl): (u64, u32, u32)) -> [u8; POSTING] {
        let mut b = [0u8; POSTING];
        b[..8].copy_from_slice(&id.to_le_bytes());
        b[8..12].copy_from_slice(&tf.to_le_bytes());
        b[12..].copy_from_slice(&dl.to_le_bytes());
        b
    }

    fn decode_posting(b: &[u8]) -> (u64, u32, u32) {
        let mut id = [0u8; 8];
        let mut tf = [0u8; 4];
        let mut dl = [0u8; 4];
        id.copy_from_slice(&b[..8]);
        tf.copy_from_slice(&b[8..12]);
        dl.copy_from_slice(&b[12..16]);
        (
            u64::from_le_bytes(id),
            u32::from_le_bytes(tf),
            u32::from_le_bytes(dl),
        )
    }

    fn encode_doc(id: u64, dl: u32) -> [u8; DOC] {
        let mut b = [0u8; DOC];
        b[..8].copy_from_slice(&id.to_le_bytes());
        b[8..].copy_from_slice(&dl.to_le_bytes());
        b
    }

    fn decode_doc(b: &[u8]) -> (u64, u32) {
        let mut id = [0u8; 8];
        let mut dl = [0u8; 4];
        id.copy_from_slice(&b[..8]);
        dl.copy_from_slice(&b[8..12]);
        (u64::from_le_bytes(id), u32::from_le_bytes(dl))
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        /// A store in a fresh file under the temp dir; its `Drop` removes it.
        fn store(case: &str, min_budget: usize) -> DiskStore {
            let path =
                std::env::temp_dir().join(format!("drevo_fts_store_{case}_{}", std::process::id()));
            let mut store = DiskStore::new(path).unwrap();
            store.min_budget = min_budget;
            store
        }

        /// Document `i`: 40 trigrams, 8 of them its own, the rest shared.
        fn doc(i: u64) -> ChangedDoc {
            let mut freqs = HashMap::new();
            for t in 0..8 {
                freqs.insert(format!("u{i}.{t}"), 1);
            }
            for t in 0..32 {
                freqs.insert(format!("s{}", (i + t) % 500), 1);
            }
            Some((freqs, 40))
        }

        /// Indexing a large number of documents writes each of their bytes a
        /// bounded number of times. With a fixed budget for the changes, every
        /// merge rewrote the whole segment: the bytes written grew with the
        /// square of the segment, and loading 100,000 nodes into a database
        /// on disk took more than an hour.
        #[test]
        fn indexing_writes_each_byte_a_bounded_number_of_times() {
            let mut store = store("bounded", 16 << 10);
            for i in 0..6_000 {
                store.insert(i, doc(i));
            }
            store.merge().unwrap();
            let size = store.file.metadata().unwrap().len();
            let ratio = store.written as f64 / size as f64;
            assert!(
                ratio < 150.0,
                "{} bytes written for a {size}-byte segment: {ratio:.0} times its size",
                store.written
            );
        }

        /// A larger budget does not change what a search reads.
        #[test]
        fn the_postings_are_the_same_after_any_number_of_merges() {
            let mut store = store("same", 4 << 10);
            for i in 0..2_000 {
                store.insert(i, doc(i));
            }
            for i in (0..2_000).step_by(3) {
                store.insert(i, None);
            }
            let live: Vec<u64> = (0..2_000).filter(|i| i % 3 != 0).collect();
            assert_eq!(store.n(), live.len() as u64);
            let ids = |store: &DiskStore, t: &str| -> Vec<u64> {
                match store.posting(t) {
                    Some(p) => p.ids().collect(),
                    None => Vec::new(),
                }
            };
            let s7: Vec<u64> = live
                .iter()
                .copied()
                .filter(|i| (0..32).any(|t| (i + t) % 500 == 7))
                .collect();
            assert_eq!(ids(&store, "s7"), s7);
            assert_eq!(ids(&store, "u1.3"), vec![1]);
            assert!(ids(&store, "u3.3").is_empty());
            store.merge().unwrap();
            assert_eq!(ids(&store, "s7"), s7);
            assert_eq!(store.doc_len(1), Some(40));
            assert_eq!(store.doc_len(3), None);
        }
    }
}
