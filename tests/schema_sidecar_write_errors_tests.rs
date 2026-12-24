//! A schema change the client is told succeeded survives a restart.
//!
//! Constraints, indexes and triggers are saved in the `semantic.json` file
//! next to the log. When that file cannot be written, the statement that
//! changed the schema fails with the error instead of reporting success and
//! losing the change at the next restart.

#![cfg(unix)]

use std::collections::HashMap;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use drevo::cypher::executor::ExecResult;
use drevo::cypher::parser::parse;
use drevo::native_service::NativeService;

/// A fresh directory under the test target dir, removed on drop.
struct Dir(PathBuf);

impl Dir {
    fn new(name: &str) -> Self {
        let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
            .join(format!("schema_sidecar_{name}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn wal(&self) -> PathBuf {
        self.0.join("native.wal")
    }

    /// Make the directory read-only (`read_only = true`) or writable again.
    fn set_read_only(&self, read_only: bool) {
        let mode = if read_only { 0o555 } else { 0o755 };
        std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(mode)).unwrap();
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        self.set_read_only(false);
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn run(svc: &NativeService, query: &str) -> Result<ExecResult, String> {
    svc.execute(&parse(query).unwrap(), HashMap::new())
        .map_err(|e| e.to_string())
}

fn constraints(svc: &NativeService) -> usize {
    run(svc, "SHOW CONSTRAINTS").unwrap().rows.len()
}

const CREATE: &str = "CREATE CONSTRAINT place_k FOR (p:Place) REQUIRE p.k IS UNIQUE";

#[test]
fn a_constraint_reported_created_is_there_after_a_restart() {
    let dir = Dir::new("create");
    let svc = NativeService::open(dir.wal()).unwrap();
    run(&svc, "CREATE (:Place {k: 1})").unwrap();
    // The schema file cannot be written from now on.
    dir.set_read_only(true);
    let created = run(&svc, CREATE);
    drop(svc);
    dir.set_read_only(false);

    let svc = NativeService::open(dir.wal()).unwrap();
    let kept = constraints(&svc);
    assert!(
        created.is_err() || kept == 1,
        "CREATE CONSTRAINT returned {created:?}, but after a restart there are {kept} constraints"
    );
}

#[test]
fn a_constraint_reported_dropped_stays_dropped_after_a_restart() {
    let dir = Dir::new("drop");
    let svc = NativeService::open(dir.wal()).unwrap();
    run(&svc, CREATE).unwrap();
    dir.set_read_only(true);
    let dropped = run(&svc, "DROP CONSTRAINT place_k");
    drop(svc);
    dir.set_read_only(false);

    let svc = NativeService::open(dir.wal()).unwrap();
    let kept = constraints(&svc);
    assert!(
        dropped.is_err() || kept == 0,
        "DROP CONSTRAINT returned {dropped:?}, but after a restart there are {kept} constraints"
    );
}
