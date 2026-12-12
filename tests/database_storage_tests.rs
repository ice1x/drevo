//! `CREATE DATABASE <name> OPTIONS {storage: 'memory' | 'disk'}` (#927,
//! criterion 7): a database keeps its record values where it was created to,
//! whatever `DREVO_STORAGE` says for the rest, across restarts; one in memory
//! next to one on disk never reads through the cache.
#![cfg(all(feature = "http", not(target_arch = "wasm32")))]

use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard};

use drevo::cypher::admin;
use drevo::cypher::executor::Value;
use drevo::cypher::parser::parse;
use drevo::database_registry::{CatalogError, CatalogOutcome, DatabaseRegistry, RegistryError};
use drevo::native_service::NativeService;
use drevo_core::native::{Storage, ValueCache};

/// The default storage is process-wide: one test at a time sets it.
fn serial() -> MutexGuard<'static, ()> {
    static ONE: Mutex<()> = Mutex::new(());
    ONE.lock().unwrap_or_else(|e| e.into_inner())
}

/// A server whose `DREVO_STORAGE` is `default`, on `dir`.
fn server(dir: &Path, default: Storage) -> DatabaseRegistry {
    NativeService::set_default_storage(default);
    let main = NativeService::open(dir.join("native.wal")).unwrap();
    DatabaseRegistry::with_durable_dir(Arc::new(main), dir).unwrap()
}

fn admin(registry: &DatabaseRegistry, q: &str) -> Result<CatalogOutcome, CatalogError> {
    let command = admin::parse(q).unwrap_or_else(|| panic!("`{q}` is a catalog command"));
    registry.run_command(command, None, false)
}

fn on_disk(registry: &DatabaseRegistry, name: &str) -> bool {
    let db = registry
        .get(name)
        .unwrap_or_else(|| panic!("{name} exists"));
    matches!(db.graph().storage(), Storage::Disk(_))
}

fn run(db: &NativeService, q: &str) -> Vec<Vec<Value>> {
    db.execute(&parse(q).unwrap(), HashMap::new())
        .unwrap_or_else(|e| panic!("`{q}`: {e:?}"))
        .rows
}

/// A few hundred stops with their departures, then the answers a journey
/// planner reads.
fn timetable(db: &NativeService) -> Vec<Vec<Value>> {
    run(
        db,
        "UNWIND range(0, 299) AS i \
         CREATE (:Stop {stop: i, name: 'Stop ' + toString(i), dep: [i * 60, i * 60 + 600]})",
    );
    run(
        db,
        "MATCH (a:Stop), (b:Stop) WHERE b.stop = a.stop + 1 \
         CREATE (a)-[:HOP {dep: a.dep, arr: [x IN a.dep | x + 90]}]->(b)",
    );
    db.graph().compact_wal().unwrap();
    answers(db)
}

fn answers(db: &NativeService) -> Vec<Vec<Value>> {
    run(
        db,
        "MATCH (a:Stop {stop: 7})-[h:HOP]->(b)-[h2:HOP]->(c) \
         RETURN a.name, h.arr, b.name, h2.dep, c.name",
    )
}

#[test]
fn a_database_keeps_the_storage_it_was_created_with() {
    let _one = serial();
    let dir = tempfile::tempdir().unwrap();
    let cache = ValueCache::new(1 << 20);
    for default in [Storage::Memory, Storage::Disk(cache.clone())] {
        let disk_default = matches!(default, Storage::Disk(_));
        let dir = dir
            .path()
            .join(if disk_default { "disk" } else { "memory" });
        std::fs::create_dir_all(&dir).unwrap();
        let want;
        {
            let registry = server(&dir, default.clone());
            admin(
                &registry,
                "CREATE DATABASE transit OPTIONS {storage: 'disk'}",
            )
            .unwrap();
            admin(
                &registry,
                "CREATE DATABASE roads OPTIONS {storage: 'memory'}",
            )
            .unwrap();
            admin(&registry, "CREATE DATABASE languages").unwrap();
            assert!(on_disk(&registry, "transit"));
            assert!(!on_disk(&registry, "roads"));
            assert_eq!(on_disk(&registry, "languages"), disk_default);
            want = timetable(&registry.get("transit").unwrap());
            assert_eq!(timetable(&registry.get("roads").unwrap()), want);
            assert_eq!(want.len(), 1);
        }
        // After a restart, with the same DREVO_STORAGE and with the other.
        for again in [
            default.clone(),
            Storage::Disk(cache.clone()),
            Storage::Memory,
        ] {
            let registry = server(&dir, again.clone());
            assert!(on_disk(&registry, "transit"));
            assert!(!on_disk(&registry, "roads"));
            assert_eq!(
                on_disk(&registry, "languages"),
                matches!(again, Storage::Disk(_)),
                "a database created without the option follows DREVO_STORAGE"
            );
            assert_eq!(answers(&registry.get("transit").unwrap()), want);
            assert_eq!(answers(&registry.get("roads").unwrap()), want);
        }
    }
    NativeService::set_default_storage(Storage::Memory);
}

#[test]
fn a_database_in_memory_next_to_one_on_disk_never_reads_through_the_cache() {
    let _one = serial();
    let dir = tempfile::tempdir().unwrap();
    let cache = ValueCache::new(1 << 20);
    let registry = server(dir.path(), Storage::Disk(cache.clone()));
    admin(
        &registry,
        "CREATE DATABASE roads OPTIONS {storage: 'memory'}",
    )
    .unwrap();
    admin(&registry, "CREATE DATABASE transit").unwrap();
    let (roads, transit) = (
        registry.get("roads").unwrap(),
        registry.get("transit").unwrap(),
    );
    timetable(&transit);
    let want = timetable(&roads);
    let before = cache.stats();
    for _ in 0..20 {
        assert_eq!(answers(&roads), want);
    }
    let after = cache.stats();
    assert_eq!(
        (after.hits, after.misses),
        (before.hits, before.misses),
        "reads of the database in memory went through the cache"
    );
    assert_eq!(answers(&transit), want);
    let read = cache.stats();
    assert!(read.hits + read.misses > after.hits + after.misses);
    NativeService::set_default_storage(Storage::Memory);
}

#[test]
fn a_database_on_disk_on_a_server_in_memory_reads_through_one_shared_cache() {
    let _one = serial();
    let dir = tempfile::tempdir().unwrap();
    let registry = server(dir.path(), Storage::Memory);
    admin(
        &registry,
        "CREATE DATABASE transit OPTIONS {storage: 'disk'}",
    )
    .unwrap();
    admin(
        &registry,
        "CREATE DATABASE timetable2 OPTIONS {storage: 'disk'}",
    )
    .unwrap();
    let (a, b) = (
        registry.get("transit").unwrap(),
        registry.get("timetable2").unwrap(),
    );
    let (Storage::Disk(one), Storage::Disk(two)) = (a.graph().storage(), b.graph().storage())
    else {
        panic!("both on disk");
    };
    assert_eq!(one, two, "every database on disk shares one cache");
    assert_eq!(timetable(&a), timetable(&b));
    assert!(a.graph().value_cache_stats().misses > 0);
    NativeService::set_default_storage(Storage::Memory);
}

/// A database on disk adds the values it opens with to a cache sized to
/// the data, on a server in memory too, and a closed one takes them out.
#[test]
fn a_database_on_disk_grows_a_cache_sized_to_the_data() {
    let _one = serial();
    let dir = tempfile::tempdir().unwrap();
    let cache = ValueCache::sized_to_data(1 << 10, 25);
    NativeService::set_disk_cache(cache.clone());
    {
        let registry = server(dir.path(), Storage::Memory);
        admin(
            &registry,
            "CREATE DATABASE tracker OPTIONS {storage: 'disk'}",
        )
        .unwrap();
        let db = registry.get("tracker").unwrap();
        run(
            &db,
            "UNWIND range(1, 400) AS i \
             CREATE (:Task {key: 'OPS-' + toString(i), body: reduce(s = '', x IN range(1, 50) | s + 'done when the tests pass ')})",
        );
    }
    assert_eq!(cache.stats().capacity, 1 << 10, "nothing open on disk");
    let registry = server(dir.path(), Storage::Memory);
    let db = registry.get("tracker").unwrap();
    let values = db.graph().disk_value_bytes();
    assert!(values > 400 * 1_000, "{values} bytes of 400 tasks");
    assert_eq!(cache.stats().capacity, values / 4);
    drop((db, registry));
    assert_eq!(
        cache.stats().capacity,
        1 << 10,
        "a closed database gives its share back"
    );
    NativeService::set_disk_cache(ValueCache::sized_to_data(64 << 20, 25));
    NativeService::set_default_storage(Storage::Memory);
}

#[test]
fn an_unknown_option_or_storage_is_refused_and_creates_nothing() {
    let _one = serial();
    let dir = tempfile::tempdir().unwrap();
    let registry = server(dir.path(), Storage::Memory);
    for (q, needle) in [
        ("CREATE DATABASE transit OPTIONS {storage: 'tape'}", "tape"),
        ("CREATE DATABASE transit OPTIONS {color: 'red'}", "color"),
        (
            "CREATE DATABASE transit OPTIONS {storage: 'disk', storage: 'memory'}",
            "storage",
        ),
    ] {
        match admin(&registry, q) {
            Err(CatalogError::Registry(RegistryError::InvalidOption(m))) => {
                assert!(m.contains(needle), "{q}: {m}");
            }
            other => panic!("{q}: {other:?}"),
        }
        assert!(registry.get("transit").is_none(), "{q}");
        assert!(
            !dir.path().join("databases").join("transit").exists(),
            "{q}"
        );
    }
    // `IF NOT EXISTS` on a database that exists does not check its storage
    // against the options: the database is left as it is.
    admin(
        &registry,
        "CREATE DATABASE transit OPTIONS {storage: 'disk'}",
    )
    .unwrap();
    admin(
        &registry,
        "CREATE DATABASE transit IF NOT EXISTS OPTIONS {storage: 'memory'}",
    )
    .unwrap();
    assert!(on_disk(&registry, "transit"));
    NativeService::set_default_storage(Storage::Memory);
}
