//! Async TCP listener - accepts Bolt connections, performs the
//! handshake, then drives the session loop.
//!
//! Gated behind the `http` Cargo feature because that's what already
//! pulls in `tokio`. [`crate::bolt::listener::accept_handshake`] runs
//! the 20-byte exchange and returns the still-open socket so callers
//! can layer their own protocol on top;
//! [`crate::bolt::listener::accept_and_run_session_durable`] (task `00071`)
//! bundles handshake + session loop in one call so a `tokio::spawn`-
//! per-connection server is a one-liner.
//!
//! ## What's intentionally minimal
//!
//! * Authentication is opt-in (task `00074`): the entry points here accept
//!   any connection; credential enforcement is provided by the
//!   `with_auth_durable` session constructors in [`crate::bolt::session`],
//!   which bind a [`crate::bolt::auth::Authenticator`] on every `HELLO`.
//! * No back-pressure / connection limit - added when MVCC concurrency
//!   work (`00080`+) gives us a meaningful budget to enforce.
//!
//! TLS lands as task `00073` in the sibling `crate::bolt::tls`
//! module (feature `bolt-tls`; link not generated under default
//! features so this rustdoc compiles either way). It is layered on
//! top of the generic
//! [`crate::bolt::listener::accept_handshake_on`] /
//! [`crate::bolt::listener::run_session_on_durable`] entry points exposed
//! here - those work over *any* `AsyncRead + AsyncWrite + Unpin`
//! stream, not just [`tokio::net::TcpStream`], so the only TLS-aware
//! code path is the wrapper that calls `tokio_rustls::TlsAcceptor`
//! before invoking the same handshake + session loop.

use std::io;

use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;

use super::error::{BoltError, BoltResult};
use super::handshake::{parse_client_handshake, BoltVersion, HANDSHAKE_LEN};
use super::packstream::{decode, encode};
use super::session::{decode_client, encode_server, ServerMessage, Session, State};

/// Result of a completed Bolt handshake.
#[derive(Debug)]
pub struct AcceptedConnection {
    /// The socket, returned to the caller so it can drive a session
    /// loop on top of [`super::chunked`]. Already past the 20-byte
    /// handshake and the 4-byte server reply.
    pub socket: TcpStream,
    /// The selected version, or `None` if no proposal was supported.
    /// When `None`, the connection has had `00 00 00 00` written to
    /// it and the caller should close it.
    pub negotiated: Option<BoltVersion>,
}

/// Generic counterpart of [`AcceptedConnection`] returned by
/// [`accept_handshake_on`]. Exists so the TLS module (task `00073`)
/// can drive the same handshake over a `tokio_rustls::server::TlsStream`
/// without paying for a separate code path. The `S` type parameter is
/// whatever async stream the caller passed in - most commonly
/// [`tokio::net::TcpStream`] (the back-compat alias [`AcceptedConnection`]
/// remains) or a TLS-wrapped variant.
#[derive(Debug)]
pub struct AcceptedConnectionOn<S> {
    /// The stream, returned past the handshake + server reply.
    pub stream: S,
    /// Negotiated version, or `None` if no client proposal was
    /// supported (reply `00 00 00 00` was written; caller closes).
    pub negotiated: Option<BoltVersion>,
}

/// Read the 20-byte client handshake from `socket`, choose a version,
/// and write the 4-byte server reply.
///
/// Thin wrapper over [`accept_handshake_on`] preserved for callers
/// that work with [`tokio::net::TcpStream`] directly. New code that
/// needs to support both plain TCP and TLS should call
/// [`accept_handshake_on`] instead.
///
/// On success returns the still-open socket plus the chosen version
/// (or `None` if no proposal was supported - in that case the server
/// reply was `0x00 0x00 0x00 0x00` and the caller is expected to
/// close the socket).
///
/// # Errors
///
/// * [`super::error::BoltError::InvalidMagic`] - bad preamble.
/// * [`super::error::BoltError::Io`] - socket read or write failure.
pub async fn accept_handshake(socket: TcpStream) -> BoltResult<AcceptedConnection> {
    send_without_delay(&socket);
    let accepted = accept_handshake_on(socket).await?;
    Ok(AcceptedConnection {
        socket: accepted.stream,
        negotiated: accepted.negotiated,
    })
}

/// Turn Nagle's algorithm off on an accepted socket: a reply goes out at
/// once, also while the client has yet to acknowledge the one before it,
/// which a Linux client delays by 40 ms.
pub(crate) fn send_without_delay(socket: &TcpStream) {
    if let Err(error) = socket.set_nodelay(true) {
        // The peer may be gone already; the session finds out by itself.
        tracing::debug!(target: "drevo::bolt", %error, "cannot set TCP_NODELAY");
    }
}

/// Same as [`accept_handshake`] but generic over any
/// `AsyncRead + AsyncWrite + Unpin` stream - TCP, TLS-wrapped TCP,
/// in-memory duplex, etc. The bytes-on-the-wire layer is identical;
/// the only thing that changes is what `S` is.
///
/// Used as the foundation for both the plain-TCP entry point and the
/// TLS entry point (task `00073`).
///
/// # Errors
///
/// Same as [`accept_handshake`].
pub async fn accept_handshake_on<S: AsyncRead + AsyncWrite + Unpin>(
    mut stream: S,
) -> BoltResult<AcceptedConnectionOn<S>> {
    let mut buf = [0u8; HANDSHAKE_LEN];
    stream.read_exact(&mut buf).await?;
    let parsed = parse_client_handshake(&buf)?;
    let negotiated = parsed.select();
    match negotiated {
        Some(v) => tracing::debug!(
            target: "drevo::bolt",
            version = %format!("{}.{}", v.major, v.minor),
            "negotiated Bolt version"
        ),
        None => tracing::debug!(
            target: "drevo::bolt",
            offered = ?parsed.versions,
            "no Bolt version in common"
        ),
    }
    let reply = negotiated.unwrap_or(BoltVersion::NONE).to_be_bytes();
    stream.write_all(&reply).await?;
    Ok(AcceptedConnectionOn { stream, negotiated })
}

/// Bundle handshake + session loop in a single call. Suitable as the
/// body of a `tokio::spawn`-per-connection server. Returns once the
/// peer hits clean EOF, sends `GOODBYE`, or the connection errors.
///
/// On handshake failure (bad magic, no compatible version) the socket
/// is closed; the function returns `Ok(())` for the "no compatible
/// version" case (the spec reply `00 00 00 00` was already written by
/// [`accept_handshake`]) and `Err` for malformed handshakes.
///
/// # Errors
///
/// Propagates handshake / I/O errors from [`accept_handshake`]; Cypher
/// errors are surfaced as `FAILURE` messages on the wire and do *not*
/// abort this loop.
pub async fn accept_and_run_session_durable(
    socket: TcpStream,
    service: &std::sync::Arc<crate::native_service::NativeService>,
) -> BoltResult<()> {
    send_without_delay(&socket);
    let accepted = accept_handshake_on(socket).await?;
    let Some(version) = accepted.negotiated else {
        return Ok(());
    };
    let mut stream = accepted.stream;
    run_session_on_durable(&mut stream, service, version).await
}

/// Catalog-backed counterpart of [`accept_and_run_session_durable`]: handshake
/// plus session loop, but the session routes each statement's `db` selector
/// through the shared multi-database
/// [`DatabaseRegistry`](crate::database_registry::DatabaseRegistry) (issue
/// #523). Autocommit statements run on the named database (default when
/// unspecified); an explicit transaction fixes its database at `BEGIN`. A `db`
/// naming a database the catalog does not hold fails the `RUN` / `BEGIN` with
/// `Neo.ClientError.Database.DatabaseNotFound`.
///
/// The registry is shared with the HTTP surface, so a `CREATE DATABASE` over
/// either protocol is immediately visible to the other.
///
/// # Errors
///
/// Same as [`accept_and_run_session_durable`].
pub async fn accept_and_run_session_durable_with_registry(
    socket: TcpStream,
    registry: &std::sync::Arc<crate::database_registry::DatabaseRegistry>,
) -> BoltResult<()> {
    send_without_delay(&socket);
    let accepted = accept_handshake_on(socket).await?;
    if accepted.negotiated.is_none() {
        return Ok(());
    }
    let mut stream = accepted.stream;
    run_session_on_inner(
        &mut stream,
        Session::new_durable_with_registry(std::sync::Arc::clone(registry)),
    )
    .await
}

/// Like [`accept_and_run_session_durable_with_registry`], with the server's
/// users for the Cypher user-management commands (`CREATE USER`, …).
pub async fn accept_and_run_session_durable_with_security(
    socket: TcpStream,
    registry: &std::sync::Arc<crate::database_registry::DatabaseRegistry>,
    security: crate::security::Security,
) -> BoltResult<()> {
    let client = socket.peer_addr().ok();
    send_without_delay(&socket);
    let accepted = accept_handshake_on(socket).await?;
    let Some(version) = accepted.negotiated else {
        return Ok(());
    };
    let mut stream = accepted.stream;
    run_session_on_durable_with_security(&mut stream, registry, security, client, version).await
}

/// Complete the handshake on `socket`, answer the client's first message with
/// a `FAILURE` carrying [`crate::limits::BOLT_REFUSED_CODE`] and `message`,
/// and return: the connection is refused, not served. Used when the server
/// already serves `DREVO_MAX_CONNECTIONS` connections, so the driver reports
/// why instead of a bare disconnect.
///
/// # Errors
///
/// Propagates I/O failures from the stream.
pub async fn accept_and_refuse(socket: TcpStream, message: &str) -> BoltResult<()> {
    send_without_delay(&socket);
    let accepted = accept_handshake_on(socket).await?;
    if accepted.negotiated.is_none() {
        return Ok(());
    }
    let mut stream = accepted.stream;
    refuse_on(&mut stream, message).await
}

/// After a completed handshake on `stream`: read the client's first message
/// and answer it with the refusal of [`accept_and_refuse`].
///
/// # Errors
///
/// Propagates I/O failures from the stream.
pub async fn refuse_on<S: AsyncRead + AsyncWrite + Unpin>(
    stream: &mut S,
    message: &str,
) -> BoltResult<()> {
    match read_message_async(stream).await {
        Ok(_) | Err(BoltError::Eof) => {}
        Err(e) => return Err(e),
    }
    let mut metadata = std::collections::BTreeMap::new();
    metadata.insert(
        "code".to_string(),
        crate::bolt::packstream::Value::String(crate::limits::BOLT_REFUSED_CODE.to_string()),
    );
    metadata.insert(
        "message".to_string(),
        crate::bolt::packstream::Value::String(message.to_string()),
    );
    write_replies_async(&[ServerMessage::Failure { metadata }], stream).await?;
    stream.shutdown().await?;
    Ok(())
}

/// Post-handshake session loop over every database in `registry`, logging in
/// against `security`'s users when it requires a login; `client` is the
/// peer's address for the audit log, and `version` the Bolt version the
/// handshake negotiated. Drives
/// a [`Session`] over any `AsyncRead + AsyncWrite + Unpin` stream - TCP, TLS,
/// etc. The stream must already be past the 20-byte handshake (call
/// [`accept_handshake_on`] first).
///
/// Used directly by the TLS module (task `00073`) so the same session-loop
/// bytes flow whether the underlying transport is plain TCP or TLS-wrapped TCP.
///
/// Returns once the peer hits clean EOF, sends `GOODBYE`, or the connection
/// errors. Cypher errors are reported on the wire as `FAILURE` messages and do
/// *not* abort the loop.
///
/// # Errors
///
/// Propagates I/O failures from the stream. Cypher / protocol errors are
/// surfaced as Bolt `FAILURE` messages.
pub async fn run_session_on_durable_with_security<S: AsyncRead + AsyncWrite + Unpin>(
    stream: &mut S,
    registry: &std::sync::Arc<crate::database_registry::DatabaseRegistry>,
    security: crate::security::Security,
    client: Option<std::net::SocketAddr>,
    version: BoltVersion,
) -> BoltResult<()> {
    run_session_on_inner(
        stream,
        Session::new_durable_with_registry(std::sync::Arc::clone(registry))
            .with_security(security)
            .with_client(client)
            .with_idle_timeout(registry.idle_session_timeout())
            .with_version(version),
    )
    .await
}

/// Like [`run_session_on_durable_with_security`], over a single database
/// and with no users, speaking Bolt `version`.
///
/// # Errors
///
/// Propagates I/O failures from the stream.
pub async fn run_session_on_durable<S: AsyncRead + AsyncWrite + Unpin>(
    stream: &mut S,
    service: &std::sync::Arc<crate::native_service::NativeService>,
    version: BoltVersion,
) -> BoltResult<()> {
    run_session_on_inner(
        stream,
        Session::new_durable(std::sync::Arc::clone(service)).with_version(version),
    )
    .await
}

async fn run_session_on_inner<S: AsyncRead + AsyncWrite + Unpin>(
    stream: &mut S,
    mut session: Session<'_>,
) -> BoltResult<()> {
    // Buffered, so waiting for the next message with a timeout never loses
    // bytes already read: `fill_buf` keeps them for the read that follows.
    let mut stream = BufReader::new(stream);
    let stream = &mut stream;
    // `TERMINATE CONNECTIONS` wakes the loop, which closes the connection;
    // dropping the session rolls its transaction back.
    let closed = std::sync::Arc::new(tokio::sync::Notify::new());
    {
        let closed = std::sync::Arc::clone(&closed);
        session
            .listed_connection()
            .on_close(move || closed.notify_one());
    }
    loop {
        // Wait for the next message; with an open transaction that has a
        // `tx_timeout` or an idle limit, only that long.
        let wait = session.wake_in();
        let quiet = async {
            match wait {
                Some(wait) => tokio::time::sleep(wait).await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            ready = async { stream.fill_buf().await.map(|buf| buf.is_empty()) } => match ready {
                Ok(true) => return Ok(()),
                Ok(false) => {}
                Err(e) => return Err(BoltError::Io(e)),
            },
            () = closed.notified() => return Ok(()),
            () = quiet => {
                if crate::native_api::run_blocking(|| session.on_quiet()) {
                    continue;
                }
                return Ok(());
            }
        }
        let payload = match read_message_async(stream).await {
            Ok(p) => p,
            Err(BoltError::Eof) => return Ok(()),
            Err(e) => return Err(e),
        };
        let (value, rest) = decode(&payload)?;
        if !rest.is_empty() {
            return Err(BoltError::Io(io::Error::new(
                io::ErrorKind::InvalidData,
                "trailing bytes after Bolt message",
            )));
        }
        let msg = match decode_client(&value) {
            Ok(m) => m,
            Err(e) => {
                let reply = ServerMessage::Failure {
                    metadata: super::session::protocol_failure_metadata(&format!("{e}")),
                };
                write_replies_async(&[reply], stream).await?;
                continue;
            }
        };
        // RUN/PULL execute Cypher synchronously; keep the worker free (#547).
        let replies = crate::native_api::run_blocking(|| session.handle(msg));
        write_replies_async(&replies, stream).await?;
        if session.state() == State::Defunct || session.listed_connection().is_closed() {
            return Ok(());
        }
    }
}

/// Send the replies to one message, gathered into as few writes as their
/// size allows: every small write may become a packet of its own, and over
/// TLS a record of its own.
async fn write_replies_async<W: AsyncWrite + Unpin>(
    replies: &[ServerMessage],
    writer: &mut W,
) -> BoltResult<()> {
    /// Send what is gathered once it is this long, so a large result is not
    /// held in memory a second time.
    const SEND_AT: usize = 64 * 1024;
    let mut gathered = Vec::new();
    let mut payload = Vec::new();
    for reply in replies {
        payload.clear();
        encode(&encode_server(reply), &mut payload)?;
        super::chunked::write_message(&payload, &mut gathered)?;
        if gathered.len() >= SEND_AT {
            writer.write_all(&gathered).await?;
            gathered.clear();
        }
    }
    writer.write_all(&gathered).await?;
    writer.flush().await?;
    Ok(())
}

async fn read_message_async<R: AsyncRead + Unpin>(reader: &mut R) -> BoltResult<Vec<u8>> {
    let mut payload = Vec::new();
    loop {
        let mut len_bytes = [0u8; 2];
        match reader.read_exact(&mut len_bytes).await {
            Ok(_) => {}
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => {
                if payload.is_empty() {
                    return Err(BoltError::Eof);
                }
                return Err(BoltError::Eof);
            }
            Err(e) => return Err(BoltError::Io(e)),
        }
        let len = u16::from_be_bytes(len_bytes) as usize;
        if len == 0 {
            return Ok(payload);
        }
        let start = payload.len();
        payload.resize(start + len, 0);
        reader
            .read_exact(&mut payload[start..])
            .await
            .map_err(|e| {
                if e.kind() == io::ErrorKind::UnexpectedEof {
                    BoltError::Eof
                } else {
                    BoltError::Io(e)
                }
            })?;
    }
}
