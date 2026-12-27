//! Guards for the durable-native serving layer (`NativeService`, RFC #307
//! Phase 4/7): the store of record IS the WAL-backed native graph, and the
//! full index stack - label, property, value cache, full-text - serves
//! Cypher, staying correct across writes, restarts, and concurrency.

use std::collections::HashMap;
use std::sync::Arc;

use drevo::cypher::executor::{ExecResult, Value};
use drevo::cypher::parser::parse;
use drevo::native_service::NativeService;

fn run(service: &NativeService, source: &str) -> ExecResult {
    let q = parse(source).expect("parse");
    service
        .execute(&q, HashMap::new())
        .unwrap_or_else(|e| panic!("`{source}`: {e}"))
}

fn int(result: &ExecResult) -> i64 {
    match result.rows[0].as_slice() {
        [Value::Integer(n)] => *n,
        other => panic!("expected integer, got {other:?}"),
    }
}

fn strings(result: &ExecResult) -> Vec<String> {
    result
        .rows
        .iter()
        .map(|row| match &row[0] {
            Value::String(s) => s.clone(),
            other => panic!("expected string, got {other:?}"),
        })
        .collect()
}

#[test]
fn writes_survive_a_restart() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("native.wal");
    {
        let service = NativeService::open(&path).expect("open");
        run(&service, "CREATE (:Person {title: 'ada', age: 36})");
        run(
            &service,
            "CREATE (:Person {title: 'bob', age: 25})-[:KNOWS]->(:City {title: 'paris'})",
        );
    }
    let service = NativeService::open(&path).expect("reopen");
    assert_eq!(int(&run(&service, "MATCH (n) RETURN count(*)")), 3);
    assert_eq!(
        strings(&run(
            &service,
            "MATCH (a)-[:KNOWS]->(b) RETURN b.title ORDER BY b.title"
        )),
        ["paris"]
    );
}

#[test]
fn reads_after_writes_see_fresh_indexes() {
    let service = NativeService::in_memory();
    run(&service, "CREATE (:Person {title: 'ada', team: 'core'})");
    // Property-indexed read right after the write (the re-sync path).
    assert_eq!(
        int(&run(&service, "MATCH (n {team: 'core'}) RETURN count(*)")),
        1
    );
    run(&service, "MATCH (n {title: 'ada'}) SET n.team = 'infra'");
    assert_eq!(
        int(&run(&service, "MATCH (n {team: 'infra'}) RETURN count(*)")),
        1
    );
    assert_eq!(
        int(&run(&service, "MATCH (n {team: 'core'}) RETURN count(*)")),
        0
    );
}

#[test]
fn mixed_write_then_read_statement_sees_its_own_writes() {
    let service = NativeService::in_memory();
    let r = run(
        &service,
        "CREATE (:W {k: 7}) WITH 1 AS one MATCH (m {k: 7}) RETURN count(*)",
    );
    assert_eq!(int(&r), 1);
}

#[test]
fn full_text_search_is_served_natively() {
    let service = NativeService::in_memory();
    run(
        &service,
        "CREATE (:Doc {title: 'rust-notes', body: 'ownership and borrowing in rust'})",
    );
    run(
        &service,
        "CREATE (:Doc {title: 'cooking', body: 'how to bake bread'})",
    );
    let hits = run(&service, "CALL fts.search('borrowing', 5)");
    assert_eq!(hits.rows.len(), 1, "one document mentions borrowing");
    let hits = run(&service, "CALL fts.search('bread', 5)");
    assert_eq!(hits.rows.len(), 1);
}

#[test]
fn count_pushdown_and_engine_reads_work_through_the_service() {
    let service = NativeService::in_memory();
    run(
        &service,
        "CREATE (:A {title: 'x'}), (:A {title: 'y'}), (:B {title: 'z'})",
    );
    assert_eq!(int(&run(&service, "MATCH (n) RETURN count(*)")), 3);
    assert_eq!(int(&run(&service, "MATCH (n:A) RETURN count(*)")), 2);
}

#[test]
fn semantic_status_runs_on_native() {
    // Before #447 this surfaced `EngineCapability` (the control plane lived only
    // on the KV secondary). It now resolves against the native registry.
    let service = NativeService::in_memory();
    let q = parse("CALL drevo.semantic.status()").expect("parse");
    service
        .execute(&q, HashMap::new())
        .expect("semantic.status runs on the native engine now (#447)");
}

#[test]
fn semantic_register_then_status_roundtrips_on_native() {
    let service = NativeService::in_memory();
    // `register` resolves against the native registry (not a KV secondary).
    run(
        &service,
        "CALL drevo.semantic.register('Doc', 'text', 'embedding', 'auto')",
    );
    // `status` reflects the freshly registered target.
    let status = run(
        &service,
        "CALL drevo.semantic.status() YIELD label RETURN count(*)",
    );
    assert_eq!(int(&status), 1);
}

#[test]
fn reopen_compacts_the_log() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("native.wal");
    {
        let service = NativeService::open(&path).expect("open");
        run(&service, "CREATE (:Counter {title: 'c', v: 0})");
        for i in 1..=20 {
            run(&service, &format!("MATCH (n:Counter) SET n.v = {i}"));
        }
    }
    let history_lines = std::fs::read_to_string(&path).unwrap().lines().count();
    assert!(history_lines >= 21, "history accumulates: {history_lines}");
    // The reopen compacts a log grown by the compaction threshold since
    // its checkpoint; 21 ops are past a threshold of 10.
    {
        let service =
            NativeService::open_with_compact_threshold(&path, 10).expect("reopen compacts");
        assert_eq!(int(&run(&service, "MATCH (n) RETURN count(*)")), 1);
    }
    let compacted_lines = std::fs::read_to_string(&path).unwrap().lines().count();
    assert_eq!(
        compacted_lines, 1,
        "the reopened log holds state, not history"
    );
    // And the compacted log still recovers correctly.
    let service = NativeService::open(&path).expect("open after compact");
    let v = run(&service, "MATCH (n:Counter) RETURN n.v");
    assert_eq!(v.rows, vec![vec![Value::Integer(20)]]);
}

#[test]
fn concurrent_readers_and_writer_stay_consistent() {
    let service = Arc::new(NativeService::in_memory());
    run(&service, "CREATE (:Seed {title: 's0', k: 0})");

    let writer = {
        let service = Arc::clone(&service);
        std::thread::spawn(move || {
            for i in 1..=50 {
                let q = parse(&format!("CREATE (:Seed {{title: 's{i}', k: {i}}})")).unwrap();
                service.execute(&q, HashMap::new()).expect("write");
            }
        })
    };
    let readers: Vec<_> = (0..4)
        .map(|_| {
            let service = Arc::clone(&service);
            std::thread::spawn(move || {
                let q = parse("MATCH (n:Seed) RETURN count(*)").unwrap();
                for _ in 0..100 {
                    let r = service.execute(&q, HashMap::new()).expect("read");
                    let n = match r.rows[0].as_slice() {
                        [Value::Integer(n)] => *n,
                        other => panic!("unexpected {other:?}"),
                    };
                    assert!((1..=51).contains(&n), "count out of range: {n}");
                }
            })
        })
        .collect();
    writer.join().unwrap();
    for r in readers {
        r.join().unwrap();
    }
    assert_eq!(int(&run(&service, "MATCH (n:Seed) RETURN count(*)")), 51);
}

// ── vector + semantic on the durable engine ────────────────────────────

#[test]
fn vector_query_is_served_on_the_native_engine() {
    let service = NativeService::in_memory();
    run(
        &service,
        "CREATE (:Doc {title: 'a', emb: [1.0, 0.0]}), \
                (:Doc {title: 'b', emb: [0.0, 1.0]}), \
                (:Doc {title: 'c', emb: [0.9, 0.1]}), \
                (:Other {title: 'd', emb: [1.0, 0.0]})",
    );
    let hits = run(
        &service,
        "CALL drevo.vector.query('Doc', 'emb', [1.0, 0.0], 2) YIELD node, score \
         RETURN node.title, score",
    );
    let titles: Vec<&str> = hits
        .rows
        .iter()
        .map(|r| match &r[0] {
            Value::String(s) => s.as_str(),
            other => panic!("expected title, got {other:?}"),
        })
        .collect();
    assert_eq!(titles, ["a", "c"], "top-2 by cosine, label-scoped");
}

#[cfg(feature = "http")]
#[test]
fn fts_search_relationships_is_served_on_the_native_engine() {
    // Edge full-text (fts.searchRelationships, #229) reads the native
    // relationship FTS index the service syncs from the change-feed - no KV
    // secondary. An edge's document is its string properties.
    let service = NativeService::in_memory();
    run(
        &service,
        "CREATE (a:Doc {title: 'a'}), (b:Doc {title: 'b'}), (c:Doc {title: 'c'}) \
         CREATE (a)-[:MENTIONS {note: 'the quick brown zebra'}]->(b) \
         CREATE (a)-[:MENTIONS {note: 'a lazy dog sleeps'}]->(c)",
    );
    let hits = run(
        &service,
        "CALL fts.searchRelationships('zebra', 10) YIELD rel, score \
         RETURN rel, score",
    );
    // Only the zebra edge matches, with a positive BM25 score.
    assert_eq!(hits.rows.len(), 1, "exactly the zebra relationship matches");
    match &hits.rows[0][0] {
        Value::Relationship(_) => {}
        other => panic!("expected a relationship, got {other:?}"),
    }
    match &hits.rows[0][1] {
        Value::Float(s) => assert!(*s > 0.0, "positive BM25 score, got {s}"),
        other => panic!("expected a float score, got {other:?}"),
    }
}

/// Deterministic test embedder: 'rust'-ish text points at [1, 0], anything
/// else at [0, 1].
#[cfg(feature = "http")]
struct MockEmbedder;

#[cfg(feature = "http")]
impl drevo::embeddings::TextEmbedder for MockEmbedder {
    fn embed_query(&self, text: &str) -> Result<Vec<f32>, drevo::embeddings::EmbeddingsError> {
        if text.contains("rust") {
            Ok(vec![1.0, 0.0])
        } else {
            Ok(vec![0.0, 1.0])
        }
    }
}

#[cfg(feature = "http")]
#[test]
fn semantic_reindex_backfills_embeddings_on_native() {
    let service = NativeService::in_memory();
    assert!(service.set_embedder(Arc::new(MockEmbedder)));
    // Two Doc nodes with text but no embedding yet.
    run(
        &service,
        "CREATE (:Doc {title: 'a', text: 'rust ownership'}), \
                (:Doc {title: 'b', text: 'sourdough bread'})",
    );
    run(
        &service,
        "CALL drevo.semantic.register('Doc', 'text', 'emb', 'auto')",
    );
    // Reindex backfills both nodes' `emb` property via the installed embedder.
    let report = run(
        &service,
        "CALL drevo.semantic.reindex('Doc', 'emb', 100) \
         YIELD scanned, embedded, skipped, remaining \
         RETURN scanned, embedded, skipped, remaining",
    );
    assert_eq!(
        report.rows,
        vec![vec![
            Value::Integer(2),
            Value::Integer(2),
            Value::Integer(0),
            Value::Integer(0),
        ]]
    );
    // A second pass is a no-op - everything is already embedded (idempotent).
    let again = run(
        &service,
        "CALL drevo.semantic.reindex('Doc', 'emb', 100) YIELD embedded RETURN embedded",
    );
    assert_eq!(again.rows, vec![vec![Value::Integer(0)]]);
    // The backfilled embedding is now queryable.
    let hits = run(
        &service,
        "CALL drevo.semantic.query('Doc', 'emb', 'rust ownership', 1) YIELD node RETURN node.title",
    );
    assert_eq!(hits.rows, vec![vec![Value::String("a".to_string())]]);
}

#[cfg(feature = "http")]
#[test]
fn semantic_reindex_rel_backfills_edge_embeddings_on_native() {
    let service = NativeService::in_memory();
    assert!(service.set_embedder(Arc::new(MockEmbedder)));
    run(
        &service,
        "CREATE (:N {title: 'a'})-[:LINKS {text: 'rust ownership'}]->(:N {title: 'b'})",
    );
    run(
        &service,
        "CALL drevo.semantic.registerRel('LINKS', 'text', 'emb', 'auto')",
    );
    let report = run(
        &service,
        "CALL drevo.semantic.reindexRel('LINKS', 'emb', 100) \
         YIELD scanned, embedded, skipped, remaining \
         RETURN scanned, embedded, skipped, remaining",
    );
    assert_eq!(
        report.rows,
        vec![vec![
            Value::Integer(1),
            Value::Integer(1),
            Value::Integer(0),
            Value::Integer(0),
        ]]
    );
}

#[cfg(feature = "http")]
#[test]
fn semantic_info_reports_the_native_embedder() {
    // Was `EngineCapability` on native before #447 (info lived on the KV
    // secondary); it now reports the installed native embedder directly.
    let service = NativeService::in_memory();
    assert!(service.set_embedder(Arc::new(MockEmbedder)));
    let info = run(
        &service,
        "CALL drevo.semantic.info() YIELD embedder_present, dimension \
         RETURN embedder_present, dimension",
    );
    // MockEmbedder returns a 2-element vector, so the probed dimension is 2.
    assert_eq!(info.rows, vec![vec![Value::Bool(true), Value::Integer(2)]]);
}

#[cfg(feature = "http")]
#[test]
fn semantic_embed_and_query_use_the_installed_native_embedder() {
    let service = NativeService::in_memory();
    assert!(service.set_embedder(Arc::new(MockEmbedder)));
    run(
        &service,
        "CREATE (:Doc {title: 'rust-doc', emb: [1.0, 0.0]}), \
                (:Doc {title: 'bread-doc', emb: [0.0, 1.0]})",
    );

    let vector = run(&service, "CALL drevo.semantic.embed('rust ownership')");
    assert_eq!(
        vector.rows,
        vec![vec![Value::List(vec![
            Value::Float(1.0),
            Value::Float(0.0)
        ])]]
    );

    let hits = run(
        &service,
        "CALL drevo.semantic.query('Doc', 'emb', 'rust ownership', 1) YIELD node, score \
         RETURN node.title",
    );
    assert_eq!(hits.rows, vec![vec![Value::String("rust-doc".to_string())]]);
    let hits = run(
        &service,
        "CALL drevo.semantic.query('Doc', 'emb', 'baking bread', 1) YIELD node, score \
         RETURN node.title",
    );
    assert_eq!(
        hits.rows,
        vec![vec![Value::String("bread-doc".to_string())]]
    );
}

// The semantic procedures exist only with `http` (the embedder).
#[cfg(feature = "http")]
#[test]
fn semantic_embed_without_an_embedder_surfaces_the_capability_error() {
    let service = NativeService::in_memory();
    let q = parse("CALL drevo.semantic.embed('text')").expect("parse");
    let err = service
        .execute(&q, HashMap::new())
        .expect_err("no embedder installed");
    assert!(
        err.to_string()
            .contains("`semantic embedding` is not available"),
        "unexpected error: {err}"
    );
}

// ── runtime WAL compaction + feed trimming ─────────────────────────────

#[test]
fn runtime_compaction_bounds_the_log_without_a_restart() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("native.wal");
    let service = NativeService::open_with_compact_threshold(&path, 16).expect("open");
    run(&service, "CREATE (:Counter {title: 'c', v: 0})");

    // 60 overwrites cross the 16-op threshold several times; the log must
    // stay bounded near the state size instead of accumulating history.
    for i in 1..=60 {
        run(&service, &format!("MATCH (n:Counter) SET n.v = {i}"));
    }
    let lines = std::fs::read_to_string(&path).unwrap().lines().count();
    assert!(
        lines <= 17,
        "the log must be compacted at runtime, found {lines} records"
    );

    // Correctness across the compactions, live and after reopen.
    assert_eq!(
        run(&service, "MATCH (n:Counter) RETURN n.v").rows,
        vec![vec![Value::Integer(60)]]
    );
    drop(service);
    let service = NativeService::open(&path).expect("reopen");
    assert_eq!(
        run(&service, "MATCH (n:Counter) RETURN n.v").rows,
        vec![vec![Value::Integer(60)]]
    );
}

#[test]
fn below_the_threshold_the_log_keeps_history() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("native.wal");
    let service = NativeService::open_with_compact_threshold(&path, 1_000_000).expect("open");
    run(&service, "CREATE (:Counter {title: 'c', v: 0})");
    for i in 1..=10 {
        run(&service, &format!("MATCH (n:Counter) SET n.v = {i}"));
    }
    let lines = std::fs::read_to_string(&path).unwrap().lines().count();
    assert_eq!(lines, 11, "no compaction below the threshold");
}

#[test]
fn runtime_compaction_trims_the_change_feed() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("native.wal");
    let service = NativeService::open_with_compact_threshold(&path, 8).expect("open");
    // Keep only the latest few changes for event subscribers.
    service.set_event_history(4);
    run(&service, "CREATE (:Counter {title: 'c', v: 0})");
    for i in 1..=40 {
        run(&service, &format!("MATCH (n:Counter) SET n.v = {i}"));
    }
    let floor = service.graph().change_floor();
    assert!(floor > 0, "consumed feed history must be trimmed");
    assert!(
        service.change_head() - floor <= 4 + 8,
        "history beyond the kept changes must go: floor {floor}, head {}",
        service.change_head()
    );
    // Indexed reads stay correct over the trimmed feed.
    assert_eq!(int(&run(&service, "MATCH (n {v: 40}) RETURN count(*)")), 1);
}

#[test]
fn runtime_compaction_keeps_the_event_history() {
    // By default compaction keeps the latest changes for `GET /events`
    // subscribers to resume from.
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("native.wal");
    let service = NativeService::open_with_compact_threshold(&path, 8).expect("open");
    run(&service, "CREATE (:Counter {title: 'c', v: 0})");
    for i in 1..=40 {
        run(&service, &format!("MATCH (n:Counter) SET n.v = {i}"));
    }
    assert!(service.change_head() < NativeService::DEFAULT_EVENT_HISTORY);
    assert_eq!(service.graph().change_floor(), 0);
    assert_eq!(
        service.changes_since(0).ops.len() as u64,
        service.change_head()
    );
}

// ── Replica identity + causal clock (issue #389, the multi-writer/P2P
// substrate: a persisted OriginId + an HLC that stamps writes) ──────────────

#[test]
fn origin_id_persists_across_a_restart() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("native.wal");

    let first = {
        let service = NativeService::open(&path).expect("open");
        service.origin_id()
    };
    // The sidecar is written next to the WAL.
    assert!(
        dir.path().join("native.wal.origin.json").exists(),
        "the origin sidecar must be persisted next to the WAL, named after it"
    );

    // Reopening the same data dir reuses the same identity.
    let reopened = NativeService::open(&path).expect("reopen").origin_id();
    assert_eq!(first, reopened, "origin id must survive a restart");
}

#[test]
fn distinct_data_dirs_get_distinct_origins() {
    let a = tempfile::tempdir().unwrap();
    let b = tempfile::tempdir().unwrap();
    let oa = NativeService::open(a.path().join("native.wal"))
        .expect("open a")
        .origin_id();
    let ob = NativeService::open(b.path().join("native.wal"))
        .expect("open b")
        .origin_id();
    assert_ne!(oa, ob, "two fresh replicas must not share an origin");
}

#[test]
fn next_stamp_is_strictly_increasing_and_carries_the_origin() {
    let service = NativeService::in_memory();
    let origin = service.origin_id();
    let mut prev = service.next_stamp();
    assert_eq!(prev.origin(), origin, "stamp must carry the replica origin");
    for _ in 0..1000 {
        let next = service.next_stamp();
        assert!(
            next > prev,
            "stamps must strictly increase: {prev:?} !< {next:?}"
        );
        assert_eq!(next.origin(), origin);
        prev = next;
    }
}

#[test]
fn in_memory_service_has_an_origin() {
    // An ephemeral store still has a (fresh, non-persisted) identity so the
    // stamping API works uniformly.
    let service = NativeService::in_memory();
    let _ = service.origin_id();
    assert_eq!(service.next_stamp().origin(), service.origin_id());
}

#[test]
fn keywords_are_extracted_on_native() {
    // `keywords(...)` reached into the KV secondary before #447; it now computes
    // its corpus statistics from the native FTS index.
    let service = NativeService::in_memory();
    run(
        &service,
        "CREATE (:Doc {body: 'rust ownership and borrowing'}), \
                (:Doc {body: 'bread baking recipe'}), \
                (:Doc {body: 'rust concurrency model'})",
    );
    let kws = run(&service, "RETURN keywords('rust ownership model', 2)");
    match &kws.rows[0][0] {
        Value::List(terms) => {
            assert!(
                !terms.is_empty() && terms.len() <= 2,
                "expected 1-2 keywords, got {terms:?}"
            );
        }
        other => panic!("expected a list of keywords, got {other:?}"),
    }
}

#[test]
fn update_bumps_recency_and_survives_a_restart() {
    // `update_node` must advance `updated_at` so the touched node leads
    // `list_recent` (parity with the KV engine's `apply_patch`), and the bumped
    // timestamp must be durable - the WAL records the full node record, so a
    // cold reopen recovers the same recency order rather than the create order.
    use drevo::model::{NewNode, NodePatch, Properties};

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("recency.wal");
    let (first_id, second_id) = {
        let service = NativeService::open(&path).expect("open");
        let mk = |title: &str| NewNode {
            kind: "note".into(),
            title: title.into(),
            body: String::new(),
            body_html: String::new(),
            properties: Properties::default(),
        };
        let first = service.create_node(mk("first")).expect("create first");
        let second = service.create_node(mk("second")).expect("create second");
        // Freshly created, `second` (higher id) leads on the create-order tie.
        assert_eq!(service.list_recent(2)[0].id, second.id);

        // Touch `first`; it must now lead, with a strictly newer timestamp.
        let updated = service
            .update_node(
                first.id,
                NodePatch {
                    body: Some("edited".into()),
                    ..Default::default()
                },
            )
            .expect("update first");
        assert!(updated.updated_at > updated.created_at);
        assert_eq!(service.list_recent(2)[0].id, first.id);
        (first.id, second.id)
    };

    // Cold reopen: the recency order (updated `first` ahead of `second`) and the
    // bumped timestamp both recover from the WAL.
    let service = NativeService::open(&path).expect("reopen");
    let recent = service.list_recent(2);
    assert_eq!(recent[0].id, first_id, "updated node leads after reopen");
    assert_eq!(recent[1].id, second_id);
    assert!(recent[0].updated_at > recent[0].created_at);
}

// ── Sidecars named after the log (issue #826) ───────────────────────────────

#[test]
fn a_store_takes_over_its_registrations_under_the_old_name() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("native.wal");
    {
        let service = NativeService::open(&path).expect("open");
        run(
            &service,
            "CREATE CONSTRAINT ticket_key FOR (t:Ticket) REQUIRE t.key IS UNIQUE",
        );
    }
    let new = dir.path().join("native.wal.semantic.json");
    let old = dir.path().join("semantic.json");
    assert!(new.exists(), "the registrations are named after the log");
    // As an earlier version left them.
    std::fs::rename(&new, &old).unwrap();
    let service = NativeService::open(&path).expect("reopen");
    let rows = run(&service, "SHOW CONSTRAINTS").rows;
    assert_eq!(rows.len(), 1, "the constraint is taken over: {rows:?}");
    assert!(
        new.exists() && !old.exists(),
        "the file moved to its new name"
    );
}

#[test]
fn two_services_in_one_directory_keep_their_own_registrations() {
    let dir = tempfile::tempdir().unwrap();
    let a = NativeService::open(dir.path().join("a.wal")).expect("open a");
    let b = NativeService::open(dir.path().join("b.wal")).expect("open b");
    run(
        &a,
        "CREATE CONSTRAINT ticket_key FOR (t:Ticket) REQUIRE t.key IS UNIQUE",
    );
    assert_ne!(a.origin_id(), b.origin_id());
    drop((a, b));
    let b = NativeService::open(dir.path().join("b.wal")).expect("reopen b");
    assert!(
        run(&b, "SHOW CONSTRAINTS").rows.is_empty(),
        "B does not see A's constraint"
    );
}
