//! Vush's own connector, which Vush's own pool calls through
//! [`Connector::connect_to`] for each new connection.
//!
//! It resolves the host, connects, and runs the TLS handshake for `https`,
//! timing each step. Each connection gets a [`ConnInfo`] with a process-wide
//! ID and its setup times, which the pool shows every hop it hands the
//! connection, and [`Conn::is_h2`] tells the pool whether ALPN picked
//! HTTP/2.
//!
//! Each connect, from resolving to the end of the handshake, runs under a
//! limit and fails as a timeout past it. A lookup on the system's resolver
//! can't be cancelled, so it runs on past that limit, bounded as
//! [`crate::lookup`] says. The pool runs each connect on a
//! task of its own and finishes it after its hop took another connection or
//! was dropped, so no hop's deadline bounds that connect.
//!
//! An HTTP/1.1 connection fails when a write-side call has waited longer than
//! the same limit with nothing written, and every later write-side call
//! fails too. Without this, hyper would keep flushing the body of a hop that
//! timed out or was dropped, to a peer that never reads it. A write waits
//! only for the exchange it belongs to, whose hop started before the wait,
//! so that hop's deadline has passed by then. The exception is a server that
//! answered early, before reading the whole request, and then stopped
//! reading. The pool may hand the connection to the next hop while those
//! bytes still wait, and that hop can fail before its deadline. Its request is
//! stuck behind bytes the server never read, so no conforming server could
//! answer it. The hop fails as `timeout`. HTTP/2 connections have no such
//! limit, because a dropped stream frees its data.
//!
//! Its errors carry a kind and a fixed message, never a host, a port or a
//! library's text.

use std::fmt;
use std::future::Future;
use std::io;
use std::net::{IpAddr, Ipv6Addr, SocketAddr};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::task::{Context, Poll};
use std::time::Duration;

use http::Uri;
use hyper::rt::{Read, ReadBufCursor, Write};
use hyper_util::rt::TokioIo;
use rustls::pki_types::ServerName;
use rustls::{AlertDescription, ClientConfig};
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;
use tokio_rustls::client::TlsStream;
use vush_core::plan::HttpVersion;
use vush_core::protocol::{ConnectionId, ConnectionSetup, FailureKind};

use crate::text;
use crate::tls::user_config;

/// The next connection ID. Every connector in the process shares it, so IDs
/// never repeat across executors.
static NEXT_ID: AtomicU64 = AtomicU64::new(1);

/// What a connection tells the hops that use it.
pub(crate) struct ConnInfo {
    pub id: ConnectionId,
    setup: Mutex<Option<ConnectionSetup>>,
    /// Whether an HTTP/1.1 write-side call is waiting (see
    /// [`ConnInfo::write_waiting`]).
    waiting: AtomicBool,
}

impl ConnInfo {
    /// The setup times, for the first hop that asks. Later calls get `None`.
    pub(crate) fn take_setup(&self) -> Option<ConnectionSetup> {
        self.setup
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
    }

    /// Whether the connection's writes are waiting: true from a write-side
    /// call's first `Pending` until a flush is `Ready`. hyper flushes only
    /// once it has written all the bytes it holds, so a write that goes
    /// through in part, with more to come, doesn't end the wait. Only
    /// HTTP/1.1 connections, which have the stall limit, track it, so it
    /// stays false under HTTP/2.
    pub(crate) fn write_waiting(&self) -> bool {
        self.waiting.load(Ordering::Acquire)
    }
}

/// Why no connection was opened. It holds only a kind and a fixed message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ConnectError {
    pub kind: FailureKind,
    pub message: &'static str,
}

impl fmt::Display for ConnectError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.message)
    }
}

impl std::error::Error for ConnectError {}

const fn error(kind: FailureKind, message: &'static str) -> ConnectError {
    ConnectError { kind, message }
}

const UNSUPPORTED_SCHEME: ConnectError =
    error(FailureKind::InvalidRequest, text::URL_UNSUPPORTED_SCHEME);
// `prepare` refuses these URLs first, so the connector should never see one.
// The texts are `prepare`'s.
const NO_HOST: ConnectError = error(FailureKind::InvalidRequest, text::URL_NO_HOST);
const UNPARSABLE: ConnectError = error(FailureKind::InvalidRequest, text::URL_UNPARSABLE);
const UNRESOLVED: ConnectError = error(FailureKind::Dns, text::HOST_UNRESOLVED);
const LOOKUPS_FULL: ConnectError = error(FailureKind::Dns, text::LOOKUPS_FULL);
const UNREACHABLE: ConnectError = error(FailureKind::Connect, text::CONNECTION_UNREACHABLE);
const HANDSHAKE_FAILED: ConnectError = error(FailureKind::Tls, text::HANDSHAKE_FAILED);
const NO_HTTP2: ConnectError = error(FailureKind::Tls, text::NO_HTTP2);
const TOO_LONG: ConnectError = error(FailureKind::Timeout, text::CONNECTION_TOOK_TOO_LONG);

/// Looks up a host name's addresses for a port. A seam, so a test can fail a
/// lookup without asking a real resolver.
pub(crate) type Resolver = Arc<
    dyn Fn(String, u16) -> Pin<Box<dyn Future<Output = io::Result<Vec<SocketAddr>>> + Send>>
        + Send
        + Sync,
>;

/// The host part of a URL.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Host {
    /// An IP literal, without the brackets of an IPv6 address.
    Ip(IpAddr),
    /// A name to resolve.
    Name(String),
}

/// The host and port to connect to. Only `http` and `https` are accepted, and
/// their default ports are 80 and 443.
pub(crate) fn host_and_port(uri: &Uri) -> Result<(Host, u16), ConnectError> {
    let default_port = match uri.scheme_str() {
        Some("http") => 80,
        Some("https") => 443,
        _ => return Err(UNSUPPORTED_SCHEME),
    };
    let authority = uri.authority().ok_or(NO_HOST)?;
    let host = authority.host();
    if host.is_empty() {
        return Err(NO_HOST);
    }
    // `Authority::port` reads a port that isn't a `u16` as no port at all, so
    // the text after the host is read here instead.
    let after_userinfo = authority.as_str().rsplit('@').next().unwrap_or_default();
    let port = match after_userinfo
        .strip_prefix(host)
        .and_then(|rest| rest.strip_prefix(':'))
    {
        None | Some("") => default_port,
        Some(digits) => digits.parse().map_err(|_| UNPARSABLE)?,
    };
    let host = match host.strip_prefix('[').and_then(|h| h.strip_suffix(']')) {
        Some(literal) => Host::Ip(IpAddr::V6(
            literal.parse::<Ipv6Addr>().map_err(|_| UNPARSABLE)?,
        )),
        None => match host.parse::<IpAddr>() {
            Ok(ip) => Host::Ip(ip),
            Err(_) => Host::Name(host.to_owned()),
        },
    };
    Ok((host, port))
}

/// Opens connections for Vush's own pool. Clones share their settings.
#[derive(Clone)]
pub(crate) struct Connector {
    tls: TlsConnector,
    version: HttpVersion,
    limit: Duration,
    resolver: Resolver,
}

impl Connector {
    /// A connector that uses `tls` for `https` and the system's resolver,
    /// with lookups of its own (see [`crate::lookup`]).
    /// `version` must be the one `tls` was built for. A connect that takes
    /// longer than `limit` fails as a timeout, and so does an HTTP/1.1 write that
    /// waits longer than `limit` with nothing written.
    pub(crate) fn new(tls: Arc<ClientConfig>, version: HttpVersion, limit: Duration) -> Self {
        Self {
            tls: TlsConnector::from(tls),
            version,
            limit,
            resolver: crate::lookup::system(),
        }
    }

    /// A copy for one user under `pool: vu`, whose TLS session cache is its
    /// own. Its other settings are this connector's.
    pub(crate) fn for_user(&self) -> Self {
        Self {
            tls: TlsConnector::from(user_config(self.tls.config())),
            version: self.version,
            limit: self.limit,
            resolver: self.resolver.clone(),
        }
    }

    #[cfg(test)]
    pub(crate) fn with_resolver(
        tls: Arc<ClientConfig>,
        version: HttpVersion,
        limit: Duration,
        resolver: Resolver,
    ) -> Self {
        Self {
            resolver,
            ..Self::new(tls, version, limit)
        }
    }

    /// Opens a connection to `uri`'s origin: the whole connect, resolving,
    /// TCP and TLS, under the limit. Only the URI's scheme and authority are
    /// read. The future needs no hop: it can run on a task of its own.
    pub(crate) fn connect_to(&self, uri: Uri) -> ConnectFuture {
        Box::pin(self.clone().connect(uri))
    }

    async fn connect(self, uri: Uri) -> Result<Conn, ConnectError> {
        let limit = self.limit;
        tokio::time::timeout(limit, self.open(uri))
            .await
            .unwrap_or(Err(TOO_LONG))
    }

    async fn open(self, uri: Uri) -> Result<Conn, ConnectError> {
        let (host, port) = host_and_port(&uri)?;

        let (addrs, dns) = match &host {
            Host::Ip(ip) => (vec![SocketAddr::new(*ip, port)], None),
            Host::Name(name) => {
                let start = crate::clock::now();
                let addrs = (self.resolver)(name.clone(), port).await.map_err(|error| {
                    if crate::lookup::is_full(&error) {
                        LOOKUPS_FULL
                    } else {
                        UNRESOLVED
                    }
                })?;
                if addrs.is_empty() {
                    return Err(UNRESOLVED);
                }
                (addrs, Some(crate::clock::since(start)))
            }
        };

        let start = crate::clock::now();
        let tcp = connect_in_order(&addrs).await?;
        let connect = crate::clock::since(start);
        // Only latency depends on it, and hyper-util's own connector also
        // carries on when it can't be set.
        let _ = tcp.set_nodelay(true);

        let (stream, tls, h2) = if uri.scheme_str() == Some("https") {
            let name = match host {
                Host::Ip(ip) => ServerName::from(ip),
                Host::Name(name) => ServerName::try_from(name).map_err(|_| HANDSHAKE_FAILED)?,
            };
            let start = crate::clock::now();
            let stream = self
                .tls
                .connect(name, tcp)
                .await
                .map_err(|error| self.handshake_error(&error))?;
            let tls = crate::clock::since(start);
            let h2 = stream.get_ref().1.alpn_protocol() == Some(b"h2".as_slice());
            // rustls accepts a server that chose no protocol, and HTTP/2 would
            // then be spoken blind.
            if self.version == HttpVersion::Http2 && !h2 {
                return Err(NO_HTTP2);
            }
            (Stream::Tls(Box::new(TokioIo::new(stream))), Some(tls), h2)
        } else {
            (Stream::Plain(TokioIo::new(tcp)), None, false)
        };

        let info = ConnInfo {
            id: ConnectionId(NEXT_ID.fetch_add(1, Ordering::Relaxed)),
            setup: Mutex::new(Some(ConnectionSetup { dns, connect, tls })),
            waiting: AtomicBool::new(false),
        };
        Ok(Conn {
            stream,
            info: Arc::new(info),
            h2,
            stall: (!(h2 || self.version == HttpVersion::Http2))
                .then(|| StallLimit::new(self.limit)),
        })
    }

    /// A server that shares none of the offered protocols refuses the
    /// handshake with an alert. Under `http2` the only offer is `h2`, so the
    /// alert means the server didn't agree to HTTP/2.
    fn handshake_error(&self, error: &io::Error) -> ConnectError {
        let refused_alpn = matches!(
            error
                .get_ref()
                .and_then(|inner| inner.downcast_ref::<rustls::Error>()),
            Some(rustls::Error::AlertReceived(
                AlertDescription::NoApplicationProtocol
            ))
        );
        if self.version == HttpVersion::Http2 && refused_alpn {
            NO_HTTP2
        } else {
            HANDSHAKE_FAILED
        }
    }
}

/// Tries each address in order until one accepts. No racing.
async fn connect_in_order(addrs: &[SocketAddr]) -> Result<TcpStream, ConnectError> {
    for addr in addrs {
        if let Ok(tcp) = TcpStream::connect(*addr).await {
            return Ok(tcp);
        }
    }
    Err(UNREACHABLE)
}

/// A connect in progress, from [`Connector::connect_to`].
pub(crate) type ConnectFuture = Pin<Box<dyn Future<Output = Result<Conn, ConnectError>> + Send>>;

/// A connection the connector opened. Under HTTP/1.1, a write-side call that
/// waits too long, with nothing written, fails the connection.
pub(crate) struct Conn {
    stream: Stream,
    info: Arc<ConnInfo>,
    h2: bool,
    /// The write-stall limit. `None` under HTTP/2.
    stall: Option<StallLimit>,
}

impl Conn {
    /// The connection's info, shared with every hop that uses it.
    pub(crate) fn info(&self) -> Arc<ConnInfo> {
        self.info.clone()
    }

    /// Whether ALPN picked HTTP/2. A plaintext connection has no ALPN, so it
    /// is never true there, even under `http2`, which speaks HTTP/2 to it
    /// with prior knowledge.
    pub(crate) fn is_h2(&self) -> bool {
        self.h2
    }

    /// Whether a write-side call fails before it starts, because the
    /// connection has stalled (see [`StallLimit::over`]).
    fn stalled(&mut self) -> bool {
        self.stall
            .as_mut()
            .is_some_and(|stall| stall.over(tokio::time::Instant::now))
    }

    /// Passes a write-side result through the stall limit, if the connection
    /// has one (see [`StallLimit::pass`]). A `Pending` also sets the info's
    /// [`ConnInfo::write_waiting`], which only a flush clears.
    fn limited<T>(
        &mut self,
        cx: &mut Context<'_>,
        polled: Poll<io::Result<T>>,
    ) -> Poll<io::Result<T>> {
        let Some(stall) = &mut self.stall else {
            return polled;
        };
        if polled.is_pending() {
            self.info.waiting.store(true, Ordering::Release);
        }
        stall.pass(cx, polled, tokio::time::Instant::now)
    }
}

/// An HTTP/1.1 connection's write-stall limit: a write-side call that waits
/// longer than `limit`, with nothing written, fails the connection. Each
/// check takes the clock it reads, so tests move the time themselves. It
/// reads the clock only while a write waits.
struct StallLimit {
    /// The limit, capped at [`LONGEST_STALL`].
    limit: Duration,
    /// The wait in progress, from the first `Pending` since a call was
    /// `Ready`. Its timer wakes the waiting call at the limit.
    wait: Option<Pin<Box<tokio::time::Sleep>>>,
    /// Set once a wait reached the limit: every later write-side call fails.
    stalled: bool,
}

/// The longest stall limit: about 30 years, the cap tokio's `sleep` puts
/// on a delay, so a longer limit waits as it would there.
const LONGEST_STALL: Duration = Duration::from_secs(86400 * 365 * 30);

impl StallLimit {
    fn new(limit: Duration) -> Self {
        Self {
            limit: limit.min(LONGEST_STALL),
            wait: None,
            stalled: false,
        }
    }

    /// Whether a write-side call fails before it starts: the connection has
    /// stalled, or the wait in progress has run past the limit by `now`,
    /// which marks it stalled. The wait counts from the write's first
    /// `Pending`, not from its last poll, so a call that is polled late fails
    /// even when the socket would take bytes again.
    fn over(&mut self, now: impl FnOnce() -> tokio::time::Instant) -> bool {
        if self
            .wait
            .as_ref()
            .is_some_and(|wait| wait.deadline() <= now())
        {
            self.wait = None;
            self.stalled = true;
        }
        self.stalled
    }

    /// Passes a write-side result through the limit. `Ready` ends the wait,
    /// so a write that moves starts the limit afresh at its next `Pending`.
    /// A `Pending` starts the wait at `now`, or checks it, and fails once it
    /// is over.
    fn pass<T>(
        &mut self,
        cx: &mut Context<'_>,
        polled: Poll<io::Result<T>>,
        now: impl FnOnce() -> tokio::time::Instant,
    ) -> Poll<io::Result<T>> {
        if polled.is_ready() {
            self.wait = None;
            return polled;
        }
        let now = now();
        let limit = self.limit;
        let wait = self
            .wait
            .get_or_insert_with(|| Box::pin(tokio::time::sleep_until(now + limit)));
        // Polling the timer also has it wake this call at the limit.
        if wait.deadline() <= now || wait.as_mut().poll(cx).is_ready() {
            self.wait = None;
            self.stalled = true;
            return stalled_error();
        }
        polled
    }
}

/// What a stalled HTTP/1.1 write fails with, inside its `io::Error`, so
/// `classify` can tell it apart. It holds no text of the peer's.
#[derive(Debug)]
pub(crate) struct WriteStalled;

impl fmt::Display for WriteStalled {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("the write stalled")
    }
}

impl std::error::Error for WriteStalled {}

/// What a write-side call gives once the connection has stalled.
fn stalled_error<T>() -> Poll<io::Result<T>> {
    Poll::Ready(Err(io::Error::new(io::ErrorKind::TimedOut, WriteStalled)))
}

enum Stream {
    Plain(TokioIo<TcpStream>),
    // Boxed, because a TLS session is far larger than a socket.
    Tls(Box<TokioIo<TlsStream<TcpStream>>>),
}

impl Read for Conn {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: ReadBufCursor<'_>,
    ) -> Poll<io::Result<()>> {
        match &mut self.get_mut().stream {
            Stream::Plain(io) => Pin::new(io).poll_read(cx, buf),
            Stream::Tls(io) => Pin::new(&mut **io).poll_read(cx, buf),
        }
    }
}

impl Write for Conn {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        if this.stalled() {
            return stalled_error();
        }
        let polled = match &mut this.stream {
            Stream::Plain(io) => Pin::new(io).poll_write(cx, buf),
            Stream::Tls(io) => Pin::new(&mut **io).poll_write(cx, buf),
        };
        this.limited(cx, polled)
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        if this.stalled() {
            return stalled_error();
        }
        let polled = match &mut this.stream {
            Stream::Plain(io) => Pin::new(io).poll_flush(cx),
            Stream::Tls(io) => Pin::new(&mut **io).poll_flush(cx),
        };
        let polled = this.limited(cx, polled);
        // hyper has written everything it held. A flush that ends a wait
        // wakes the connection's task once more: hyper asks for its next
        // request, and so tells its sender it is ready, only from a later
        // poll. After a server answered early, that flush can be the last
        // thing on the connection, with nothing else to wake the task, and
        // the connection would never go back to its pool. hyper flushes
        // only once its queue is empty, and a request body is one frame
        // (see `CountingBody`), so this flush ends the request's write. A
        // body sent in several frames would need this, and `Lease`'s
        // check of `write_waiting`, looked at again.
        if matches!(polled, Poll::Ready(Ok(()))) && this.info.waiting.swap(false, Ordering::AcqRel)
        {
            cx.waker().wake_by_ref();
        }
        polled
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        if this.stalled() {
            return stalled_error();
        }
        let polled = match &mut this.stream {
            Stream::Plain(io) => Pin::new(io).poll_shutdown(cx),
            Stream::Tls(io) => Pin::new(&mut **io).poll_shutdown(cx),
        };
        this.limited(cx, polled)
    }

    fn is_write_vectored(&self) -> bool {
        match &self.stream {
            Stream::Plain(io) => io.is_write_vectored(),
            Stream::Tls(io) => io.is_write_vectored(),
        }
    }

    fn poll_write_vectored(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        if this.stalled() {
            return stalled_error();
        }
        let polled = match &mut this.stream {
            Stream::Plain(io) => Pin::new(io).poll_write_vectored(cx, bufs),
            Stream::Tls(io) => Pin::new(&mut **io).poll_write_vectored(cx, bufs),
        };
        this.limited(cx, polled)
    }
}

#[cfg(test)]
mod tests {
    use std::net::Ipv4Addr;
    use std::sync::atomic::AtomicUsize;
    use std::task::Waker;
    use std::time::Duration;

    use rcgen::{
        BasicConstraints, CertificateParams, CertifiedIssuer, DnType, IsCa, KeyPair,
        KeyUsagePurpose, SanType,
    };
    use rustls::RootCertStore;
    use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
    use tokio::net::TcpListener;
    use tokio_rustls::TlsAcceptor;

    use super::*;
    use crate::clock::Frozen;
    use crate::tls::{Verification, client_config};

    type Ca = CertifiedIssuer<'static, KeyPair>;
    type Leaf = (CertificateDer<'static>, PrivateKeyDer<'static>);
    /// A version mode, the server's ALPN protocols, and whether the
    /// connection speaks HTTP/2.
    type AlpnCase = (
        HttpVersion,
        &'static [&'static [u8]],
        Result<bool, ConnectError>,
    );

    const LOCALHOST: IpAddr = IpAddr::V4(Ipv4Addr::LOCALHOST);

    const UNSUPPORTED: ConnectError = ConnectError {
        kind: FailureKind::InvalidRequest,
        message: "only http and https URLs are supported",
    };
    const UNRESOLVED: ConnectError = ConnectError {
        kind: FailureKind::Dns,
        message: "the host name didn't resolve",
    };
    const REFUSED: ConnectError = ConnectError {
        kind: FailureKind::Connect,
        message: "the connection was refused or unreachable",
    };
    const HANDSHAKE: ConnectError = ConnectError {
        kind: FailureKind::Tls,
        message: "the TLS handshake failed",
    };
    const NO_HTTP2: ConnectError = ConnectError {
        kind: FailureKind::Tls,
        message: "the server didn't agree to HTTP/2",
    };
    const TOO_LONG: ConnectError = ConnectError {
        kind: FailureKind::Timeout,
        message: "the connection took too long",
    };

    fn ca() -> (RootCertStore, Ca) {
        let mut params = CertificateParams::default();
        params
            .distinguished_name
            .push(DnType::CommonName, "vush test ca");
        params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        params.key_usages = vec![
            KeyUsagePurpose::KeyCertSign,
            KeyUsagePurpose::DigitalSignature,
        ];
        let ca = CertifiedIssuer::self_signed(params, KeyPair::generate().unwrap()).unwrap();
        let mut roots = RootCertStore::empty();
        roots.add(ca.der().clone()).unwrap();
        (roots, ca)
    }

    fn leaf_params(sans: &[SanType]) -> CertificateParams {
        let mut params = CertificateParams::default();
        params
            .distinguished_name
            .push(DnType::CommonName, "vush test leaf");
        params.subject_alt_names = sans.to_vec();
        params
    }

    fn private_key(key: &KeyPair) -> PrivateKeyDer<'static> {
        PrivatePkcs8KeyDer::from(key.serialize_der()).into()
    }

    fn leaf(ca: &Ca, sans: &[SanType]) -> Leaf {
        let key = KeyPair::generate().unwrap();
        let cert = leaf_params(sans).signed_by(&key, ca).unwrap();
        (cert.der().clone(), private_key(&key))
    }

    fn self_signed_leaf(sans: &[SanType]) -> Leaf {
        let key = KeyPair::generate().unwrap();
        let cert = leaf_params(sans).self_signed(&key).unwrap();
        (cert.der().clone(), private_key(&key))
    }

    fn localhost_san() -> [SanType; 1] {
        [SanType::IpAddress(LOCALHOST)]
    }

    /// Accepts in a loop and runs each handshake. Each stream, or what is left
    /// of a failed handshake, is held open until the test ends.
    async fn tls_server((cert, key): Leaf, alpn: &[&[u8]]) -> SocketAddr {
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let mut config = rustls::ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(vec![cert], key)
            .unwrap();
        config.alpn_protocols = alpn.iter().map(|name| name.to_vec()).collect();
        let acceptor = TlsAcceptor::from(Arc::new(config));
        let listener = TcpListener::bind((LOCALHOST, 0)).await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((tcp, _)) = listener.accept().await {
                let acceptor = acceptor.clone();
                tokio::spawn(async move {
                    let _held = acceptor.accept(tcp).into_fallible().await;
                    std::future::pending::<()>().await;
                });
            }
        });
        addr
    }

    /// Accepts in a loop and holds each stream until the test ends.
    async fn tcp_server() -> SocketAddr {
        let listener = TcpListener::bind((LOCALHOST, 0)).await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok((stream, _)) = listener.accept().await {
                held.push(stream);
            }
        });
        addr
    }

    /// A port on 127.0.0.1 that refuses every connection. It is the port a
    /// listener bound, and the guard keeps a connected pair on it open while
    /// it lives. The listener is dropped, so nothing listens and a connect
    /// gets a reset. The pair also keeps other tests from binding the port.
    /// A socket that is only bound won't do: Linux refuses a connect to it,
    /// but macOS drops it unanswered. The port is one `bind` made, so on
    /// Linux no connect can take it as its source port and reach itself.
    struct RefusedPort {
        _client: std::net::TcpStream,
        _server: std::net::TcpStream,
        addr: SocketAddr,
    }

    fn refused_port() -> RefusedPort {
        let listener = std::net::TcpListener::bind((LOCALHOST, 0)).unwrap();
        let client = std::net::TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (server, _) = listener.accept().unwrap();
        let addr = server.local_addr().unwrap();
        RefusedPort {
            _client: client,
            _server: server,
            addr,
        }
    }

    /// The limit of every connector a test doesn't give its own.
    const LIMIT: Duration = Duration::from_secs(30);

    fn connector(roots: RootCertStore, version: HttpVersion) -> Connector {
        Connector::new(
            client_config(Verification::Roots(roots), version),
            version,
            LIMIT,
        )
    }

    fn plain() -> Connector {
        connector(RootCertStore::empty(), HttpVersion::Auto)
    }

    fn resolving(resolver: Resolver) -> Connector {
        resolving_for(HttpVersion::Auto, resolver)
    }

    fn resolving_for(version: HttpVersion, resolver: Resolver) -> Connector {
        let tls = client_config(Verification::Roots(RootCertStore::empty()), version);
        Connector::with_resolver(tls, version, LIMIT, resolver)
    }

    fn failing_resolver() -> Resolver {
        Arc::new(|_, _| Box::pin(async { Err(io::Error::other("no such host")) }))
    }

    async fn connect(connector: &Connector, url: &str) -> Result<Conn, ConnectError> {
        connector.connect_to(url.parse().unwrap()).await
    }

    async fn connect_err(connector: &Connector, url: &str) -> ConnectError {
        connect(connector, url)
            .await
            .err()
            .expect("the connect should fail")
    }

    fn uri(text: &str) -> http::Uri {
        text.parse().unwrap()
    }

    #[tokio::test]
    async fn plain_connections_get_fresh_ids_and_setup_times() {
        let url = format!("http://{}/", tcp_server().await);
        let connector = plain();
        let first = connect(&connector, &url).await.unwrap();
        let second = connect(&connector, &url).await.unwrap();
        assert!(!first.is_h2());
        let (first, second) = (first.info(), second.info());
        assert!(second.id.0 > first.id.0);
        let setup = first.take_setup().expect("a new connection has its setup");
        assert_eq!(setup.dns, None);
        assert_eq!(setup.tls, None);
        assert_eq!(first.take_setup(), None);
        assert!(second.take_setup().is_some());
    }

    #[tokio::test]
    async fn ids_are_unique_across_connectors() {
        let url = format!("http://{}/", tcp_server().await);
        let a = connect(&plain(), &url).await.unwrap().info().id;
        let b = connect(&plain(), &url).await.unwrap().info().id;
        assert_ne!(a, b);
    }

    #[tokio::test]
    async fn trusted_tls_negotiates_alpn() {
        let (roots, ca) = ca();
        let addr = tls_server(leaf(&ca, &localhost_san()), &[b"h2", b"http/1.1"]).await;
        let connector = connector(roots, HttpVersion::Auto);
        let conn = connect(&connector, &format!("https://{addr}/"))
            .await
            .unwrap();
        assert!(conn.is_h2());
        let setup = conn.info().take_setup().unwrap();
        assert!(setup.tls.is_some());
        assert_eq!(setup.dns, None);
    }

    #[tokio::test]
    async fn alpn_follows_the_version_mode() {
        let cases: [AlpnCase; 5] = [
            (HttpVersion::Http1, &[b"h2", b"http/1.1"], Ok(false)),
            (HttpVersion::Auto, &[b"http/1.1"], Ok(false)),
            (HttpVersion::Http2, &[b"h2", b"http/1.1"], Ok(true)),
            (HttpVersion::Http2, &[b"http/1.1"], Err(NO_HTTP2)),
            (HttpVersion::Http2, &[], Err(NO_HTTP2)),
        ];
        for (version, offer, expected) in cases {
            let (roots, ca) = ca();
            let addr = tls_server(leaf(&ca, &localhost_san()), offer).await;
            let got = connect(&connector(roots, version), &format!("https://{addr}/"))
                .await
                .map(|conn| conn.is_h2());
            assert_eq!(
                got, expected,
                "{version:?} against a server offering {offer:?}"
            );
        }
    }

    #[tokio::test]
    async fn untrusted_and_wrong_name_certificates_fail_as_tls() {
        let (roots, ca) = ca();
        let other_name = [SanType::DnsName("other.test".try_into().unwrap())];
        let untrusted = tls_server(self_signed_leaf(&localhost_san()), &[b"http/1.1"]).await;
        let wrong_name = tls_server(leaf(&ca, &other_name), &[b"http/1.1"]).await;
        for addr in [untrusted, wrong_name] {
            let connector = connector(roots.clone(), HttpVersion::Auto);
            let error = connect_err(&connector, &format!("https://{addr}/")).await;
            assert_eq!(error, HANDSHAKE);
        }
    }

    #[tokio::test]
    async fn insecure_accepts_any_certificate_for_any_name() {
        let other_name = [SanType::DnsName("other.test".try_into().unwrap())];
        let addr = tls_server(self_signed_leaf(&other_name), &[b"h2", b"http/1.1"]).await;
        let tls = client_config(Verification::Insecure, HttpVersion::Auto);
        let connector = Connector::new(tls, HttpVersion::Auto, LIMIT);
        let conn = connect(&connector, &format!("https://{addr}/"))
            .await
            .unwrap();
        assert!(conn.is_h2());
    }

    /// Polls `future` once and gives what that poll returned.
    async fn poll_once<F: Future + Unpin>(future: &mut F) -> Poll<F::Output> {
        std::future::poll_fn(|cx| Poll::Ready(Pin::new(&mut *future).poll(cx))).await
    }

    /// The clock is frozen, and moves to the limit once the connection has
    /// reached the server, which never answers the handshake.
    #[tokio::test(start_paused = true)]
    async fn a_connect_past_its_limit_fails_as_timeout() {
        let _frozen = Frozen::new();
        let listener = TcpListener::bind((LOCALHOST, 0)).await.unwrap();
        let addr = listener.local_addr().unwrap();
        let tls = client_config(
            Verification::Roots(RootCertStore::empty()),
            HttpVersion::Http2,
        );
        let limit = Duration::from_millis(200);
        let connector = Connector::new(tls, HttpVersion::Http2, limit);
        let mut connecting = connector.connect_to(uri(&format!("https://{addr}/")));
        let _held = tokio::select! {
            biased;
            _ = &mut connecting => panic!("the connect ended before it reached the server"),
            accepted = listener.accept() => accepted.unwrap(),
        };
        let tick = Duration::from_millis(1);
        tokio::time::advance(limit - tick).await;
        assert!(poll_once(&mut connecting).await.is_pending());
        tokio::time::advance(tick).await;
        let error = connecting.await.err().expect("the connect should fail");
        assert_eq!(error, TOO_LONG);
    }

    #[tokio::test]
    async fn a_refused_port_fails_as_connect() {
        let refused = refused_port();
        let error = connect_err(&plain(), &format!("http://{}/", refused.addr)).await;
        assert_eq!(error, REFUSED);
    }

    #[tokio::test]
    async fn a_failing_resolver_fails_as_dns() {
        let empty: Resolver = Arc::new(|_, _| Box::pin(async { Ok(Vec::new()) }));
        for resolver in [failing_resolver(), empty] {
            let error = connect_err(&resolving(resolver), "http://unresolvable.test/").await;
            assert_eq!(error, UNRESOLVED);
        }
    }

    #[tokio::test]
    async fn a_resolved_name_is_timed_and_tried_address_by_address() {
        let refused = refused_port();
        let addrs = vec![refused.addr, tcp_server().await];
        let asked = Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen = asked.clone();
        let resolver: Resolver = Arc::new(move |host, port| {
            seen.lock().unwrap().push((host, port));
            let addrs = addrs.clone();
            Box::pin(async move { Ok(addrs) })
        });
        let conn = connect(&resolving(resolver), "http://api.test/")
            .await
            .unwrap();
        assert_eq!(*asked.lock().unwrap(), [("api.test".to_owned(), 80)]);
        let setup = conn.info().take_setup().unwrap();
        assert!(setup.dns.is_some());
        assert_eq!(setup.tls, None);
    }

    #[tokio::test]
    async fn unsupported_schemes_are_refused_before_resolving() {
        let calls = Arc::new(AtomicUsize::new(0));
        let counter = calls.clone();
        let counting: Resolver = Arc::new(move |_, _| {
            counter.fetch_add(1, Ordering::SeqCst);
            Box::pin(async { Ok(Vec::new()) })
        });
        let connector = resolving(counting);
        for url in ["ftp://127.0.0.1:1/", "ftp://unresolvable.test/"] {
            assert_eq!(connect_err(&connector, url).await, UNSUPPORTED);
        }
        assert_eq!(calls.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn ipv6_literals_lose_their_brackets() {
        let v6 = Host::Ip(IpAddr::V6(Ipv6Addr::LOCALHOST));
        assert_eq!(
            host_and_port(&uri("http://[::1]:8080/")),
            Ok((v6.clone(), 8080))
        );
        assert_eq!(host_and_port(&uri("https://[::1]/")), Ok((v6, 443)));
        assert_eq!(
            host_and_port(&uri("http://127.0.0.1/")),
            Ok((Host::Ip(LOCALHOST), 80))
        );
        assert_eq!(
            host_and_port(&uri("https://api.test:8443/")),
            Ok((Host::Name("api.test".to_owned()), 8443))
        );
    }

    #[test]
    fn unusable_ports_and_hosts_are_refused() {
        // The http crate parses all three.
        for url in [
            "http://api.test:99999/",
            "http://api.test:8o/",
            "http://[::g]/",
        ] {
            assert_eq!(host_and_port(&uri(url)), Err(UNPARSABLE), "{url}");
        }
        assert_eq!(host_and_port(&uri("http://:80/")), Err(NO_HOST));
        assert_eq!(
            host_and_port(&uri("http://api.test:/")),
            Ok((Host::Name("api.test".to_owned()), 80))
        );
    }

    #[tokio::test]
    async fn connect_errors_hold_no_host_or_port() {
        let (roots, ca) = ca();
        let refused = refused_port();
        let untrusted = tls_server(self_signed_leaf(&localhost_san()), &[]).await;
        let other_name = [SanType::DnsName("other.test".try_into().unwrap())];
        let wrong_name = tls_server(leaf(&ca, &other_name), &[]).await;
        let no_h2 = tls_server(leaf(&ca, &localhost_san()), &[b"http/1.1"]).await;

        let mut errors = vec![
            connect_err(&plain(), &format!("ftp://{}/", refused.addr)).await,
            connect_err(&resolving(failing_resolver()), "http://unresolvable.test/").await,
            connect_err(&plain(), &format!("http://{}/", refused.addr)).await,
        ];
        for addr in [untrusted, wrong_name] {
            let connector = connector(roots.clone(), HttpVersion::Auto);
            errors.push(connect_err(&connector, &format!("https://{addr}/")).await);
        }
        let http2 = connector(roots, HttpVersion::Http2);
        errors.push(connect_err(&http2, &format!("https://{no_h2}/")).await);

        assert_eq!(
            errors,
            [
                UNSUPPORTED,
                UNRESOLVED,
                REFUSED,
                HANDSHAKE,
                HANDSHAKE,
                NO_HTTP2
            ]
        );
        let ports =
            [refused.addr, untrusted, wrong_name, no_h2].map(|addr| addr.port().to_string());
        for error in errors {
            assert_eq!(error.to_string(), error.message);
            let shown = format!("{error} {error:?}");
            for secret in ["127.0.0.1", "unresolvable"] {
                assert!(!shown.contains(secret), "{shown}");
            }
            for port in &ports {
                assert!(!shown.contains(port.as_str()), "{shown}");
            }
        }
    }

    /// The limit of the stall tests' connectors.
    const STALL: Duration = Duration::from_millis(200);

    fn stalling(version: HttpVersion) -> Connector {
        let tls = client_config(Verification::Roots(RootCertStore::empty()), version);
        Connector::new(tls, version, STALL)
    }

    /// Accepts connections and never reads from them.
    async fn deaf_server() -> SocketAddr {
        tcp_server().await
    }

    async fn write_chunk(conn: &mut Conn) -> io::Result<usize> {
        let chunk = [0; 64 * 1024];
        std::future::poll_fn(|cx| Pin::new(&mut *conn).poll_write(cx, &chunk)).await
    }

    /// Writes 64 KiB chunks until a write fails. It never ends if none does.
    /// An empty write fails the test, so a socket that takes nothing can't
    /// keep it writing without a pause.
    async fn write_until_error(conn: &mut Conn) -> io::Error {
        loop {
            match write_chunk(conn).await {
                Ok(0) => panic!("the socket took nothing"),
                Ok(_) => {}
                Err(error) => return error,
            }
        }
    }

    /// The clock is frozen, and moves to the limit once a write waits.
    #[tokio::test(start_paused = true)]
    async fn a_write_stalled_past_the_limit_fails() {
        let _frozen = Frozen::new();
        let url = format!("http://{}/", deaf_server().await);
        let mut conn = connect(&stalling(HttpVersion::Http1), &url).await.unwrap();

        let mut writing = Box::pin(write_until_error(&mut conn));
        assert!(poll_once(&mut writing).await.is_pending(), "a write waits");
        tokio::time::advance(STALL).await;
        let Poll::Ready(error) = poll_once(&mut writing).await else {
            panic!("the stalled write still waits");
        };
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        drop(writing);

        // Every later write-side call fails at once, in its first poll.
        let write = poll_once(&mut Box::pin(write_chunk(&mut conn))).await;
        assert!(
            matches!(&write, Poll::Ready(Err(error)) if error.kind() == io::ErrorKind::TimedOut),
            "{write:?}"
        );
        let flush = poll_once(&mut std::future::poll_fn(|cx| {
            Pin::new(&mut conn).poll_flush(cx)
        }))
        .await;
        assert!(
            matches!(&flush, Poll::Ready(Err(error)) if error.kind() == io::ErrorKind::TimedOut),
            "{flush:?}"
        );
    }

    /// Accepts one connection and reads nothing until `go` gives it a count
    /// of bytes. Then it reads that many, fires `read`, and goes on reading
    /// to the end of the stream. If the stream ends first, it drops `read`
    /// unfired. Given what the client wrote, it fires `read` once the
    /// client's socket has drained.
    async fn late_reader() -> (
        SocketAddr,
        tokio::sync::oneshot::Sender<usize>,
        tokio::sync::oneshot::Receiver<()>,
    ) {
        let listener = TcpListener::bind((LOCALHOST, 0)).await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (go, wait) = tokio::sync::oneshot::channel::<usize>();
        let (read, done) = tokio::sync::oneshot::channel::<()>();
        tokio::spawn(async move {
            let Ok((mut stream, _)) = listener.accept().await else {
                return;
            };
            let Ok(mut left) = wait.await else {
                return;
            };
            let mut buf = vec![0; 1 << 20];
            let mut read = Some(read);
            loop {
                if left == 0
                    && let Some(read) = read.take()
                {
                    let _ = read.send(());
                }
                match tokio::io::AsyncReadExt::read(&mut stream, &mut buf).await {
                    Ok(n) if n > 0 => left = left.saturating_sub(n),
                    _ => return,
                }
            }
        });
        (addr, go, done)
    }

    /// The clock is frozen, and moves past the limit once a write waits.
    #[tokio::test(start_paused = true)]
    async fn a_write_past_the_limit_fails_even_when_the_socket_is_ready() {
        let _frozen = Frozen::new();
        let (addr, go, done) = late_reader().await;
        let mut conn = connect(&stalling(HttpVersion::Http1), &format!("http://{addr}/"))
            .await
            .unwrap();

        // Fill the socket until a write waits, then drop that write. The
        // wait keeps running inside the connection.
        let written = std::future::poll_fn(|cx| Poll::Ready(fill(&mut conn, cx))).await;

        // Nothing polls the connection while the limit passes.
        tokio::time::advance(2 * STALL).await;

        // The socket has room again.
        go.send(written).unwrap();
        done.await.unwrap();

        let write = write_chunk(&mut conn).await;
        assert_eq!(write.unwrap_err().kind(), io::ErrorKind::TimedOut);
    }

    /// Writes 64 KiB chunks to `conn`, polled with `cx`, until a write
    /// waits, and gives how many bytes it wrote. A failed or empty write
    /// fails the test, so a broken socket can't keep it writing.
    fn fill(conn: &mut Conn, cx: &mut Context<'_>) -> usize {
        let chunk = [0; 64 * 1024];
        let mut written = 0;
        loop {
            match Pin::new(&mut *conn).poll_write(cx, &chunk) {
                Poll::Pending => return written,
                Poll::Ready(Ok(0)) => panic!("the socket took nothing"),
                Poll::Ready(Ok(n)) => written += n,
                Poll::Ready(Err(error)) => panic!("the write failed: {error}"),
            }
        }
    }

    /// Counts its wakes.
    #[derive(Default)]
    struct Wakes(AtomicUsize);

    impl std::task::Wake for Wakes {
        fn wake(self: Arc<Self>) {
            self.wake_by_ref();
        }

        fn wake_by_ref(self: &Arc<Self>) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    /// A flush that ends a write that waited wakes its task once, since
    /// hyper may not poll the connection again by itself (see
    /// `Conn::poll_flush`). A later flush, with no write waiting, wakes
    /// nothing. The writes poll with a waker that does nothing, so only the
    /// flushes can wake the counted one: a socket's flush registers none.
    #[tokio::test]
    async fn a_flush_that_ends_a_waiting_write_wakes_its_task_once() {
        // Its server never reads, and the limit is far off.
        let url = format!("http://{}/", tcp_server().await);
        let mut conn = connect(&plain(), &url).await.unwrap();
        let info = conn.info();
        fill(&mut conn, &mut Context::from_waker(Waker::noop()));
        assert!(info.write_waiting());

        let wakes = Arc::new(Wakes::default());
        let waker = Waker::from(wakes.clone());
        let mut counted = Context::from_waker(&waker);
        let flushed = Pin::new(&mut conn).poll_flush(&mut counted);
        assert!(matches!(flushed, Poll::Ready(Ok(()))));
        assert!(!info.write_waiting());
        assert_eq!(wakes.0.load(Ordering::SeqCst), 1, "the flush woke its task");

        let flushed = Pin::new(&mut conn).poll_flush(&mut counted);
        assert!(matches!(flushed, Poll::Ready(Ok(()))));
        assert_eq!(
            wakes.0.load(Ordering::SeqCst),
            1,
            "a later flush wakes nothing"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_waiting_write_shows_in_the_connections_info() {
        let (addr, go, done) = late_reader().await;
        // The limit is far off, so the wait never fails here.
        let mut conn = connect(&plain(), &format!("http://{addr}/")).await.unwrap();
        let info = conn.info();
        assert!(!info.write_waiting());

        let chunk = [0; 64 * 1024];
        let mut written = 0;
        loop {
            let polled =
                std::future::poll_fn(|cx| Poll::Ready(Pin::new(&mut conn).poll_write(cx, &chunk)))
                    .await;
            match polled {
                Poll::Pending => break,
                Poll::Ready(Ok(0)) => panic!("the socket took nothing"),
                Poll::Ready(Ok(n)) => written += n,
                Poll::Ready(Err(error)) => panic!("the write failed: {error}"),
            }
            assert!(!info.write_waiting(), "a write that went through");
        }
        assert!(info.write_waiting());

        go.send(written).unwrap();
        tokio::time::timeout(Duration::from_secs(5), done)
            .await
            .expect("the server drained the socket")
            .unwrap();
        // A write that goes through doesn't end the wait: hyper may still
        // hold bytes, and it flushes only once it has written them all.
        write_chunk(&mut conn).await.unwrap();
        assert!(info.write_waiting());
        std::future::poll_fn(|cx| Pin::new(&mut conn).poll_flush(cx))
            .await
            .unwrap();
        assert!(!info.write_waiting());
    }

    /// A write that moves ends the stall limit's wait, and the next write
    /// that waits counts from its own first `Pending`. The test moves the
    /// clock itself. The limit is far longer than the test runs, so no
    /// wait's timer fires.
    #[tokio::test]
    async fn a_write_that_moves_starts_the_stall_limit_afresh() {
        let limit = Duration::from_secs(60);
        let mut stall = StallLimit::new(limit);
        let mut cx = Context::from_waker(Waker::noop());
        let waits = || Poll::<io::Result<usize>>::Pending;
        let t0 = tokio::time::Instant::now();

        // A write waits, and moves three quarters of the limit later.
        assert!(stall.pass(&mut cx, waits(), || t0).is_pending());
        let moved = t0 + limit * 3 / 4;
        assert!(!stall.over(|| moved));
        let wrote = stall.pass(&mut cx, Poll::Ready(Ok(1)), || moved);
        assert!(matches!(wrote, Poll::Ready(Ok(1))));

        // With no write waiting, no limit runs, however long that lasts.
        let next = moved + limit * 2;
        assert!(!stall.over(|| next), "no wait runs once a write moved");

        // The next write waits from its own first `Pending`.
        assert!(stall.pass(&mut cx, waits(), || next).is_pending());
        let almost = next + limit * 3 / 4;
        assert!(!stall.over(|| almost), "the wait counts from `next`");
        assert!(stall.pass(&mut cx, waits(), || almost).is_pending());

        // It fails at its own limit, and every later call fails.
        let failed = stall.pass(&mut cx, waits(), || next + limit);
        assert!(
            matches!(&failed, Poll::Ready(Err(error)) if error.kind() == io::ErrorKind::TimedOut),
            "{failed:?}"
        );
        assert!(stall.over(|| next + limit));
    }

    /// A limit past about 30 years ends at 30 years, as tokio's `sleep`
    /// caps a delay, even one too long to add to the clock.
    #[tokio::test]
    async fn a_stall_limit_past_30_years_ends_at_30_years() {
        let mut cx = Context::from_waker(Waker::noop());
        let second = Duration::from_secs(1);
        let t0 = tokio::time::Instant::now();
        for limit in [LONGEST_STALL + second * 86400 * 365, Duration::MAX] {
            let mut stall = StallLimit::new(limit);
            let waits = stall.pass(&mut cx, Poll::<io::Result<usize>>::Pending, || t0);
            assert!(waits.is_pending(), "{limit:?}");
            assert!(!stall.over(|| t0 + LONGEST_STALL - second), "{limit:?}");
            assert!(stall.over(|| t0 + LONGEST_STALL + second), "{limit:?}");
        }
    }

    /// Writes to `conn` until a write waits, moves a frozen clock past three
    /// stall limits, and checks the write still waits.
    async fn still_waits_past_the_limit(conn: &mut Conn) {
        let mut writing = Box::pin(write_until_error(conn));
        assert!(poll_once(&mut writing).await.is_pending(), "a write waits");
        tokio::time::advance(3 * STALL).await;
        assert!(
            poll_once(&mut writing).await.is_pending(),
            "the stalled write was still waiting"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn an_http2_connection_has_no_stall_limit() {
        let _frozen = Frozen::new();
        let url = format!("http://{}/", deaf_server().await);
        let mut conn = connect(&stalling(HttpVersion::Http2), &url).await.unwrap();
        still_waits_past_the_limit(&mut conn).await;
    }

    #[tokio::test(start_paused = true)]
    async fn an_alpn_h2_connection_has_no_stall_limit() {
        let _frozen = Frozen::new();
        let (roots, ca) = ca();
        let addr = tls_server(leaf(&ca, &localhost_san()), &[b"h2"]).await;
        let tls = client_config(Verification::Roots(roots), HttpVersion::Auto);
        let connector = Connector::new(tls, HttpVersion::Auto, STALL);
        let mut conn = connect(&connector, &format!("https://{addr}/"))
            .await
            .unwrap();
        assert!(conn.is_h2());
        still_waits_past_the_limit(&mut conn).await;
    }
}
