//! Measure how long the local cross-encoder takes to rerank the candidates
//! of one search (issue #900): the question and 20, then 50, passages of
//! about 80 words, as `drevo.search.hybrid` sends them with `rerank: true`.
//!
//! ```sh
//! cargo run --release --features rerank-local --example rerank_latency -- \
//!     /path/to/mmarco-mMiniLMv2-L12-H384-v1
//! ```
//!
//! The directory holds `config.json`, `tokenizer.json` and
//! `model.safetensors`. Prints the load time and, per candidate count, the
//! median and the slowest of ten runs after one warm-up run.

use std::path::PathBuf;
use std::process::ExitCode;
use std::time::{Duration, Instant};

use drevo::rerank::local::CrossEncoder;
use drevo::rerank::Reranker;

/// A passage of about 80 words from a bug tracker, varied by `i`.
fn passage(i: usize) -> String {
    format!(
        "Ticket {i}: after the release of version 4.{i} users on mobile report that the \
         login page hangs and then shows a timeout. The proxy logs show the session \
         service answering in under a second, but the cache layer evicts the session \
         keys early when memory is short. A workaround is to raise the proxy timeout to \
         sixty seconds; the root cause is still being investigated by the platform team, \
         who will publish a fix together with the next maintenance window."
    )
}

fn main() -> ExitCode {
    let Some(dir) = std::env::args().nth(1).map(PathBuf::from) else {
        eprintln!("usage: rerank_latency <model directory>");
        return ExitCode::FAILURE;
    };
    let started = Instant::now();
    let encoder = match CrossEncoder::load(&dir) {
        Ok(encoder) => encoder,
        Err(e) => {
            eprintln!("{e}");
            return ExitCode::FAILURE;
        }
    };
    println!("model {} loaded in {:?}", dir.display(), started.elapsed());
    let query = "why does login time out on mobile after the release";
    for count in [20, 50] {
        let texts: Vec<String> = (0..count).map(passage).collect();
        let refs: Vec<&str> = texts.iter().map(String::as_str).collect();
        if let Err(e) = encoder.rerank(query, &refs) {
            eprintln!("{e}");
            return ExitCode::FAILURE;
        }
        let mut runs: Vec<Duration> = (0..10)
            .map(|_| {
                let t = Instant::now();
                let _ = encoder.rerank(query, &refs);
                t.elapsed()
            })
            .collect();
        runs.sort();
        println!(
            "{count} candidates: median {:?}, slowest {:?}",
            runs[runs.len() / 2],
            runs[runs.len() - 1]
        );
    }
    ExitCode::SUCCESS
}
