//! Links between the repository's markdown files must point at a heading
//! that exists.
//!
//! A link `[text](file.md#anchor)` or `[text](#anchor)` is checked against
//! the anchors GitHub makes from the target file's headings: lower case,
//! inline markup dropped, every character other than a letter, a digit, a
//! space, `-` and `_` removed, spaces turned into `-`, and a repeated
//! heading numbered `-1`, `-2`.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::process::Command;

fn root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

/// The heading text with inline markup removed: backticks dropped and a
/// link `[text](url)` reduced to its text.
fn plain_heading(heading: &str) -> String {
    let mut out = String::new();
    let chars: Vec<char> = heading.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        match chars[i] {
            '`' => {}
            ']' if chars.get(i + 1) == Some(&'(') => {
                // Skip the link target up to its closing bracket.
                let mut depth = 0usize;
                i += 1;
                while i < chars.len() {
                    match chars[i] {
                        '(' => depth += 1,
                        ')' => {
                            depth -= 1;
                            if depth == 0 {
                                break;
                            }
                        }
                        _ => {}
                    }
                    i += 1;
                }
            }
            '[' | ']' => {}
            c => out.push(c),
        }
        i += 1;
    }
    out
}

/// The anchor GitHub gives a heading.
fn anchor_of(heading: &str) -> String {
    plain_heading(heading)
        .trim()
        .to_lowercase()
        .chars()
        .filter(|c| c.is_alphanumeric() || matches!(c, ' ' | '-' | '_'))
        .map(|c| if c == ' ' { '-' } else { c })
        .collect()
}

/// Every anchor of a markdown text, headings inside code fences left out.
fn anchors_of(text: &str) -> HashSet<String> {
    let mut seen: HashMap<String, usize> = HashMap::new();
    let mut out = HashSet::new();
    let mut in_fence = false;
    for line in text.lines() {
        if line.trim_start().starts_with("```") {
            in_fence = !in_fence;
            continue;
        }
        if in_fence {
            continue;
        }
        let hashes = line.chars().take_while(|c| *c == '#').count();
        if !(1..=6).contains(&hashes) || !line[hashes..].starts_with(' ') {
            continue;
        }
        let anchor = anchor_of(line[hashes..].trim().trim_end_matches('#'));
        let count = seen.entry(anchor.clone()).or_insert(0);
        out.insert(if *count == 0 {
            anchor
        } else {
            format!("{anchor}-{count}")
        });
        *count += 1;
    }
    out
}

/// `(target file, anchor)` of every link with an anchor; the target is
/// empty for a link inside the same file. Links in code fences and to other
/// sites are left out.
fn anchor_links(text: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let mut in_fence = false;
    for line in text.lines() {
        if line.trim_start().starts_with("```") {
            in_fence = !in_fence;
            continue;
        }
        if in_fence {
            continue;
        }
        let mut rest = line;
        while let Some(start) = rest.find("](") {
            rest = &rest[start + 2..];
            let Some(end) = rest.find(')') else { break };
            let link = rest[..end].trim();
            rest = &rest[end..];
            if link.contains("://") || link.contains(' ') {
                continue;
            }
            if let Some((file, anchor)) = link.split_once('#') {
                if !anchor.is_empty() {
                    out.push((file.to_string(), anchor.to_string()));
                }
            }
        }
    }
    out
}

/// `dir/../x` and `./x` folded, without touching the disk.
fn normalized(path: &Path) -> String {
    let mut parts: Vec<String> = Vec::new();
    for part in path.components() {
        match part {
            Component::ParentDir => {
                parts.pop();
            }
            Component::Normal(name) => parts.push(name.to_string_lossy().into_owned()),
            _ => {}
        }
    }
    parts.join("/")
}

fn tracked_markdown(root: &Path) -> Vec<String> {
    let out = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(["ls-files", "-z", "*.md"])
        .output()
        .unwrap_or_else(|e| panic!("failed to run `git ls-files`: {e}"));
    assert!(out.status.success(), "`git ls-files` failed");
    String::from_utf8_lossy(&out.stdout)
        .split('\0')
        .filter(|name| !name.is_empty())
        .map(str::to_string)
        .collect()
}

#[test]
fn an_anchor_is_made_the_way_github_makes_it() {
    assert_eq!(anchor_of("Filtering - WHERE"), "filtering---where");
    assert_eq!(anchor_of("`CALL { ... }` subqueries"), "call----subqueries");
    assert_eq!(
        anchor_of("CDC from PostgreSQL ([`src/cdc.rs`](https://example.org/x))"),
        "cdc-from-postgresql-srccdcrs"
    );
    let anchors = anchors_of("# Same\n\n## Same\n\n```\n# not a heading\n```\n");
    assert!(anchors.contains("same") && anchors.contains("same-1"));
    assert!(!anchors.contains("not-a-heading"));
}

#[test]
fn every_markdown_link_points_at_a_heading_that_exists() {
    let root = root();
    if !root.join(".git").exists() {
        return; // a source archive without git metadata
    }
    let files = tracked_markdown(&root);
    assert!(
        files.len() > 20,
        "only {} markdown files listed",
        files.len()
    );

    let mut anchors: HashMap<String, HashSet<String>> = HashMap::new();
    let mut texts: HashMap<String, String> = HashMap::new();
    for name in &files {
        let Ok(text) = fs::read_to_string(root.join(name)) else {
            continue;
        };
        anchors.insert(name.clone(), anchors_of(&text));
        texts.insert(name.clone(), text);
    }

    let mut broken: Vec<String> = Vec::new();
    for name in &files {
        let Some(text) = texts.get(name) else {
            continue;
        };
        for (file, anchor) in anchor_links(text) {
            let target = if file.is_empty() {
                name.clone()
            } else {
                let dir = Path::new(name).parent().unwrap_or(Path::new(""));
                normalized(&dir.join(&file))
            };
            // A link to a file that is not tracked markdown is not this test's subject.
            let Some(known) = anchors.get(&target) else {
                continue;
            };
            if !known.contains(&anchor.to_lowercase()) {
                broken.push(format!("{name} -> {file}#{anchor}"));
            }
        }
    }
    broken.sort();
    broken.dedup();

    assert!(
        broken.is_empty(),
        "{} markdown link(s) point at a heading that does not exist:\n{}",
        broken.len(),
        broken.join("\n")
    );
}
