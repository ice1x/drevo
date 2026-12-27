//! The GLiNER tagger (issue #902, feature `ner-local`) behind
//! `drevo.extract.*` with `engine: 'local'`.
//!
//! The first test uses a tiny model with random weights written by
//! [`write_tiny_model`]: it proves the wiring, not the entities. The last
//! ones read a real model from `DREVO_TEST_NER_MODEL_DIR` (GLiNER multi
//! v2.1, laid out as the admin guide says) and are ignored unless run by
//! name with `--ignored`. The scenario is a CBT journal and a story editor.

#![cfg(feature = "ner-local")]

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

use drevo::cypher::executor::{ExecResult, Value};
use drevo::cypher::parser::parse;
use drevo::extract::gliner::{write_tiny_model, GlinerTagger};
use drevo::extract::tagger::{self, spans_to_entities, EntityTagger};
use drevo::extract::ExtractOptions;
use drevo::native_service::NativeService;

fn run(db: &NativeService, source: &str, text: &str) -> ExecResult {
    let q = parse(source).unwrap_or_else(|e| panic!("parse `{source}`: {e}"));
    let params = HashMap::from([("text".to_string(), Value::String(text.into()))]);
    db.execute(&q, params)
        .unwrap_or_else(|e| panic!("`{source}`: {e}"))
}

fn tiny_model(name: &str) -> PathBuf {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!("ner-{name}"));
    let _ = std::fs::remove_dir_all(&dir);
    write_tiny_model(&dir).unwrap();
    dir
}

#[test]
fn a_tiny_model_ingests_word_aligned_mentions_with_provenance() {
    let tagger = GlinerTagger::load(&tiny_model("ingest")).unwrap();
    tagger::install(Arc::new(tagger));
    drevo::extract::uninstall();
    let db = NativeService::in_memory();
    let text = "dana met lee at acme in oslo";
    let rows = run(
        &db,
        "CALL drevo.extract.ingest($text, {engine: 'local', minConfidence: 0.0, \
           source: {id: 'journal-1'}}) YIELD entities, facts RETURN entities, facts",
        text,
    )
    .rows;
    assert!(matches!(rows[0][0], Value::Integer(n) if n > 0), "{rows:?}");
    assert_eq!(rows[0][1], Value::Integer(0));
    // Overlaps were resolved: the mentions of a chunk never overlap, and
    // each is whole words at its place.
    let mentions = run(
        &db,
        "MATCH (:Entity)-[m:MENTIONED_IN]->(c:Chunk) \
         RETURN m.offset, m.length, substring(c.text, m.offset, m.length) = m.surface \
         ORDER BY m.offset",
        text,
    )
    .rows;
    let mut last_end = 0;
    for row in &mentions {
        let (Value::Integer(offset), Value::Integer(length)) = (&row[0], &row[1]) else {
            panic!("{row:?}")
        };
        assert!(*offset >= last_end, "{mentions:?}");
        last_end = offset + length;
        assert_eq!(row[2], Value::Bool(true));
    }
    let status = run(
        &db,
        "CALL drevo.extract.status() YIELD engines, nerModel RETURN engines, nerModel",
        text,
    )
    .rows;
    assert_eq!(
        status[0][0],
        Value::List(vec![Value::String("local".into())])
    );
    assert_eq!(status[0][1], Value::String("ner-ingest".into()));
    tagger::uninstall();
}

/// The real model in `DREVO_TEST_NER_MODEL_DIR`.
fn real_model() -> GlinerTagger {
    let dir = std::env::var_os("DREVO_TEST_NER_MODEL_DIR")
        .expect("set DREVO_TEST_NER_MODEL_DIR to a GLiNER model directory");
    GlinerTagger::load(&PathBuf::from(dir)).unwrap()
}

/// The entities a real model finds in `text`, as `surface/TYPE`.
fn found(tagger: &GlinerTagger, text: &str, types: &[&str]) -> Vec<String> {
    let options = ExtractOptions {
        types: types.iter().map(|t| (*t).to_string()).collect(),
        ..ExtractOptions::default()
    };
    let spans = tagger.tag(text, &options.types, 0.5).unwrap();
    spans_to_entities(text, spans, &options)
        .entities
        .into_iter()
        .map(|e| format!("{}/{}", e.surface, e.entity_type))
        .collect()
}

#[test]
#[ignore = "needs a real model in DREVO_TEST_NER_MODEL_DIR"]
fn a_real_model_finds_people_places_and_organisations_in_english() {
    let tagger = real_model();
    let got = found(
        &tagger,
        "Dana Scully joined the FBI in Washington after medical school.",
        &["PERSON", "ORGANIZATION", "LOCATION"],
    );
    for want in [
        "Dana Scully/PERSON",
        "FBI/ORGANIZATION",
        "Washington/LOCATION",
    ] {
        assert!(got.contains(&want.to_string()), "{want} not in {got:?}");
    }
}

#[test]
#[ignore = "needs a real model in DREVO_TEST_NER_MODEL_DIR"]
fn a_real_model_finds_people_places_and_organisations_in_russian() {
    let tagger = real_model();
    let got = found(
        &tagger,
        "Анна Петрова переехала в Казань и устроилась в Сбербанк.",
        &["PERSON", "ORGANIZATION", "LOCATION"],
    );
    for want in [
        "Анна Петрова/PERSON",
        "Казань/LOCATION",
        "Сбербанк/ORGANIZATION",
    ] {
        assert!(got.contains(&want.to_string()), "{want} not in {got:?}");
    }
}
