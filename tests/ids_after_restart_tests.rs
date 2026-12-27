//! A bug tracker keeps ticket ids in links outside the database. A server
//! compacts a database's log every time it opens it; after a closed ticket
//! is deleted and the server restarts, a new ticket must not take its id.

use std::collections::HashMap;
use std::path::Path;

use drevo::cypher::executor::{ExecResult, Value};
use drevo::cypher::parser::parse;
use drevo::native_service::NativeService;

fn run(db: &NativeService, q: &str) -> ExecResult {
    db.execute(&parse(q).unwrap(), HashMap::new())
        .unwrap_or_else(|e| panic!("`{q}`: {e}"))
}

fn ids(r: &ExecResult) -> Vec<i64> {
    r.rows
        .iter()
        .map(|row| match &row[0] {
            Value::Integer(i) => *i,
            other => panic!("not an id: {other:?}"),
        })
        .collect()
}

fn open(dir: &Path) -> NativeService {
    NativeService::open(dir.join("native.wal")).unwrap()
}

#[test]
fn a_new_ticket_never_takes_the_id_of_a_deleted_one_across_restarts() {
    let d = tempfile::tempdir().unwrap();
    let (tickets, links) = {
        let db = open(d.path());
        let tickets = ids(&run(
            &db,
            "UNWIND range(1, 4) AS n CREATE (t:Ticket {key: 'BUG-' + toString(n)}) RETURN id(t)",
        ));
        let links = ids(&run(
            &db,
            "MATCH (a:Ticket {key: 'BUG-3'}), (b:Ticket {key: 'BUG-4'}) \
             CREATE (a)-[r:BLOCKS]->(b) RETURN id(r)",
        ));
        run(&db, "MATCH (t:Ticket {key: 'BUG-4'}) DETACH DELETE t");
        (tickets, links)
    };
    for _ in 0..2 {
        drop(open(d.path()));
    }
    let db = open(d.path());
    assert_eq!(
        ids(&run(&db, "MATCH (t:Ticket) RETURN count(t)")),
        vec![3],
        "only the three open tickets are left"
    );
    let new_ticket = ids(&run(&db, "CREATE (t:Ticket {key: 'BUG-5'}) RETURN id(t)"))[0];
    assert!(
        !tickets.contains(&new_ticket),
        "BUG-5 got id {new_ticket}, which BUG-4 had"
    );
    let new_link = ids(&run(
        &db,
        "MATCH (a:Ticket {key: 'BUG-1'}), (b:Ticket {key: 'BUG-5'}) \
         CREATE (a)-[r:BLOCKS]->(b) RETURN id(r)",
    ))[0];
    assert!(
        !links.contains(&new_link),
        "the new link got id {new_link}, which a deleted one had"
    );
}
