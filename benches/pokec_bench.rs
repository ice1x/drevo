//! The Pokec social network (SNAP: 1,632,803 users, 30,622,564 directed
//! friendships): the memory and build time of the property index that serves
//! range queries, the time to load the graph and to open it, and the latency
//! of a fixed mix of reads.
//!
//! Every user becomes `:User {id, age, gender, region, completion_percentage}`
//! (a field the user left empty is left out) and every friendship a
//! `:FRIEND` relationship. drevo indexes every top-level node property on its
//! own (`CREATE INDEX` on one is a no-op), so the "range index" is the
//! property index, [`NativePropertyIndex`](drevo::native_property_index::NativePropertyIndex),
//! which serves `u.age >= $lo AND u.age < $hi` through its ordered numeric
//! maps. For each size the bench prints:
//!
//! 1. **the property index**: heap and build time over the users with only
//!    `id` and `age` (the cost of the `age` index), and over the users with
//!    every stored field (what a server holds), measured with a counting
//!    allocator;
//! 2. **load and open**, for each storage mode: the time to write the graph
//!    to a new store; the time a server takes to open it with all its
//!    indexes and answer a first query, the first time (which also compacts
//!    the log) and again; the heap the open server holds and the size of
//!    the store files;
//! 3. **reads**: p50 / p95 / p99 / max of each query of the mix, the same
//!    seeded users and age ranges on every run.
//!
//! # Running
//!
//! Download the two files (560 MB, compressed) from
//! <https://snap.stanford.edu/data/soc-pokec.html> into one directory; they
//! are read compressed or not:
//!
//! ```sh
//! curl -O https://snap.stanford.edu/data/soc-pokec-profiles.txt.gz
//! curl -O https://snap.stanford.edu/data/soc-pokec-relationships.txt.gz
//! DREVO_POKEC_DIR=$PWD cargo bench --bench pokec_bench
//! ```
//!
//! Without `DREVO_POKEC_DIR` the bench prints this and exits. Other settings:
//!
//! * `DREVO_POKEC_SIZES` - the sizes, users `1..=N` with the friendships
//!   between them; `all` is the whole network (default `100000,1000000,all`);
//! * `DREVO_POKEC_STORAGE` - the storage modes, `memory`, `disk` or both
//!   (default `memory,disk`);
//! * `DREVO_POKEC_QUERIES` - queries of each kind (default 300);
//! * `DREVO_POKEC_STORE` - the directory the stores are written to (default
//!   the system's temporary directory); each store is removed after its run.

use std::alloc::{GlobalAlloc, Layout, System};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicIsize, Ordering};
use std::time::{Duration, Instant};

use serde_json::Value as Json;

use drevo::cypher::executor::Value;
use drevo::cypher::parser::parse;
use drevo::model::{NewEdge, NewNode, Properties};
use drevo::native::NativeGraph;
use drevo::native_property_index::NativePropertyIndex;
use drevo::native_service::NativeService;

#[allow(dead_code)]
#[path = "pokec/loader.rs"]
mod loader;

use loader::{read_friendships, read_users, snap_file, Input, User};

/// The system allocator, counting the bytes currently allocated.
struct Counting;

static LIVE: AtomicIsize = AtomicIsize::new(0);

// SAFETY: every call is forwarded to `System` unchanged; the counter is only
// bookkeeping.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        // SAFETY: forwarded with the caller's layout.
        let p = unsafe { System.alloc(layout) };
        if !p.is_null() {
            LIVE.fetch_add(layout.size() as isize, Ordering::Relaxed);
        }
        p
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: `ptr` came from `alloc` / `realloc` with this layout.
        unsafe { System.dealloc(ptr, layout) };
        LIVE.fetch_sub(layout.size() as isize, Ordering::Relaxed);
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        // SAFETY: forwarded unchanged.
        let p = unsafe { System.realloc(ptr, layout, new_size) };
        if !p.is_null() {
            LIVE.fetch_add(
                new_size as isize - layout.size() as isize,
                Ordering::Relaxed,
            );
        }
        p
    }
}

#[global_allocator]
static ALLOC: Counting = Counting;

type Error = Box<dyn std::error::Error>;

const BATCH: usize = 20_000;

fn live() -> isize {
    LIVE.load(Ordering::Relaxed)
}

fn mb(bytes: isize) -> f64 {
    bytes as f64 / 1_048_576.0
}

/// A small deterministic generator (xorshift64*), so every run asks the same
/// questions.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }

    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

/// The node of `user`: every stored field when `full`, else `id` and `age`.
fn user_node(user: &User, full: bool) -> NewNode {
    let mut p = Properties::default();
    p.insert("id", Json::from(user.id));
    if let Some(age) = user.age {
        p.insert("age", Json::from(age));
    }
    if full {
        if let Some(gender) = user.gender {
            p.insert("gender", Json::from(gender));
        }
        if let Some(region) = &user.region {
            p.insert("region", Json::from(region.as_str()));
        }
        if let Some(c) = user.completion_percentage {
            p.insert("completion_percentage", Json::from(c));
        }
    }
    NewNode {
        kind: "User".into(),
        title: String::new(),
        body: String::new(),
        body_html: String::new(),
        properties: p,
    }
}

/// Write `users` (and `friendships`, by user id) into `graph`.
fn write(
    graph: &NativeGraph,
    users: &[User],
    friendships: &[(u32, u32)],
    full: bool,
) -> Result<(), Error> {
    let mut node_of: HashMap<u32, u64> = HashMap::with_capacity(users.len());
    for chunk in users.chunks(BATCH) {
        let batch = chunk.iter().map(|u| user_node(u, full)).collect();
        for (user, node) in chunk.iter().zip(graph.create_nodes(batch)?) {
            node_of.insert(user.id, node.id);
        }
    }
    for chunk in friendships.chunks(BATCH) {
        let batch = chunk
            .iter()
            .filter_map(|(a, b)| {
                Some(NewEdge {
                    from_id: *node_of.get(a)?,
                    to_id: *node_of.get(b)?,
                    kind: "FRIEND".into(),
                    weight: 1.0,
                    properties: Properties::default(),
                })
            })
            .collect();
        graph.create_edges(batch)?;
    }
    Ok(())
}

/// Heap and build time of the property index over `users` alone.
fn property_index(users: &[User], full: bool) -> Result<(), Error> {
    let graph = NativeGraph::new();
    write(&graph, users, &[], full)?;
    let before = live();
    let t = Instant::now();
    let mut index = NativePropertyIndex::new();
    index.sync(&graph);
    let took = t.elapsed();
    let bytes = live() - before;
    let what = if full {
        "property index, every field"
    } else {
        "property index, id and age"
    };
    println!(
        "  {what:<32} {:>8.1} MB  {:>5.0} B/user  {:>7.1} MB per 1M users  built in {took:.2?}",
        mb(bytes),
        bytes as f64 / users.len().max(1) as f64,
        mb(bytes) * 1_000_000.0 / users.len().max(1) as f64,
    );
    drop(index);
    Ok(())
}

fn percentiles(label: &str, mut times: Vec<Duration>, rows: &mut [u64]) {
    times.sort();
    rows.sort_unstable();
    let at = |p: f64| times[((times.len() as f64 * p).ceil() as usize).clamp(1, times.len()) - 1];
    println!(
        "  {label:<26} n={:<5} p50 {:>9.2?}  p95 {:>9.2?}  p99 {:>9.2?}  max {:>9.2?}  rows median {}",
        times.len(),
        at(0.50),
        at(0.95),
        at(0.99),
        times[times.len() - 1],
        rows[rows.len() / 2],
    );
}

/// The read mix: `(name, statement)`; `$id` is a user, `$lo` / `$hi` an age
/// range five years wide.
const QUERIES: &[(&str, &str)] = &[
    ("point lookup", "MATCH (u:User {id: $id}) RETURN u"),
    (
        "age range, count",
        "MATCH (u:User) WHERE u.age >= $lo AND u.age < $hi RETURN count(u) AS n",
    ),
    (
        "age range, 100 rows",
        "MATCH (u:User) WHERE u.age >= $lo AND u.age < $hi RETURN u.id LIMIT 100",
    ),
    (
        "friends",
        "MATCH (:User {id: $id})-[:FRIEND]->(f) RETURN count(DISTINCT f) AS n",
    ),
    (
        "friends of friends",
        "MATCH (:User {id: $id})-[:FRIEND]->()-[:FRIEND]->(f) RETURN count(DISTINCT f) AS n",
    ),
    (
        "regions in an age range",
        "MATCH (u:User) WHERE u.age >= $lo AND u.age < $hi \
         RETURN u.region AS region, count(*) AS n ORDER BY n DESC LIMIT 10",
    ),
];

/// The number a query answered: the single integer of a one-row,
/// one-column answer (a count), else its row count.
fn answer(rows: &[Vec<Value>]) -> u64 {
    match rows {
        [row] => match row.as_slice() {
            [Value::Integer(n)] => *n as u64,
            _ => 1,
        },
        _ => rows.len() as u64,
    }
}

fn reads(svc: &NativeService, users: &[User], queries: usize) -> Result<(), Error> {
    for (seed, (name, text)) in QUERIES.iter().enumerate() {
        let statement = parse(text)?;
        let mut rng = Rng(0x00b0_ca5e + seed as u64);
        let mut times = Vec::with_capacity(queries);
        let mut rows = Vec::with_capacity(queries);
        for _ in 0..queries {
            let user = &users[rng.below(users.len() as u64) as usize];
            let lo = 15 + rng.below(45) as i64;
            let params = HashMap::from([
                ("id".to_string(), Value::Integer(i64::from(user.id))),
                ("lo".to_string(), Value::Integer(lo)),
                ("hi".to_string(), Value::Integer(lo + 5)),
            ]);
            let t = Instant::now();
            let result = svc.execute(&statement, params)?;
            times.push(t.elapsed());
            rows.push(answer(&result.rows));
        }
        percentiles(name, times, &mut rows);
    }
    Ok(())
}

/// Load the graph into a new store in `dir` with `storage`, reopen it as a
/// server does, and run the read mix.
fn store(
    dir: &Path,
    storage: &str,
    users: &[User],
    friendships: &[(u32, u32)],
    queries: usize,
) -> Result<(), Error> {
    NativeService::set_default_storage(match storage {
        "disk" => {
            drevo_core::native::Storage::Disk(drevo::native_service::value_cache_sized_to_data())
        }
        _ => drevo_core::native::Storage::Memory,
    });
    let _ = std::fs::remove_dir_all(dir);
    std::fs::create_dir_all(dir)?;
    let wal = dir.join("native.wal");
    let t = Instant::now();
    {
        let svc = NativeService::open(&wal)?;
        write(svc.graph(), users, friendships, true)?;
    }
    let load = t.elapsed();
    let log_mb = mb(std::fs::metadata(&wal).map_or(0, |m| m.len() as isize));
    // The first open after a load of this size also compacts the log (one
    // runs at a start 4,096 operations or more past the checkpoint); the
    // second is what every later restart costs.
    for open in ["first open after the load", "reopen"] {
        let t = Instant::now();
        let svc = NativeService::open(&wal)?;
        svc.execute(&parse("MATCH (u:User) RETURN count(u)")?, HashMap::new())?;
        let took = t.elapsed();
        drop(svc);
        println!("  {storage}: {open} with all indexes and a first query {took:.2?}");
    }
    let before = live();
    let svc = NativeService::open(&wal)?;
    svc.execute(&parse("MATCH (u:User) RETURN count(u)")?, HashMap::new())?;
    let held = live() - before;
    let files: isize = std::fs::read_dir(dir)?
        .filter_map(|e| e.ok()?.metadata().ok())
        .map(|m| m.len() as isize)
        .sum();
    println!(
        "  {storage}: load {load:.2?} (log {log_mb:.0} MB); the open server holds {:.0} MB of heap; \
         store files {:.0} MB",
        mb(held),
        mb(files)
    );
    reads(&svc, users, queries)?;
    drop(svc);
    let _ = std::fs::remove_dir_all(dir);
    Ok(())
}

fn main() -> Result<(), Error> {
    let Ok(data) = std::env::var("DREVO_POKEC_DIR") else {
        eprintln!(
            "pokec_bench skipped: set DREVO_POKEC_DIR to a directory with soc-pokec-profiles.txt(.gz) \
             and soc-pokec-relationships.txt(.gz) from https://snap.stanford.edu/data/soc-pokec.html"
        );
        return Ok(());
    };
    let data = PathBuf::from(data);
    let sizes: Vec<Option<u32>> = std::env::var("DREVO_POKEC_SIZES")
        .unwrap_or_else(|_| "100000,1000000,all".into())
        .split(',')
        .map(|s| match s.trim() {
            "all" => Ok(None),
            n => n.parse().map(Some),
        })
        .collect::<Result<_, _>>()?;
    let storages: Vec<String> = std::env::var("DREVO_POKEC_STORAGE")
        .unwrap_or_else(|_| "memory,disk".into())
        .split(',')
        .map(|s| s.trim().to_string())
        .collect();
    let queries: usize = std::env::var("DREVO_POKEC_QUERIES")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(300);
    let root = std::env::var("DREVO_POKEC_STORE").map_or_else(
        |_| std::env::temp_dir().join(format!("drevo_pokec_{}", std::process::id())),
        PathBuf::from,
    );

    let t = Instant::now();
    let users =
        Input::open(&snap_file(&data, "soc-pokec-profiles.txt")?)?.read(|r| read_users(r, None))?;
    let friendships = Input::open(&snap_file(&data, "soc-pokec-relationships.txt")?)?
        .read(|r| read_friendships(r, None))?;
    println!(
        "read {} users and {} friendships in {:.1?}\n",
        users.len(),
        friendships.len(),
        t.elapsed()
    );

    for size in sizes {
        let (users, friendships): (Vec<User>, Vec<(u32, u32)>) = match size {
            None => (users.clone(), friendships.clone()),
            Some(n) => (
                users.iter().filter(|u| u.id <= n).cloned().collect(),
                friendships
                    .iter()
                    .filter(|(a, b)| *a <= n && *b <= n)
                    .copied()
                    .collect(),
            ),
        };
        println!("{} users, {} friendships", users.len(), friendships.len());
        property_index(&users, false)?;
        property_index(&users, true)?;
        for storage in &storages {
            store(&root.join(storage), storage, &users, &friendships, queries)?;
        }
        println!();
    }
    Ok(())
}
