//! A pair score learned from the graph's own reviewed pairs.
//!
//! - `CALL drevo.entity.fit(label, config) YIELD positives, negatives,
//!   accuracy, features, coefficients, intercept` fits a small classifier on
//!   the pairs a reviewer merged (an `:Alias` and the node it names) and
//!   rejected (`NOT_SAME_AS`), and stores it in the graph.
//! - `CALL drevo.entity.candidates(label, {scorer: 'learned'})` scores pairs
//!   with it; the default scorer stays the fixed weights.
//!
//! The fixture is a literature knowledge base after a first round of review:
//! the same writer written "first name, surname" and "surname, first name",
//! or with a typo, was merged, and relatives with one surname and different initials (the
//! poets Aleksandr and Vasily Pushkin, the brothers Chekhov) were told apart.

use std::collections::HashMap;

use drevo::cypher::executor::{Access, ExecError, ExecResult, Value};
use drevo::cypher::parser::parse;
use drevo::native_service::NativeService;

/// Reviewed as one writer: `(kept, merged into it)`; the last two with a
/// typo.
const SAME: [(&str, &str); 10] = [
    ("Фёдор Достоевский", "Достоевский Фёдор"),
    ("Антон Павлович Чехов", "Чехов Антон Павлович"),
    ("Leo Tolstoy", "Tolstoy Leo"),
    ("Николай Гоголь", "Гоголь Николай"),
    ("Анна Ахматова", "Ахматова Анна"),
    ("Иван Тургенев", "Тургенев Иван"),
    ("Александр Блок", "Блок Александр"),
    ("Осип Мандельштам", "Мандельштам Осип"),
    ("Владимир Маяковский", "Владимир Маяковскй"),
    ("Максим Горький", "Максим Горкий"),
];

/// Reviewed as two people.
const DIFFERENT: [(&str, &str); 6] = [
    ("А. С. Пушкин", "В. Л. Пушкин"),
    ("Л. Н. Толстой", "А. К. Толстой"),
    ("А. П. Чехов", "М. П. Чехов"),
    ("И. С. Тургенев", "Н. И. Тургенев"),
    ("Ф. М. Достоевский", "М. М. Достоевский"),
    ("Н. С. Гумилёв", "Л. Н. Гумилёв"),
];

/// Not reviewed yet, one writer each; the last with a typo.
const NEW_SAME: [(&str, &str); 4] = [
    ("Михаил Булгаков", "Булгаков Михаил"),
    ("Борис Пастернак", "Пастернак Борис"),
    ("Марина Цветаева", "Цветаева Марина"),
    ("Сергей Есенин", "Сергей Есенн"),
];

/// Not reviewed yet, two people each: the writer and a relative.
const NEW_DIFFERENT: [(&str, &str); 2] = [
    ("И. А. Бунин", "Ю. А. Бунин"),
    ("В. В. Набоков", "В. Д. Набоков"),
];

fn run(svc: &NativeService, q: &str) -> Result<ExecResult, ExecError> {
    svc.execute(&parse(q).expect("parse"), HashMap::new())
}

fn run_ok(svc: &NativeService, q: &str) -> ExecResult {
    run(svc, q).unwrap_or_else(|e| panic!("execute `{q}`: {e:?}"))
}

/// The `InvalidProcedureCall` message `q` fails with.
fn invalid_call(svc: &NativeService, q: &str) -> String {
    match run(svc, q) {
        Err(ExecError::InvalidProcedureCall { message, .. }) => message,
        other => panic!("`{q}`: expected InvalidProcedureCall, got {other:?}"),
    }
}

fn int(v: &Value) -> i64 {
    match v {
        Value::Integer(n) => *n,
        other => panic!("expected an integer, got {other:?}"),
    }
}

fn float(v: &Value) -> f64 {
    match v {
        Value::Float(f) => *f,
        other => panic!("expected a float, got {other:?}"),
    }
}

fn string(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        other => panic!("expected a string, got {other:?}"),
    }
}

fn list(v: &Value) -> &[Value] {
    match v {
        Value::List(items) => items,
        other => panic!("expected a list, got {other:?}"),
    }
}

fn remember(svc: &NativeService, name: &str) {
    run_ok(
        svc,
        &format!(
            "CALL drevo.memory.rememberEntity(null, '{name}', 'PERSON', null) \
             YIELD node RETURN node"
        ),
    );
}

fn merge(svc: &NativeService, keep: &str, drop: &str) {
    run_ok(
        svc,
        &format!(
            "MATCH (k:Entity {{name: '{keep}'}}), (d:Entity {{name: '{drop}'}}) \
             CALL drevo.entity.merge(k, [d]) YIELD merged RETURN merged"
        ),
    );
}

fn reject(svc: &NativeService, a: &str, b: &str) {
    run_ok(
        svc,
        &format!(
            "MATCH (x:Entity {{name: '{a}'}}), (y:Entity {{name: '{b}'}}) \
             CALL drevo.entity.reject(x, y) YIELD created RETURN created"
        ),
    );
}

/// The knowledge base after the first round of review.
fn reviewed() -> NativeService {
    let svc = NativeService::in_memory();
    for (keep, drop) in SAME {
        remember(&svc, keep);
        remember(&svc, drop);
        merge(&svc, keep, drop);
    }
    for (a, b) in DIFFERENT {
        remember(&svc, a);
        remember(&svc, b);
        reject(&svc, a, b);
    }
    svc
}

/// `[positives, negatives, accuracy, features, coefficients, intercept]`.
fn fit(svc: &NativeService, config: &str) -> Vec<Value> {
    let res = run_ok(
        svc,
        &format!(
            "CALL drevo.entity.fit('Entity', {config}) \
             YIELD positives, negatives, accuracy, features, coefficients, intercept \
             RETURN positives, negatives, accuracy, features, coefficients, intercept"
        ),
    );
    assert_eq!(res.rows.len(), 1, "{:?}", res.rows);
    res.rows[0].clone()
}

/// `(a.name, b.name, score, reasons)` of the candidates, as returned.
fn candidates(svc: &NativeService, config: &str) -> Vec<(String, String, f64, Vec<String>)> {
    run_ok(
        svc,
        &format!(
            "CALL drevo.entity.candidates('Entity', {config}) YIELD a, b, score, reasons \
             RETURN a.name, b.name, score, reasons"
        ),
    )
    .rows
    .iter()
    .map(|r| {
        (
            string(&r[0]),
            string(&r[1]),
            float(&r[2]),
            list(&r[3]).iter().map(string).collect(),
        )
    })
    .collect()
}

/// Whether the candidates offer the two names as a pair, either way round.
fn offered(found: &[(String, String, f64, Vec<String>)], pair: (&str, &str)) -> bool {
    found
        .iter()
        .any(|(a, b, ..)| (a == pair.0 && b == pair.1) || (a == pair.1 && b == pair.0))
}

// ----- fit -------------------------------------------------------------------------

#[test]
fn fit_counts_its_examples_and_separates_them() {
    let svc = reviewed();
    let row = fit(&svc, "{}");
    assert_eq!(int(&row[0]), 10, "positives");
    assert_eq!(int(&row[1]), 6, "negatives");
    assert_eq!(float(&row[2]), 1.0, "accuracy on its own examples");
    let features: Vec<String> = list(&row[3]).iter().map(string).collect();
    assert_eq!(
        features,
        [
            "name_score",
            "jaro_winkler",
            "shared_tokens",
            "length_ratio",
            "initials_conflict"
        ]
    );
    let coefficients: Vec<f64> = list(&row[4]).iter().map(float).collect();
    assert_eq!(coefficients.len(), features.len());
    assert!(
        coefficients.iter().all(|c| c.is_finite()),
        "{coefficients:?}"
    );
    // Differing initials speak against a pair in this graph.
    assert!(coefficients[4] < 0.0, "{coefficients:?}");
    assert!(float(&row[5]).is_finite());
}

#[test]
fn fit_stores_one_model_per_label() {
    let svc = reviewed();
    let first = fit(&svc, "{}");
    let stored = run_ok(
        &svc,
        "MATCH (m:EntityModel) \
         RETURN m.label, m.positives, m.negatives, m.coefficients, m.intercept, m.features, \
                m.fitted_at IS NOT NULL",
    );
    assert_eq!(stored.rows.len(), 1, "{:?}", stored.rows);
    let m = &stored.rows[0];
    assert_eq!(m[0], Value::String("Entity".into()));
    assert_eq!((&m[1], &m[2]), (&first[0], &first[1]));
    assert_eq!((&m[3], &m[4], &m[5]), (&first[4], &first[5], &first[3]));
    assert_eq!(m[6], Value::Bool(true));
    // One more review, one more fit: the same node holds the new model.
    remember(&svc, "Велимир Хлебников");
    remember(&svc, "Хлебников Велимир");
    merge(&svc, "Велимир Хлебников", "Хлебников Велимир");
    let second = fit(&svc, "{}");
    assert_eq!(int(&second[0]), 11);
    let again = run_ok(&svc, "MATCH (m:EntityModel) RETURN m.label, m.positives");
    assert_eq!(
        again.rows,
        vec![vec![Value::String("Entity".into()), Value::Integer(11)]]
    );
}

#[test]
fn the_same_examples_give_the_same_model() {
    let (first, second) = (reviewed(), reviewed());
    let a = fit(&first, "{}");
    assert_eq!(a, fit(&first, "{}"));
    assert_eq!(a, fit(&second, "{}"));
}

#[test]
fn fit_refuses_too_few_examples() {
    let svc = NativeService::in_memory();
    remember(&svc, "Анна Ахматова");
    remember(&svc, "Ахматова Анна");
    merge(&svc, "Анна Ахматова", "Ахматова Анна");
    assert_eq!(
        invalid_call(&svc, "CALL drevo.entity.fit('Entity')"),
        "label 'Entity' has 1 pair known to be the same thing (an :Alias left by \
         drevo.entity.merge) and 0 known not to be (NOT_SAME_AS, written by \
         drevo.entity.reject); a fit needs at least 5 of each (minExamples)"
    );
    assert_eq!(
        run_ok(&svc, "MATCH (m:EntityModel) RETURN count(m)").rows[0][0],
        Value::Integer(0)
    );
    // The reviewed set has 10 and 6.
    let svc = reviewed();
    assert!(
        invalid_call(&svc, "CALL drevo.entity.fit('Entity', {minExamples: 7})")
            .contains("10 pairs known to be the same thing")
    );
    fit(&svc, "{minExamples: 6}");
}

#[test]
fn fit_refuses_bad_arguments() {
    let svc = reviewed();
    assert_eq!(
        invalid_call(&svc, "CALL drevo.entity.fit(7)"),
        "label must be a string, got 7"
    );
    assert_eq!(
        invalid_call(&svc, "CALL drevo.entity.fit('Entity', {threshold: 0.5})"),
        "unknown config key `threshold`; expected nameProperty, normalise, minExamples"
    );
    assert_eq!(
        invalid_call(&svc, "CALL drevo.entity.fit('Entity', {minExamples: 0})"),
        "minExamples must be an integer ≥ 1, got 0"
    );
    assert_eq!(
        invalid_call(&svc, "CALL drevo.entity.fit('Entity', 'fast')"),
        "the config must be a map, got 'fast'"
    );
}

#[test]
fn fit_reads_only_pairs_of_its_label() {
    let svc = reviewed();
    // A reviewed pair of another label is no example for :Entity.
    run_ok(
        &svc,
        "CREATE (a:Publisher {name: 'Посев'}), (b:Publisher {name: 'Посевъ'}), \
                (a)-[:NOT_SAME_AS]->(b)",
    );
    let row = fit(&svc, "{}");
    assert_eq!((int(&row[0]), int(&row[1])), (10, 6));
}

#[test]
fn fit_is_refused_in_a_read_session() {
    let svc = reviewed();
    let q = parse("CALL drevo.entity.fit('Entity')").unwrap();
    match svc.execute_with_access(&q, HashMap::new(), None, Access::Read) {
        Err(ExecError::AccessMode { message }) => {
            assert!(message.contains("drevo.entity.fit"), "{message}");
        }
        other => panic!("expected an AccessMode refusal, got {other:?}"),
    }
}

// ----- candidates: scorer ----------------------------------------------------------

#[test]
fn the_learned_scorer_needs_a_fitted_model() {
    let svc = reviewed();
    assert_eq!(
        invalid_call(
            &svc,
            "CALL drevo.entity.candidates('Entity', {scorer: 'learned'})"
        ),
        "no model is fitted for label 'Entity'; call drevo.entity.fit('Entity') first"
    );
}

#[test]
fn the_default_scorer_is_the_fixed_weights_with_or_without_a_model() {
    let svc = reviewed();
    for (a, b) in NEW_SAME.iter().chain(&NEW_DIFFERENT) {
        remember(&svc, a);
        remember(&svc, b);
    }
    let config = "{blocking: 'token', threshold: 0.5}";
    let before = candidates(&svc, config);
    assert!(!before.is_empty());
    fit(&svc, "{}");
    assert_eq!(candidates(&svc, config), before);
    assert_eq!(
        candidates(
            &svc,
            "{blocking: 'token', threshold: 0.5, scorer: 'weights'}"
        ),
        before
    );
}

#[test]
fn the_learned_scorer_finds_more_true_pairs_and_fewer_false_ones() {
    let svc = reviewed();
    fit(&svc, "{}");
    for (a, b) in NEW_SAME.iter().chain(&NEW_DIFFERENT) {
        remember(&svc, a);
        remember(&svc, b);
    }
    let fixed = candidates(&svc, "{blocking: 'token'}");
    let learned = candidates(&svc, "{blocking: 'token', scorer: 'learned'}");
    let count = |found: &[(String, String, f64, Vec<String>)], pairs: &[(&str, &str)]| {
        pairs.iter().filter(|p| offered(found, **p)).count()
    };
    let (fixed_true, fixed_false) = (count(&fixed, &NEW_SAME), count(&fixed, &NEW_DIFFERENT));
    let (learned_true, learned_false) =
        (count(&learned, &NEW_SAME), count(&learned, &NEW_DIFFERENT));
    // The fixed formula reads the names letter by letter: a typo looks alike,
    // swapped words look unlike, and so do initials that differ in one letter.
    assert_eq!((fixed_true, fixed_false), (1, 2), "{fixed:?}");
    assert_eq!((learned_true, learned_false), (4, 0), "{learned:?}");
}

#[test]
fn learned_scores_are_probabilities_best_first() {
    let svc = reviewed();
    fit(&svc, "{}");
    for (a, b) in NEW_SAME {
        remember(&svc, a);
        remember(&svc, b);
    }
    let found = candidates(
        &svc,
        "{blocking: 'token', scorer: 'learned', threshold: 0.0}",
    );
    assert!(found.len() >= NEW_SAME.len(), "{found:?}");
    assert!(found.iter().all(|(_, _, s, _)| (0.0..=1.0).contains(s)));
    assert!(found.windows(2).all(|w| w[0].2 >= w[1].2), "{found:?}");
    // The default threshold of the learned scorer is one half.
    let default = candidates(&svc, "{blocking: 'token', scorer: 'learned'}");
    let above: Vec<_> = found.iter().filter(|(_, _, s, _)| *s >= 0.5).collect();
    assert_eq!(default.iter().collect::<Vec<_>>(), above);
}

#[test]
fn learned_reasons_name_the_features_that_moved_the_score() {
    let svc = reviewed();
    fit(&svc, "{}");
    remember(&svc, "Михаил Булгаков");
    remember(&svc, "Булгаков Михаил");
    let found = candidates(&svc, "{blocking: 'token', scorer: 'learned'}");
    let (_, _, _, reasons) = found
        .iter()
        .find(|(a, ..)| a == "Михаил Булгаков")
        .unwrap_or_else(|| panic!("the pair is offered: {found:?}"));
    // Every feature with what it added to the log-odds, the largest move
    // first, then the shared words.
    let (moves, shared) = reasons.split_at(5);
    let mut names: Vec<&str> = moves
        .iter()
        .map(|r| r.split(':').next().unwrap_or_default())
        .collect();
    let sizes: Vec<f64> = moves
        .iter()
        .map(|r| {
            let value = r.split(':').nth(1).unwrap_or_default();
            assert!(value.starts_with('+') || value.starts_with('-'), "{r}");
            value
                .parse::<f64>()
                .unwrap_or_else(|e| panic!("{r}: {e}"))
                .abs()
        })
        .collect();
    assert!(sizes.windows(2).all(|w| w[0] >= w[1]), "{reasons:?}");
    names.sort_unstable();
    assert_eq!(
        names,
        [
            "initials_conflict",
            "jaro_winkler",
            "length_ratio",
            "name_score",
            "shared_tokens"
        ]
    );
    assert_eq!(shared, ["shared_token:булгаков", "shared_token:михаил"]);
}

#[test]
fn the_scorer_option_is_checked() {
    let svc = reviewed();
    fit(&svc, "{}");
    assert_eq!(
        invalid_call(
            &svc,
            "CALL drevo.entity.candidates('Entity', {scorer: 'neural'})"
        ),
        "scorer must be 'weights' or 'learned', got 'neural'"
    );
    assert_eq!(
        invalid_call(
            &svc,
            "CALL drevo.entity.candidates('Entity', {scorer: 'learned', nameWeight: 0.7})"
        ),
        "nameWeight and vectorWeight belong to scorer 'weights'; the learned scorer has \
         its own coefficients"
    );
}

#[test]
fn a_model_of_other_features_is_refused() {
    let svc = reviewed();
    fit(&svc, "{}");
    run_ok(
        &svc,
        "MATCH (m:EntityModel) SET m.features = ['name_score'], m.coefficients = [1.0]",
    );
    assert_eq!(
        invalid_call(
            &svc,
            "CALL drevo.entity.candidates('Entity', {scorer: 'learned'})"
        ),
        "the model of label 'Entity' has other features than this version reads; call \
         drevo.entity.fit('Entity') again"
    );
}

#[test]
fn a_rejected_pair_stays_out_under_the_learned_scorer() {
    let svc = reviewed();
    fit(&svc, "{}");
    let found = candidates(
        &svc,
        "{blocking: 'none', scorer: 'learned', threshold: 0.0}",
    );
    for pair in DIFFERENT {
        assert!(!offered(&found, pair), "{pair:?}: {found:?}");
    }
}
