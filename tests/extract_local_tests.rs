//! `engine: 'local'` of `drevo.extract.*` (#902): entity mentions found by
//! a local span model instead of the chat model, with no chat upstream at
//! all.
//!
//! The model is a fake [`EntityTagger`] that tags every occurrence of a
//! fixed cast; the real GLiNER backend is tested in
//! `tests/ner_local_tests.rs`. The scenario is a CBT journal: entries are
//! ingested with the people and places they mention, offline.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use drevo::cypher::executor::{ExecError, ExecResult, Value};
use drevo::cypher::parser::parse;
use drevo::extract::tagger::{self, EntityTagger, TaggedSpan};
use drevo::native_service::NativeService;

/// Serialises the tests of this binary: the installed models are
/// process-wide.
static SERIAL: Mutex<()> = Mutex::new(());

fn serial() -> MutexGuard<'static, ()> {
    let guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    drevo::extract::uninstall();
    tagger::uninstall();
    guard
}

/// Tags every occurrence of its cast.
struct Cast(Vec<(&'static str, &'static str, f64)>);

impl EntityTagger for Cast {
    fn tag(&self, passage: &str, types: &[String], _: f64) -> Result<Vec<TaggedSpan>, String> {
        let chars: Vec<char> = passage.chars().collect();
        let mut spans = Vec::new();
        for (name, entity_type, score) in &self.0 {
            if !types.iter().any(|t| t == entity_type) {
                continue;
            }
            let w: Vec<char> = name.chars().collect();
            for start in 0..=chars.len().saturating_sub(w.len()) {
                if chars.len() >= w.len() && chars[start..start + w.len()] == w[..] {
                    spans.push(TaggedSpan {
                        offset: start,
                        length: w.len(),
                        entity_type: (*entity_type).to_string(),
                        score: *score,
                    });
                }
            }
        }
        Ok(spans)
    }

    fn model(&self) -> Option<String> {
        Some("cast-tagger".into())
    }
}

fn journal_cast() -> Arc<Cast> {
    Arc::new(Cast(vec![
        ("Анна", "PERSON", 0.93),
        ("Казани", "LOCATION", 0.88),
        ("Dr. Lee", "PERSON", 0.9),
        ("Riverside Clinic", "ORGANIZATION", 0.86),
        ("Monday", "EVENT", 0.3),
    ]))
}

const ENTRY: &str = "Встреча с Анной? Нет: Анна уехала в Казани. \
                     Dr. Lee at Riverside Clinic suggested a walk on Monday.";

fn run(svc: &NativeService, q: &str, params: &[(&str, Value)]) -> Result<ExecResult, ExecError> {
    let params: HashMap<String, Value> = params
        .iter()
        .map(|(k, v)| ((*k).to_string(), v.clone()))
        .collect();
    svc.execute(&parse(q).expect("parse"), params)
}

fn ok(svc: &NativeService, q: &str, params: &[(&str, Value)]) -> ExecResult {
    run(svc, q, params).unwrap_or_else(|e| panic!("execute `{q}`: {e:?}"))
}

fn count(svc: &NativeService, q: &str) -> i64 {
    match ok(svc, q, &[]).rows[0][0] {
        Value::Integer(n) => n,
        ref other => panic!("expected a count, got {other:?}"),
    }
}

fn s(v: &str) -> Value {
    Value::String(v.into())
}

fn capability(svc: &NativeService, q: &str, params: &[(&str, Value)]) -> String {
    match run(svc, q, params) {
        Err(ExecError::EngineCapability { feature }) => feature,
        other => panic!("`{q}`: expected the capability error, got {other:?}"),
    }
}

#[test]
fn a_local_ingest_writes_the_mentions_with_provenance_and_no_chat_model() {
    let _s = serial();
    tagger::install(journal_cast());
    let svc = NativeService::in_memory();
    let res = ok(
        &svc,
        "CALL drevo.extract.ingest($text, {engine: 'local', chunkChars: 50, \
           source: {id: 'journal-2026-12-05', kind: 'journal'}}) \
         YIELD source, chunks, entities, facts, skipped \
         RETURN source, chunks, entities, facts, skipped",
        &[("text", s(ENTRY))],
    );
    let row = &res.rows[0];
    assert_eq!(row[0], s("journal-2026-12-05"));
    assert_eq!(row[3], Value::Integer(0), "no facts without a chat model");
    let Value::Integer(entities) = row[2] else {
        panic!("{row:?}")
    };
    assert_eq!(entities, 4, "{row:?}");
    // `Monday` scored below the default floor of 0.5.
    assert!(matches!(row[4], Value::Integer(n) if n >= 1), "{row:?}");
    let names = ok(
        &svc,
        "MATCH (e:Entity) RETURN e.name + '/' + e.type ORDER BY e.name",
        &[],
    );
    let names: Vec<Value> = names.rows.into_iter().map(|r| r[0].clone()).collect();
    assert_eq!(
        names,
        [
            s("Dr. Lee/PERSON"),
            s("Riverside Clinic/ORGANIZATION"),
            s("Анна/PERSON"),
            s("Казани/LOCATION"),
        ]
    );
    // Every mention points at its words in its chunk, in characters.
    let exact = ok(
        &svc,
        "MATCH (e:Entity)-[m:MENTIONED_IN]->(c:Chunk)-[:FROM]->(:Source {id: 'journal-2026-12-05'}) \
         RETURN substring(c.text, m.offset, m.length) = m.surface AND m.surface = e.name",
        &[],
    );
    assert_eq!(i64::try_from(exact.rows.len()).unwrap(), entities);
    assert!(exact.rows.iter().all(|r| r[0] == Value::Bool(true)));
    assert_eq!(
        count(&svc, "MATCH ()-[f:RELATED_TO]->() RETURN count(f)"),
        0
    );
}

#[test]
fn a_local_dry_run_counts_without_writing() {
    let _s = serial();
    tagger::install(journal_cast());
    let svc = NativeService::in_memory();
    let res = ok(
        &svc,
        "CALL drevo.extract.ingest($text, {engine: 'local', source: {id: 'j-1'}, dryRun: true}) \
         YIELD entities RETURN entities",
        &[("text", s(ENTRY))],
    );
    assert!(matches!(res.rows[0][0], Value::Integer(n) if n == 4));
    assert_eq!(count(&svc, "MATCH (n) RETURN count(n)"), 0);
}

#[test]
fn asking_a_local_ingest_for_facts_without_a_chat_model_fails_clearly() {
    let _s = serial();
    tagger::install(journal_cast());
    let svc = NativeService::in_memory();
    let feature = capability(
        &svc,
        "CALL drevo.extract.ingest($text, {engine: 'local', facts: true, source: {id: 'j-1'}}) \
         YIELD facts RETURN facts",
        &[("text", s(ENTRY))],
    );
    assert!(
        feature.contains("facts are read by the chat model"),
        "{feature}"
    );
    assert!(feature.contains("DREVO_EXTRACT_UPSTREAM"), "{feature}");
    let feature = capability(
        &svc,
        "CALL drevo.extract.facts($text, {engine: 'local'}) YIELD quote RETURN quote",
        &[("text", s(ENTRY))],
    );
    assert!(
        feature.contains("facts are read by the chat model"),
        "{feature}"
    );
    assert_eq!(count(&svc, "MATCH (n) RETURN count(n)"), 0);
}

#[test]
fn without_a_local_model_the_error_names_its_setting() {
    let _s = serial();
    let svc = NativeService::in_memory();
    for q in [
        "CALL drevo.extract.entities($text, {engine: 'local'}) YIELD name RETURN name",
        "CALL drevo.extract.ingest($text, {engine: 'local', source: {id: 'j-1'}}) YIELD entities \
         RETURN entities",
    ] {
        let feature = capability(&svc, q, &[("text", s(ENTRY))]);
        assert!(feature.contains("DREVO_NER_MODEL_DIR"), "{q}: {feature}");
        assert!(
            feature.contains("CALL drevo.extract.status()"),
            "{q}: {feature}"
        );
    }
}

#[test]
fn local_entities_are_read_with_exact_offsets_and_the_asked_types() {
    let _s = serial();
    tagger::install(journal_cast());
    let svc = NativeService::in_memory();
    let res = ok(
        &svc,
        "CALL drevo.extract.entities($text, {engine: 'local', types: ['person']}) \
         YIELD name, type, offset, length, surface, confidence \
         RETURN name, type, substring($text, offset, length) = surface, confidence",
        &[("text", s(ENTRY))],
    );
    let names: Vec<(Value, Value, Value)> = res
        .rows
        .iter()
        .map(|r| (r[0].clone(), r[1].clone(), r[2].clone()))
        .collect();
    assert_eq!(
        names,
        [
            (s("Анна"), s("PERSON"), Value::Bool(true)),
            (s("Dr. Lee"), s("PERSON"), Value::Bool(true)),
        ]
    );
    assert_eq!(res.rows[0][3], Value::Float(0.93));
}

#[test]
fn status_lists_the_engines_and_the_local_model() {
    let _s = serial();
    let svc = NativeService::in_memory();
    let q = "CALL drevo.extract.status() YIELD configured, engines, nerModel \
             RETURN configured, engines, nerModel";
    assert_eq!(
        ok(&svc, q, &[]).rows,
        vec![vec![Value::Bool(false), Value::List(vec![]), Value::Null]]
    );
    tagger::install(journal_cast());
    assert_eq!(
        ok(&svc, q, &[]).rows,
        vec![vec![
            Value::Bool(false),
            Value::List(vec![s("local")]),
            s("cast-tagger"),
        ]]
    );
}

#[test]
fn a_local_ingest_job_waits_for_the_model_then_runs_without_a_chat_model() {
    let _s = serial();
    let svc = Arc::new(NativeService::in_memory());
    svc.start_ingest();
    let res = ok(
        &svc,
        "CALL drevo.ingest.submit({text: $text}, {engine: 'local', chunkChars: 50, \
           source: {id: 'journal-1'}}) YIELD jobId RETURN jobId",
        &[("text", s(ENTRY))],
    );
    let job = res.rows[0][0].clone();
    let state = |svc: &NativeService| {
        ok(
            svc,
            "CALL drevo.ingest.status($job) YIELD job RETURN job.state",
            &[("job", job.clone())],
        )
        .rows[0][0]
            .clone()
    };
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(state(&svc), s("queued"), "no model yet: the job waits");
    tagger::install(journal_cast());
    let deadline = Instant::now() + Duration::from_secs(20);
    while state(&svc) != s("done") {
        assert!(Instant::now() < deadline, "last state {:?}", state(&svc));
        std::thread::sleep(Duration::from_millis(20));
    }
    let mentions = count(
        &svc,
        "MATCH (:Entity)-[m:MENTIONED_IN]->(:Chunk) RETURN count(m)",
    );
    assert!(mentions >= 4, "{mentions}");
    svc.stop_ingest();
}
