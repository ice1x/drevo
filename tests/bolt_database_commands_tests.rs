//! The database commands over Bolt (issue #897): `SHOW DATABASES`,
//! `CREATE DATABASE`, `ALTER DATABASE ... SET ACCESS` and `USE <name>` answer
//! a Bolt client as they answer `POST /cypher`, against the same registry.

#![cfg(all(feature = "http", not(target_arch = "wasm32")))]

use std::collections::BTreeMap;
use std::sync::Arc;

use drevo::bolt::packstream::Value;
use drevo::bolt::session::{ClientMessage, ServerMessage, Session, State};
use drevo::database_registry::DatabaseRegistry;
use drevo::native_service::NativeService;

const NOT_FOUND: &str = "Neo.ClientError.Database.DatabaseNotFound";
const EXISTS: &str = "Neo.ClientError.Database.ExistingDatabaseFound";
const ARGUMENT: &str = "Neo.ClientError.Statement.ArgumentError";
const ACCESS_MODE: &str = "Neo.ClientError.Statement.AccessMode";
const READ_ONLY_DATABASE: &str = "Neo.ClientError.General.ForbiddenOnReadOnlyDatabase";
const TRANSACTION_TYPE: &str = "Neo.ClientError.Transaction.ForbiddenDueToTransactionType";
const UNSUPPORTED: &str = "Neo.ClientError.Statement.UnsupportedOperationError";

type Extra = BTreeMap<String, Value>;

fn dict<I: IntoIterator<Item = (&'static str, Value)>>(entries: I) -> Extra {
    entries
        .into_iter()
        .map(|(k, v)| (k.to_string(), v))
        .collect()
}

fn text(s: &str) -> Value {
    Value::String(s.to_string())
}

/// A registry with the default database and one more for each of `names`.
fn registry(names: &[&str]) -> Arc<DatabaseRegistry> {
    let registry = Arc::new(DatabaseRegistry::new(Arc::new(NativeService::in_memory())));
    for name in names {
        registry.create_in_memory(name).expect("valid name");
    }
    registry
}

/// A session over `registry`, past `HELLO`.
fn session(registry: &Arc<DatabaseRegistry>) -> Session<'static> {
    let mut s = Session::new_durable_with_registry(Arc::clone(registry));
    s.handle(ClientMessage::Hello { extra: dict([]) });
    assert_eq!(s.state(), State::Ready);
    s
}

/// The columns and rows of a statement, or the code and message it failed
/// with. A failed session is reset, so the next statement runs.
struct Reply {
    columns: Vec<String>,
    rows: Vec<Vec<Value>>,
}

fn failure(metadata: &Extra) -> (String, String) {
    let field = |key: &str| match metadata.get(key) {
        Some(Value::String(s)) => s.clone(),
        other => panic!("failure without `{key}`: {other:?}"),
    };
    (field("code"), field("message"))
}

fn run_with(
    s: &mut Session<'_>,
    query: &str,
    parameters: Extra,
    extra: Extra,
) -> Result<Reply, (String, String)> {
    let run = s.handle(ClientMessage::Run {
        query: query.to_string(),
        parameters,
        extra,
    });
    let columns = match run.last() {
        Some(ServerMessage::Success { metadata }) => match metadata.get("fields") {
            Some(Value::List(items)) => items
                .iter()
                .map(|v| match v {
                    Value::String(s) => s.clone(),
                    other => panic!("field name {other:?}"),
                })
                .collect(),
            other => panic!("`{query}`: no fields: {other:?}"),
        },
        Some(ServerMessage::Failure { metadata }) => {
            let failed = failure(metadata);
            s.handle(ClientMessage::Reset);
            return Err(failed);
        }
        other => panic!("`{query}`: unexpected reply {other:?}"),
    };
    let pulled = s.handle(ClientMessage::Pull {
        extra: dict([("n", Value::Integer(-1))]),
    });
    let mut rows = Vec::new();
    for message in pulled {
        match message {
            ServerMessage::Record { fields } => rows.push(fields),
            ServerMessage::Success { .. } => {}
            ServerMessage::Failure { metadata } => {
                let failed = failure(&metadata);
                s.handle(ClientMessage::Reset);
                return Err(failed);
            }
            ServerMessage::Ignored => panic!("`{query}`: PULL ignored"),
        }
    }
    Ok(Reply { columns, rows })
}

fn run(s: &mut Session<'_>, query: &str) -> Result<Reply, (String, String)> {
    run_with(s, query, dict([]), dict([]))
}

fn ok(s: &mut Session<'_>, query: &str) -> Reply {
    run(s, query).unwrap_or_else(|(code, message)| panic!("`{query}` failed: {code}: {message}"))
}

/// The code a statement fails with.
fn code(s: &mut Session<'_>, query: &str) -> String {
    match run(s, query) {
        Ok(reply) => panic!("`{query}` should fail, returned {:?}", reply.rows),
        Err((code, _)) => code,
    }
}

/// How many nodes the database `name` holds, read through its own service.
fn nodes_in(registry: &DatabaseRegistry, name: &str) -> usize {
    let service = registry.get(name).expect("database exists");
    service.list_nodes_by_kind("Marker", 100, 0).len()
}

fn databases(s: &mut Session<'_>) -> Vec<Vec<Value>> {
    ok(s, "SHOW DATABASES").rows
}

#[test]
fn show_databases_lists_every_database_with_its_access() {
    let registry = registry(&["languages", "b"]);
    let mut s = session(&registry);
    let reply = ok(&mut s, "SHOW DATABASES");
    assert_eq!(reply.columns, ["name", "access"]);
    assert_eq!(
        reply.rows,
        [
            vec![text("b"), text("read-write")],
            vec![text("drevo"), text("read-write")],
            vec![text("languages"), text("read-write")],
        ]
    );
    assert_eq!(s.state(), State::Ready);
    // Any case, and a trailing semicolon, as over HTTP.
    assert_eq!(ok(&mut s, "show databases;").rows.len(), 3);
}

#[test]
fn create_database_adds_it_to_the_shared_registry() {
    let registry = registry(&[]);
    let mut s = session(&registry);
    let reply = ok(&mut s, "CREATE DATABASE languages");
    assert!(reply.rows.is_empty());
    assert!(registry.get("languages").is_some(), "HTTP sees it too");
    assert_eq!(
        databases(&mut s),
        [
            vec![text("drevo"), text("read-write")],
            vec![text("languages"), text("read-write")],
        ]
    );
    // A second time it exists; IF NOT EXISTS makes that no error.
    assert_eq!(code(&mut s, "CREATE DATABASE languages"), EXISTS);
    ok(&mut s, "CREATE DATABASE languages IF NOT EXISTS");
    assert_eq!(databases(&mut s).len(), 2);
}

#[test]
fn create_database_refuses_a_name_that_is_not_one() {
    let registry = registry(&[]);
    let mut s = session(&registry);
    assert_eq!(code(&mut s, "CREATE DATABASE -bad-"), ARGUMENT);
    assert_eq!(databases(&mut s).len(), 1);
}

#[test]
fn create_database_refuses_an_option_it_does_not_know() {
    let registry = registry(&[]);
    let mut s = session(&registry);
    assert_eq!(
        code(&mut s, "CREATE DATABASE opts OPTIONS {storage: 'tape'}"),
        ARGUMENT
    );
    assert_eq!(
        code(&mut s, "CREATE DATABASE opts OPTIONS {color: 'red'}"),
        ARGUMENT
    );
    assert_eq!(databases(&mut s).len(), 1);
    ok(&mut s, "CREATE DATABASE opts OPTIONS {storage: 'memory'}");
    assert_eq!(databases(&mut s).len(), 2);
}

#[test]
fn use_sends_a_statement_to_the_named_database() {
    let registry = registry(&["languages", "other"]);
    let mut s = session(&registry);
    ok(&mut s, "USE languages CREATE (:Marker {id: 'probe'})");
    assert_eq!(nodes_in(&registry, "languages"), 1);
    assert_eq!(nodes_in(&registry, "other"), 0);
    assert_eq!(nodes_in(&registry, "drevo"), 0);

    let counted = ok(
        &mut s,
        "USE languages\nMATCH (m:Marker)\nRETURN count(m) AS c",
    );
    assert_eq!(counted.columns, ["c"]);
    assert_eq!(counted.rows, [vec![Value::Integer(1)]]);
    let counted = ok(&mut s, "MATCH (m:Marker) RETURN count(m) AS c");
    assert_eq!(counted.rows, [vec![Value::Integer(0)]]);
}

#[test]
fn use_passes_the_parameters_on() {
    let registry = registry(&["languages"]);
    let mut s = session(&registry);
    let reply = run_with(
        &mut s,
        "USE languages CREATE (m:Marker {id: $id}) RETURN m.id",
        dict([("id", text("probe"))]),
        dict([]),
    )
    .expect("runs");
    assert_eq!(reply.rows, [vec![text("probe")]]);
    assert_eq!(nodes_in(&registry, "languages"), 1);
}

#[test]
fn use_of_a_database_that_does_not_exist_fails() {
    let registry = registry(&[]);
    let mut s = session(&registry);
    assert_eq!(code(&mut s, "USE ghost CREATE (:Marker)"), NOT_FOUND);
    assert_eq!(code(&mut s, "USE ghost"), NOT_FOUND);
    assert_eq!(nodes_in(&registry, "drevo"), 0);
}

#[test]
fn a_bare_use_only_checks_the_database() {
    let registry = registry(&["languages"]);
    let mut s = session(&registry);
    let reply = ok(&mut s, "USE languages");
    assert!(reply.rows.is_empty());
    // It selects nothing for later statements: the next one names none.
    ok(&mut s, "CREATE (:Marker)");
    assert_eq!(nodes_in(&registry, "drevo"), 1);
    assert_eq!(nodes_in(&registry, "languages"), 0);
}

#[test]
fn use_must_agree_with_the_database_the_run_names() {
    let registry = registry(&["languages", "other"]);
    let mut s = session(&registry);
    let db = |name: &str| dict([("db", text(name))]);

    let (code, message) = run_with(
        &mut s,
        "USE other CREATE (:Marker)",
        dict([]),
        db("languages"),
    )
    .err()
    .expect("two databases in one request");
    assert_eq!(code, "Neo.ClientError.Statement.ArgumentError");
    assert!(
        message.contains("languages") && message.contains("other"),
        "the error names both: {message}"
    );
    assert_eq!(nodes_in(&registry, "languages"), 0);
    assert_eq!(nodes_in(&registry, "other"), 0);

    run_with(
        &mut s,
        "USE languages CREATE (:Marker)",
        dict([]),
        db("languages"),
    )
    .expect("the same");
    assert_eq!(nodes_in(&registry, "languages"), 1);
}

#[test]
fn alter_database_switches_the_access() {
    let registry = registry(&["languages"]);
    let mut s = session(&registry);
    ok(&mut s, "ALTER DATABASE languages SET ACCESS READ ONLY");
    assert!(registry.is_read_only("languages"));
    assert_eq!(
        databases(&mut s),
        [
            vec![text("drevo"), text("read-write")],
            vec![text("languages"), text("read-only")],
        ]
    );
    assert_eq!(
        code(&mut s, "USE languages CREATE (:Marker)"),
        READ_ONLY_DATABASE
    );

    ok(&mut s, "ALTER DATABASE languages SET ACCESS READ WRITE");
    ok(&mut s, "USE languages CREATE (:Marker)");
    assert_eq!(nodes_in(&registry, "languages"), 1);
    assert_eq!(
        code(&mut s, "ALTER DATABASE ghost SET ACCESS READ ONLY"),
        NOT_FOUND
    );
}

#[test]
fn a_read_run_may_list_and_read_but_not_create_or_alter() {
    let registry = registry(&["languages"]);
    let mut s = session(&registry);
    let read = || dict([("mode", text("r"))]);
    let attempt = |s: &mut Session<'_>, query: &str| {
        run_with(s, query, dict([]), read())
            .map(|r| r.rows)
            .map_err(|e| e.0)
    };

    assert_eq!(attempt(&mut s, "SHOW DATABASES").expect("lists").len(), 2);
    assert_eq!(
        attempt(&mut s, "USE languages MATCH (n) RETURN count(n)").expect("reads"),
        [vec![Value::Integer(0)]]
    );
    assert_eq!(
        attempt(&mut s, "CREATE DATABASE fresh").expect_err("creates"),
        ACCESS_MODE
    );
    assert_eq!(
        attempt(&mut s, "ALTER DATABASE languages SET ACCESS READ ONLY").expect_err("alters"),
        ACCESS_MODE
    );
    assert_eq!(
        attempt(&mut s, "USE languages CREATE (:Marker)").expect_err("writes"),
        ACCESS_MODE
    );
    assert!(registry.get("fresh").is_none());
    assert!(!registry.is_read_only("languages"));
    assert_eq!(nodes_in(&registry, "languages"), 0);
}

#[test]
fn inside_a_transaction_only_listing_and_the_own_database_work() {
    let registry = registry(&["languages", "other"]);
    let mut s = session(&registry);
    let begin = s.handle(ClientMessage::Begin {
        extra: dict([("db", text("languages"))]),
    });
    assert!(
        matches!(begin.last(), Some(ServerMessage::Success { .. })),
        "{begin:?}"
    );

    assert_eq!(ok(&mut s, "SHOW DATABASES").rows.len(), 3);
    // The transaction's own database: the statement runs inside it.
    ok(&mut s, "USE languages CREATE (:Marker)");
    let counted = ok(&mut s, "USE languages MATCH (m:Marker) RETURN count(m)");
    assert_eq!(counted.rows, [vec![Value::Integer(1)]]);
    let rolled = s.handle(ClientMessage::Rollback);
    assert!(
        matches!(rolled.last(), Some(ServerMessage::Success { .. })),
        "{rolled:?}"
    );
    assert_eq!(nodes_in(&registry, "languages"), 0, "rolled back with it");

    // Another database, or a change of the catalog, is refused.
    for (query, expected) in [
        ("USE other CREATE (:Marker)", ARGUMENT),
        ("CREATE DATABASE fresh", TRANSACTION_TYPE),
        (
            "ALTER DATABASE other SET ACCESS READ ONLY",
            TRANSACTION_TYPE,
        ),
    ] {
        let begin = s.handle(ClientMessage::Begin {
            extra: dict([("db", text("languages"))]),
        });
        assert!(
            matches!(begin.last(), Some(ServerMessage::Success { .. })),
            "{begin:?}"
        );
        assert_eq!(code(&mut s, query), expected, "{query}");
    }
    assert!(registry.get("fresh").is_none());
    assert!(!registry.is_read_only("other"));
    assert_eq!(nodes_in(&registry, "other"), 0);
}

#[test]
fn a_session_with_one_database_answers_for_that_one() {
    let service = Arc::new(NativeService::in_memory());
    let mut s = Session::new_durable(Arc::clone(&service));
    s.handle(ClientMessage::Hello { extra: dict([]) });

    assert_eq!(databases(&mut s), [vec![text("drevo"), text("read-write")]]);
    ok(&mut s, "USE drevo CREATE (:Marker)");
    assert_eq!(service.list_nodes_by_kind("Marker", 10, 0).len(), 1);
    assert_eq!(code(&mut s, "USE other RETURN 1"), NOT_FOUND);
    assert_eq!(code(&mut s, "CREATE DATABASE fresh"), UNSUPPORTED);
    assert_eq!(
        code(&mut s, "ALTER DATABASE drevo SET ACCESS READ ONLY"),
        UNSUPPORTED
    );
}

#[test]
fn other_show_and_create_statements_are_untouched() {
    let registry = registry(&[]);
    let mut s = session(&registry);
    ok(&mut s, "CREATE (:Marker {database: 'x'})");
    ok(&mut s, "SHOW INDEXES");
    assert_eq!(nodes_in(&registry, "drevo"), 1);
}

#[cfg(feature = "auth")]
mod with_logins {
    use super::*;
    use drevo::security::Security;
    use drevo_auth::catalog::MemoryStore;
    use drevo_auth::users::{AuthManager, NewUser};

    const FORBIDDEN: &str = "Neo.ClientError.Security.Forbidden";

    fn signed_in(
        registry: &Arc<DatabaseRegistry>,
        users: &Arc<AuthManager>,
        name: &str,
    ) -> Session<'static> {
        let mut s = Session::new_durable_with_registry(Arc::clone(registry))
            .with_security(Security::new(Arc::clone(users)));
        s.handle(ClientMessage::Hello {
            extra: dict([
                ("scheme", text("basic")),
                ("principal", text(name)),
                ("credentials", text("long-password")),
            ]),
        });
        assert_eq!(s.state(), State::Ready, "{name} signs in");
        s
    }

    #[test]
    fn creating_and_altering_a_database_need_database_management() {
        let users = Arc::new(AuthManager::open(Arc::new(MemoryStore::new())).unwrap());
        for (name, role) in [("admin", "admin"), ("ed", "editor")] {
            users
                .create_user(NewUser::new(name, "long-password").change_required(false))
                .unwrap();
            users.grant_role(role, name).unwrap();
        }
        let registry = registry(&["languages"]);

        let mut ed = signed_in(&registry, &users, "ed");
        assert_eq!(code(&mut ed, "CREATE DATABASE fresh"), FORBIDDEN);
        assert_eq!(
            code(&mut ed, "ALTER DATABASE languages SET ACCESS READ ONLY"),
            FORBIDDEN
        );
        assert!(registry.get("fresh").is_none());
        assert!(!registry.is_read_only("languages"));

        let mut admin = signed_in(&registry, &users, "admin");
        ok(&mut admin, "CREATE DATABASE fresh");
        ok(&mut admin, "ALTER DATABASE languages SET ACCESS READ ONLY");
        assert!(registry.get("fresh").is_some());
        assert!(registry.is_read_only("languages"));
    }
}
