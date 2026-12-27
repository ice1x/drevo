//! The local cross-encoder reranker (issue #900, feature `rerank-local`)
//! behind `drevo.search.hybrid` with `rerank: true`.
//!
//! The first tests use a tiny model with random weights written by
//! [`write_tiny_model`]: it proves the wiring, not relevance. The last ones
//! read a real model from `DREVO_TEST_RERANK_MODEL_DIR` (for example
//! `cross-encoder/mmarco-mMiniLMv2-L12-H384-v1`) and are ignored unless run
//! by name with `--ignored`.

#![cfg(all(feature = "rerank-local", feature = "http"))]

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use drevo::cypher::executor::{ExecResult, Value};
use drevo::cypher::parser::parse;
use drevo::native_service::NativeService;
use drevo::rerank::local::{write_tiny_model, CrossEncoder};
use drevo::rerank::Reranker;

fn run(db: &NativeService, source: &str) -> ExecResult {
    let q = parse(source).unwrap_or_else(|e| panic!("parse `{source}`: {e}"));
    db.execute(&q, HashMap::new())
        .unwrap_or_else(|e| panic!("`{source}`: {e}"))
}

fn tiny_model(name: &str) -> PathBuf {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!("rerank-{name}"));
    let _ = std::fs::remove_dir_all(&dir);
    write_tiny_model(&dir).unwrap();
    dir
}

/// A story editor's chapters: four mention the lighthouse.
fn chapters(db: &NativeService) {
    run(
        db,
        "CREATE (:Chapter {title: 'the lighthouse keeper', body: 'Mira climbs the stairs'}), \
                (:Chapter {title: 'storm at the lighthouse', body: 'the lamp goes dark'}), \
                (:Chapter {title: 'letters from the lighthouse', body: 'a ship is late'}), \
                (:Chapter {title: 'the lighthouse sold', body: 'the town votes'}), \
                (:Chapter {title: 'harvest', body: 'apples in the cellar'})",
    );
}

#[test]
fn a_tiny_model_reorders_a_hybrid_search_by_its_scores() {
    let db = NativeService::in_memory();
    let encoder = CrossEncoder::load(&tiny_model("search")).unwrap();
    assert!(db.set_reranker(Arc::new(encoder)));
    chapters(&db);
    let rows = run(
        &db,
        "CALL drevo.search.hybrid('lighthouse', 'Chapter', 'embedding', 4, {rerank: true}) \
         YIELD node, rerankScore RETURN node.title, rerankScore",
    )
    .rows;
    assert_eq!(rows.len(), 4);
    let scores: Vec<f64> = rows
        .iter()
        .map(|r| match r[1] {
            Value::Float(f) => f,
            ref other => panic!("rerankScore {other:?}"),
        })
        .collect();
    assert!(
        scores.windows(2).all(|w| w[0] >= w[1]),
        "rows are ordered by the model's scores: {scores:?}"
    );
}

#[test]
fn the_model_is_named_after_its_directory() {
    let dir = tiny_model("named");
    let encoder = CrossEncoder::load(&dir).unwrap();
    assert_eq!(encoder.model().as_deref(), Some("rerank-named"));
}

/// The real model named by `DREVO_TEST_RERANK_MODEL_DIR`.
fn real_model() -> CrossEncoder {
    let dir = std::env::var("DREVO_TEST_RERANK_MODEL_DIR")
        .expect("set DREVO_TEST_RERANK_MODEL_DIR to a cross-encoder directory");
    CrossEncoder::load(Path::new(&dir)).unwrap()
}

#[test]
#[ignore = "needs a real model in DREVO_TEST_RERANK_MODEL_DIR"]
fn a_real_model_puts_the_answer_first_in_english() {
    let encoder = real_model();
    let scores = encoder
        .rerank(
            "how do I reset my password",
            &[
                "The office is closed on public holidays.",
                "To reset your password, open Settings, choose Security and press Reset.",
                "Passwords must be at least twelve characters long.",
            ],
        )
        .unwrap();
    assert!(scores[1] > scores[0] && scores[1] > scores[2], "{scores:?}");
}

#[test]
#[ignore = "needs a real model in DREVO_TEST_RERANK_MODEL_DIR"]
fn a_real_model_puts_the_answer_first_in_russian() {
    let encoder = real_model();
    let scores = encoder
        .rerank(
            "почему падает вход после релиза",
            &[
                "Отчёт о продажах за третий квартал.",
                "После релиза вход падает из-за очистки кэша сессий.",
                "Вход в здание по пропускам.",
            ],
        )
        .unwrap();
    assert!(scores[1] > scores[0] && scores[1] > scores[2], "{scores:?}");
}
