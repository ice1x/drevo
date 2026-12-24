//! Liveness while a heavy HTTP route runs.
//!
//! `/cypher` runs its statement off the async workers (#547), but routes that
//! export, import or traverse the whole graph ran their synchronous work
//! straight on a tokio worker. A few full-graph exports in flight parked every
//! worker of a two-worker runtime, and `GET /health` stopped answering until
//! they finished.
//!
//! The test keeps more exports in flight than there are workers and requires
//! `/health` to answer while they still run; every export must finish after
//! the health reply, otherwise the check would be vacuous.

#![cfg(feature = "http")]

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use drevo::native_api::{build_native_router, NativeApiState};
use drevo::native_service::NativeService;

/// One HTTP/1.1 request; returns the status code (0 if unparsable).
fn http(addr: SocketAddr, method: &str, path: &str, body: &str, timeout: Duration) -> u16 {
    let mut stream = TcpStream::connect(addr).expect("connect");
    stream.set_read_timeout(Some(timeout)).expect("timeout");
    let req = format!(
        "{method} {path} HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\n\
         Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(req.as_bytes()).expect("write");
    let mut buf = Vec::new();
    if stream.read_to_end(&mut buf).is_err() {
        return 0;
    }
    std::str::from_utf8(&buf)
        .ok()
        .and_then(|s| s.split_whitespace().nth(1))
        .and_then(|c| c.parse().ok())
        .unwrap_or(0)
}

fn start_server(workers: usize) -> (tokio::runtime::Runtime, SocketAddr) {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(workers)
        .enable_all()
        .build()
        .expect("runtime");
    let router = build_native_router(NativeApiState::new(Arc::new(NativeService::in_memory())));
    let listener = rt
        .block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))
        .expect("bind");
    let addr = listener.local_addr().expect("addr");
    rt.spawn(async move {
        let _ = axum::serve(listener, router).await;
    });
    (rt, addr)
}

/// GET `path`; returns the status code and the moment the reply ended.
fn get(addr: SocketAddr, path: &str) -> (u16, Instant) {
    let code = http(addr, "GET", path, "", Duration::from_secs(300));
    (code, Instant::now())
}

#[test]
fn health_answers_while_more_exports_than_workers_run() {
    let (_rt, addr) = start_server(2);
    let quick = Duration::from_secs(5);
    assert_eq!(http(addr, "GET", "/health", "", quick), 200, "server up");

    // Grow the graph until one export takes well over the health budget, so
    // "still running" below is meaningful on any machine.
    let mut total = 0;
    loop {
        let add = 20_000;
        let body = format!(
            r#"{{"query": "UNWIND range({total}, {}) AS i CREATE (:Doc {{title: 'doc ' + toString(i), body: 'a page of text about release ' + toString(i), n: i}})"}}"#,
            total + add - 1
        );
        assert_eq!(
            http(addr, "POST", "/cypher", &body, Duration::from_secs(300)),
            200
        );
        total += add;
        let t = Instant::now();
        assert_eq!(get(addr, "/export/graphml").0, 200);
        if t.elapsed() >= Duration::from_millis(1500) || total >= 400_000 {
            break;
        }
    }

    let exports: Vec<_> = (0..4)
        .map(|_| thread::spawn(move || get(addr, "/export/graphml")))
        .collect();
    thread::sleep(Duration::from_millis(200)); // let them occupy the server

    let asked = Instant::now();
    let health = http(addr, "GET", "/health", "", quick);
    let answered = Instant::now();
    assert_eq!(health, 200, "/health must answer while exports run");
    assert!(
        answered - asked < Duration::from_secs(1),
        "/health took {:?} behind {total}-node exports",
        answered - asked
    );
    for handle in exports {
        let (code, done) = handle.join().expect("export thread");
        assert_eq!(code, 200, "export completes normally");
        assert!(
            done > answered,
            "an export finished before /health answered - the check was vacuous"
        );
    }
}
