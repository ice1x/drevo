//! Tombstones of deleted records in a [`NativeService`]: a program that
//! merges its stores with peers keeps them, also across restarts (issue
//! #1024); a store that merges with nobody does not grow by them (#941).

use std::collections::HashMap;
use std::path::Path;
use std::time::Duration;

use drevo::cypher::parser::parse;
use drevo::engine::GraphEngine;
use drevo::model::{NewNode, Properties};
use drevo::native_service::NativeService;

fn run(db: &NativeService, q: &str) {
    db.execute(&parse(q).unwrap(), HashMap::new()).unwrap();
}

fn tombstones_bytes(dir: &Path) -> u64 {
    std::fs::read_dir(dir)
        .unwrap()
        .filter_map(Result::ok)
        .filter(|e| e.file_name().to_string_lossy().contains("tombstones"))
        .map(|e| e.metadata().unwrap().len())
        .sum()
}

/// A stop list kept up to date by a program that merges with nobody: each
/// day every stop is written, then deleted before the next day's.
#[test]
fn a_store_that_merges_with_nobody_can_keep_no_tombstones() {
    let d = tempfile::tempdir().unwrap();
    let db = NativeService::open(d.path().join("native.wal")).unwrap();
    db.graph().set_tombstone_retention(Some(Duration::ZERO));
    let mut sizes = Vec::new();
    for _ in 0..3 {
        let ids: Vec<u64> = (0..100).map(|i| note(&db, &format!("Stop {i}"))).collect();
        for id in ids {
            db.delete_node(id).unwrap();
        }
        db.graph().compact_wal().unwrap();
        sizes.push(tombstones_bytes(d.path()));
    }
    assert!(sizes.iter().all(|&b| b < 1_000), "{sizes:?} bytes");
}

fn note(db: &NativeService, title: &str) -> u64 {
    db.create_node(NewNode {
        kind: "Note".into(),
        title: title.into(),
        body: String::new(),
        body_html: String::new(),
        properties: Properties::default(),
    })
    .unwrap()
    .id
}

/// Send `to` everything `from` has that `to` has not seen.
fn sync(from: &NativeService, to: &NativeService) {
    let delta = from.graph().delta_since(&to.graph().version_vector());
    to.graph().apply_delta(&delta).unwrap();
}

fn titles(db: &NativeService) -> Vec<String> {
    let nodes = db.graph().all_nodes().unwrap();
    let mut titles: Vec<String> = nodes.iter().map(|n| n.title.clone()).collect();
    titles.sort();
    titles
}

/// Two teammates share a workspace (issue #1024): a note one deletes is
/// deleted for the other, and does not come back with the other's changes.
#[test]
fn a_delete_reaches_the_peer_and_does_not_come_back() {
    let (ana, bo) = (NativeService::in_memory(), NativeService::in_memory());
    note(&ana, "kept");
    let draft = note(&ana, "draft");
    sync(&ana, &bo);
    assert_eq!(titles(&bo), ["draft", "kept"]);

    ana.delete_node(draft).unwrap();
    sync(&ana, &bo);
    sync(&bo, &ana);
    assert_eq!(titles(&bo), ["kept"]);
    assert_eq!(titles(&ana), ["kept"]);
}

/// Every way to open a store keeps the deletes made in earlier sessions:
/// opening writes the sidecar again, and must not write it empty (#1024).
#[test]
fn a_delete_made_before_restarts_still_reaches_the_peer() {
    type Open = fn(&Path) -> NativeService;
    let ways: [(&str, Open); 5] = [
        ("open", |p| NativeService::open(p).unwrap()),
        ("open_with_compact_threshold", |p| {
            NativeService::open_with_compact_threshold(p, 1).unwrap()
        }),
        ("open_with_storage", |p| {
            NativeService::open_with_storage(p, NativeService::disk_storage()).unwrap()
        }),
        ("open_with_layout", |p| {
            NativeService::open_with_layout(
                p,
                NativeService::disk_storage(),
                drevo_core::native::Relationships::Memory,
            )
            .unwrap()
        }),
        ("open_read_only", |p| {
            NativeService::open_read_only(p).unwrap()
        }),
    ];
    for (name, open) in ways {
        let d = tempfile::tempdir().unwrap();
        let wal = d.path().join("workspace.wal");
        let peer = NativeService::in_memory();
        {
            let db = NativeService::open(&wal).unwrap();
            let draft = note(&db, "draft");
            sync(&db, &peer);
            db.delete_node(draft).unwrap();
        }
        drop(open(&wal));
        let db = open(&wal);
        sync(&db, &peer);
        assert!(titles(&peer).is_empty(), "{name}: {:?}", titles(&peer));
    }
}

/// Everything a teammate does in Cypher reaches the other one (issue #1025):
/// a tracker's tickets are created, linked, closed and deleted.
#[test]
fn cypher_writes_reach_the_peer() {
    let (ana, bo) = (NativeService::in_memory(), NativeService::in_memory());
    let board = |db: &NativeService| {
        let q = "MATCH (t:Ticket) OPTIONAL MATCH (t)-[:BLOCKS]->(b) \
                 RETURN t.title, t.status, b.title ORDER BY t.title";
        db.execute(&parse(q).unwrap(), HashMap::new()).unwrap().rows
    };
    run(
        &ana,
        "CREATE (:Ticket {title: 'login', status: 'open'})\
         -[:BLOCKS]->(:Ticket {title: 'release', status: 'open'})",
    );
    sync(&ana, &bo);
    assert_eq!(board(&bo).len(), 2);
    assert_eq!(board(&bo), board(&ana));

    run(&bo, "MATCH (t {title: 'login'}) SET t.status = 'closed'");
    sync(&bo, &ana);
    assert_eq!(board(&ana), board(&bo));

    run(&ana, "MATCH (t {title: 'login'}) DETACH DELETE t");
    sync(&ana, &bo);
    sync(&bo, &ana);
    assert_eq!(board(&bo).len(), 1);
    assert_eq!(board(&ana), board(&bo));
}

#[cfg(feature = "http")]
mod server {
    use super::*;
    use drevo::database_registry::DatabaseRegistry;
    use drevo_core::delta::VersionVector;
    use std::sync::Arc;

    /// The databases of a server merge with no peers: a catalog told to keep no
    /// tombstones keeps none in the databases it has, those it opens again and
    /// those created later, whatever Cypher deletes (#941).
    #[test]
    fn a_server_catalog_keeps_no_tombstones_in_any_database() {
        let d = tempfile::tempdir().unwrap();
        let open = || {
            let default = Arc::new(NativeService::open(d.path().join("native.wal")).unwrap());
            DatabaseRegistry::with_durable_dir(default, d.path()).unwrap()
        };
        open().create("before").unwrap();

        let registry = open();
        registry.set_tombstone_retention(Some(Duration::ZERO));
        registry.create("after").unwrap();
        for name in ["drevo", "before", "after"] {
            let db = registry.get(name).unwrap();
            run(
                &db,
                "UNWIND range(1, 100) AS i CREATE (:Hop {i: i})-[:NEXT]->(:Hop {i: -i})",
            );
            run(&db, "MATCH (h:Hop) DETACH DELETE h");
            let delta = db.graph().delta_since(&VersionVector::new());
            assert!(delta.changes.is_empty(), "{name}: {:?}", delta.changes);
        }
    }

    /// The server itself tells its catalog so: what a client deletes over HTTP
    /// leaves no tombstone file behind.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_running_server_leaves_no_tombstones() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let d = tempfile::tempdir().unwrap();
        let data_dir = d.path().to_string_lossy().to_string();
        let mut cfg = drevo::server::Config::from_env(move |k| match k {
            "DREVO_HOST" => Some("127.0.0.1".to_string()),
            "DREVO_DATA_DIR" => Some(data_dir.clone()),
            "DREVO_AUTH" => Some("none".to_string()),
            _ => None,
        })
        .unwrap();
        // Port 0: the system picks a free port, the server reports it.
        cfg.port = 0;
        let (listening, announced) = tokio::sync::oneshot::channel();
        let server = tokio::spawn(async move {
            let _ = drevo::server::run_announcing(cfg, listening).await;
        });
        let at = tokio::time::timeout(Duration::from_secs(60), announced)
            .await
            .expect("the server started in time")
            .expect("the server did not start")
            .http;
        for query in ["CREATE (:Stop {title: 'gone'})", "MATCH (s:Stop) DELETE s"] {
            let body = serde_json::json!({ "query": query }).to_string();
            let mut stream = tokio::net::TcpStream::connect(at).await.unwrap();
            let request = format!(
                "POST /cypher HTTP/1.1\r\nHost: drevo\r\nContent-Type: application/json\r\n\
             Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            stream.write_all(request.as_bytes()).await.unwrap();
            let mut answer = String::new();
            stream.read_to_string(&mut answer).await.unwrap();
            assert!(answer.starts_with("HTTP/1.1 200"), "{query}: {answer}");
        }
        server.abort();
        // An empty list, `[]`, or no sidecar at all.
        let bytes = tombstones_bytes(d.path());
        assert!(bytes <= 2, "{bytes} bytes");
    }
}
