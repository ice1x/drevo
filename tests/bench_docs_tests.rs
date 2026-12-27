//! The benchmark guide (`docs/benchmarks.md`) and the nightly benchmark
//! workflow (`.github/workflows/bench.yml`) name files of this repository: a
//! bench to run, a test that holds a number, a workflow that runs them. A
//! reader follows those names, so each one must exist.

use std::fs;
use std::path::PathBuf;

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

/// The repository paths `text` names: every run of path characters that ends
/// in `.rs`, `.yml`, `.md` or `.sh` and has a directory part, with the
/// GitHub `tree/main/` / `blob/main/` prefix of a link taken off. Web links
/// to other hosts and bare file names are left out.
fn repo_paths(text: &str) -> Vec<String> {
    let is_path_char = |c: char| c.is_ascii_alphanumeric() || "_./-:".contains(c);
    let mut paths = Vec::new();
    for token in text.split(|c: char| !is_path_char(c)) {
        let token = token.trim_end_matches(['.', ':']);
        let path = match token
            .split_once("/tree/main/")
            .or_else(|| token.split_once("/blob/main/"))
        {
            Some((host, rest)) if host.ends_with("github.com/ice1x/drevo") => rest,
            Some(_) => continue,
            None if token.contains("://") => continue,
            None => token,
        };
        let has_dir = path.contains('/');
        let has_ext = [".rs", ".yml", ".md", ".sh"]
            .iter()
            .any(|ext| path.ends_with(ext));
        if has_dir && has_ext && !path.starts_with('/') && !path.starts_with("target/") {
            paths.push(path.to_string());
        }
    }
    paths.sort();
    paths.dedup();
    paths
}

/// The paths of `paths` that do not exist in the repository. A path in
/// `docs/` may also be written relative to `docs/`.
fn missing(paths: &[String]) -> Vec<String> {
    let root = repo_root();
    paths
        .iter()
        .filter(|p| !root.join(p).exists() && !root.join("docs").join(p).exists())
        .cloned()
        .collect()
}

#[test]
fn the_benchmark_guide_names_only_files_that_exist() {
    let text = fs::read_to_string(repo_root().join("docs/benchmarks.md")).unwrap();
    let paths = repo_paths(&text);
    assert!(
        paths.iter().any(|p| p.starts_with("benches/")),
        "the guide names its benches: {paths:?}"
    );
    let gone = missing(&paths);
    assert!(
        gone.is_empty(),
        "docs/benchmarks.md names files that do not exist: {gone:?}"
    );
}

#[test]
fn the_benchmark_workflow_names_only_files_that_exist() {
    let text = fs::read_to_string(repo_root().join(".github/workflows/bench.yml")).unwrap();
    let gone = missing(&repo_paths(&text));
    assert!(
        gone.is_empty(),
        ".github/workflows/bench.yml names files that do not exist: {gone:?}"
    );
}

#[test]
fn the_benchmark_workflow_names_only_benches_that_exist() {
    // The header lists the bench crates the nightly run goes through.
    let text = fs::read_to_string(repo_root().join(".github/workflows/bench.yml")).unwrap();
    let mut gone: Vec<&str> = text
        .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .filter(|word| word.ends_with("_bench") && word.len() > "_bench".len())
        .filter(|name| !repo_root().join(format!("benches/{name}.rs")).exists())
        .collect();
    gone.sort_unstable();
    gone.dedup();
    assert!(
        gone.is_empty(),
        ".github/workflows/bench.yml names benches that do not exist: {gone:?}"
    );
}

#[test]
fn the_benchmark_guide_quotes_no_numbers_of_the_removed_engine() {
    // The key-value engine and its `MemoryBackend` were removed; a reference
    // run measured on them is not a number drevo can reproduce.
    let text = fs::read_to_string(repo_root().join("docs/benchmarks.md")).unwrap();
    for stale in ["MemoryBackend", "comparison_bench"] {
        assert!(
            !text.contains(stale),
            "docs/benchmarks.md still describes the removed engine (`{stale}`)"
        );
    }
}

#[test]
fn repo_paths_finds_relative_and_linked_paths_only() {
    let text = "see [`a`](https://github.com/ice1x/drevo/tree/main/benches/a_bench.rs), \
                `drevo-core/tests/tx.rs`, [b](sdk-reference.md), https://example.com/x/y.md, \
                /usr/bin/x.sh and target/tmp/z.rs.";
    assert_eq!(
        repo_paths(text),
        vec![
            "benches/a_bench.rs".to_string(),
            "drevo-core/tests/tx.rs".to_string()
        ]
    );
}
