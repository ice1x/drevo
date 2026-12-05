//! Measure the local embedder (issue #901): the latency of one query and the
//! throughput of a reindex, on CPU.
//!
//! ```sh
//! cargo run --release --features embeddings-local --example embed_throughput -- \
//!     /path/to/multilingual-e5-small 'query: '
//! ```
//!
//! The directory holds `config.json`, `tokenizer.json`, `model.safetensors`
//! and, when the model has one, `1_Pooling/config.json`; the second argument
//! is the optional prefix. Prints the load time, the median and the slowest
//! of twenty single queries after one warm-up, and the texts per second of
//! 256 passages of about 60 words embedded in batches of 32, as a reindex
//! does.

use std::path::PathBuf;
use std::process::ExitCode;
use std::time::{Duration, Instant};

use drevo::embeddings::local::LocalEmbedder;
use drevo::embeddings::TextEmbedder;

/// A passage of about 60 words from a bug tracker, varied by `i`.
fn passage(i: usize) -> String {
    format!(
        "Ticket {i}: after the release of version 4.{i} users on mobile report that the \
         login page hangs and then shows a timeout. The proxy logs show the session \
         service answering in under a second, but the cache layer evicts the session \
         keys early when memory is short. A workaround is to raise the proxy timeout."
    )
}

fn main() -> ExitCode {
    let mut args = std::env::args().skip(1);
    let Some(dir) = args.next().map(PathBuf::from) else {
        eprintln!("usage: embed_throughput <model directory> [prefix]");
        return ExitCode::FAILURE;
    };
    let prefix = args.next();
    let started = Instant::now();
    let model = match LocalEmbedder::load(&dir, prefix.as_deref()) {
        Ok(model) => model,
        Err(e) => {
            eprintln!("{e}");
            return ExitCode::FAILURE;
        }
    };
    println!(
        "model {} ({} dimensions) loaded in {:?}",
        dir.display(),
        model.dimension().unwrap_or(0),
        started.elapsed()
    );

    let query = "why does login time out on mobile after the release";
    if let Err(e) = model.embed_query(query) {
        eprintln!("{e}");
        return ExitCode::FAILURE;
    }
    let mut runs: Vec<Duration> = (0..20)
        .map(|_| {
            let t = Instant::now();
            let _ = model.embed_query(query);
            t.elapsed()
        })
        .collect();
    runs.sort();
    println!(
        "one query: median {:?}, slowest {:?}",
        runs[runs.len() / 2],
        runs[runs.len() - 1]
    );

    let texts: Vec<String> = (0..256).map(passage).collect();
    let refs: Vec<&str> = texts.iter().map(String::as_str).collect();
    let t = Instant::now();
    if let Err(e) = model.embed_batch(&refs) {
        eprintln!("{e}");
        return ExitCode::FAILURE;
    }
    let elapsed = t.elapsed();
    println!(
        "{} passages in batches of {}: {:?}, {:.1} texts/s",
        refs.len(),
        LocalEmbedder::batch_size(),
        elapsed,
        refs.len() as f64 / elapsed.as_secs_f64()
    );
    ExitCode::SUCCESS
}
