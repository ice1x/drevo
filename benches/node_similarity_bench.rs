//! Node similarity and link prediction on a graph of 1 000 nodes and about
//! 2 400 relationships: `drevo.similarity.neighbours`,
//! `drevo.linkprediction.top` and `drevo.linkprediction.score`.
//!
//! The graph is a languages graph like the one the procedures were made
//! for: 800 words, 150 concepts and 50 languages. Each word belongs to one
//! language (`IN`) and means one to three concepts (`MEANS`), chosen with a
//! fixed seed, which gives about 2 400 relationships.
//!
//! # Running
//!
//! ```sh
//! cargo bench --bench node_similarity_bench
//! ```
//!
//! `DREVO_SIMILARITY_RUNS` sets the number of runs of each call (default 20).
//! The bench prints the latency percentiles of each call and how many rows it
//! returned.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use serde_json::Value as Json;

use drevo::cypher::executor::Value;
use drevo::cypher::parser::parse;
use drevo::model::{NewEdge, NewNode, Properties};
use drevo::native_service::NativeService;

type Error = Box<dyn std::error::Error>;

const WORDS: u64 = 800;
const CONCEPTS: u64 = 150;
const LANGUAGES: u64 = 50;

/// A xorshift generator, so every run builds the same graph.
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

fn node(kind: &str, name: String) -> NewNode {
    let mut properties = Properties::default();
    properties.insert("name", Json::from(name));
    NewNode {
        kind: kind.into(),
        title: String::new(),
        properties,
        body: String::new(),
        body_html: String::new(),
    }
}

fn build(rng: &mut Rng) -> Result<NativeService, Error> {
    let started = Instant::now();
    let svc = NativeService::in_memory();
    let ids = |nodes: Vec<drevo::model::Node>| nodes.iter().map(|n| n.id).collect::<Vec<u64>>();
    let words = ids(svc.create_nodes((0..WORDS).map(|i| node("Word", format!("w{i}"))).collect())?);
    let concepts = ids(svc.create_nodes(
        (0..CONCEPTS)
            .map(|i| node("Concept", format!("c{i}")))
            .collect(),
    )?);
    let languages = ids(svc.create_nodes(
        (0..LANGUAGES)
            .map(|i| node("Language", format!("l{i}")))
            .collect(),
    )?);
    let mut edges = Vec::new();
    let edge = |from: u64, to: u64, kind: &str| NewEdge {
        from_id: from,
        to_id: to,
        kind: kind.into(),
        weight: 1.0,
        properties: Properties::default(),
    };
    for &word in &words {
        edges.push(edge(word, languages[rng.below(LANGUAGES) as usize], "IN"));
        for _ in 0..=rng.below(3) {
            edges.push(edge(word, concepts[rng.below(CONCEPTS) as usize], "MEANS"));
        }
    }
    let relationships = edges.len();
    svc.graph().create_edges(edges)?;
    println!(
        "built in {:.1?}: {} nodes, {relationships} relationships",
        started.elapsed(),
        WORDS + CONCEPTS + LANGUAGES,
    );
    Ok(svc)
}

fn percentiles(label: &str, mut times: Vec<Duration>) {
    times.sort();
    let at = |p: f64| times[((times.len() as f64 * p).ceil() as usize).clamp(1, times.len()) - 1];
    println!(
        "{label:<28} n={:<4} p50 {:>9.2?}  p95 {:>9.2?}  max {:>9.2?}",
        times.len(),
        at(0.50),
        at(0.95),
        times[times.len() - 1],
    );
}

fn main() -> Result<(), Error> {
    let runs: usize = std::env::var("DREVO_SIMILARITY_RUNS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(20)
        .max(1);
    let svc = build(&mut Rng(0x5eed_0906))?;
    let pair = svc.execute(
        &parse("MATCH (w:Word) RETURN id(w) ORDER BY id(w) LIMIT 2")?,
        HashMap::new(),
    )?;
    let (a, b) = (pair.rows[0][0].clone(), pair.rows[1][0].clone());
    for (label, source) in [
        (
            "similarity.neighbours",
            "CALL drevo.similarity.neighbours({labels: ['Word']}) YIELD similarity RETURN count(*)",
        ),
        (
            "linkprediction.top",
            "CALL drevo.linkprediction.top({labels: ['Word'], relationshipTypes: ['MEANS']}) \
             YIELD score RETURN count(*)",
        ),
        (
            "linkprediction.score",
            "CALL drevo.linkprediction.score($a, $b) YIELD score RETURN count(*)",
        ),
    ] {
        let statement = parse(source)?;
        let params = HashMap::from([("a".to_string(), a.clone()), ("b".to_string(), b.clone())]);
        let mut times = Vec::with_capacity(runs);
        let mut rows = Value::Null;
        for _ in 0..runs {
            let t = Instant::now();
            let result = svc.execute(&statement, params.clone())?;
            times.push(t.elapsed());
            rows = result.rows[0][0].clone();
        }
        percentiles(label, times);
        println!("  rows: {rows:?}");
    }
    Ok(())
}
