//! Catalog-level Cypher admin commands - `SHOW DATABASES`, `USE`,
//! `CREATE DATABASE` and `ALTER DATABASE … SET ACCESS`.
//!
//! These are *not* graph queries: they list, select, and create the named
//! databases the process serves (see `catalog`). The graph executor
//! operates on a single database and knows nothing about the catalog, so
//! these commands are recognised here, at the string level, and handled by
//! the catalog-aware HTTP layer *before* the query reaches the parser.
//!
//! This module is pure syntax - it classifies a query string and extracts
//! the operands. Name validation and the actual create/list/select happen in
//! the caller against the live `Catalog`.
//!
//! Grammar (keywords case-insensitive, a single optional trailing `;`):
//!
//! ```text
//! SHOW DATABASES
//! CREATE DATABASE <name> [IF NOT EXISTS] [OPTIONS {key: 'value', ...}]
//! ALTER DATABASE <name> SET ACCESS READ ONLY | READ WRITE
//! USE <name>                 -- select only
//! USE <name> <query>         -- run <query> against <name>
//! ```
//!
//! Anything else returns [`None`] and flows to the normal Cypher parser.

/// A recognised catalog admin command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AdminCommand {
    /// `SHOW DATABASES` - list every database in the catalog.
    ShowDatabases,
    /// `CREATE DATABASE <name> [IF NOT EXISTS] [OPTIONS {key: 'value', ...}]`.
    CreateDatabase {
        /// Requested database name (validated by the catalog, not here).
        name: String,
        /// `IF NOT EXISTS` present - a pre-existing name is a no-op, not an
        /// error.
        if_not_exists: bool,
        /// The `OPTIONS` map as written, in order (keys and values are
        /// checked by the catalog, not here): `storage: 'memory' | 'disk'`.
        options: Vec<(String, String)>,
    },
    /// `ALTER DATABASE <name> SET ACCESS READ ONLY | READ WRITE`.
    AlterDatabaseAccess {
        /// The database (validated by the catalog, not here).
        name: String,
        /// `READ ONLY` (`true`) or `READ WRITE` (`false`).
        read_only: bool,
    },
    /// `USE <name>` optionally followed by a query to run against it. With
    /// no trailing query the command just names a database to select.
    Use {
        /// Target database name.
        name: String,
        /// The query to run against `name`, or `None` for a bare `USE`.
        query: Option<String>,
    },
}

/// Classify `input` as a catalog admin command, or `None` if it is an
/// ordinary graph query.
#[must_use]
pub fn parse(input: &str) -> Option<AdminCommand> {
    let s = input.trim();
    let mut words = s.split_whitespace();
    let keyword = words.next()?.to_ascii_uppercase();
    match keyword.as_str() {
        "SHOW" => {
            let second = words.next()?.trim_end_matches(';');
            // Exactly `SHOW DATABASES` (nothing after it).
            if second.eq_ignore_ascii_case("DATABASES") && words.next().is_none() {
                Some(AdminCommand::ShowDatabases)
            } else {
                None
            }
        }
        "CREATE" => {
            if !words.next()?.eq_ignore_ascii_case("DATABASE") {
                return None; // e.g. `CREATE (n) …` - a real graph write.
            }
            // Only `IF NOT EXISTS` and then `OPTIONS {…}` may follow the
            // name; any other tail flows to the parser to fail with a clear
            // error.
            let rest = s.strip_suffix(';').unwrap_or(s);
            let rest = after_words(rest, 2)?;
            let name_end = rest
                .find(|c: char| c.is_whitespace() || c == ';')
                .unwrap_or(rest.len());
            let name = rest[..name_end].to_string();
            if name.is_empty() {
                return None;
            }
            let mut rest = rest[name_end..].trim_start();
            let if_not_exists = match keywords(rest, &["IF", "NOT", "EXISTS"]) {
                Some(after) => {
                    rest = after;
                    true
                }
                None => false,
            };
            let options = match keywords(rest, &["OPTIONS"]) {
                Some(after) => {
                    let (options, after) = option_map(after)?;
                    rest = after;
                    options
                }
                None => Vec::new(),
            };
            if !rest.trim().is_empty() {
                return None;
            }
            Some(AdminCommand::CreateDatabase {
                name,
                if_not_exists,
                options,
            })
        }
        "ALTER" => {
            let words: Vec<String> = words
                .map(|w| w.trim_end_matches(';').to_string())
                .filter(|w| !w.is_empty())
                .collect();
            let upper: Vec<String> = words.iter().map(|w| w.to_ascii_uppercase()).collect();
            let upper: Vec<&str> = upper.iter().map(String::as_str).collect();
            let read_only = match upper.as_slice() {
                ["DATABASE", _, "SET", "ACCESS", "READ", "ONLY"] => true,
                ["DATABASE", _, "SET", "ACCESS", "READ", "WRITE"] => false,
                _ => return None,
            };
            Some(AdminCommand::AlterDatabaseAccess {
                name: words[1].clone(),
                read_only,
            })
        }
        "USE" => {
            // Take the substring after the `USE` keyword so the trailing
            // query keeps its original spacing.
            let after = s.get(keyword.len()..).unwrap_or("").trim_start();
            if after.is_empty() {
                return None;
            }
            let name_end = after.find(char::is_whitespace).unwrap_or(after.len());
            let name = after[..name_end].trim_end_matches(';').to_string();
            if name.is_empty() {
                return None;
            }
            let rest = after[name_end..].trim().trim_end_matches(';').trim();
            let query = if rest.is_empty() {
                None
            } else {
                Some(rest.to_string())
            };
            Some(AdminCommand::Use { name, query })
        }
        _ => None,
    }
}

/// `s` after its first `n` whitespace-separated words, trimmed at the start.
fn after_words(s: &str, n: usize) -> Option<&str> {
    let mut rest = s.trim_start();
    for _ in 0..n {
        let end = rest.find(char::is_whitespace)?;
        rest = rest[end..].trim_start();
    }
    Some(rest)
}

/// `s` after `words` (case-insensitive, each a whole word), or `None` when it
/// does not start with them.
fn keywords<'a>(s: &'a str, words: &[&str]) -> Option<&'a str> {
    let mut rest = s.trim_start();
    for word in words {
        let head = rest.get(..word.len())?;
        let next = rest[word.len()..].chars().next();
        if !head.eq_ignore_ascii_case(word) || next.is_some_and(|c| c.is_alphanumeric() || c == '_')
        {
            return None;
        }
        rest = rest[word.len()..].trim_start();
    }
    Some(rest)
}

/// A map of quoted strings, `{key: 'value', `key`: "value"}`, at the start
/// of `s`: its entries in order, and what follows it.
fn option_map(s: &str) -> Option<(Vec<(String, String)>, &str)> {
    let mut rest = s.trim_start().strip_prefix('{')?.trim_start();
    let mut entries = Vec::new();
    if let Some(after) = rest.strip_prefix('}') {
        return Some((entries, after));
    }
    loop {
        let (key, after) = if let Some(quoted) = rest.strip_prefix('`') {
            let end = quoted.find('`')?;
            (&quoted[..end], &quoted[end + 1..])
        } else {
            let end = rest
                .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
                .unwrap_or(rest.len());
            (&rest[..end], &rest[end..])
        };
        if key.is_empty() {
            return None;
        }
        let after = after.trim_start().strip_prefix(':')?.trim_start();
        let quote = after.chars().next().filter(|c| *c == '\'' || *c == '"')?;
        let body = &after[1..];
        let end = body.find(quote)?;
        entries.push((key.to_string(), body[..end].to_string()));
        rest = body[end + 1..].trim_start();
        if let Some(after) = rest.strip_prefix('}') {
            return Some((entries, after));
        }
        rest = rest.strip_prefix(',')?.trim_start();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn show_databases_any_case_and_semicolon() {
        assert_eq!(parse("SHOW DATABASES"), Some(AdminCommand::ShowDatabases));
        assert_eq!(parse("show databases"), Some(AdminCommand::ShowDatabases));
        assert_eq!(
            parse("  Show   Databases  "),
            Some(AdminCommand::ShowDatabases)
        );
        assert_eq!(parse("SHOW DATABASES;"), Some(AdminCommand::ShowDatabases));
    }

    #[test]
    fn show_other_is_not_admin() {
        assert_eq!(parse("SHOW INDEXES"), None);
        assert_eq!(parse("SHOW DATABASES foo"), None);
        assert_eq!(parse("SHOW"), None);
    }

    #[test]
    fn create_database_plain_and_if_not_exists() {
        assert_eq!(
            parse("CREATE DATABASE foo"),
            Some(AdminCommand::CreateDatabase {
                name: "foo".into(),
                if_not_exists: false,
                options: vec![],
            })
        );
        assert_eq!(
            parse("create database Bar_2"),
            Some(AdminCommand::CreateDatabase {
                name: "Bar_2".into(),
                if_not_exists: false,
                options: vec![],
            })
        );
        assert_eq!(
            parse("CREATE DATABASE foo IF NOT EXISTS"),
            Some(AdminCommand::CreateDatabase {
                name: "foo".into(),
                if_not_exists: true,
                options: vec![],
            })
        );
        assert_eq!(
            parse("CREATE DATABASE foo;"),
            Some(AdminCommand::CreateDatabase {
                name: "foo".into(),
                if_not_exists: false,
                options: vec![],
            })
        );
    }

    #[test]
    fn create_database_with_options() {
        let create = |if_not_exists, options: &[(&str, &str)]| {
            Some(AdminCommand::CreateDatabase {
                name: "transit".into(),
                if_not_exists,
                options: options
                    .iter()
                    .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
                    .collect(),
            })
        };
        assert_eq!(
            parse("CREATE DATABASE transit OPTIONS {storage: 'disk'}"),
            create(false, &[("storage", "disk")])
        );
        assert_eq!(
            parse("create database transit if not exists options {storage:\"memory\"};"),
            create(true, &[("storage", "memory")])
        );
        assert_eq!(
            parse("CREATE DATABASE transit OPTIONS { `storage` : 'disk' , cache: 'big' }"),
            create(false, &[("storage", "disk"), ("cache", "big")])
        );
        assert_eq!(
            parse("CREATE DATABASE transit OPTIONS {}"),
            create(false, &[])
        );
        // A value may hold spaces, commas and the other quote.
        assert_eq!(
            parse("CREATE DATABASE transit OPTIONS {note: 'a, \"b\" c'}"),
            create(false, &[("note", "a, \"b\" c")])
        );
    }

    #[test]
    fn malformed_options_are_not_a_database_command() {
        for q in [
            "CREATE DATABASE transit OPTIONS",
            "CREATE DATABASE transit OPTIONS storage: 'disk'",
            "CREATE DATABASE transit OPTIONS {storage: 'disk'",
            "CREATE DATABASE transit OPTIONS {storage: disk}",
            "CREATE DATABASE transit OPTIONS {storage 'disk'}",
            "CREATE DATABASE transit OPTIONS {storage: 'disk'} NOW",
            "CREATE DATABASE transit OPTIONS {storage: 'disk',}",
            "CREATE DATABASE transit OPTIONS {storage: 'disk'} IF NOT EXISTS",
        ] {
            assert_eq!(parse(q), None, "{q}");
        }
    }

    #[test]
    fn create_node_is_not_a_database_command() {
        assert_eq!(parse("CREATE (n) RETURN n"), None);
        assert_eq!(parse("CREATE (n:Database) RETURN n"), None);
        assert_eq!(parse("CREATE DATABASE"), None); // missing name
        assert_eq!(parse("CREATE DATABASE foo bar"), None); // unknown tail
    }

    #[test]
    fn use_selects_and_optionally_runs() {
        assert_eq!(
            parse("USE foo"),
            Some(AdminCommand::Use {
                name: "foo".into(),
                query: None
            })
        );
        assert_eq!(
            parse("USE foo;"),
            Some(AdminCommand::Use {
                name: "foo".into(),
                query: None
            })
        );
        assert_eq!(
            parse("USE foo MATCH (n) RETURN n"),
            Some(AdminCommand::Use {
                name: "foo".into(),
                query: Some("MATCH (n) RETURN n".into())
            })
        );
        assert_eq!(
            parse("use my-db RETURN 1"),
            Some(AdminCommand::Use {
                name: "my-db".into(),
                query: Some("RETURN 1".into())
            })
        );
    }

    #[test]
    fn alter_database_set_access() {
        assert_eq!(
            parse("ALTER DATABASE crm SET ACCESS READ ONLY"),
            Some(AdminCommand::AlterDatabaseAccess {
                name: "crm".into(),
                read_only: true,
            })
        );
        assert_eq!(
            parse("alter database crm set access read write;"),
            Some(AdminCommand::AlterDatabaseAccess {
                name: "crm".into(),
                read_only: false,
            })
        );
        assert_eq!(
            parse("  ALTER   DATABASE drevo  SET ACCESS  READ ONLY  "),
            Some(AdminCommand::AlterDatabaseAccess {
                name: "drevo".into(),
                read_only: true,
            })
        );
    }

    #[test]
    fn other_alter_statements_are_not_access_commands() {
        assert_eq!(parse("ALTER USER ann SET PASSWORD 'x'"), None);
        assert_eq!(parse("ALTER DATABASE crm"), None);
        assert_eq!(parse("ALTER DATABASE crm SET ACCESS"), None);
        assert_eq!(parse("ALTER DATABASE crm SET ACCESS READ"), None);
        assert_eq!(parse("ALTER DATABASE crm SET ACCESS WRITE ONLY"), None);
        assert_eq!(parse("ALTER DATABASE crm SET ACCESS READ ONLY NOW"), None);
        assert_eq!(parse("ALTER DATABASE crm SET TOPOLOGY 1 PRIMARY"), None);
    }

    #[test]
    fn ordinary_queries_pass_through() {
        assert_eq!(parse("MATCH (n) RETURN n"), None);
        assert_eq!(parse("RETURN 1"), None);
        assert_eq!(parse(""), None);
        assert_eq!(parse("   "), None);
        // `USE` is only special as the leading keyword.
        assert_eq!(parse("MATCH (n) WHERE n.use = 1 RETURN n"), None);
    }
}
