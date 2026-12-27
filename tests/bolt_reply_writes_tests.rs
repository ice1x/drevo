//! A Bolt reply leaves the server in one piece and at once (issue #1028):
//! sent in small pieces, the kernel holds back all but the first until the
//! client acknowledges it, which a Linux client delays by 40 ms.

#![cfg(all(not(target_arch = "wasm32"), feature = "http"))]

use std::collections::BTreeMap;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};

use drevo::bolt::chunked::write_message;
use drevo::bolt::handshake::{BoltVersion, MAGIC_PREAMBLE};
use drevo::bolt::listener::{
    accept_and_run_session_durable, accept_handshake, run_session_on_durable,
};
use drevo::bolt::packstream::{encode, Value};
use drevo::bolt::session::{GOODBYE, HELLO, PULL, RESET, RUN};
use drevo::native_service::NativeService;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};
use tokio::net::{TcpListener, TcpStream};

/// A client that has sent all of `input`; `writes` keeps the size of every
/// write the server makes.
struct Client {
    input: std::io::Cursor<Vec<u8>>,
    writes: Arc<Mutex<Vec<usize>>>,
}

impl AsyncRead for Client {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.input).poll_read(cx, buf)
    }
}

impl AsyncWrite for Client {
    fn poll_write(
        self: Pin<&mut Self>,
        _: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        self.writes.lock().unwrap().push(buf.len());
        Poll::Ready(Ok(buf.len()))
    }
    fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Poll::Ready(Ok(()))
    }
    fn poll_shutdown(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Poll::Ready(Ok(()))
    }
}

fn message(tag: u8, fields: Vec<Value>) -> Vec<u8> {
    let mut payload = Vec::new();
    encode(&Value::Structure { tag, fields }, &mut payload).unwrap();
    let mut framed = Vec::new();
    write_message(&payload, &mut framed).unwrap();
    framed
}

fn map(entries: &[(&str, Value)]) -> Value {
    Value::Dictionary(
        entries
            .iter()
            .map(|(k, v)| (k.to_string(), v.clone()))
            .collect::<BTreeMap<_, _>>(),
    )
}

/// The sizes of the server's writes in a session where the client logs in,
/// runs `query`, pulls everything, resets and leaves.
async fn writes_of(query: &str) -> Vec<usize> {
    let mut input = message(
        HELLO,
        vec![map(&[
            ("user_agent", Value::String("test/1".into())),
            ("scheme", Value::String("none".into())),
        ])],
    );
    input.extend(message(
        RUN,
        vec![Value::String(query.into()), map(&[]), map(&[])],
    ));
    input.extend(message(PULL, vec![map(&[("n", Value::Integer(-1))])]));
    input.extend(message(RESET, vec![]));
    input.extend(message(GOODBYE, vec![]));
    let writes = Arc::new(Mutex::new(Vec::new()));
    let mut client = Client {
        input: std::io::Cursor::new(input),
        writes: Arc::clone(&writes),
    };
    let service = Arc::new(NativeService::in_memory());
    run_session_on_durable(&mut client, &service, BoltVersion { major: 4, minor: 4 })
        .await
        .unwrap();
    let sizes = writes.lock().unwrap().clone();
    sizes
}

/// The replies to one message are one write: HELLO, RUN, PULL (its record
/// and its summary together) and RESET.
#[tokio::test]
async fn the_replies_to_a_message_are_one_write() {
    let writes = writes_of("RETURN 1 AS x").await;
    assert_eq!(writes.len(), 4, "{writes:?}");
}

/// A large result is not gathered whole before it is sent.
#[tokio::test]
async fn a_large_result_is_sent_in_large_pieces() {
    let writes = writes_of("UNWIND range(1, 20000) AS i RETURN 'stop number ' + i").await;
    let total: usize = writes.iter().sum();
    assert!(total > 400_000, "{total} bytes");
    assert!(writes.len() < 20, "{} writes", writes.len());
    let largest = writes.iter().max().unwrap();
    assert!(*largest < 200_000, "{largest} bytes in one write");
}

/// The kernel does not hold a reply back to fill a packet.
#[tokio::test]
async fn an_accepted_socket_sends_without_delay() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut client = TcpStream::connect(listener.local_addr().unwrap())
        .await
        .unwrap();
    let (socket, _) = listener.accept().await.unwrap();
    assert!(!socket.nodelay().unwrap());
    client.write_all(&MAGIC_PREAMBLE).await.unwrap();
    client.write_all(&[0, 0, 4, 4]).await.unwrap();
    client.write_all(&[0; 12]).await.unwrap();
    let accepted = accept_handshake(socket).await.unwrap();
    assert!(accepted.socket.nodelay().unwrap());
}

/// Over a real socket a small exchange does not wait for the client's
/// delayed acknowledgement: 40 ms per reply on Linux before.
#[tokio::test]
async fn a_small_exchange_takes_no_delayed_acknowledgement() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let at = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let (socket, _) = listener.accept().await.unwrap();
        let service = Arc::new(NativeService::in_memory());
        let _ = accept_and_run_session_durable(socket, &service).await;
    });
    let mut client = TcpStream::connect(at).await.unwrap();
    client.set_nodelay(true).unwrap();
    let mut hello = MAGIC_PREAMBLE.to_vec();
    hello.extend([0, 0, 4, 4]);
    hello.extend([0; 12]);
    hello.extend(message(
        HELLO,
        vec![map(&[
            ("user_agent", Value::String("test/1".into())),
            ("scheme", Value::String("none".into())),
        ])],
    ));
    client.write_all(&hello).await.unwrap();
    let mut version = [0; 4];
    client.read_exact(&mut version).await.unwrap();
    read_reply(&mut client).await;

    let mut took = Vec::new();
    for _ in 0..41 {
        let start = std::time::Instant::now();
        client.write_all(&message(RESET, vec![])).await.unwrap();
        read_reply(&mut client).await;
        took.push(start.elapsed());
    }
    took.sort();
    assert!(took[20] < std::time::Duration::from_millis(30), "{took:?}");
}

/// Read one reply whose payload fits one chunk, with its terminator.
async fn read_reply(client: &mut TcpStream) {
    let len = client.read_u16().await.unwrap();
    let mut rest = vec![0; usize::from(len) + 2];
    client.read_exact(&mut rest).await.unwrap();
}
