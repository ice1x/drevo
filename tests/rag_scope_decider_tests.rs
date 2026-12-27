//! `drevo.rag.context` with `scope: 'auto'` and `scopeDecider: 'learned'`:
//! a logistic regression over the question's embedding, fitted by
//! `drevo.rag.fitScope` on questions labelled local or global, picks the
//! scope instead of the word hint and the seed-score threshold.
//!
//! The fixture is an IT task manager with a backend team (login work) and a
//! mobile team (release work), summarised into two communities, and Dana,
//! the release manager, with a phone number. The embedder is an in-process
//! stub with five dimensions: login, mobile release, a broad ask (overview,
//! big picture, summary, themes), a lookup (phone, who, which, when, status)
//! and a constant one.
//!
//! The word hint sends «what is Dana's phone number» to the community
//! summaries because it starts with «what»; the learned decider keeps it
//! local. «Give me the big picture of the login and mobile work» has strong
//! seeds, so the rules keep it local; the learned decider sends it global.

#![cfg(feature = "http")]

use std::collections::HashMap;
use std::sync::Arc;

use drevo::cypher::executor::{ExecError, ExecResult, Value};
use drevo::cypher::parser::parse;
use drevo::embeddings::{EmbeddingsError, TextEmbedder};
use drevo::native_service::NativeService;

/// Serialises the tests: `drevo.community.summarize` reads the process-wide
/// chat model, which these tests keep uninstalled.
static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn serial() -> std::sync::MutexGuard<'static, ()> {
    let guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    drevo::extract::uninstall();
    guard
}

const BROAD: [&str; 6] = [
    "overview",
    "big picture",
    "summary",
    "summarize",
    "themes",
    "about",
];
const LOOKUP: [&str; 6] = ["phone", "who ", "which", "when", "status", "email"];

struct StubEmbedder;

impl TextEmbedder for StubEmbedder {
    fn embed_query(&self, text: &str) -> Result<Vec<f32>, EmbeddingsError> {
        let text = text.to_lowercase();
        let has = |words: &[&str]| words.iter().any(|w| text.contains(w));
        let flag = |b: bool| if b { 1.0 } else { 0.0 };
        Ok(vec![
            flag(has(&["login", "token"])),
            flag(has(&["mobile", "release"])),
            flag(has(&BROAD)),
            flag(has(&LOOKUP)),
            1.0,
        ])
    }
}

fn try_run(db: &NativeService, source: &str) -> Result<ExecResult, ExecError> {
    let q = parse(source).unwrap_or_else(|e| panic!("parse `{source}`: {e}"));
    db.execute(&q, HashMap::new())
}

fn run(db: &NativeService, source: &str) -> ExecResult {
    try_run(db, source).unwrap_or_else(|e| panic!("`{source}`: {e}"))
}

/// The `InvalidProcedureCall` message `source` fails with, from `proc`.
fn invalid_call(db: &NativeService, source: &str, proc: &str) -> String {
    match try_run(db, source) {
        Err(ExecError::InvalidProcedureCall { name, message, .. }) => {
            assert_eq!(name, proc, "{message}");
            message
        }
        other => panic!("`{source}`: expected InvalidProcedureCall, got {other:?}"),
    }
}

fn string(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        other => panic!("expected a string, got {other:?}"),
    }
}

fn int(v: &Value) -> i64 {
    match v {
        Value::Integer(i) => *i,
        other => panic!("expected an integer, got {other:?}"),
    }
}

fn float(v: &Value) -> f64 {
    match v {
        Value::Float(f) => *f,
        other => panic!("expected a float, got {other:?}"),
    }
}

fn tracker(db: &NativeService) {
    run(
        db,
        "CREATE (alice:Person {name: 'Alice', description: 'Backend lead'}), \
                (bob:Person {name: 'Bob', description: 'Backend engineer'}), \
                (be142:Ticket {title: 'BE-142 Login token expires early', body: 'Session tokens on the auth server expire after five minutes', embedding: [1.0, 0.0, 0.0, 0.0, 1.0]}), \
                (be143:Ticket {title: 'BE-143 Login page redesign', body: 'New login form for the web client', embedding: [1.0, 0.0, 0.0, 0.0, 1.0]}), \
                (dana:Person {name: 'Dana', description: 'Release manager', phone: '+1 555 0100', embedding: [0.0, 1.0, 0.0, 1.0, 1.0]}), \
                (erin:Person {name: 'Erin', description: 'iOS developer'}), \
                (mo7:Ticket {title: 'MO-7 iOS release build', body: 'Ship the mobile release to the app store', embedding: [0.0, 1.0, 0.0, 0.0, 1.0]}), \
                (mo12:Ticket {title: 'MO-12 Mobile release notes', body: 'Write the mobile release notes', embedding: [0.0, 1.0, 0.0, 0.0, 1.0]}), \
                (alice)-[:WORKS_ON]->(be142), (alice)-[:WORKS_ON]->(be143), \
                (bob)-[:WORKS_ON]->(be142), (bob)-[:WORKS_ON]->(be143), (alice)-[:MENTORS]->(bob), \
                (dana)-[:WORKS_ON]->(mo7), (dana)-[:WORKS_ON]->(mo12), \
                (erin)-[:WORKS_ON]->(mo7), (erin)-[:WORKS_ON]->(mo12), (dana)-[:MENTORS]->(erin)",
    );
    run(
        db,
        "CALL drevo.community.summarize({mode: 'extractive'}) YIELD community RETURN count(*)",
    );
}

fn with_embedder() -> NativeService {
    let db = NativeService::in_memory();
    assert!(db.set_embedder(Arc::new(StubEmbedder)));
    tracker(&db);
    db
}

/// Questions a reviewer labelled: an overview is global, a lookup is local.
const GLOBAL_QUESTIONS: [&str; 6] = [
    "give me an overview of the project",
    "what is this project about",
    "summarize the main themes",
    "an overview of the login work",
    "a summary of the mobile releases",
    "the big picture of everything",
];
const LOCAL_QUESTIONS: [&str; 6] = [
    "what is the phone of the release manager",
    "who owns the login token ticket",
    "which release is blocked",
    "when does the mobile release ship",
    "what is the status of the login page",
    "what is the email of Alice",
];

/// The labelled questions as a Cypher list of `{query, scope}` maps.
fn examples() -> String {
    let one = |q: &str, scope: &str| format!("{{query: '{q}', scope: '{scope}'}}");
    let all: Vec<String> = GLOBAL_QUESTIONS
        .iter()
        .map(|q| one(q, "global"))
        .chain(LOCAL_QUESTIONS.iter().map(|q| one(q, "local")))
        .collect();
    format!("[{}]", all.join(", "))
}

/// One `drevo.rag.fitScope` row.
#[derive(Debug, PartialEq)]
struct Fitted {
    local: i64,
    global: i64,
    dimension: i64,
    accuracy: f64,
}

fn fit_scope(db: &NativeService, args: &str) -> Fitted {
    let rows = run(
        db,
        &format!(
            "CALL drevo.rag.fitScope({args}) YIELD local, global, dimension, accuracy \
             RETURN local, global, dimension, accuracy"
        ),
    )
    .rows;
    assert_eq!(rows.len(), 1, "{rows:?}");
    Fitted {
        local: int(&rows[0][0]),
        global: int(&rows[0][1]),
        dimension: int(&rows[0][2]),
        accuracy: float(&rows[0][3]),
    }
}

/// `drevo.rag.context` as (scope, decider).
fn context(db: &NativeService, q: &str, config: &str) -> (String, Value) {
    let row = run(
        db,
        &format!(
            "CALL drevo.rag.context(\"{q}\", {config}) YIELD scope, decider RETURN scope, decider"
        ),
    )
    .rows[0]
        .clone();
    (string(&row[0]), row[1].clone())
}

fn text(s: &str) -> Value {
    Value::String(s.to_string())
}

const PHONE: &str = "what is Dana's phone number";
const BIG_PICTURE: &str = "give me the big picture of the login and mobile work";

// ── the decider ──────────────────────────────────────────────────────

#[test]
fn the_rules_stay_the_default() {
    let _g = serial();
    let db = with_embedder();
    // «what» matches the word hint: global, though it is a lookup.
    assert_eq!(
        context(&db, PHONE, "{scope: 'auto'}"),
        ("global".to_string(), text("rules"))
    );
    // Strong seeds keep an overview local.
    assert_eq!(
        context(&db, BIG_PICTURE, "{scope: 'auto', label: 'Ticket'}"),
        ("local".to_string(), text("rules"))
    );
    // A named scope needs no decider.
    assert_eq!(
        context(&db, PHONE, "{scope: 'local'}"),
        ("local".to_string(), Value::Null)
    );
    assert_eq!(
        context(&db, PHONE, "{}"),
        ("local".to_string(), Value::Null)
    );
}

#[test]
fn a_fitted_decider_picks_the_scope_from_the_meaning_of_the_question() {
    let _g = serial();
    let db = with_embedder();
    let fitted = fit_scope(&db, &examples());
    assert_eq!(
        (fitted.local, fitted.global, fitted.dimension),
        (6, 6, 5),
        "{fitted:?}"
    );
    assert_eq!(fitted.accuracy, 1.0, "{fitted:?}");
    let learned = "{scope: 'auto', scopeDecider: 'learned', label: 'Ticket'}";
    assert_eq!(
        context(&db, PHONE, learned),
        ("local".to_string(), text("learned"))
    );
    assert_eq!(
        context(&db, BIG_PICTURE, learned),
        ("global".to_string(), text("learned"))
    );
    // The rules still decide when the config does not ask for the model.
    assert_eq!(
        context(&db, PHONE, "{scope: 'auto'}"),
        ("global".to_string(), text("rules"))
    );
}

#[test]
fn the_model_is_stored_once_per_embedder_and_dimension() {
    let _g = serial();
    let db = with_embedder();
    fit_scope(&db, &examples());
    fit_scope(&db, &examples());
    let rows = run(
        &db,
        "MATCH (m:ScopeModel) RETURN m.dimension, size(m.coefficients), m.local, m.global, \
         m.accuracy, m.fitted_at IS NOT NULL",
    )
    .rows;
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(int(&rows[0][0]), 5);
    assert_eq!(int(&rows[0][1]), 5);
    assert_eq!((int(&rows[0][2]), int(&rows[0][3])), (6, 6));
    assert_eq!(float(&rows[0][4]), 1.0);
    assert_eq!(rows[0][5], Value::Bool(true));
}

#[test]
fn the_fit_is_deterministic_whatever_the_order_of_the_examples() {
    let _g = serial();
    let db = with_embedder();
    let coefficients = |db: &NativeService| {
        run(
            db,
            "MATCH (m:ScopeModel) RETURN m.intercept, m.coefficients",
        )
        .rows[0]
            .clone()
    };
    fit_scope(&db, &examples());
    let first = coefficients(&db);
    let reversed = {
        let one = |q: &str, scope: &str| format!("{{query: '{q}', scope: '{scope}'}}");
        let all: Vec<String> = LOCAL_QUESTIONS
            .iter()
            .rev()
            .map(|q| one(q, "local"))
            .chain(GLOBAL_QUESTIONS.iter().rev().map(|q| one(q, "global")))
            .collect();
        format!("[{}]", all.join(", "))
    };
    fit_scope(&db, &reversed);
    assert_eq!(coefficients(&db), first);
}

#[test]
fn without_a_model_the_learned_decider_falls_back_to_the_rules() {
    let _g = serial();
    let db = with_embedder();
    assert_eq!(
        context(&db, PHONE, "{scope: 'auto', scopeDecider: 'learned'}"),
        ("global".to_string(), text("rules"))
    );
}

#[test]
fn a_model_for_another_dimension_is_ignored() {
    let _g = serial();
    let db = with_embedder();
    run(
        &db,
        "CREATE (:ScopeModel {dimension: 3, coefficients: [5.0, 5.0, 5.0], intercept: 0.0, \
         local: 5, global: 5, accuracy: 1.0, fitted_at: '2026-12-05T00:00:00Z'})",
    );
    assert_eq!(
        context(&db, PHONE, "{scope: 'auto', scopeDecider: 'learned'}"),
        ("global".to_string(), text("rules"))
    );
}

#[test]
fn without_an_embedder_the_rules_decide() {
    let _g = serial();
    let db = NativeService::in_memory();
    tracker(&db);
    assert_eq!(
        context(&db, PHONE, "{scope: 'auto', scopeDecider: 'learned'}"),
        ("global".to_string(), text("rules"))
    );
}

#[test]
fn retrieve_reports_the_decider_too() {
    let _g = serial();
    let db = with_embedder();
    fit_scope(&db, &examples());
    let rows = run(
        &db,
        &format!(
            "CALL drevo.rag.retrieve(\"{PHONE}\", {{scope: 'auto', scopeDecider: 'learned'}}) \
             YIELD scope, decider RETURN DISTINCT scope, decider"
        ),
    )
    .rows;
    assert_eq!(rows, vec![vec![text("local"), text("learned")]]);
}

// ── labels from context traces ───────────────────────────────────────

#[test]
fn traces_marked_by_a_reviewer_are_the_examples_when_no_list_is_given() {
    let _g = serial();
    let db = with_embedder();
    // Every question is asked under the rules, which get the lookups that
    // start with «what» and the overviews with strong seeds wrong.
    for q in GLOBAL_QUESTIONS.iter().chain(LOCAL_QUESTIONS.iter()) {
        run(
            &db,
            &format!(
                "CALL drevo.rag.context('{q}', {{scope: 'auto', trace: true}}) \
                 YIELD traceId RETURN traceId"
            ),
        );
    }
    // A trace nobody reviewed is no example.
    run(
        &db,
        "CALL drevo.rag.context('unreviewed question', {scope: 'auto', trace: true}) \
         YIELD traceId RETURN traceId",
    );
    let traces = run(
        &db,
        "MATCH (t:ContextTrace) RETURN t.query, t.scope, t.decider",
    )
    .rows;
    assert!(
        traces.iter().all(|r| r[2] == text("rules")),
        "a trace records the decider: {traces:?}"
    );
    // The reviewer marks each answer as in the right or the wrong scope.
    for (questions, right) in [(GLOBAL_QUESTIONS, "global"), (LOCAL_QUESTIONS, "local")] {
        for q in questions {
            run(
                &db,
                &format!(
                    "MATCH (t:ContextTrace {{query: '{q}'}}) SET t.wrongScope = t.scope <> '{right}'"
                ),
            );
        }
    }
    let fitted = fit_scope(&db, "null");
    assert_eq!((fitted.local, fitted.global), (6, 6), "{fitted:?}");
    assert_eq!(
        context(
            &db,
            PHONE,
            "{scope: 'auto', scopeDecider: 'learned', label: 'Ticket'}"
        ),
        ("local".to_string(), text("learned"))
    );
}

#[test]
fn a_trace_records_the_decider_that_chose_its_scope() {
    let _g = serial();
    let db = with_embedder();
    fit_scope(&db, &examples());
    run(
        &db,
        &format!(
            "CALL drevo.rag.context(\"{PHONE}\", {{scope: 'auto', scopeDecider: 'learned', trace: true}}) \
             YIELD traceId RETURN traceId"
        ),
    );
    run(
        &db,
        &format!(
            "CALL drevo.rag.context(\"{PHONE}\", {{trace: true}}) YIELD traceId RETURN traceId"
        ),
    );
    let mut rows = run(&db, "MATCH (t:ContextTrace) RETURN t.scope, t.decider").rows;
    rows.sort_by_key(|r| format!("{r:?}"));
    assert_eq!(
        rows,
        vec![
            vec![text("local"), Value::Null],
            vec![text("local"), text("learned")],
        ]
    );
}

// ── errors ───────────────────────────────────────────────────────────

const FIT: &str = "drevo.rag.fitScope";

#[test]
fn fit_refuses_too_few_examples_and_names_both_counts() {
    let _g = serial();
    let db = with_embedder();
    let message = invalid_call(
        &db,
        "CALL drevo.rag.fitScope([{query: 'an overview', scope: 'global'}, \
         {query: 'who is Dana', scope: 'local'}]) YIELD local RETURN local",
        FIT,
    );
    assert!(message.contains("1 local"), "{message}");
    assert!(message.contains("1 global"), "{message}");
    assert!(message.contains("minExamples"), "{message}");
    // Fewer examples are enough when the config says so.
    let fitted = fit_scope(
        &db,
        "[{query: 'an overview', scope: 'global'}, {query: 'who is Dana', scope: 'local'}], \
         {minExamples: 1}",
    );
    assert_eq!((fitted.local, fitted.global), (1, 1));
}

#[test]
fn fit_refuses_bad_arguments() {
    let _g = serial();
    let db = with_embedder();
    for (args, expected) in [
        (
            "'questions'",
            "examples must be a list of maps or null, got 'questions'",
        ),
        (
            "[{query: 'x', scope: 'auto'}]",
            "scope must be 'local' or 'global', got 'auto'",
        ),
        ("[{scope: 'local'}]", "query must be a string"),
        (
            "[{query: 'x', scope: 'local', extra: 1}]",
            "unknown key `extra`",
        ),
        (
            "null, {minExamples: 0}",
            "minExamples must be an integer ≥ 1, got 0",
        ),
        ("null, {color: 'red'}", "unknown config key `color`"),
    ] {
        let message = invalid_call(
            &db,
            &format!("CALL drevo.rag.fitScope({args}) YIELD local RETURN local"),
            FIT,
        );
        assert!(message.contains(expected), "{args}: {message}");
    }
}

#[test]
fn fit_needs_an_embedder() {
    let _g = serial();
    let db = NativeService::in_memory();
    tracker(&db);
    match try_run(
        &db,
        &format!(
            "CALL drevo.rag.fitScope({}) YIELD local RETURN local",
            examples()
        ),
    ) {
        Err(e) => assert!(e.to_string().contains("embedding"), "{e}"),
        Ok(r) => panic!("expected an error, got {:?}", r.rows),
    }
}

#[test]
fn the_decider_config_is_checked() {
    let _g = serial();
    let db = with_embedder();
    let message = invalid_call(
        &db,
        "CALL drevo.rag.context('x', {scope: 'auto', scopeDecider: 'magic'}) YIELD text RETURN text",
        "drevo.rag.context",
    );
    assert!(
        message.contains("scopeDecider must be 'rules' or 'learned', got 'magic'"),
        "{message}"
    );
}

// ── evaluation ───────────────────────────────────────────────────────

#[test]
fn evaluate_compares_the_rules_with_the_learned_decider() {
    let _g = serial();
    let db = with_embedder();
    fit_scope(&db, &examples());
    let rows = run(
        &db,
        &format!(
            "CALL drevo.rag.evaluate([{{query: \"{PHONE}\", expected: [{{name: 'Dana', label: 'Person'}}]}}], \
             {{strategies: ['rag', 'rag-global', 'rag-auto', 'rag-auto-learned']}}) \
             YIELD strategy, nodeIds RETURN strategy, nodeIds"
        ),
    )
    .rows;
    let strategies: Vec<Value> = rows.iter().map(|r| r[0].clone()).collect();
    assert_eq!(
        strategies,
        vec![
            text("rag"),
            text("rag-global"),
            text("rag-auto"),
            text("rag-auto-learned")
        ]
    );
    assert_ne!(rows[0][1], rows[1][1], "local and global differ: {rows:?}");
    // The rules answer this lookup from the community summaries; the
    // learned decider answers it from the nodes around Dana.
    assert_eq!(rows[2][1], rows[1][1], "{rows:?}");
    assert_eq!(rows[3][1], rows[0][1], "{rows:?}");
}

#[test]
fn the_auto_strategies_are_not_in_the_default_list() {
    let _g = serial();
    let db = with_embedder();
    fit_scope(&db, &examples());
    let rows = run(
        &db,
        &format!(
            "CALL drevo.rag.evaluate([{{query: \"{PHONE}\", expected: [{{name: 'Dana', label: 'Person'}}]}}]) \
             YIELD strategy RETURN strategy"
        ),
    )
    .rows;
    assert!(
        rows.iter().all(|r| !string(&r[0]).starts_with("rag-auto")),
        "{rows:?}"
    );
}
