//! The checkpoint a compaction leaves next to a store's log
//! (`<log>.checkpoint`): what the compacted log holds, without the values.
//!
//! It names the log it belongs to by its length and a fingerprint of its
//! bytes, and keeps the id counters and every record's place in the graph:
//! for a node, where it is in the log, its kind and its title; for a
//! relationship, where it is, its two ends and its kind. A store opened on
//! disk loads it instead of decoding every record of the log, then reads the
//! log from where the records end (embeddings, prepared transactions, the
//! id marks, then whatever was written after the compaction).
//!
//! The file is a magic number, a [`Head`], the node and relationship
//! entries, and a SHA-256 of all of it: a file that does not check, or does
//! not match the log, is not used, and the store reads its whole log as
//! before. For an encrypted store the file is sealed like the other
//! sidecars.

use std::collections::HashMap;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::wal_format::SealKey;

/// The sidecar name.
pub(crate) const SIDECAR: &str = "checkpoint";

/// What a sealed checkpoint is sealed for.
const CONTEXT: &[u8] = b"drevo checkpoint";

const MAGIC: &[u8; 8] = b"DRVCKPT1";

/// The layout this code writes and reads.
const VERSION: u32 = 1;

fn config() -> impl bincode::config::Config {
    bincode::config::standard()
}

/// What the checkpoint says about the log and the graph, before the entries.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct Head {
    version: u32,
    /// The length of the compacted log.
    pub(crate) log_len: u64,
    /// [`fingerprint`] of the log's first `log_len` bytes.
    pub(crate) fingerprint: [u8; 32],
    /// The log's format, as `wal_format_to_u8` gives it.
    pub(crate) format: u8,
    pub(crate) last_node: u64,
    pub(crate) last_edge: u64,
    pub(crate) last_updated_at: i64,
    /// Where the ops that are not node or relationship records start.
    pub(crate) rest_from: u64,
    /// The bytes the values of the nodes, and of the relationships, take
    /// when read back, by estimate.
    pub(crate) node_bytes: u64,
    pub(crate) edge_bytes: u64,
    /// Node kinds, by the number a [`NodeAt`] names.
    pub(crate) node_kinds: Vec<String>,
    /// Relationship kinds, by their interned number.
    pub(crate) edge_kinds: Vec<String>,
    pub(crate) nodes: u64,
    pub(crate) edges: u64,
}

/// One entry of a checkpoint, as [`Checkpoint::visit`] hands it out.
pub(crate) enum Entry {
    Node(NodeAt),
    Edge(EdgeAt),
}

/// A node's place: its record in the log, its kind and its title.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct NodeAt {
    pub(crate) id: u64,
    pub(crate) offset: u64,
    pub(crate) len: u32,
    pub(crate) kind: u32,
    pub(crate) title: String,
}

/// A relationship's place: its record in the log, its ends and its kind.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct EdgeAt {
    pub(crate) id: u64,
    pub(crate) offset: u64,
    pub(crate) len: u32,
    pub(crate) from: u64,
    pub(crate) to: u64,
    pub(crate) kind: u32,
}

/// A checkpoint read back and checked against its log. Its entries are
/// decoded one at a time by [`Checkpoint::visit`].
pub(crate) struct Checkpoint {
    pub(crate) head: Head,
    data: Vec<u8>,
    entries: usize,
}

impl Checkpoint {
    /// Hand every node entry to `f`, then every relationship entry. `None`
    /// when an entry does not decode or names a kind or a place the
    /// checkpoint does not have: the checkpoint is then not to be used,
    /// whatever was handed out before.
    pub(crate) fn visit(&self, mut f: impl FnMut(Entry)) -> Option<()> {
        let (head, data) = (&self.head, &self.data);
        let mut at = self.entries;
        for _ in 0..head.nodes {
            let (n, used): (NodeAt, usize) =
                bincode::serde::decode_from_slice(data.get(at..)?, config()).ok()?;
            if n.kind as usize >= head.node_kinds.len() || n.offset >= head.log_len {
                return None;
            }
            f(Entry::Node(n));
            at += used;
        }
        for _ in 0..head.edges {
            let (e, used): (EdgeAt, usize) =
                bincode::serde::decode_from_slice(data.get(at..)?, config()).ok()?;
            if e.kind as usize >= head.edge_kinds.len() || e.offset >= head.log_len {
                return None;
            }
            f(Entry::Edge(e));
            at += used;
        }
        (at == data.len()).then_some(())
    }
}

/// A fingerprint of the first `len` bytes of `file`: the length, the first
/// and last 64 KB and sixteen 4 KB blocks spread between them. Telling a
/// log from another one does not need every byte, and reading every byte
/// would cost what the checkpoint saves.
pub(crate) fn fingerprint(file: &std::fs::File, len: u64) -> std::io::Result<[u8; 32]> {
    const EDGE: u64 = 64 * 1024;
    const BLOCK: u64 = 4 * 1024;
    let mut h = Sha256::new();
    h.update(len.to_le_bytes());
    let mut read = |from: u64, n: u64| -> std::io::Result<()> {
        let n = n.min(len.saturating_sub(from));
        let mut buf = vec![0u8; usize::try_from(n).map_err(std::io::Error::other)?];
        crate::disk_values::read_exact_at(file, &mut buf, from)?;
        h.update(&buf);
        Ok(())
    };
    read(0, EDGE)?;
    for i in 1..=16 {
        read(len / 17 * i, BLOCK)?;
    }
    read(len.saturating_sub(EDGE), EDGE)?;
    Ok(h.finalize().into())
}

/// Builds a checkpoint while a compaction writes the log.
#[derive(Default)]
pub(crate) struct Writer {
    body: Vec<u8>,
    nodes: u64,
    edges: u64,
    node_kinds: Vec<String>,
    node_kind_ids: HashMap<String, u32>,
    node_bytes: u64,
    edge_bytes: u64,
    rest_from: u64,
}

impl Writer {
    /// A node record written at `offset`, `len` bytes long.
    pub(crate) fn node(&mut self, node: &crate::model::Node, offset: u64, len: u64, bytes: usize) {
        let kind = match self.node_kind_ids.get(&node.kind) {
            Some(k) => *k,
            None => {
                let k = u32::try_from(self.node_kinds.len()).unwrap_or(u32::MAX);
                self.node_kinds.push(node.kind.clone());
                self.node_kind_ids.insert(node.kind.clone(), k);
                k
            }
        };
        let at = NodeAt {
            id: node.id,
            offset,
            len: u32::try_from(len).unwrap_or(u32::MAX),
            kind,
            title: node.title.clone(),
        };
        // Encoding into a vector cannot fail.
        let _ = bincode::serde::encode_into_std_write(&at, &mut self.body, config());
        self.nodes += 1;
        self.node_bytes += bytes as u64;
        self.rest_from = offset + len;
    }

    /// A relationship record written at `offset`, `len` bytes long; `kind`
    /// is its interned kind.
    pub(crate) fn edge(
        &mut self,
        edge: &crate::model::Edge,
        kind: u32,
        offset: u64,
        len: u64,
        bytes: usize,
    ) {
        let at = EdgeAt {
            id: edge.id,
            offset,
            len: u32::try_from(len).unwrap_or(u32::MAX),
            from: edge.from_id,
            to: edge.to_id,
            kind,
        };
        let _ = bincode::serde::encode_into_std_write(&at, &mut self.body, config());
        self.edges += 1;
        self.edge_bytes += bytes as u64;
        self.rest_from = offset + len;
    }

    /// Where the records end when there are none: after the log's header.
    pub(crate) fn records_start(&mut self, at: u64) {
        if self.nodes == 0 && self.edges == 0 {
            self.rest_from = at;
        }
    }

    /// Write the checkpoint of the compacted log at `log` (`log_len` bytes
    /// in `format`) to `path`, sealed with `key`.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn finish(
        self,
        path: &std::path::Path,
        log: &std::fs::File,
        log_len: u64,
        format: u8,
        counters: (u64, u64, i64),
        edge_kinds: Vec<String>,
        key: Option<&SealKey>,
    ) -> std::io::Result<()> {
        let head = Head {
            version: VERSION,
            log_len,
            fingerprint: fingerprint(log, log_len)?,
            format,
            last_node: counters.0,
            last_edge: counters.1,
            last_updated_at: counters.2,
            rest_from: self.rest_from,
            node_bytes: self.node_bytes,
            edge_bytes: self.edge_bytes,
            node_kinds: self.node_kinds,
            edge_kinds,
            nodes: self.nodes,
            edges: self.edges,
        };
        let mut out = MAGIC.to_vec();
        bincode::serde::encode_into_std_write(&head, &mut out, config())
            .map_err(std::io::Error::other)?;
        out.extend_from_slice(&self.body);
        let sum: [u8; 32] = Sha256::digest(&out).into();
        out.extend_from_slice(&sum);
        crate::sealed_file::write(path, key, CONTEXT, &out)
    }
}

/// The checkpoint at `path`, if there is one that checks and matches the
/// log `log` (currently `log_len_now` bytes long).
pub(crate) fn read(
    path: &std::path::Path,
    key: Option<&SealKey>,
    log: &std::fs::File,
    log_len_now: u64,
) -> Option<Checkpoint> {
    let mut bytes = crate::sealed_file::read(path, key, CONTEXT).ok()??;
    if !bytes.starts_with(MAGIC) || bytes.len() < MAGIC.len() + 32 {
        return None;
    }
    let sum_at = bytes.len() - 32;
    if Sha256::digest(&bytes[..sum_at]).as_slice() != &bytes[sum_at..] {
        return None;
    }
    bytes.truncate(sum_at);
    let data = bytes.split_off(MAGIC.len());
    let (head, entries): (Head, usize) = bincode::serde::decode_from_slice(&data, config()).ok()?;
    if head.version != VERSION
        || head.log_len > log_len_now
        || head.rest_from > head.log_len
        || fingerprint(log, head.log_len).ok()? != head.fingerprint
    {
        return None;
    }
    Some(Checkpoint {
        head,
        data,
        entries,
    })
}

/// Remove the checkpoint at `path`: the log is about to stop matching it.
pub(crate) fn remove(path: &std::path::Path) -> std::io::Result<()> {
    match std::fs::remove_file(path) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A directory of its own, removed at the end of the test.
    struct Dir(std::path::PathBuf);

    impl Dir {
        fn new(name: &str) -> Self {
            let d = std::env::temp_dir()
                .join(format!("drevo_checkpoint_{name}_{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&d);
            std::fs::create_dir_all(&d).unwrap();
            Dir(d)
        }

        fn path(&self) -> &std::path::Path {
            &self.0
        }
    }

    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn file(dir: &std::path::Path, name: &str, bytes: &[u8]) -> std::fs::File {
        let path = dir.join(name);
        std::fs::write(&path, bytes).unwrap();
        std::fs::File::open(path).unwrap()
    }

    fn node(id: u64, kind: &str, title: &str) -> crate::model::Node {
        crate::model::Node {
            id,
            uuid: [0; 16],
            kind: kind.into(),
            title: title.into(),
            body: String::new(),
            body_html: String::new(),
            created_at: 0,
            updated_at: 0,
            properties: crate::model::Properties::new(),
        }
    }

    #[test]
    fn a_fingerprint_tells_logs_apart_whatever_their_length() {
        let dir = Dir::new("fingerprint");
        for len in [0usize, 1, 100, 70_000, 300_000] {
            let bytes: Vec<u8> = (0..len).map(|i| (i % 251) as u8).collect();
            let a = file(dir.path(), "a", &bytes);
            let mut other = bytes.clone();
            if let Some(last) = other.last_mut() {
                *last ^= 1;
            }
            let b = file(dir.path(), "b", &other);
            let len = len as u64;
            assert_eq!(fingerprint(&a, len).unwrap(), fingerprint(&a, len).unwrap());
            if len > 0 {
                assert_ne!(fingerprint(&a, len).unwrap(), fingerprint(&b, len).unwrap());
                assert_ne!(
                    fingerprint(&a, len).unwrap(),
                    fingerprint(&a, len - 1).unwrap()
                );
            }
        }
    }

    #[test]
    fn a_checkpoint_reads_back_only_with_its_log() {
        let dir = Dir::new("read");
        let log = file(dir.path(), "log", &[7u8; 5000]);
        let mut w = Writer::default();
        w.records_start(10);
        w.node(&node(1, "Entry", "Monday"), 10, 100, 40);
        w.node(&node(2, "Distortion", "labeling"), 110, 90, 30);
        let edge = crate::model::Edge {
            id: 1,
            uuid: [0; 16],
            from_id: 1,
            to_id: 2,
            kind: "SHOWS".into(),
            weight: 1.0,
            created_at: 0,
            properties: crate::model::Properties::new(),
        };
        w.edge(&edge, 0, 200, 50, 20);
        let path = dir.path().join("log.checkpoint");
        w.finish(&path, &log, 5000, 0, (2, 1, 9), vec!["SHOWS".into()], None)
            .unwrap();

        let c = read(&path, None, &log, 5000).expect("its own log");
        assert_eq!(
            (c.head.last_node, c.head.last_edge, c.head.rest_from),
            (2, 1, 250)
        );
        assert_eq!((c.head.node_bytes, c.head.edge_bytes), (70, 20));
        let mut seen = Vec::new();
        c.visit(|e| {
            seen.push(match e {
                Entry::Node(n) => format!(
                    "{} {} {}",
                    n.id, c.head.node_kinds[n.kind as usize], n.title
                ),
                Entry::Edge(e) => format!(
                    "{}->{} {}",
                    e.from, e.to, c.head.edge_kinds[e.kind as usize]
                ),
            });
        })
        .unwrap();
        assert_eq!(
            seen,
            ["1 Entry Monday", "2 Distortion labeling", "1->2 SHOWS"]
        );

        // The log grew: still its log.
        let grown = file(dir.path(), "log", &[7u8; 6000]);
        assert!(read(&path, None, &grown, 6000).is_some());
        // Shorter, or other bytes: another log.
        let short = file(dir.path(), "log", &[7u8; 4000]);
        assert!(read(&path, None, &short, 4000).is_none());
        let other = file(dir.path(), "log", &[8u8; 5000]);
        assert!(read(&path, None, &other, 5000).is_none());
        // No file: none.
        assert!(read(&dir.path().join("none"), None, &log, 5000).is_none());
    }
}
