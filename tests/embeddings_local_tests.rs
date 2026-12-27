//! The built-in CPU text embedder (issue #901, feature `embeddings-local`)
//! with no upstream configured: auto-embed on write, `drevo.semantic.query`,
//! the vector leg of `drevo.search.hybrid`, `drevo.semantic.info` and
//! `POST /v1/embeddings`.
//!
//! The first tests use a tiny BERT with random weights written by
//! [`write_tiny_model`]: they prove the wiring, not relevance. The last ones
//! read a real model from `DREVO_TEST_EMBEDDINGS_MODEL_DIR` (for example
//! `intfloat/multilingual-e5-small` with the prefix `query: `, or
//! `cointegrated/rubert-tiny2`) and are ignored unless run with `--ignored`.

#![cfg(all(feature = "embeddings-local", feature = "http"))]

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use drevo::cypher::executor::{ExecResult, Value};
use drevo::cypher::parser::parse;
use drevo::embeddings::local::{write_tiny_model, LocalEmbedder};
use drevo::embeddings::{EmbeddingBackend, TextEmbedder};
use drevo::native_api::{build_native_router, NativeApiState};
use drevo::native_service::NativeService;
use http_body_util::BodyExt;
use serde_json::{json, Value as JsonValue};
use tower::ServiceExt;

fn run(db: &NativeService, source: &str) -> ExecResult {
    let q = parse(source).unwrap_or_else(|e| panic!("parse `{source}`: {e}"));
    db.execute(&q, HashMap::new())
        .unwrap_or_else(|e| panic!("`{source}`: {e}"))
}

fn tiny_model(name: &str) -> PathBuf {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!("embed-{name}"));
    let _ = std::fs::remove_dir_all(&dir);
    write_tiny_model(&dir, "mean").unwrap();
    dir
}

/// A bug tracker with the built-in embedder and an auto-embedded `summary`.
fn tracker(name: &str) -> NativeService {
    let db = NativeService::in_memory();
    let embedder = LocalEmbedder::load(&tiny_model(name), None).unwrap();
    assert!(db.set_embedder(Arc::new(embedder)));
    run(
        &db,
        "CALL drevo.semantic.register('Ticket', 'summary', 'embedding', 'auto')",
    );
    run(
        &db,
        "CREATE (:Ticket {title: 'login timeout', summary: 'login times out after the deploy'}), \
                (:Ticket {title: 'billing export', summary: 'the invoice export is empty'}), \
                (:Ticket {title: 'session cache', summary: 'session cache is cleared on restart'})",
    );
    db
}

#[test]
fn a_write_is_embedded_with_no_upstream() {
    let db = tracker("autoembed");
    let rows = run(
        &db,
        "MATCH (t:Ticket) RETURN t.title, size(t.embedding) ORDER BY t.title",
    )
    .rows;
    assert_eq!(rows.len(), 3);
    for row in rows {
        assert_eq!(row[1], Value::Integer(16), "{row:?}");
    }
}

#[test]
fn a_semantic_query_finds_the_embedded_tickets() {
    let db = tracker("query");
    let rows = run(
        &db,
        "CALL drevo.semantic.query('Ticket', 'embedding', 'login times out after the deploy', 3) \
         YIELD node, score RETURN node.title, score ORDER BY score DESC",
    )
    .rows;
    assert_eq!(rows.len(), 3);
    assert_eq!(
        rows[0][0],
        Value::String("login timeout".into()),
        "the same text is the nearest: {rows:?}"
    );
}

#[test]
fn a_hybrid_search_has_a_vector_leg() {
    let db = tracker("hybrid");
    let rows = run(
        &db,
        "CALL drevo.search.hybrid('session cache', 'Ticket', 'embedding', 3) \
         YIELD node, vectorRank, mode RETURN node.title, vectorRank, mode",
    )
    .rows;
    assert_eq!(rows.len(), 3);
    assert!(
        rows.iter().all(|r| matches!(r[1], Value::Integer(_))),
        "every ticket has a vector rank: {rows:?}"
    );
    assert_eq!(rows[0][2], Value::String("hybrid".into()));
}

#[test]
fn semantic_info_names_the_local_backend() {
    let db = tracker("info");
    let rows = run(
        &db,
        "CALL drevo.semantic.info() YIELD embedder_present, model, dimension, upstream, backend \
         RETURN embedder_present, model, dimension, upstream, backend",
    )
    .rows;
    assert_eq!(rows[0][0], Value::Bool(true));
    assert_eq!(rows[0][1], Value::String("embed-info".into()));
    assert_eq!(rows[0][2], Value::Integer(16));
    assert_eq!(rows[0][3], Value::Null);
    assert_eq!(rows[0][4], Value::String("local".into()));
}

#[test]
fn reindex_embeds_what_was_written_before_the_target() {
    let db = NativeService::in_memory();
    let embedder = LocalEmbedder::load(&tiny_model("reindex"), None).unwrap();
    assert!(db.set_embedder(Arc::new(embedder)));
    for i in 0..40 {
        run(
            &db,
            &format!("CREATE (:Note {{title: 'n{i}', text: 'thought record number {i}'}})"),
        );
    }
    run(
        &db,
        "CALL drevo.semantic.register('Note', 'text', 'embedding', 'auto')",
    );
    let rows = run(
        &db,
        "CALL drevo.semantic.reindex('Note', 'embedding', 25) \
         YIELD embedded, remaining RETURN embedded, remaining",
    )
    .rows;
    assert_eq!(rows[0], vec![Value::Integer(25), Value::Integer(15)]);
    let rows = run(
        &db,
        "MATCH (n:Note) WHERE n.embedding IS NOT NULL RETURN count(n)",
    )
    .rows;
    assert_eq!(rows[0][0], Value::Integer(25));
}

async fn post_embeddings(app: &axum::Router, body: JsonValue) -> (StatusCode, JsonValue) {
    let req = Request::builder()
        .method("POST")
        .uri("/v1/embeddings")
        .header("content-type", "application/json")
        .body(Body::from(serde_json::to_vec(&body).unwrap()))
        .unwrap();
    let response = app.clone().oneshot(req).await.unwrap();
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (status, serde_json::from_slice(&bytes).unwrap())
}

fn local_app(name: &str) -> axum::Router {
    let embedder = Arc::new(LocalEmbedder::load(&tiny_model(name), None).unwrap());
    let state = NativeApiState::new(Arc::new(NativeService::in_memory()))
        .with_embeddings_backend(EmbeddingBackend::Local(embedder));
    build_native_router(state)
}

#[tokio::test]
async fn the_endpoint_answers_in_the_openai_shape() {
    let app = local_app("endpoint");
    let (status, body) = post_embeddings(
        &app,
        json!({"input": ["login timeout", "billing export"], "model": "anything"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["object"], "list");
    assert_eq!(
        body["model"], "embed-endpoint",
        "a request cannot pick the model"
    );
    let data = body["data"].as_array().unwrap();
    assert_eq!(data.len(), 2);
    for (i, item) in data.iter().enumerate() {
        assert_eq!(item["object"], "embedding");
        assert_eq!(item["index"], i);
        assert_eq!(item["embedding"].as_array().unwrap().len(), 16);
    }
}

#[tokio::test]
async fn the_endpoint_gives_a_single_input_one_vector() {
    let app = local_app("single");
    let (status, body) = post_embeddings(&app, json!({"input": "session cache"})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"].as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn the_endpoint_refuses_an_empty_input() {
    let app = local_app("empty");
    let (status, _) = post_embeddings(&app, json!({"input": []})).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

/// The real model named by `DREVO_TEST_EMBEDDINGS_MODEL_DIR`, with the
/// prefix in `DREVO_TEST_EMBEDDINGS_PREFIX` when set.
fn real_model() -> LocalEmbedder {
    let dir = std::env::var("DREVO_TEST_EMBEDDINGS_MODEL_DIR")
        .expect("set DREVO_TEST_EMBEDDINGS_MODEL_DIR to a sentence-embedding model directory");
    let prefix = std::env::var("DREVO_TEST_EMBEDDINGS_PREFIX").ok();
    LocalEmbedder::load(std::path::Path::new(&dir), prefix.as_deref()).unwrap()
}

fn cosine(a: &[f32], b: &[f32]) -> f32 {
    a.iter().zip(b).map(|(x, y)| x * y).sum()
}

#[test]
#[ignore = "needs a real model in DREVO_TEST_EMBEDDINGS_MODEL_DIR"]
fn a_real_model_puts_the_paraphrase_nearest_in_english() {
    let model = real_model();
    let v = model
        .embed_batch(&[
            "how do I reset my password",
            "To reset your password, open Settings and choose Security.",
            "The office is closed on public holidays.",
        ])
        .unwrap();
    assert!(cosine(&v[0], &v[1]) > cosine(&v[0], &v[2]));
}

#[test]
#[ignore = "needs a real model in DREVO_TEST_EMBEDDINGS_MODEL_DIR"]
fn a_real_model_puts_the_paraphrase_nearest_in_russian() {
    let model = real_model();
    let v = model
        .embed_batch(&[
            "почему падает вход после релиза",
            "После релиза вход падает из-за очистки кэша сессий.",
            "Отчёт о продажах за третий квартал.",
        ])
        .unwrap();
    assert!(cosine(&v[0], &v[1]) > cosine(&v[0], &v[2]));
}

// ── The server: DREVO_EMBEDDINGS_LOCAL_DIR / _BACKEND at startup ──────────

/// A fresh data directory; `upstream` stores an embeddings upstream in it,
/// as the Web UI would.
fn data_dir(name: &str, upstream: bool) -> PathBuf {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!("embed-data-{name}"));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    if upstream {
        std::fs::write(
            dir.join("embeddings_config.json"),
            r#"{"upstream": "http://127.0.0.1:9/v1/embeddings", "api_key": null, "model": "m"}"#,
        )
        .unwrap();
    }
    dir
}

fn server_config(data: &std::path::Path, env: &[(&str, String)]) -> drevo::server::Config {
    let data = data.to_string_lossy().to_string();
    let env: HashMap<String, String> = env
        .iter()
        .map(|(k, v)| ((*k).to_string(), v.clone()))
        .collect();
    let mut cfg = drevo::server::Config::from_env(move |k| match k {
        "DREVO_HOST" => Some("127.0.0.1".to_string()),
        "DREVO_DATA_DIR" => Some(data.clone()),
        other => env.get(other).cloned(),
    })
    .unwrap();
    cfg.port = 0;
    cfg
}

/// Start the server; the address it listens on, or the startup error.
async fn start(cfg: drevo::server::Config) -> Result<std::net::SocketAddr, String> {
    let (listening, announced) = tokio::sync::oneshot::channel();
    let server = tokio::spawn(drevo::server::run_announcing(cfg, listening));
    match tokio::time::timeout(std::time::Duration::from_secs(60), announced).await {
        Ok(Ok(addresses)) => Ok(addresses.http),
        _ => match server.await {
            Ok(Err(e)) => Err(e.to_string()),
            other => panic!("the server neither started nor failed: {other:?}"),
        },
    }
}

/// POST `body` to `/v1/embeddings` at `addr` over plain HTTP/1.1.
async fn post_to(addr: std::net::SocketAddr, body: &str) -> (u16, JsonValue) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
    let request = format!(
        "POST /v1/embeddings HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/json\r\n\
         Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).await.unwrap();
    let status = response[9..12].parse().unwrap();
    let json = response.split("\r\n\r\n").nth(1).unwrap_or("null");
    (
        status,
        serde_json::from_str(json).unwrap_or(JsonValue::Null),
    )
}

#[tokio::test(flavor = "multi_thread")]
async fn the_server_serves_the_local_model_when_it_is_chosen() {
    let model = tiny_model("server");
    let data = data_dir("chosen", true);
    let cfg = server_config(
        &data,
        &[
            ("DREVO_EMBEDDINGS_LOCAL_DIR", model.display().to_string()),
            ("DREVO_EMBEDDINGS_BACKEND", "local".to_string()),
        ],
    );
    let addr = start(cfg).await.expect("the server starts");
    let (status, body) = post_to(addr, r#"{"input": ["login timeout"]}"#).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["model"], "embed-server");
    assert_eq!(body["data"][0]["embedding"].as_array().unwrap().len(), 16);
}

#[tokio::test(flavor = "multi_thread")]
async fn the_server_refuses_two_backends_without_a_choice() {
    let model = tiny_model("both");
    let data = data_dir("both", true);
    let cfg = server_config(
        &data,
        &[("DREVO_EMBEDDINGS_LOCAL_DIR", model.display().to_string())],
    );
    let message = start(cfg).await.expect_err("two backends, no choice");
    assert!(message.contains("DREVO_EMBEDDINGS_BACKEND"), "{message}");
}

#[tokio::test(flavor = "multi_thread")]
async fn the_server_names_a_broken_model_directory() {
    let data = data_dir("broken", false);
    let missing = data.join("no-model-here");
    let cfg = server_config(
        &data,
        &[("DREVO_EMBEDDINGS_LOCAL_DIR", missing.display().to_string())],
    );
    let message = start(cfg).await.expect_err("no model in the directory");
    assert!(message.contains("DREVO_EMBEDDINGS_LOCAL_DIR"), "{message}");
    assert!(message.contains("config.json"), "{message}");
}
