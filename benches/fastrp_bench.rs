//! FastRP structural embeddings on 10 000 nodes and 50 000 relationships at
//! dimension 128: `drevo.embed.fastrp` (stream) and `drevo.embed.fastrp.write`.
//!
//! The graph has 10 000 `:Item` nodes and 50 000 `LINKS` relationships between
//! nodes chosen with a fixed seed, so every run builds the same graph. The
//! algorithm runs on one CPU core.
//!
//! # Running
//!
//! ```sh
//! cargo bench --bench fastrp_bench
//! ```
//!
//! `DREVO_FASTRP_RUNS` sets the number of runs of each call (default 5). The
//! bench prints the latency percentiles of each call and the size of the
//! algorithm's working tables (three `nodes × dimension` tables of `f64`).

use std::collections::HashMap;
use std::time::{Duration, Instant};

use drevo::cypher::parser::parse;
use drevo::model::{NewEdge, NewNode, Properties};
use drevo::native_service::NativeService;

type Error = Box<dyn std::error::Error>;

const NODES: u64 = 10_000;
const RELATIONSHIPS: usize = 50_000;
const DIMENSION: usize = 128;

/// A xorshift generator, so every run builds the same graph.
struct Rng(u64);

impl Rng {
    fn below(&mut self, n: u64) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d) % n
    }
}

fn build() -> Result<NativeService, Error> {
    let started = Instant::now();
    let svc = NativeService::in_memory();
    let ids: Vec<u64> = svc
        .create_nodes(
            (0..NODES)
                .map(|_| NewNode {
                    kind: "Item".into(),
                    title: String::new(),
                    properties: Properties::default(),
                    body: String::new(),
                    body_html: String::new(),
                })
                .collect(),
        )?
        .iter()
        .map(|n| n.id)
        .collect();
    let mut rng = Rng(0x0907_fa57);
    let mut edges = Vec::with_capacity(RELATIONSHIPS);
    while edges.len() < RELATIONSHIPS {
        let (a, b) = (rng.below(NODES), rng.below(NODES));
        if a != b {
            edges.push(NewEdge {
                from_id: ids[a as usize],
                to_id: ids[b as usize],
                kind: "LINKS".into(),
                weight: 1.0,
                properties: Properties::default(),
            });
        }
    }
    svc.graph().create_edges(edges)?;
    println!(
        "built in {:.1?}: {NODES} nodes, {RELATIONSHIPS} relationships",
        started.elapsed()
    );
    Ok(svc)
}

fn percentiles(label: &str, mut times: Vec<Duration>) {
    times.sort();
    let at = |p: f64| times[((times.len() as f64 * p).ceil() as usize).clamp(1, times.len()) - 1];
    println!(
        "{label:<22} n={:<3} p50 {:>9.2?}  p95 {:>9.2?}  max {:>9.2?}",
        times.len(),
        at(0.50),
        at(0.95),
        times[times.len() - 1],
    );
}

fn main() -> Result<(), Error> {
    let runs: usize = std::env::var("DREVO_FASTRP_RUNS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(5)
        .max(1);
    let svc = build()?;
    println!(
        "working tables: 3 x {NODES} x {DIMENSION} x 8 bytes = {:.1} MiB",
        (3 * NODES as usize * DIMENSION * 8) as f64 / (1024.0 * 1024.0)
    );
    for (label, source) in [
        (
            "embed.fastrp",
            "CALL drevo.embed.fastrp({dimension: 128}) YIELD node RETURN count(node)",
        ),
        (
            "embed.fastrp.write",
            "CALL drevo.embed.fastrp.write({dimension: 128, writeProperty: 'fastrp'}) \
             YIELD nodesWritten RETURN nodesWritten",
        ),
    ] {
        let statement = parse(source)?;
        let mut times = Vec::with_capacity(runs);
        let mut rows = String::new();
        for _ in 0..runs {
            let t = Instant::now();
            let result = svc.execute(&statement, HashMap::new())?;
            times.push(t.elapsed());
            rows = format!("{:?}", result.rows[0][0]);
        }
        percentiles(label, times);
        println!("  rows: {rows}");
    }
    Ok(())
}
