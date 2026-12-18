//! A statement that has written keeps reading through the label and property
//! indexes, completed with the nodes it wrote (issue #986).
//!
//! The indexes describe the graph as the statement found it. Until #986, the
//! first write of a statement made the executor distrust them, and every
//! later lookup of the statement walked every node of the graph: a batched
//! `UNWIND $rows AS r MERGE (n:Subdivision {title: r.title})` that creates
//! nodes read the whole graph once per row after its first new node, and so
//! did a `MATCH` after a clause that wrote.
//!
//! The scenario is the reference data of an ERP system: subdivisions and the
//! countries they belong to, re-synced in batches. The engine counts the calls
//! that enumerate every node, so the tests see whether a statement walked the
//! whole graph.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use drevo::cypher::executor::{
    execute_on_engine_with_context, ExecResult, NativeQueryContext, Value,
};
use drevo::cypher::parser::parse;
use drevo::native::{NativeGraph, NativeTxEngine, NativeTxId};
use drevo::native_label_index::NativeLabelIndex;
use drevo::native_property_index::NativePropertyIndex;
use drevo_core::dump::{Dump, ImportReport};
use drevo_core::engine::GraphEngine;
use drevo_core::error::Result;
use drevo_core::model::{Direction, Edge, EdgePatch, NewEdge, NewNode, Node, NodePatch};

/// A transaction's engine that counts the calls enumerating every node.
struct Counting<'a> {
    inner: NativeTxEngine<'a>,
    all: AtomicUsize,
}

impl GraphEngine for Counting<'_> {
    fn create_node(&self, n: NewNode) -> Result<Node> {
        self.inner.create_node(n)
    }
    fn get_node(&self, id: u64) -> Result<Option<Arc<Node>>> {
        self.inner.get_node(id)
    }
    fn update_node(&self, id: u64, p: NodePatch) -> Result<Node> {
        self.inner.update_node(id, p)
    }
    fn delete_node(&self, id: u64) -> Result<()> {
        self.inner.delete_node(id)
    }
    fn create_edge(&self, e: NewEdge) -> Result<Edge> {
        self.inner.create_edge(e)
    }
    fn get_edge(&self, id: u64) -> Result<Option<Edge>> {
        self.inner.get_edge(id)
    }
    fn update_edge(&self, id: u64, p: EdgePatch) -> Result<Edge> {
        self.inner.update_edge(id, p)
    }
    fn delete_edge(&self, id: u64) -> Result<()> {
        self.inner.delete_edge(id)
    }
    fn neighbor_ids(&self, id: u64, d: Direction, k: Option<&str>) -> Result<Vec<u64>> {
        self.inner.neighbor_ids(id, d, k)
    }
    fn neighbors(&self, id: u64, d: Direction, k: Option<&str>) -> Result<Vec<Arc<Node>>> {
        self.inner.neighbors(id, d, k)
    }
    fn edges_of(&self, id: u64, d: Direction) -> Result<Vec<Edge>> {
        self.inner.edges_of(id, d)
    }
    fn all_nodes(&self) -> Result<Vec<Arc<Node>>> {
        self.all.fetch_add(1, Ordering::SeqCst);
        self.inner.all_nodes()
    }
    fn all_edges(&self) -> Result<Vec<Edge>> {
        self.inner.all_edges()
    }
    fn nodes_by_kind(&self, kind: &str, limit: usize, offset: usize) -> Result<Vec<Arc<Node>>> {
        self.inner.nodes_by_kind(kind, limit, offset)
    }
    fn export_dump(&self) -> Result<Dump> {
        self.inner.export_dump()
    }
    fn apply_dump(&self, dump: Dump) -> Result<ImportReport> {
        self.inner.apply_dump(dump)
    }
}

/// 200 subdivisions in 20 countries, committed and indexed.
struct Erp {
    graph: NativeGraph,
    labels: NativeLabelIndex,
    props: NativePropertyIndex,
}

impl Erp {
    fn new() -> Self {
        let mut erp = Erp {
            graph: NativeGraph::new(),
            labels: NativeLabelIndex::new(),
            props: NativePropertyIndex::new(),
        };
        let tx = erp.graph.tx_begin();
        erp.statement(
            tx,
            "UNWIND range(0, 19) AS i CREATE (:Country {title: 'Country ' + toString(i)})",
            HashMap::new(),
        );
        erp.statement(
            tx,
            "UNWIND range(0, 199) AS i CREATE (:Subdivision {title: 'Sub ' + toString(i), \
             country: 'Country ' + toString(i % 20), name: 'old'})",
            HashMap::new(),
        );
        erp.graph.tx_commit(tx).unwrap();
        erp.labels.sync(&erp.graph);
        erp.props.sync(&erp.graph);
        erp
    }

    /// Run one statement in transaction `tx` as the service does: the
    /// indexes as they were before the statement, the nodes the transaction
    /// wrote in earlier statements, and the transaction itself. Returns the
    /// result and how many times the statement enumerated every node.
    fn statement(
        &self,
        tx: NativeTxId,
        q: &str,
        params: HashMap<String, Value>,
    ) -> (ExecResult, usize) {
        let overlay: Option<HashSet<u64>> = self.graph.tx_index_overlay(tx);
        let indexed = overlay.is_some();
        let ctx = NativeQueryContext {
            labels: indexed.then_some(&self.labels),
            properties: indexed.then_some(&self.props),
            tx: Some((&self.graph, tx)),
            tx_written: overlay.as_ref(),
            ..NativeQueryContext::default()
        };
        let engine = Counting {
            inner: self.graph.tx_engine(tx).unwrap(),
            all: AtomicUsize::new(0),
        };
        let result =
            execute_on_engine_with_context(&parse(q).expect("parse"), &engine, &ctx, params)
                .unwrap_or_else(|e| panic!("`{q}`: {e:?}"));
        (result, engine.all.load(Ordering::SeqCst))
    }
}

fn rows(range: std::ops::Range<i64>) -> HashMap<String, Value> {
    let rows = range
        .map(|i| {
            Value::Map(
                [
                    ("title".to_string(), Value::String(format!("Sub {i}"))),
                    (
                        "country".to_string(),
                        Value::String(format!("Country {}", i % 20)),
                    ),
                    ("name".to_string(), Value::String(format!("Name {i}"))),
                ]
                .into_iter()
                .collect(),
            )
        })
        .collect();
    [("rows".to_string(), Value::List(rows))].into()
}

fn int(r: &ExecResult) -> i64 {
    match &r.rows[0][0] {
        Value::Integer(n) => *n,
        other => panic!("{other:?}"),
    }
}

#[test]
fn a_batched_merge_and_set_reads_through_the_indexes_after_its_first_write() {
    let erp = Erp::new();
    let tx = erp.graph.tx_begin();
    // 150 existing subdivisions and 50 new ones.
    let (r, scans) = erp.statement(
        tx,
        "UNWIND $rows AS r MERGE (n:Subdivision {title: r.title}) SET n.name = r.name \
         RETURN count(*)",
        rows(50..250),
    );
    assert_eq!(int(&r), 200);
    assert_eq!(r.stats.nodes_created, 50);
    assert_eq!(scans, 0, "the statement walked every node {scans} times");
    erp.graph.tx_commit(tx).unwrap();
}

#[test]
fn a_batched_match_and_create_reads_through_the_indexes_after_its_first_write() {
    let erp = Erp::new();
    let tx = erp.graph.tx_begin();
    let (r, scans) = erp.statement(
        tx,
        "UNWIND $rows AS r MATCH (n:Subdivision {title: r.title}), (c:Country {title: r.country}) \
         CREATE (n)-[:IN_COUNTRY]->(c) RETURN count(*)",
        rows(0..200),
    );
    assert_eq!(int(&r), 200);
    assert_eq!(r.stats.relationships_created, 200);
    assert_eq!(scans, 0, "the statement walked every node {scans} times");
    erp.graph.tx_commit(tx).unwrap();
}

#[test]
fn a_match_after_a_writing_clause_reads_through_the_indexes() {
    let erp = Erp::new();
    let tx = erp.graph.tx_begin();
    let (r, scans) = erp.statement(
        tx,
        "UNWIND $rows AS r CREATE (:SyncLog {title: r.title}) \
         WITH r MATCH (n:Subdivision {title: r.title}) SET n.name = r.name RETURN count(*)",
        rows(0..200),
    );
    assert_eq!(int(&r), 200);
    assert_eq!(scans, 0, "the statement walked every node {scans} times");
    erp.graph.tx_commit(tx).unwrap();
}

#[test]
fn a_statement_finds_a_node_it_created_in_an_earlier_row() {
    let erp = Erp::new();
    let tx = erp.graph.tx_begin();
    let (r, _) = erp.statement(
        tx,
        "UNWIND ['Sub new', 'Sub new', 'Sub 3'] AS t MERGE (n:Subdivision {title: t}) \
         RETURN count(DISTINCT n)",
        HashMap::new(),
    );
    assert_eq!(int(&r), 2);
    assert_eq!(r.stats.nodes_created, 1);
    erp.graph.tx_commit(tx).unwrap();
}

#[test]
fn a_statement_finds_a_node_by_a_property_it_set() {
    let erp = Erp::new();
    let tx = erp.graph.tx_begin();
    let (r, _) = erp.statement(
        tx,
        "MATCH (a:Subdivision {title: 'Sub 1'}) SET a.code = 'X1' \
         WITH a MATCH (b:Subdivision {code: 'X1'}) RETURN b.title",
        HashMap::new(),
    );
    assert_eq!(r.rows, vec![vec![Value::String("Sub 1".into())]]);
    // And no longer by the value it replaced.
    let (r, _) = erp.statement(
        tx,
        "MATCH (a:Subdivision {title: 'Sub 2'}) SET a.name = 'renamed' \
         WITH a MATCH (b:Subdivision {title: 'Sub 2', name: 'old'}) RETURN count(b)",
        HashMap::new(),
    );
    assert_eq!(int(&r), 0);
    erp.graph.tx_rollback(tx);
}

#[test]
fn a_statement_finds_a_node_by_a_label_it_added_and_not_one_it_deleted() {
    let erp = Erp::new();
    let tx = erp.graph.tx_begin();
    let (r, _) = erp.statement(
        tx,
        "MATCH (a:Subdivision {title: 'Sub 4'}) SET a:Capital \
         WITH a MATCH (b:Capital) RETURN b.title",
        HashMap::new(),
    );
    assert_eq!(r.rows, vec![vec![Value::String("Sub 4".into())]]);
    let (r, _) = erp.statement(
        tx,
        "MATCH (a:Subdivision {title: 'Sub 5'}) DETACH DELETE a \
         WITH count(*) AS gone MATCH (b:Subdivision {title: 'Sub 5'}) RETURN count(b)",
        HashMap::new(),
    );
    assert_eq!(int(&r), 0);
    erp.graph.tx_rollback(tx);
}
