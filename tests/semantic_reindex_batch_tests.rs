//! `drevo.semantic.reindex` hands the embedder its texts in batches (#901):
//! a local model embeds a batch in one forward pass, so a reindex of many
//! nodes must not ask for one vector at a time. The embedder here records
//! every call; it needs no network and no model.

#![cfg(feature = "http")]

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use drevo::cypher::executor::{ExecResult, Value};
use drevo::cypher::parser::parse;
use drevo::embeddings::{EmbeddingsError, TextEmbedder};
use drevo::native_service::NativeService;

/// Records the size of every call: 1 for `embed_query`, n for a batch.
#[derive(Default)]
struct Recording {
    calls: Mutex<Vec<(&'static str, usize)>>,
    /// Texts containing this word fail.
    poison: Option<&'static str>,
}

impl Recording {
    fn vector(&self, text: &str) -> Result<Vec<f32>, EmbeddingsError> {
        if self.poison.is_some_and(|p| text.contains(p)) {
            return Err(EmbeddingsError::Local(format!("cannot embed `{text}`")));
        }
        Ok(vec![1.0, text.len() as f32])
    }
}

impl TextEmbedder for Recording {
    fn embed_query(&self, text: &str) -> Result<Vec<f32>, EmbeddingsError> {
        self.calls.lock().unwrap().push(("one", 1));
        self.vector(text)
    }

    fn embed_batch(&self, texts: &[&str]) -> Result<Vec<Vec<f32>>, EmbeddingsError> {
        self.calls.lock().unwrap().push(("batch", texts.len()));
        texts.iter().map(|t| self.vector(t)).collect()
    }
}

fn run(db: &NativeService, source: &str) -> ExecResult {
    let q = parse(source).unwrap_or_else(|e| panic!("parse `{source}`: {e}"));
    db.execute(&q, HashMap::new())
        .unwrap_or_else(|e| panic!("`{source}`: {e}"))
}

/// A CBT journal with `n` thought records written before the target exists.
fn journal(embedder: Arc<Recording>, n: usize) -> NativeService {
    let db = NativeService::in_memory();
    for i in 0..n {
        run(
            &db,
            &format!("CREATE (:Thought {{title: 't{i}', text: 'automatic thought {i}'}})"),
        );
    }
    assert!(db.set_embedder(embedder));
    run(
        &db,
        "CALL drevo.semantic.register('Thought', 'text', 'embedding', 'auto')",
    );
    db
}

fn reindex(db: &NativeService, batch: usize) -> Vec<Value> {
    run(
        db,
        &format!(
            "CALL drevo.semantic.reindex('Thought', 'embedding', {batch}) \
             YIELD embedded, remaining RETURN embedded, remaining"
        ),
    )
    .rows
    .remove(0)
}

#[test]
fn a_reindex_embeds_in_batches_not_one_text_at_a_time() {
    let embedder = Arc::new(Recording::default());
    let db = journal(embedder.clone(), 40);
    assert_eq!(
        reindex(&db, 100),
        vec![Value::Integer(40), Value::Integer(0)]
    );
    let calls = embedder.calls.lock().unwrap().clone();
    assert!(calls.iter().all(|(kind, _)| *kind == "batch"), "{calls:?}");
    assert_eq!(calls.iter().map(|(_, n)| n).sum::<usize>(), 40);
    assert!(calls.len() <= 3, "40 texts in a few batches: {calls:?}");
}

#[test]
fn a_reindex_batch_never_goes_past_the_budget() {
    let embedder = Arc::new(Recording::default());
    let db = journal(embedder.clone(), 10);
    assert_eq!(reindex(&db, 4), vec![Value::Integer(4), Value::Integer(6)]);
    let embedded: usize = embedder.calls.lock().unwrap().iter().map(|(_, n)| n).sum();
    assert_eq!(embedded, 4);
    let rows = run(
        &db,
        "MATCH (t:Thought) WHERE t.embedding IS NOT NULL RETURN count(t)",
    )
    .rows;
    assert_eq!(rows[0][0], Value::Integer(4));
}

#[test]
fn a_failed_batch_leaves_its_texts_for_a_later_pass() {
    let embedder = Arc::new(Recording {
        poison: Some("thought 3"),
        ..Recording::default()
    });
    let db = journal(embedder, 6);
    let row = reindex(&db, 100);
    let Value::Integer(remaining) = row[1] else {
        panic!("{row:?}");
    };
    assert!(remaining >= 1, "the failing text stays to do: {row:?}");
    let rows = run(
        &db,
        "MATCH (t:Thought {title: 't3'}) RETURN t.embedding IS NULL",
    )
    .rows;
    assert_eq!(rows[0][0], Value::Bool(true));
}

#[test]
fn a_relationship_reindex_embeds_in_batches_too() {
    let embedder = Arc::new(Recording::default());
    let db = NativeService::in_memory();
    run(&db, "CREATE (:Task {title: 'root'})");
    for i in 0..12 {
        run(
            &db,
            &format!(
                "MATCH (r:Task {{title: 'root'}}) \
                 CREATE (r)-[:BLOCKS {{why: 'waiting on review {i}'}}]->(:Task {{title: 'k{i}'}})"
            ),
        );
    }
    assert!(db.set_embedder(embedder.clone()));
    run(
        &db,
        "CALL drevo.semantic.registerRel('BLOCKS', 'why', 'embedding', 'auto')",
    );
    let rows = run(
        &db,
        "CALL drevo.semantic.reindexRel('BLOCKS', 'embedding', 100) \
         YIELD embedded RETURN embedded",
    )
    .rows;
    assert_eq!(rows[0][0], Value::Integer(12));
    let calls = embedder.calls.lock().unwrap().clone();
    assert!(calls.iter().all(|(kind, _)| *kind == "batch"), "{calls:?}");
}
