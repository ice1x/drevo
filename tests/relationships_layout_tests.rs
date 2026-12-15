//! Where a database on disk keeps its relationships (#927, phase 4 of
//! `docs/rfc-page-store.md`): in store files next to its log unless
//! `DREVO_RELATIONSHIPS=memory` says otherwise, or as `CREATE DATABASE …
//! OPTIONS {storage: 'disk', relationships: …}` chose, across restarts; the
//! catalog reports each database's layout. Data from a bug tracker: issues,
//! what blocks what, who works on what.
#![cfg(all(feature = "http", not(target_arch = "wasm32")))]

use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard};

use axum::body::Body;
use axum::http::{Request, StatusCode};
use drevo::cypher::admin;
use drevo::cypher::executor::Value;
use drevo::cypher::parser::parse;
use drevo::database_registry::{
    CatalogError, CatalogOutcome, DatabaseLayout, DatabaseRegistry, DatabaseRelationships,
    DatabaseStorage, RegistryError,
};
use drevo::native_api::{build_native_router, NativeApiState};
use drevo::native_service::NativeService;
use drevo::server::{Config, ConfigError, RelationshipsConfig};
use drevo_core::native::{sidecar_path, Relationships, Storage, ValueCache};
use http_body_util::BodyExt;
use serde_json::json;
use tower::ServiceExt;

/// The default storage and layout are process-wide: one test at a time
/// sets them.
fn serial() -> MutexGuard<'static, ()> {
    static ONE: Mutex<()> = Mutex::new(());
    ONE.lock().unwrap_or_else(|e| e.into_inner())
}

/// Puts the process-wide defaults back when a test ends, passed or not.
struct Defaults;

impl Drop for Defaults {
    fn drop(&mut self) {
        NativeService::set_default_storage(Storage::Memory);
        NativeService::set_default_relationships(Relationships::Disk);
    }
}

/// A server on `dir` with `DREVO_STORAGE=disk` and `DREVO_RELATIONSHIPS`
/// as `relationships` says.
fn server(dir: &Path, cache: &ValueCache, relationships: Relationships) -> DatabaseRegistry {
    NativeService::set_default_storage(Storage::Disk(cache.clone()));
    NativeService::set_default_relationships(relationships);
    let main = NativeService::open(dir.join("native.wal")).unwrap();
    DatabaseRegistry::with_durable_dir(Arc::new(main), dir).unwrap()
}

fn admin(registry: &DatabaseRegistry, q: &str) -> Result<CatalogOutcome, CatalogError> {
    let command = admin::parse(q).unwrap_or_else(|| panic!("`{q}` is a catalog command"));
    registry.run_command(command, None, false)
}

fn run(db: &NativeService, q: &str) -> Vec<Vec<Value>> {
    db.execute(&parse(q).unwrap(), HashMap::new())
        .unwrap_or_else(|e| panic!("`{q}`: {e:?}"))
        .rows
}

fn layout(registry: &DatabaseRegistry, name: &str) -> Relationships {
    registry
        .get(name)
        .unwrap_or_else(|| panic!("{name} exists"))
        .graph()
        .relationships()
}

/// A tracker of 200 issues, each blocking the next two and assigned to one
/// of 7 people; compacted, so what it holds is in its store files.
fn tracker(db: &NativeService) -> Vec<Vec<Value>> {
    run(
        db,
        "UNWIND range(0, 6) AS i CREATE (:Person {login: 'dev' + toString(i)})",
    );
    run(
        db,
        "UNWIND range(0, 199) AS i \
         CREATE (:Issue {number: i, title: 'Issue ' + toString(i), open: i % 3 <> 0})",
    );
    run(
        db,
        "MATCH (a:Issue), (b:Issue) WHERE b.number = a.number + 1 OR b.number = a.number + 2 \
         CREATE (a)-[:BLOCKS]->(b)",
    );
    run(
        db,
        "MATCH (i:Issue), (p:Person) WHERE p.login = 'dev' + toString(i.number % 7) \
         CREATE (p)-[:ASSIGNED {since: i.number}]->(i)",
    );
    db.graph().compact_wal().unwrap();
    answers(db)
}

/// What a triage page reads: the open issues dev3 works on, what each
/// blocks two steps out, and who works on those.
fn answers(db: &NativeService) -> Vec<Vec<Value>> {
    run(
        db,
        "MATCH (:Person {login: 'dev3'})-[a:ASSIGNED]->(i:Issue {open: true})-[:BLOCKS*1..2]->(j:Issue)<-[:ASSIGNED]-(p:Person) \
         RETURN i.number, a.since, j.number, p.login ORDER BY i.number, j.number, p.login",
    )
}

fn store_files(dir: &Path) -> (bool, bool) {
    let wal = dir.join("native.wal");
    (
        sidecar_path(&wal, "rels").exists(),
        sidecar_path(&wal, "adj").exists(),
    )
}

// ---------------------------------------------------------------------
// DREVO_RELATIONSHIPS
// ---------------------------------------------------------------------

fn getter(map: HashMap<&'static str, &'static str>) -> impl Fn(&str) -> Option<String> {
    move |k| map.get(k).map(|v| (*v).to_string())
}

#[test]
fn relationships_default_to_disk_and_take_memory_or_disk() {
    let cfg = Config::from_env(getter(HashMap::new())).expect("defaults");
    assert_eq!(cfg.relationships, RelationshipsConfig::Disk);
    let cfg = Config::from_env(getter(HashMap::from([("DREVO_RELATIONSHIPS", " Memory ")])))
        .expect("memory");
    assert_eq!(cfg.relationships, RelationshipsConfig::Memory);
    let cfg =
        Config::from_env(getter(HashMap::from([("DREVO_RELATIONSHIPS", "disk")]))).expect("disk");
    assert_eq!(cfg.relationships, RelationshipsConfig::Disk);
    assert_eq!(RelationshipsConfig::Memory.layout(), Relationships::Memory);
    assert_eq!(RelationshipsConfig::Disk.layout(), Relationships::Disk);
}

#[test]
fn relationships_reject_unknown_modes() {
    let err = Config::from_env(getter(HashMap::from([("DREVO_RELATIONSHIPS", "ssd")])))
        .expect_err("not a layout");
    assert!(
        matches!(err, ConfigError::InvalidRelationships { .. }),
        "{err}"
    );
    assert!(err.to_string().contains("ssd"), "{err}");
}

// ---------------------------------------------------------------------
// The server's default
// ---------------------------------------------------------------------

/// Unset, `DREVO_RELATIONSHIPS` means disk: a database on disk writes its
/// relationships and neighbour lists to store files at a compaction and
/// reads them from there after a restart. With `memory` it keeps them in
/// memory and the next compaction removes the files; the answers stay the
/// same either way.
#[test]
fn a_database_on_disk_keeps_its_relationships_on_disk_unless_told_otherwise() {
    let _one = serial();
    let _back = Defaults;
    assert_eq!(
        NativeService::default_relationships(),
        Relationships::Disk,
        "the library's default is the server's"
    );
    let dir = tempfile::tempdir().unwrap();
    let cache = ValueCache::new(1 << 20);
    let want = {
        let registry = server(dir.path(), &cache, Relationships::Disk);
        assert_eq!(layout(&registry, "drevo"), Relationships::Disk);
        let want = tracker(&registry.default_service());
        assert_eq!(store_files(dir.path()), (true, true));
        want
    };
    assert!(want.len() > 10, "{want:?}");
    {
        let registry = server(dir.path(), &cache, Relationships::Disk);
        assert_eq!(layout(&registry, "drevo"), Relationships::Disk);
        assert_eq!(answers(&registry.default_service()), want);
    }
    {
        let registry = server(dir.path(), &cache, Relationships::Memory);
        let db = registry.default_service();
        assert_eq!(layout(&registry, "drevo"), Relationships::Memory);
        assert_eq!(answers(&db), want);
        db.graph().compact_wal().unwrap();
        assert_eq!(store_files(dir.path()), (false, false));
        assert_eq!(answers(&db), want);
    }
    // A database in memory has no store files whatever the layout says.
    NativeService::set_default_storage(Storage::Memory);
    let memory = tempfile::tempdir().unwrap();
    let db = NativeService::open(memory.path().join("native.wal")).unwrap();
    assert_eq!(db.graph().relationships(), Relationships::Memory);
    assert_eq!(tracker(&db), want);
    assert_eq!(store_files(memory.path()), (false, false));
}

// ---------------------------------------------------------------------
// CREATE DATABASE … OPTIONS {relationships: …}
// ---------------------------------------------------------------------

/// A database created with a layout keeps it across restarts, whatever
/// `DREVO_RELATIONSHIPS` says then; one created without follows it.
#[test]
fn a_database_keeps_the_layout_it_was_created_with() {
    let _one = serial();
    let _back = Defaults;
    let dir = tempfile::tempdir().unwrap();
    let cache = ValueCache::new(1 << 20);
    let want = {
        let registry = server(dir.path(), &cache, Relationships::Disk);
        admin(
            &registry,
            "CREATE DATABASE triage OPTIONS {storage: 'disk', relationships: 'memory'}",
        )
        .unwrap();
        admin(
            &registry,
            "CREATE DATABASE backlog OPTIONS {storage: 'disk', relationships: 'disk'}",
        )
        .unwrap();
        admin(&registry, "CREATE DATABASE sprint").unwrap();
        assert_eq!(layout(&registry, "triage"), Relationships::Memory);
        assert_eq!(layout(&registry, "backlog"), Relationships::Disk);
        assert_eq!(layout(&registry, "sprint"), Relationships::Disk);
        let want = tracker(&registry.get("triage").unwrap());
        assert_eq!(tracker(&registry.get("backlog").unwrap()), want);
        assert_eq!(tracker(&registry.get("sprint").unwrap()), want);
        let dbs = dir.path().join("databases");
        assert_eq!(store_files(&dbs.join("triage")), (false, false));
        assert_eq!(store_files(&dbs.join("backlog")), (true, true));
        assert_eq!(store_files(&dbs.join("sprint")), (true, true));
        // What the database was created with is kept next to its log, in a
        // file an older server reads too: `storage` is always there.
        let saved: serde_json::Value = serde_json::from_slice(
            &std::fs::read(dbs.join("triage").join("storage.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(saved, json!({"storage": "disk", "relationships": "memory"}));
        want
    };
    for again in [Relationships::Disk, Relationships::Memory] {
        let registry = server(dir.path(), &cache, again);
        assert_eq!(layout(&registry, "triage"), Relationships::Memory);
        assert_eq!(layout(&registry, "backlog"), Relationships::Disk);
        assert_eq!(
            layout(&registry, "sprint"),
            again,
            "a database created without the option follows DREVO_RELATIONSHIPS"
        );
        for name in ["triage", "backlog", "sprint"] {
            assert_eq!(answers(&registry.get(name).unwrap()), want, "{name}");
        }
    }
}

/// `relationships` is a choice for a database on disk: it comes with
/// `storage: 'disk'`, takes `memory` or `disk`, and is given once. A
/// refused option creates nothing.
#[test]
fn the_relationships_option_needs_storage_on_disk_and_a_known_layout() {
    let _one = serial();
    let _back = Defaults;
    let dir = tempfile::tempdir().unwrap();
    let cache = ValueCache::new(1 << 20);
    let registry = server(dir.path(), &cache, Relationships::Disk);
    for query in [
        "CREATE DATABASE triage OPTIONS {relationships: 'disk'}",
        "CREATE DATABASE triage OPTIONS {storage: 'memory', relationships: 'disk'}",
        "CREATE DATABASE triage OPTIONS {storage: 'disk', relationships: 'ssd'}",
        "CREATE DATABASE triage OPTIONS {storage: 'disk', relationships: 'disk', relationships: 'memory'}",
    ] {
        let err = admin(&registry, query).expect_err(query);
        assert!(
            matches!(
                err,
                CatalogError::Registry(RegistryError::InvalidOption(_))
            ),
            "{query}: {err:?}"
        );
    }
    assert!(registry.get("triage").is_none());
    assert_eq!(
        DatabaseLayout::from_options(&[
            ("storage".to_string(), "disk".to_string()),
            ("relationships".to_string(), "memory".to_string()),
        ]),
        Ok(DatabaseLayout {
            storage: Some(DatabaseStorage::Disk),
            relationships: Some(DatabaseRelationships::Memory),
        })
    );
    assert_eq!(
        DatabaseLayout::from_options(&[]),
        Ok(DatabaseLayout::default())
    );
}

// ---------------------------------------------------------------------
// HTTP: GET /databases reports the layout, POST /databases takes it
// ---------------------------------------------------------------------

async fn send(
    app: &axum::Router,
    method: &str,
    uri: &str,
    body: Option<serde_json::Value>,
) -> (StatusCode, serde_json::Value) {
    let req = Request::builder().method(method).uri(uri);
    let req = match body {
        Some(value) => req
            .header("content-type", "application/json")
            .body(Body::from(serde_json::to_vec(&value).unwrap())),
        None => req.body(Body::empty()),
    }
    .unwrap();
    let response = app.clone().oneshot(req).await.unwrap();
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let value = if bytes.is_empty() {
        serde_json::Value::Null
    } else {
        serde_json::from_slice(&bytes).unwrap()
    };
    (status, value)
}

/// Holds the process-wide defaults for the whole request run, so it
/// drives its own runtime rather than holding the lock across awaits.
#[test]
fn the_catalog_reports_and_takes_each_databases_layout() {
    let _one = serial();
    let _back = Defaults;
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
        let dir = tempfile::tempdir().unwrap();
        let cache = ValueCache::new(1 << 20);
        let registry = Arc::new(server(dir.path(), &cache, Relationships::Disk));
        let app = build_native_router(NativeApiState::with_registry(
            registry.default_service(),
            Arc::clone(&registry),
        ));
        let (status, body) = send(
            &app,
            "POST",
            "/databases",
            Some(json!({"name": "triage", "storage": "disk", "relationships": "memory"})),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        let (status, body) = send(
            &app,
            "POST",
            "/databases",
            Some(json!({"name": "archive", "storage": "memory"})),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        let (status, body) = send(
            &app,
            "POST",
            "/databases",
            Some(json!({"name": "broken", "relationships": "disk"})),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        let (status, body) = send(
            &app,
            "POST",
            "/cypher",
            Some(json!({"query": "CREATE DATABASE backlog OPTIONS {storage: 'disk', relationships: 'disk'}"})),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let (status, dbs) = send(&app, "GET", "/databases", None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            dbs["databases"],
            json!(["archive", "backlog", "drevo", "triage"])
        );
        assert_eq!(
            dbs["layout"],
            json!({
                "archive": {"storage": "memory", "relationships": "memory"},
                "backlog": {"storage": "disk", "relationships": "disk"},
                "drevo": {"storage": "disk", "relationships": "disk"},
                "triage": {"storage": "disk", "relationships": "memory"},
            })
        );
        });
}
