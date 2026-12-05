//! Rerank of hybrid-search candidates (issue #900): `rerank: true` in the
//! config of `drevo.search.hybrid`, `drevo.search.hybridRelationships` and
//! the graph-RAG procedures sends the question and the text of the top fused
//! candidates to the server's reranker and reorders them by its scores; a
//! `rerankScore` column reports each score.
//!
//! The fixture is a bug tracker. Three tickets match "login timeout" in
//! their title; their `summary`, the text their semantic target embeds, says
//! how far each got. The reranker is an
//! in-process fake: a text naming a root cause scores 0.9, one offering a
//! workaround 0.5, anything else 0.1, and it records every text it was sent.

#![cfg(feature = "http")]

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use drevo::cypher::executor::{ExecError, ExecResult, Value};
use drevo::cypher::parser::parse;
use drevo::native_service::NativeService;
use drevo::rerank::{RerankError, Reranker};

/// Scores by keyword and records what it was asked.
#[derive(Default)]
struct KeywordReranker {
    calls: Mutex<Vec<(String, Vec<String>)>>,
}

impl Reranker for KeywordReranker {
    fn rerank(&self, query: &str, texts: &[&str]) -> Result<Vec<f32>, RerankError> {
        self.calls.lock().unwrap().push((
            query.to_string(),
            texts.iter().map(|t| (*t).to_string()).collect(),
        ));
        Ok(texts
            .iter()
            .map(|t| {
                if t.contains("root cause") {
                    0.9
                } else if t.contains("workaround") {
                    0.5
                } else {
                    0.1
                }
            })
            .collect())
    }
}

impl KeywordReranker {
    /// The texts of every call, in call order.
    fn texts(&self) -> Vec<Vec<String>> {
        self.calls
            .lock()
            .unwrap()
            .iter()
            .map(|(_, texts)| texts.clone())
            .collect()
    }
}

/// Gives every text the same score.
struct FlatReranker;

impl Reranker for FlatReranker {
    fn rerank(&self, _query: &str, texts: &[&str]) -> Result<Vec<f32>, RerankError> {
        Ok(vec![0.5; texts.len()])
    }
}

/// Always fails.
struct BrokenReranker;

impl Reranker for BrokenReranker {
    fn rerank(&self, _query: &str, _texts: &[&str]) -> Result<Vec<f32>, RerankError> {
        Err(RerankError("the model file is truncated".into()))
    }
}

/// Answers one score whatever it was sent.
struct ShortReranker;

impl Reranker for ShortReranker {
    fn rerank(&self, _query: &str, _texts: &[&str]) -> Result<Vec<f32>, RerankError> {
        Ok(vec![1.0])
    }
}

fn try_run(db: &NativeService, source: &str) -> Result<ExecResult, ExecError> {
    let q = parse(source).unwrap_or_else(|e| panic!("parse `{source}`: {e}"));
    db.execute(&q, HashMap::new())
}

fn run(db: &NativeService, source: &str) -> ExecResult {
    try_run(db, source).unwrap_or_else(|e| panic!("`{source}`: {e}"))
}

fn invalid_call(db: &NativeService, source: &str) -> String {
    match try_run(db, source) {
        Err(ExecError::InvalidProcedureCall { message, .. }) => message,
        other => panic!("`{source}`: expected InvalidProcedureCall, got {other:?}"),
    }
}

/// Three tickets about the login timeout and one about billing, with a
/// semantic target embedding their `summary`; a `RELATES_TO` relationship
/// with a `note` between each of the first three and the billing ticket.
fn tracker(db: &NativeService) {
    run(
        db,
        "CALL drevo.semantic.register('Ticket', 'summary', 'embedding', 'manual')",
    );
    run(
        db,
        "CREATE (a:Ticket {title: 'login timeout on mobile', summary: 'duplicate report, no details'}), \
                (b:Ticket {title: 'login timeout after deploy', summary: 'root cause: session cache eviction'}), \
                (c:Ticket {title: 'login timeout in admin panel', summary: 'workaround: raise the proxy timeout'}), \
                (d:Ticket {title: 'billing page slow', summary: 'unrelated'}), \
                (a)-[:RELATES_TO {note: 'login timeout seen twice'}]->(d), \
                (b)-[:RELATES_TO {note: 'login timeout root cause found'}]->(d), \
                (c)-[:RELATES_TO {note: 'login timeout workaround shared'}]->(d)",
    );
}

fn with_reranker(reranker: Arc<dyn Reranker>) -> NativeService {
    let db = NativeService::in_memory();
    assert!(db.set_reranker(reranker));
    tracker(&db);
    db
}

fn without_reranker() -> NativeService {
    let db = NativeService::in_memory();
    tracker(&db);
    db
}

/// `(title, rerankScore)` of each row of a node hybrid search.
fn search(db: &NativeService, k: usize, config: &str) -> Vec<(String, Option<f64>)> {
    run(
        db,
        &format!(
            "CALL drevo.search.hybrid('login timeout', 'Ticket', 'embedding', {k}, {config}) \
             YIELD node, rerankScore RETURN node.title, rerankScore"
        ),
    )
    .rows
    .iter()
    .map(|row| {
        let title = match &row[0] {
            Value::String(s) => s.clone(),
            other => panic!("title: {other:?}"),
        };
        let score = match &row[1] {
            Value::Float(f) => Some(*f),
            Value::Null => None,
            other => panic!("rerankScore is a Float or null, got {other:?}"),
        };
        (title, score)
    })
    .collect()
}

fn titles(rows: &[(String, Option<f64>)]) -> Vec<&str> {
    rows.iter().map(|(t, _)| t.as_str()).collect()
}

#[test]
fn without_rerank_the_order_is_the_fused_one_and_no_score_is_reported() {
    let plain = without_reranker();
    let installed = with_reranker(Arc::new(KeywordReranker::default()));
    let fused = search(&plain, 3, "{}");
    assert_eq!(fused.len(), 3);
    assert!(fused.iter().all(|(_, score)| score.is_none()));
    assert_eq!(search(&installed, 3, "{}"), fused);
    assert_eq!(search(&installed, 3, "{rerank: false}"), fused);
}

#[test]
fn rerank_without_a_reranker_says_what_to_configure() {
    let db = without_reranker();
    let message = invalid_call(
        &db,
        "CALL drevo.search.hybrid('login timeout', 'Ticket', 'embedding', 3, {rerank: true})",
    );
    assert!(
        message.contains("no reranker") && message.contains("DREVO_RERANK_MODEL_DIR"),
        "{message}"
    );
}

#[test]
fn the_reranker_orders_the_tickets_by_its_scores() {
    let db = with_reranker(Arc::new(KeywordReranker::default()));
    let rows = search(&db, 3, "{rerank: true}");
    assert_eq!(
        titles(&rows),
        [
            "login timeout after deploy",
            "login timeout in admin panel",
            "login timeout on mobile"
        ]
    );
    let scores: Vec<Option<f64>> = rows.iter().map(|(_, s)| *s).collect();
    assert_eq!(
        scores,
        [
            Some(0.9_f32.into()),
            Some(0.5_f32.into()),
            Some(0.1_f32.into())
        ]
    );
}

#[test]
fn the_reranker_reads_the_question() {
    let reranker = Arc::new(KeywordReranker::default());
    let db = with_reranker(reranker.clone());
    search(&db, 3, "{rerank: true}");
    let calls = reranker.calls.lock().unwrap();
    assert_eq!(calls.len(), 1, "one call per search");
    assert_eq!(calls[0].0, "login timeout");
}

#[test]
fn only_the_top_candidates_are_sent_and_the_rest_keep_the_fused_order() {
    let reranker = Arc::new(KeywordReranker::default());
    let db = with_reranker(reranker.clone());
    let fused = search(&db, 3, "{}");
    let rows = search(&db, 3, "{rerank: {top: 2}}");
    assert_eq!(reranker.texts()[0].len(), 2);
    assert_eq!(
        rows[2], fused[2],
        "the third keeps its place and has no score"
    );
    let mut top: Vec<&str> = titles(&rows)[..2].to_vec();
    let mut fused_top: Vec<&str> = titles(&fused)[..2].to_vec();
    top.sort_unstable();
    fused_top.sort_unstable();
    assert_eq!(
        top, fused_top,
        "the first two are the fused top two, reordered"
    );
}

#[test]
fn equal_scores_keep_the_fused_order() {
    let db = with_reranker(Arc::new(FlatReranker));
    let fused = titles(&search(&db, 3, "{}"))
        .into_iter()
        .map(str::to_string)
        .collect::<Vec<_>>();
    assert_eq!(titles(&search(&db, 3, "{rerank: true}")), fused);
}

#[test]
fn the_text_sent_is_the_semantic_targets_text() {
    let reranker = Arc::new(KeywordReranker::default());
    let db = with_reranker(reranker.clone());
    search(&db, 3, "{rerank: true}");
    let mut sent = reranker.texts()[0].clone();
    sent.sort();
    assert_eq!(
        sent,
        [
            "duplicate report, no details",
            "root cause: session cache eviction",
            "workaround: raise the proxy timeout"
        ]
    );
}

#[test]
fn a_named_property_overrides_the_semantic_target() {
    let reranker = Arc::new(KeywordReranker::default());
    let db = with_reranker(reranker.clone());
    search(&db, 3, "{rerank: {property: 'title'}}");
    assert!(
        reranker.texts()[0]
            .iter()
            .all(|t| t.starts_with("login timeout")),
        "{:?}",
        reranker.texts()
    );
}

#[test]
fn without_a_target_the_title_and_body_are_sent() {
    let reranker = Arc::new(KeywordReranker::default());
    let db = NativeService::in_memory();
    assert!(db.set_reranker(reranker.clone()));
    run(
        &db,
        "CREATE (:Note {title: 'printer jam', body: 'root cause: worn roller'})",
    );
    run(
        &db,
        "CALL drevo.search.hybrid('printer jam', null, 'embedding', 1, {rerank: true}) YIELD node",
    );
    assert_eq!(
        reranker.texts(),
        [vec!["printer jam\nroot cause: worn roller".to_string()]]
    );
}

#[test]
fn a_candidate_without_text_is_not_sent_and_follows_the_scored_ones() {
    let reranker = Arc::new(KeywordReranker::default());
    let db = with_reranker(reranker.clone());
    run(
        &db,
        "MATCH (t:Ticket {title: 'login timeout after deploy'}) REMOVE t.summary",
    );
    let rows = search(&db, 3, "{rerank: {property: 'summary'}}");
    assert_eq!(reranker.texts()[0].len(), 2);
    assert_eq!(
        rows[2],
        ("login timeout after deploy".to_string(), None),
        "the ticket without a summary comes last, unscored"
    );
    assert_eq!(rows[0].0, "login timeout in admin panel");
}

#[test]
fn a_failing_reranker_fails_the_search() {
    let db = with_reranker(Arc::new(BrokenReranker));
    let message = invalid_call(
        &db,
        "CALL drevo.search.hybrid('login timeout', 'Ticket', 'embedding', 3, {rerank: true})",
    );
    assert_eq!(message, "the reranker failed: the model file is truncated");
}

#[test]
fn a_reranker_answering_the_wrong_number_of_scores_is_refused() {
    let db = with_reranker(Arc::new(ShortReranker));
    let message = invalid_call(
        &db,
        "CALL drevo.search.hybrid('login timeout', 'Ticket', 'embedding', 3, {rerank: true})",
    );
    assert_eq!(
        message,
        "the reranker failed: it returned 1 scores for 3 texts"
    );
}

#[test]
fn relationships_are_reranked_by_a_named_property() {
    let db = with_reranker(Arc::new(KeywordReranker::default()));
    let rows = run(
        &db,
        "CALL drevo.search.hybridRelationships('login timeout', 'RELATES_TO', 'embedding', 3, \
         {rerank: {property: 'note'}}) YIELD rel, rerankScore RETURN rel.note, rerankScore",
    )
    .rows;
    let notes: Vec<&Value> = rows.iter().map(|r| &r[0]).collect();
    assert_eq!(
        notes,
        [
            &Value::String("login timeout root cause found".into()),
            &Value::String("login timeout workaround shared".into()),
            &Value::String("login timeout seen twice".into()),
        ]
    );
}

#[test]
fn rag_seeds_follow_the_reranker() {
    let db = with_reranker(Arc::new(KeywordReranker::default()));
    let rows = run(
        &db,
        "CALL drevo.rag.retrieve('login timeout', {label: 'Ticket', k: 3, hops: 0, rerank: true}) \
         YIELD node, distance WHERE distance = 0 RETURN node.title",
    )
    .rows;
    assert_eq!(
        rows,
        [
            vec![Value::String("login timeout after deploy".into())],
            vec![Value::String("login timeout in admin panel".into())],
            vec![Value::String("login timeout on mobile".into())],
        ]
    );
}

/// `(strategy, mrr)` of `drevo.rag.evaluateSummary` for one question whose
/// gold answer is the ticket with the root cause.
fn evaluate(db: &NativeService, strategies: &str) -> Result<Vec<(String, f64)>, ExecError> {
    let source = format!(
        "CALL drevo.rag.evaluateSummary([{{query: 'login timeout', \
           expected: [{{name: 'login timeout after deploy'}}]}}], \
           {{label: 'Ticket', k: 3, hops: 0{strategies}}}) YIELD strategy, mrr RETURN strategy, mrr"
    );
    Ok(try_run(db, &source)?
        .rows
        .iter()
        .map(|row| match (&row[0], &row[1]) {
            (Value::String(s), Value::Float(m)) => (s.clone(), *m),
            other => panic!("row {other:?}"),
        })
        .collect())
}

#[test]
fn evaluate_compares_hybrid_with_and_without_rerank() {
    let db = with_reranker(Arc::new(KeywordReranker::default()));
    let rows = evaluate(&db, ", strategies: ['hybrid', 'hybrid+rerank']").unwrap();
    assert_eq!(rows[1], ("hybrid+rerank".to_string(), 1.0), "{rows:?}");
    assert_eq!(rows[0].0, "hybrid");
}

#[test]
fn evaluate_runs_hybrid_rerank_by_default_only_with_a_reranker() {
    let installed = with_reranker(Arc::new(KeywordReranker::default()));
    let names = |rows: Vec<(String, f64)>| rows.into_iter().map(|(s, _)| s).collect::<Vec<_>>();
    assert!(names(evaluate(&installed, "").unwrap()).contains(&"hybrid+rerank".to_string()));
    let plain = without_reranker();
    assert!(!names(evaluate(&plain, "").unwrap()).contains(&"hybrid+rerank".to_string()));
}

#[test]
fn evaluate_refuses_hybrid_rerank_without_a_reranker() {
    let db = without_reranker();
    match evaluate(&db, ", strategies: ['hybrid+rerank']") {
        Err(ExecError::InvalidProcedureCall { message, .. }) => assert!(
            message.contains("strategy 'hybrid+rerank' needs a reranker"),
            "{message}"
        ),
        other => panic!("expected a refusal, got {other:?}"),
    }
}
