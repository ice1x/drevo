//! drevo is licensed under Apache-2.0, and every place that states the
//! license says so: the package manifests (Cargo and Python), the license
//! files shipped in each package, the READMEs and the architecture doc.
//!
//! The README once had an Apache-2.0 badge on top and "MIT" at the bottom,
//! while the manifests said "MIT OR Apache-2.0". These tests keep every
//! statement in step with the one license.

use std::fs;
use std::path::{Path, PathBuf};

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn read(rel: &str) -> String {
    let path = repo_root().join(rel);
    fs::read_to_string(&path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()))
}

/// The value of the first `license = ...` line of a manifest.
fn license_line(rel: &str) -> String {
    read(rel)
        .lines()
        .map(str::trim)
        .find(|l| l.starts_with("license ") || l.starts_with("license="))
        .unwrap_or_else(|| panic!("{rel} has no `license` line"))
        .to_string()
}

/// The text of a markdown section from its `## License` heading to the
/// next heading of level two or higher.
fn license_section(rel: &str) -> String {
    let text = read(rel);
    let start = text
        .find("\n## License")
        .unwrap_or_else(|| panic!("{rel} has no `## License` section"));
    let body = &text[start + 1..];
    let end = body[3..].find("\n## ").map_or(body.len(), |i| i + 3);
    body[..end].to_string()
}

#[test]
fn every_cargo_manifest_declares_apache_2_0() {
    for rel in [
        "Cargo.toml",
        "drevo-core/Cargo.toml",
        "drevo-auth/Cargo.toml",
        "drevo-py/Cargo.toml",
    ] {
        assert_eq!(
            license_line(rel),
            r#"license = "Apache-2.0""#,
            "{rel} must declare Apache-2.0"
        );
    }
}

#[test]
fn every_python_project_declares_apache_2_0() {
    for rel in [
        "drevo-py/pyproject.toml",
        "tools/neo4j-to-drevo/pyproject.toml",
    ] {
        assert_eq!(
            license_line(rel),
            r#"license = { text = "Apache-2.0" }"#,
            "{rel} must declare Apache-2.0"
        );
        let text = read(rel);
        assert!(
            !text.contains("MIT License"),
            "{rel} must not carry an MIT classifier"
        );
    }
    assert!(
        read("drevo-py/pyproject.toml")
            .contains("\"License :: OSI Approved :: Apache Software License\""),
        "drevo-py/pyproject.toml keeps the Apache classifier"
    );
}

#[test]
fn every_package_ships_the_apache_text_and_no_mit_text() {
    let apache = read("LICENSE");
    assert!(
        apache.trim_start().starts_with("Apache License")
            && apache.contains("Version 2.0, January 2004")
            && apache.contains("END OF TERMS AND CONDITIONS"),
        "the root LICENSE is the full Apache-2.0 text"
    );
    for dir in ["drevo-core", "drevo-auth", "drevo-py"] {
        assert_eq!(
            read(&format!("{dir}/LICENSE")),
            apache,
            "{dir}/LICENSE must be the same Apache-2.0 text as the root LICENSE"
        );
    }
    for dir in [".", "drevo-core", "drevo-auth", "drevo-py"] {
        let mit = repo_root().join(dir).join("LICENSE-MIT");
        assert!(
            !Path::new(&mit).exists(),
            "{} must not exist: drevo is not MIT-licensed",
            mit.display()
        );
    }
}

#[test]
fn the_readmes_and_docs_name_apache_2_0_only() {
    let readme = read("README.md");
    assert!(
        readme.contains("[![License: Apache-2.0](https://img.shields.io/badge/license-Apache--2.0-blue)](LICENSE)"),
        "the README badge names Apache-2.0 and links LICENSE"
    );
    for rel in ["README.md", "drevo-core/README.md", "drevo-auth/README.md"] {
        let section = license_section(rel);
        assert!(
            section.contains("Apache-2.0") || section.contains("Apache License"),
            "{rel}: the License section must name Apache-2.0, got:\n{section}"
        );
        assert!(
            !section.contains("MIT"),
            "{rel}: the License section must not name MIT, got:\n{section}"
        );
    }
    let architecture = read("docs/architecture.md");
    assert!(
        !architecture.contains("incompatible with MIT") && !architecture.contains("under MIT"),
        "docs/architecture.md must not say drevo ships under MIT"
    );
    assert!(
        architecture.contains("drevo ships under Apache-2.0"),
        "docs/architecture.md states the license"
    );
}
