//! HTTP/2 on h2, through the stream gate.
//!
//! - **The connection** is h2's client handshake over the connector's stream,
//!   wrapped in `TokioIo`, with the settings hyper's client uses except one:
//!   until the server's first `SETTINGS` arrive, a new connection assumes no
//!   stream, where hyper assumes 100, so its first request waits for them.
//!   Its task runs on the Tokio runtime. After each poll of h2's connection,
//!   the task gives the gate the server's current limit: 0 until those
//!   `SETTINGS`, then the limit they set, or none when they set none. It then
//!   polls a sender of its own, with a waker that does nothing, to learn of a
//!   `GOAWAY` or a connection error. Either retires the connection: it takes
//!   no more streams and its gate closes, while its open streams go on. So
//!   does the end of the connection, and the task's drop with its runtime,
//!   which nothing else would see. When the last handle the pool and its
//!   hops hold is gone, the task drops its sender, so h2 closes the
//!   connection once its streams end. From when no stream is left, h2 has
//!   [`CLOSE_GRACE`] to close it, and then the task drops it, which closes
//!   the socket even when the peer has stopped reading.
//! - **A request** is handed to h2 as hyper's HTTP/2 client handed it, but
//!   for its `Host`: the URI stays absolute, for h2 to turn into the
//!   pseudo-headers, the headers go as `prepare` made them, `content-length`
//!   follows hyper's rule but is never added to a `TRACE`, and an empty body
//!   ends the stream with the head.
//!   A `Host` the request sets is the URI's authority instead of the URL's,
//!   and isn't sent as a header (RFC 9113 §8.3.1). The hop builds this head,
//!   and the clone of the connection's sender it goes on, before it waits at
//!   the gate. Each request goes on a fresh clone, so h2's rule of one
//!   waiting stream per sender never turns one down.
//! - **The head** is the final response. h2 would skip every interim
//!   (`1xx`) response unseen, so the hop looks at each one first: a `101`
//!   fails it as `protocol` and resets its stream with `PROTOCOL_ERROR`,
//!   since HTTP/2 has no `101` (RFC 9113 §8.6), and any other is skipped,
//!   up to [`MAX_INTERIMS`]. One more fails the hop as `protocol`, with its
//!   own text, and resets its stream with `ENHANCE_YOUR_CALM`. Either reset
//!   goes out only while the stream is still open: once the request has
//!   gone and the server has ended the stream, h2 sends none, and the
//!   connection stays usable (see [`Exchange::poll_interim`]).
//! - **Field sections** that h2 hands over for a response are checked for
//!   what h2 lets through: a value that starts or ends with a space or a
//!   tab (RFC 9113 §8.2.1), or a `te` field, which only a request may carry
//!   (§8.2.2). Either makes the response malformed (§8.1.1). A malformed
//!   interim or final head fails the hop as `protocol` before the executor
//!   sees the head, so none of its `Set-Cookie` values reach the jar, and
//!   malformed trailers fail its body as `protocol`. Either resets the
//!   stream with `PROTOCOL_ERROR` while it is still open. h2 cuts trailers
//!   that reach its header list setting to the fields that fit, without a
//!   word, so a field past the cut is never seen here. Nor is a field h2
//!   drops without refusing the response: the pseudo-header fields that
//!   open a trailer section (RFC 9113 §8.3), one of each name; those
//!   defined for requests that open a head, one of each name, since h2
//!   keeps only a head's `:status`; and a field h2 would refuse a section
//!   for (a connection-specific field, a `te` other than `trailers`, a
//!   misplaced or repeated pseudo-header field) when the frame that holds
//!   it ends inside a later field. HTTP/1.1 needs no such check: hyper trims
//!   a value's outer spaces and tabs, and `TE` is a legal hop-by-hop field
//!   there.
//! - **The body** goes in chunks of the capacity h2 assigns, inside the hop:
//!   alongside the wait for the head, then inside the response body. A hop
//!   that ends stops its upload.
//! - **The response body** gives each data frame's capacity back to h2 as it
//!   is read. Every error h2 gives while it is read fails it, a reset with
//!   `NO_ERROR` too, so a body cut short never counts as complete. A server
//!   that answers before reading the whole request ends its response with
//!   `END_STREAM`, then resets the stream with `NO_ERROR` (RFC 9113 §8.1):
//!   h2 keeps that end through the reset, so the body ends cleanly.
//! - **A `204` or `304`** has no content (RFC 9110 §6.4.1), and ends at its
//!   header section, with no trailers (RFC 9110 §15.3.5 and §15.4.5). So a
//!   `DATA` payload or trailers on one fail its body as `protocol` and reset
//!   its stream with `PROTOCOL_ERROR` (RFC 9113 §8.1.1), if it is still
//!   open. A payload fails it at once: it counts as received, but it is
//!   never handed on, so never decoded. Every error h2 gives fails it too,
//!   as on any other response. So for a request other than `HEAD`, one
//!   that declares a `content-length` above 0, which RFC 9113 §8.1.1 allows,
//!   must end on its `HEADERS` frame: h2 refuses one that ends on an empty
//!   `DATA` frame, and it fails as `protocol`. h2 ignores that length on a
//!   response to `HEAD`, which may end either way (see
//!   [`Streaming::poll_frame`]).
//!
//! Each stream's handles drop before its slot, so the slot of a stream that
//! ended normally never frees while h2 still counts that stream. The
//! request's own handle is among them: it is held, after its upload, until
//! the body ends. h2 counts a stream that ends with a reset, because its hop
//! ended early, the server answered before the upload was done, or a `204`
//! or `304` carried content or trailers, until the connection's task writes
//! the reset, so the request that takes its slot waits for that write.

use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::task::{Context, Poll, Waker, ready};
use std::time::Duration;

use bytes::Bytes;
use h2::client::{Builder, Connection, ResponseFuture, SendRequest};
use h2::{Reason, RecvStream, SendStream};
use http::header::{CONTENT_LENGTH, HOST, TE};
use http::uri::Authority;
use http::{HeaderMap, HeaderValue, Method, Request, Response, StatusCode, Uri};
use hyper::body::Frame;
use hyper_util::rt::TokioIo;
use tokio::time::Sleep;

use vush_core::protocol::Failure;

use super::BoxError;
use super::gate::{Gate, Slot};
use super::handoff::{Giver, Taker, handoff};
use crate::connector::{Conn, ConnInfo};
use crate::executor::H2_HEADER_LIST_BYTES;

/// The streams a new connection assumes until the server's first `SETTINGS`:
/// none, so no request is handed to h2 before the server has said how many
/// streams it allows. A server may allow none at first (RFC 9113 §6.5.2).
const INITIAL_MAX_SEND_STREAMS: usize = 0;
/// The receive window of each stream: 2 MiB, as hyper's.
const STREAM_WINDOW: u32 = 2_097_152;
/// The receive window of the connection: 5 MiB, as hyper's.
const CONNECTION_WINDOW: u32 = 5_242_880;
/// The largest frame the server may send: 16 KiB, as hyper's.
const MAX_FRAME_SIZE: u32 = 16_384;
/// The most body bytes h2 buffers for one stream: 1 MiB, as hyper's. It is
/// also the most capacity a body asks for at a time.
const MAX_SEND_BUFFER: usize = 1_048_576;

/// The connection's h2 client, over the connector's stream.
pub(super) type H2Connection = Connection<TokioIo<Conn>, Bytes>;

/// Runs h2's client handshake on `conn`. It writes the preface to the
/// stream itself, and the client's `SETTINGS` into the connection's buffer,
/// which the connection's task sends. The connection takes no stream until
/// the server's first `SETTINGS` arrive, which costs its first request up to
/// about one round trip (not measured). Against a server that never sends
/// them, its hops wait at its gate until they time out in `connect`.
pub(super) async fn handshake(conn: Conn) -> Result<(SendRequest<Bytes>, H2Connection), h2::Error> {
    let mut builder = Builder::new();
    // hyper also sets `max_local_error_reset_streams` to 1024, which is h2's
    // default. Push, an adaptive window and pings stay off.
    builder
        .initial_max_send_streams(INITIAL_MAX_SEND_STREAMS)
        .initial_window_size(STREAM_WINDOW)
        .initial_connection_window_size(CONNECTION_WINDOW)
        .max_frame_size(MAX_FRAME_SIZE)
        .max_send_buffer_size(MAX_SEND_BUFFER)
        // h2 refuses a header list once its size reaches this setting, so
        // it gets one byte more than the limit, which a list may reach.
        .max_header_list_size(H2_HEADER_LIST_BYTES + 1)
        .enable_push(false);
    builder.handshake(TokioIo::new(conn)).await
}

/// The head h2 is handed for `request`. A `Host` the request sets becomes
/// the head's authority, which h2 sends as `:authority`, in place of the
/// URL's, and isn't sent as a header: RFC 9113 §8.3.1 forbids a `Host` that
/// differs from `:authority`. Only the head changes: the connection, and
/// everything else that follows the URL, keep the URL's authority. It sets
/// `content-length` when the request has none and either the body isn't
/// empty or the method defines a body, which `GET`, `HEAD`, `DELETE` and
/// `CONNECT` don't: hyper's rule. Nor does `TRACE`, which can't have one
/// (RFC 9110 §9.3.8), so a `TRACE` gets no `content-length`, as RFC 9110
/// §8.6 asks and as over HTTP/1.1. Hyper's rule would send `0`.
pub(super) fn h2_request(request: &Request<Bytes>) -> Request<()> {
    let mut head = Request::new(());
    *head.method_mut() = request.method().clone();
    *head.uri_mut() = request.uri().clone();
    *head.headers_mut() = request.headers().clone();
    // `prepare` lets a request hold one `Host` at most.
    if let Some(host) = head.headers_mut().remove(HOST)
        && let Some(uri) = with_authority(head.uri(), &host)
    {
        *head.uri_mut() = uri;
    }
    let len = request.body().len();
    let defines_a_body = !matches!(
        *request.method(),
        Method::GET | Method::HEAD | Method::DELETE | Method::CONNECT | Method::TRACE
    );
    if (len != 0 || defines_a_body) && !head.headers().contains_key(CONTENT_LENGTH) {
        // `prepare` caps the headers far below the map's limit, so the
        // insert can't fail.
        let _ = head
            .headers_mut()
            .try_insert(CONTENT_LENGTH, HeaderValue::from(len));
    }
    head
}

/// `uri` with `host` as its authority, keeping its scheme, path and query.
/// `prepare` refuses a `Host` that isn't an authority with no user name or
/// password, so it gives `None` only for a request that skipped `prepare`,
/// which then keeps the URL's authority and still sends no `Host`.
fn with_authority(uri: &Uri, host: &HeaderValue) -> Option<Uri> {
    let mut parts = uri.clone().into_parts();
    parts.authority = Some(Authority::try_from(host.as_bytes()).ok()?);
    Uri::from_parts(parts).ok()
}

/// What an HTTP/2 connection's task shares with the pool and its hops.
pub(super) struct Link {
    /// The gate every stream on the connection goes through.
    pub(super) gate: Arc<Gate>,
    /// Set once the connection takes no more streams.
    draining: AtomicBool,
    /// Set once the server sent `GOAWAY`.
    goaway: AtomicBool,
    /// Set once h2 took a request on the connection.
    opened: AtomicBool,
    /// How many hops are handing h2 a request now (see [`Link::record_open`]).
    opening: AtomicUsize,
}

impl Link {
    /// Marks the connection as taking no more streams, because the server
    /// sent `GOAWAY` when `goaway`.
    pub(super) fn drain(&self, goaway: bool) {
        if goaway {
            self.goaway.store(true, Ordering::SeqCst);
        }
        self.draining.store(true, Ordering::SeqCst);
    }

    /// Whether the connection takes no more streams.
    pub(super) fn is_draining(&self) -> bool {
        self.draining.load(Ordering::SeqCst)
    }

    /// What follows for a request that never reached this connection, as
    /// [`after_unsent`](super::after_unsent) says: `None` to try another
    /// connection, or the hop's failure. Only a hop for which the connection
    /// is fresh asks whether it drained, so only it can wait (see
    /// [`Link::drained`]): a hop on a reused connection moves at once. It is
    /// called only once the gate has closed, as both callers in `try_h2` do.
    pub(super) async fn unsent(&self, fresh: bool) -> Option<Failure> {
        super::after_unsent(fresh, fresh && self.drained().await)
    }

    /// Whether the connection turned requests down because of a `GOAWAY`,
    /// after it had opened at least one stream. Only when the server sent
    /// `GOAWAY` and no open is recorded yet does it wait, yielding, until no
    /// hop is handing h2 a request: h2 may have sent one that its hop has
    /// yet to record. A hand-over waits for nothing but h2's lock, so the
    /// wait is short, and the hop's deadline bounds it. The gate has closed
    /// by then, so only hops already granted a slot can still be opening, and
    /// no new open can start, so the wait ends.
    async fn drained(&self) -> bool {
        if !self.goaway.load(Ordering::SeqCst) {
            return false;
        }
        loop {
            if self.opened.load(Ordering::SeqCst) {
                return true;
            }
            if self.opening.load(Ordering::SeqCst) == 0 {
                // An open that ended since the load above recorded first.
                return self.opened.load(Ordering::SeqCst);
            }
            tokio::task::yield_now().await;
        }
    }

    /// Runs `open`, which hands h2 a request, counted as an open in
    /// progress, and records an open h2 took before it stops counting it. h2
    /// may send the request, and the server answer with `GOAWAY`, before
    /// `open` returns, so [`Link::drained`] waits for it. The count takes no
    /// lock, so a hop hands h2 its request in the poll that checked its
    /// deadline. Only h2's `send_request` waits, for the connection's lock
    /// (see [`H2Conn::open`]). An open h2 turns down records nothing, so a
    /// server that answers every new connection with `GOAWAY` still fails a
    /// hop on its fresh connection.
    fn record_open<T, E>(&self, open: impl FnOnce() -> Result<T, E>) -> Result<T, E> {
        let _counted = Opening::new(&self.opening);
        let result = open();
        if result.is_ok() {
            self.opened.store(true, Ordering::SeqCst);
        }
        result
    }
}

/// An open in progress, counted in its link's `opening` until it drops, even
/// by a panic in h2.
struct Opening<'a>(&'a AtomicUsize);

impl<'a> Opening<'a> {
    fn new(count: &'a AtomicUsize) -> Self {
        count.fetch_add(1, Ordering::SeqCst);
        Self(count)
    }
}

impl Drop for Opening<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

/// An HTTP/2 connection, as the pool holds it and hands it to hops. It holds
/// a host through its sender, so it has no `Debug`.
pub(super) struct H2Conn {
    sender: SendRequest<Bytes>,
    pub(super) link: Arc<Link>,
    pub(super) info: Arc<ConnInfo>,
    /// Under `http1` and `auto`, the owner ID of the hop whose connect made
    /// the connection, for which it is fresh. `None` under `http2`.
    pub(super) owner: Option<u64>,
    /// Dropped with the last handle, which tells the task to let h2 close the
    /// connection once its streams end, and to drop it [`CLOSE_GRACE`] after
    /// that if h2 hasn't closed it by then (see [`Task`]).
    _alive: Giver<()>,
    /// Told once, just before [`H2Conn::sender`] next clones, so that a test
    /// can wait for a hop to reach its clone. The send never waits. Only in
    /// test builds.
    #[cfg(test)]
    pub(super) cloning: std::sync::Mutex<Option<std::sync::mpsc::Sender<()>>>,
}

/// A request h2 took: its response, and the stream its body goes on.
pub(super) struct Opened {
    response: ResponseFuture,
    stream: SendStream<Bytes>,
}

impl Opened {
    /// Whether the request opened the connection's first stream, so its hop
    /// takes the connection's setup. h2 gives a request its stream ID inside
    /// `send_request`, under its own lock, in the order it takes requests,
    /// and a client's first stream is 1. So exactly one request is first,
    /// whichever thread hands its request over first, and whatever it does
    /// between `send_request` and taking the setup. A request h2 turns down
    /// gets no ID, so it can't use up stream 1: h2 gives the ID only after
    /// its checks on the connection, and `prepare` refuses every header that
    /// would fail the checks after.
    pub(super) fn is_first(&self) -> bool {
        u32::from(self.response.stream_id()) == 1
    }
}

/// Why h2 turned a request down: the connection can take no more streams.
/// `prepare` refuses every header h2 would turn down, and every URL is
/// absolute, so h2 turns a request down only for its connection: after a
/// `GOAWAY` or a connection error, or once its stream IDs are used up.
pub(super) struct Refused {
    /// Whether the server's `GOAWAY` was the cause.
    pub(super) goaway: bool,
}

impl H2Conn {
    /// A clone of the connection's sender, for one request (see
    /// [`H2Conn::open`]). h2 locks the connection to make it, and to drop
    /// it, so it may wait for whatever holds that lock.
    pub(super) fn sender(&self) -> SendRequest<Bytes> {
        #[cfg(test)]
        if let Some(cloning) = self.cloning.lock().unwrap().take() {
            let _ = cloning.send(());
        }
        self.sender.clone()
    }

    /// Hands h2 `head`, which [`h2_request`] built, on `sender`, which
    /// [`H2Conn::sender`] made. `end_of_stream`, for an empty body, ends the
    /// stream with the head. The hop made both before its deadline check, so
    /// between that check and h2 taking the request there is only the open's
    /// count, never a copy of the request or a wait of the hop's own. The one
    /// wait left is h2's: `send_request` takes the connection's lock as part
    /// of the hand-over, and no check can follow it, so a hop that waits
    /// there past its deadline still hands its request over. `sender` drops
    /// once the open is recorded, after the hand-over.
    pub(super) fn open(
        &self,
        mut sender: SendRequest<Bytes>,
        head: Request<()>,
        end_of_stream: bool,
    ) -> Result<Opened, Refused> {
        match self
            .link
            .record_open(|| sender.send_request(head, end_of_stream))
        {
            Ok((response, stream)) => Ok(Opened { response, stream }),
            Err(error) => Err(Refused {
                goaway: error.is_go_away() && error.is_remote(),
            }),
        }
    }
}

/// Spawns the task that runs `connection`, and gives its handle, which
/// holds `owner` (see [`H2Conn::owner`]). The task calls `retire` when
/// h2 turns its probe down, with whether a `GOAWAY` was the cause, and when
/// the connection ends. A task dropped before either, with its runtime,
/// calls it as it drops. A runtime that is shutting down drops a new task at
/// once, inside the spawn, and `retire` takes the pool's lock, so `start`
/// must never be called under that lock. `open_h2` calls it from a
/// connect's task, holding no lock.
///
/// Once every handle is gone and no stream is open, the connection has
/// `grace` to close, and the task drops it after that, which closes the
/// socket (see [`Task`]). `open_h2` gives [`CLOSE_GRACE`].
pub(super) fn start<R>(
    sender: SendRequest<Bytes>,
    connection: H2Connection,
    info: Arc<ConnInfo>,
    owner: Option<u64>,
    grace: Duration,
    retire: R,
) -> Arc<H2Conn>
where
    R: FnMut(&Arc<Link>, bool) + Send + Unpin + 'static,
{
    let link = Arc::new(Link {
        // 0 until the task reads the server's first `SETTINGS`.
        gate: Gate::new(connection.max_concurrent_send_streams()),
        draining: AtomicBool::new(false),
        goaway: AtomicBool::new(false),
        opened: AtomicBool::new(false),
        opening: AtomicUsize::new(0),
    });
    let (alive, handles_gone) = handoff();
    tokio::spawn(Task {
        connection,
        probe: Some(sender.clone()),
        handles_gone: Some(handles_gone),
        grace,
        closing: None,
        link: link.clone(),
        retire,
        retired: false,
    });
    Arc::new(H2Conn {
        sender,
        link,
        info,
        owner,
        _alive: alive,
        #[cfg(test)]
        cloning: std::sync::Mutex::new(None),
    })
}

/// How long an HTTP/2 connection has to close once every handle is gone
/// and no stream is open on it: 1 s. h2 then sends `GOAWAY` and shuts the
/// socket down, which it does at once while the socket takes writes. A
/// peer that has stopped reading, with the socket's send buffer full, would
/// keep that flush, and the socket, pending for ever, so the task drops the
/// connection once the grace is over.
pub(super) const CLOSE_GRACE: Duration = Duration::from_secs(1);

/// An HTTP/2 connection's task.
///
/// Once every [`H2Conn`] handle is gone, however the pool let the connection go
/// (by its idle sweep, at a checkout that finds it stale, as a spare from ALPN,
/// by a retire after a `GOAWAY` or a connection error, or with the pool), the
/// task drops its probe, so h2 sees its last sender gone and closes the
/// connection once its streams end. Streams still open then go on, bounded by
/// their hops' deadlines. Once none is left, when the gate is idle, the task
/// gives the connection `grace` to close. If it hasn't ended by then, the task
/// drops it, which closes the socket. The gate wakes the task when it becomes
/// idle (see [`Gate::poll_idle`]), so the task needn't rely on the order h2's
/// handles and the slot drop in, and it never wakes itself while a stream is
/// open.
struct Task<R: FnMut(&Arc<Link>, bool)> {
    connection: H2Connection,
    /// A sender of the task's own, polled after each poll of the connection.
    /// Dropped once the connection is retired, or every handle is gone.
    probe: Option<SendRequest<Bytes>>,
    /// Ready once every [`H2Conn`] handle has dropped. `None` once it was.
    handles_gone: Option<Taker<()>>,
    /// How long the connection has to close once no handle and no stream is
    /// left.
    grace: Duration,
    /// The grace's timer, from when no handle and no stream was left.
    closing: Option<Pin<Box<Sleep>>>,
    link: Arc<Link>,
    retire: R,
    /// Set once the task has called `retire`.
    retired: bool,
}

impl<R> Future for Task<R>
where
    R: FnMut(&Arc<Link>, bool) + Unpin,
{
    type Output = ();

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        let this = self.get_mut();
        loop {
            let ended = Pin::new(&mut this.connection).poll(cx).is_ready();
            // The server's `SETTINGS`, read in that poll, may have changed
            // its limit.
            this.link
                .gate
                .set_limit(this.connection.max_concurrent_send_streams());
            // h2 turns the probe down once the server sent `GOAWAY` or the
            // connection failed. The probe has no stream waiting, so it is
            // never `Pending`, and h2 keeps no waker of it.
            if let Some(probe) = &mut this.probe
                && let Poll::Ready(Err(error)) =
                    probe.poll_ready(&mut Context::from_waker(Waker::noop()))
            {
                (this.retire)(&this.link, error.is_go_away() && error.is_remote());
                this.retired = true;
                this.probe = None;
            }
            if ended {
                (this.retire)(&this.link, false);
                this.retired = true;
                return Poll::Ready(());
            }
            if let Some(handles_gone) = &mut this.handles_gone {
                if Pin::new(handles_gone).poll(cx).is_pending() {
                    return Poll::Pending;
                }
                this.handles_gone = None;
                if this.probe.take().is_some() {
                    // Polled again at once, so h2 sees its last sender gone.
                    continue;
                }
            }
            if this.closing.is_none() {
                // Woken by the gate when it becomes idle. No handle is left,
                // so no hop can take a slot again.
                ready!(this.link.gate.poll_idle(cx));
                this.closing = Some(Box::pin(tokio::time::sleep(this.grace)));
            }
            if let Some(closing) = &mut this.closing {
                ready!(closing.as_mut().poll(cx));
            }
            // The grace is over: dropping the connection closes the socket.
            if !this.retired {
                (this.retire)(&this.link, false);
                this.retired = true;
            }
            return Poll::Ready(());
        }
    }
}

impl<R> Drop for Task<R>
where
    R: FnMut(&Arc<Link>, bool),
{
    /// A task dropped before it retired its connection, with its runtime, is
    /// never polled again. Without a retire, the connection would stay in its
    /// origin, taking streams, and its gate would never close. Retiring it
    /// sends the hops waiting at its gate on, and no later hop finds it. Its
    /// fields, h2's connection among them, drop after, outside every lock.
    fn drop(&mut self) {
        if !self.retired {
            (self.retire)(&self.link, false);
        }
    }
}

/// A hop's wait for its response head, with its body going out meanwhile.
/// Its fields drop in order, h2's handles before the slot.
pub(super) struct Exchange {
    response: ResponseFuture,
    /// The request's stream, which goes on into the body when the head
    /// arrives (see [`Streaming::send`]).
    send: Option<SendStream<Bytes>>,
    upload: Option<Upload>,
    /// The interim responses skipped so far, over every poll.
    interims: usize,
    slot: Option<Slot>,
}

impl Exchange {
    /// The exchange of a request h2 took on the stream `slot` holds, with
    /// `body` to send. `sent` counts the body bytes handed to h2.
    pub(super) fn new(opened: Opened, body: Bytes, sent: Arc<AtomicU64>, slot: Slot) -> Self {
        let Opened { response, stream } = opened;
        // An empty body ended the stream with the head.
        let upload = if body.is_empty() {
            None
        } else {
            Some(Upload { rest: body, sent })
        };
        Self {
            response,
            send: Some(stream),
            upload,
            interims: 0,
            slot: Some(slot),
        }
    }
}

impl Future for Exchange {
    type Output = Result<Response<H2Body>, BoxError>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        if let Some(upload) = &mut this.upload
            && let Some(send) = &mut this.send
            && upload.poll(send, cx).is_ready()
        {
            this.upload = None;
        }
        ready!(this.poll_interim(cx))?;
        let head = ready!(Pin::new(&mut this.response).poll(cx))?;
        // Before anyone sees the head, so none of its `Set-Cookie` values
        // reach the jar.
        if malformed_fields(head.headers()) {
            if let Some(send) = &mut this.send {
                send.send_reset(Reason::PROTOCOL_ERROR);
            }
            return Poll::Ready(Err(BoxError::from(h2::Error::from(Reason::PROTOCOL_ERROR))));
        }
        let (Some(send), Some(slot)) = (this.send.take(), this.slot.take()) else {
            unreachable!("an exchange is polled until its head");
        };
        let upload = this.upload.take();
        let no_content = matches!(
            head.status(),
            StatusCode::NO_CONTENT | StatusCode::NOT_MODIFIED
        );
        Poll::Ready(Ok(head.map(|recv| H2Body {
            stream: Some(Streaming {
                recv,
                send,
                upload,
                data_done: false,
                no_content,
                _slot: slot,
            }),
        })))
    }
}

impl Exchange {
    /// Looks at each interim (`1xx`) response h2 has queued, in order (see
    /// [`look_at_interims`]). h2's wait for the head, `ResponseFuture`'s
    /// `poll`, skips every one queued ahead of the final response without a
    /// look, so it is polled only once this is ready: when the final
    /// response is next, or the stream can give none.
    ///
    /// - **A `101`** fails the exchange as `protocol` and resets the stream
    ///   with `PROTOCOL_ERROR`, since HTTP/2 has no `101` (RFC 9113 §8.6).
    /// - **One with malformed fields** (see [`malformed_fields`]) fails it
    ///   the same way, as RFC 9113 §8.1.1 asks.
    /// - **Any other** is skipped, up to [`MAX_INTERIMS`] over the whole
    ///   exchange. The next one fails it with [`TooManyInterims`], and resets
    ///   the stream with `ENHANCE_YOUR_CALM`: the server is generating
    ///   excessive load (RFC 9113 §7). So many interim responses aren't
    ///   malformed, so it isn't `PROTOCOL_ERROR`. Once reset, h2 ignores the
    ///   stream's later frames, and it drops what it queued when the hop
    ///   lets the stream go. The hop looks at no more than one past the cap,
    ///   over all its polls.
    ///
    /// Either reset goes out only while the stream is still open. The
    /// server may have ended the stream before the hop looks, with a final
    /// response right behind the 17th: the hop fails all the same, but once
    /// the request has gone and the server has ended the stream, h2 sends no
    /// reset, and the connection stays usable.
    ///
    /// h2 itself queues interim responses without a cap until the hop reads
    /// them, and offers no way to set one. So what the connection reads in
    /// one batch, before the hop sees one past the cap, is still queued, and
    /// h2 drops it all at once, under the connection's lock, when the
    /// stream is reset or let go: a hop that fails or runs out of time
    /// there, and the connection's other streams, wait for that.
    ///
    /// While this is `Pending`, the wait for the head isn't polled, and the
    /// hop can't hang there: h2 has none queued, keeps the waker in the
    /// stream's one receive slot, the one the wait for the head uses, and
    /// wakes it whenever the stream gets a frame, is reset or ends, or the
    /// connection fails. An error h2 gives here, for a stream that failed,
    /// ends the look: the wait for the head gives the same one.
    fn poll_interim(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), BoxError>> {
        let response = &mut self.response;
        let found = ready!(look_at_interims(cx, &mut self.interims, |cx| {
            response
                .poll_informational(cx)
                .map(|interim| match interim {
                    Some(Ok(interim)) if malformed_fields(interim.headers()) => {
                        Some(Err(Malformed))
                    }
                    Some(Ok(interim)) => Some(Ok(interim.status())),
                    Some(Err(_)) | None => None,
                })
        }));
        let (reason, error) = match found {
            Interims::Done => return Poll::Ready(Ok(())),
            Interims::SwitchingProtocols | Interims::Malformed => (
                Reason::PROTOCOL_ERROR,
                BoxError::from(h2::Error::from(Reason::PROTOCOL_ERROR)),
            ),
            Interims::TooMany => (Reason::ENHANCE_YOUR_CALM, BoxError::from(TooManyInterims)),
        };
        if let Some(send) = &mut self.send {
            send.send_reset(reason);
        }
        Poll::Ready(Err(error))
    }
}

/// The most interim (`1xx`) responses a hop skips, over its whole
/// exchange: 16, several times what a real exchange sends, a `100` and a few
/// `103`s, yet few enough to bound what a server sending them without end
/// costs the hop.
const MAX_INTERIMS: usize = 16;

/// Why a hop failed at one interim response past [`MAX_INTERIMS`]. It fails
/// as `protocol`, with a text of its own.
#[derive(Debug)]
pub(crate) struct TooManyInterims;

impl fmt::Display for TooManyInterims {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("the server sent too many interim responses")
    }
}

impl std::error::Error for TooManyInterims {}

/// What [`look_at_interims`] found.
#[derive(Debug, PartialEq, Eq)]
enum Interims {
    /// The final response is next, or the stream can give none.
    Done,
    /// A `101`, which HTTP/2 doesn't have.
    SwitchingProtocols,
    /// An interim response whose fields are malformed.
    Malformed,
    /// One interim response past [`MAX_INTERIMS`].
    TooMany,
}

/// An interim response whose fields are malformed (see
/// [`malformed_fields`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Malformed;

/// Whether `fields`, a field section h2 handed over for a response, breaks
/// a rule h2 doesn't check there: a value that starts or ends with a space
/// or a tab (RFC 9113 §8.2.1), or a `te` field, which only a request may
/// carry (§8.2.2). h2 builds each value with `HeaderValue::from_bytes`,
/// which allows both, and lets `te: trailers` through on a response as on
/// a request. Either makes the response malformed (§8.1.1).
fn malformed_fields(fields: &HeaderMap) -> bool {
    fields.contains_key(TE)
        || fields.values().any(|value| {
            let bytes = value.as_bytes();
            matches!(bytes.first(), Some(b' ' | b'\t'))
                || matches!(bytes.last(), Some(b' ' | b'\t'))
        })
}

/// Looks at the interim responses `next` gives, in order: each one's
/// status, or [`Malformed`] for one whose fields are, then `None` once the
/// final response is next or the stream can give none. h2's
/// `poll_informational` is `next` for an exchange. It skips each one other
/// than a `101` or a malformed one, counted in `skipped` across polls, and
/// is `Pending` when `next` is. It is ready at a `101`, at a malformed one,
/// at a `None`, or at an interim response with [`MAX_INTERIMS`] skipped
/// already, so it never looks at more than one past the cap. A `101` and a
/// malformed one come first, so one past the cap fails as either all the
/// same.
fn look_at_interims(
    cx: &mut Context<'_>,
    skipped: &mut usize,
    mut next: impl FnMut(&mut Context<'_>) -> Poll<Option<Result<StatusCode, Malformed>>>,
) -> Poll<Interims> {
    loop {
        match ready!(next(cx)) {
            Some(Err(Malformed)) => return Poll::Ready(Interims::Malformed),
            Some(Ok(StatusCode::SWITCHING_PROTOCOLS)) => {
                return Poll::Ready(Interims::SwitchingProtocols);
            }
            Some(Ok(_)) if *skipped >= MAX_INTERIMS => return Poll::Ready(Interims::TooMany),
            Some(Ok(_)) => *skipped += 1,
            None => return Poll::Ready(Interims::Done),
        }
    }
}

/// The rest of a request body.
struct Upload {
    rest: Bytes,
    sent: Arc<AtomicU64>,
}

impl Upload {
    /// Hands h2 as much of the body as it has capacity for on `stream`, in
    /// chunks of the capacity it assigns. The last chunk ends the stream. It
    /// is ready once the whole body is handed over, or when the stream can
    /// take no more because it was reset or closed.
    fn poll(&mut self, stream: &mut SendStream<Bytes>, cx: &mut Context<'_>) -> Poll<()> {
        while !self.rest.is_empty() {
            let capacity = stream.capacity();
            if capacity == 0 {
                stream.reserve_capacity(self.rest.len().min(MAX_SEND_BUFFER));
                match ready!(stream.poll_capacity(cx)) {
                    Some(Ok(_)) => continue,
                    Some(Err(_)) | None => return Poll::Ready(()),
                }
            }
            let chunk = self.rest.split_to(capacity.min(self.rest.len()));
            let len = chunk.len() as u64;
            if stream.send_data(chunk, self.rest.is_empty()).is_err() {
                return Poll::Ready(());
            }
            self.sent.fetch_add(len, Ordering::Relaxed);
        }
        Poll::Ready(())
    }
}

/// An HTTP/2 response body. At its end, or when it fails, the stream's h2
/// handles drop, and then its slot.
pub(crate) struct H2Body {
    stream: Option<Streaming>,
}

/// A stream whose body is being read. Its fields drop in order, h2's handles
/// before the slot.
struct Streaming {
    recv: RecvStream,
    /// The request's stream, held until the body ends, so a response that
    /// breaks the rules can reset it with `PROTOCOL_ERROR` (see
    /// [`Streaming::poll_frame`]). Once the request has ended, h2 holds no
    /// capacity for it. A handle that isn't the stream's last does nothing
    /// when it drops, so holding this one changes nothing else: the
    /// stream's last handle still drops with this body.
    send: SendStream<Bytes>,
    upload: Option<Upload>,
    data_done: bool,
    /// Whether the response is a `204` or `304`, which has no content (RFC
    /// 9110 §6.4.1).
    no_content: bool,
    _slot: Slot,
}

/// Why the body of a `204` or `304` failed at a `DATA` payload, which it
/// can't have (RFC 9110 §6.4.1). The payload is never handed on, so it is
/// never decoded, but it arrived: the executor counts its `bytes` as
/// received before it classifies the failure. Its source is the
/// `PROTOCOL_ERROR` the stream was reset with, so it is classified as
/// `protocol`, as an error h2 raises itself is.
#[derive(Debug)]
pub(crate) struct NoContentRefused {
    /// The payload's length.
    pub(crate) bytes: usize,
    /// The stream error the stream was reset with.
    reset: h2::Error,
}

impl NoContentRefused {
    fn new(bytes: usize) -> Self {
        Self {
            bytes,
            reset: h2::Error::from(Reason::PROTOCOL_ERROR),
        }
    }
}

impl fmt::Display for NoContentRefused {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a response that has no content sent a payload")
    }
}

impl std::error::Error for NoContentRefused {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.reset)
    }
}

impl H2Body {
    /// The body's next frame. Data and trailers come as h2 gives them, and
    /// the stream is let go after the last, or at an error: h2's, or a
    /// [`NoContentRefused`].
    pub(super) fn poll_frame(
        &mut self,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, BoxError>>> {
        let Some(streaming) = &mut self.stream else {
            return Poll::Ready(None);
        };
        let polled = ready!(streaming.poll_frame(cx));
        if !matches!(&polled, Some(Ok(frame)) if frame.is_data()) {
            self.stream = None;
        }
        Poll::Ready(polled)
    }
}

impl Streaming {
    /// The body's next frame, from [`Streaming::poll_h2`]. Trailers with
    /// malformed fields (see [`malformed_fields`]) fail the body as
    /// `protocol` on any response, and reset the stream with
    /// `PROTOCOL_ERROR`, which h2 sends only while the request is still going
    /// out, since trailers end the stream. Then come the rules for a response
    /// that has no content:
    ///
    /// - **A payload fails it at once.** A `DATA` frame that isn't empty is
    ///   malformed on it (RFC 9113 §8.1.1), so it fails the body as
    ///   `protocol`, with a [`NoContentRefused`] that carries its length.
    ///   The frame is never handed on, so it is never decoded, and a payload
    ///   labelled with a coding it breaks can't hide why the body failed.
    ///   The hop still counts its bytes as received, from the error, as it
    ///   counts every frame that arrives. A failed hop has no response, so
    ///   those bytes reach none. The body ends there, so a later frame never
    ///   counts. The stream is reset with `PROTOCOL_ERROR`, the stream error
    ///   §8.1.1 asks for: dropping its handles alone would reset it with
    ///   `CANCEL`. h2 sends no reset for a stream that has already ended
    ///   both ways.
    /// - **Trailers fail it.** It ends at its header section, with no
    ///   trailers (RFC 9110 §15.3.5 and §15.4.5), so trailers fail the body
    ///   as `protocol`, and reset the stream with `PROTOCOL_ERROR` as a
    ///   payload does. Trailers end the stream, so h2 sends that reset only
    ///   while the request is still going out.
    /// - **Every error h2 gives fails it**, as on any other response. RFC
    ///   9113 §8.1.1 lets it declare a `content-length` above 0, which h2
    ///   lets go when `END_STREAM` comes on the head. When `END_STREAM` comes
    ///   on a `DATA` frame instead, h2 checks that length, and resets the
    ///   stream itself with `PROTOCOL_ERROR` before the reader sees anything:
    ///   for an empty frame, as for a payload that runs past the length or
    ///   ends short of it, and nothing it gives tells them apart. So for a
    ///   request other than `HEAD`, such a response must end on its head,
    ///   and one that ends on an empty `DATA` frame fails as `protocol`. h2
    ///   ignores the length on a response to `HEAD`, so there one may end
    ///   either way, though h2 still refuses any payload on it.
    fn poll_frame(&mut self, cx: &mut Context<'_>) -> Poll<Option<Result<Frame<Bytes>, BoxError>>> {
        let polled = ready!(self.poll_h2(cx));
        if let Some(Ok(frame)) = &polled
            && frame.trailers_ref().is_some_and(malformed_fields)
        {
            self.send.send_reset(Reason::PROTOCOL_ERROR);
            return Poll::Ready(Some(Err(BoxError::from(h2::Error::from(
                Reason::PROTOCOL_ERROR,
            )))));
        }
        if !self.no_content {
            return Poll::Ready(polled.map(|frame| frame.map_err(BoxError::from)));
        }
        Poll::Ready(match polled {
            Some(Ok(frame)) if frame.data_ref().is_some_and(|data| !data.is_empty()) => {
                self.send.send_reset(Reason::PROTOCOL_ERROR);
                let bytes = frame.data_ref().map_or(0, Bytes::len);
                Some(Err(BoxError::from(NoContentRefused::new(bytes))))
            }
            Some(Ok(frame)) if frame.is_trailers() => {
                self.send.send_reset(Reason::PROTOCOL_ERROR);
                Some(Err(BoxError::from(h2::Error::from(Reason::PROTOCOL_ERROR))))
            }
            polled => polled.map(|frame| frame.map_err(BoxError::from)),
        })
    }

    /// The body's next frame as h2 gives it.
    fn poll_h2(&mut self, cx: &mut Context<'_>) -> Poll<Option<Result<Frame<Bytes>, h2::Error>>> {
        if let Some(upload) = &mut self.upload
            && upload.poll(&mut self.send, cx).is_ready()
        {
            self.upload = None;
        }
        if !self.data_done {
            match ready!(self.recv.poll_data(cx)) {
                Some(Ok(data)) => {
                    // As hyper does, the window opens again as data is read.
                    let _ = self.recv.flow_control().release_capacity(data.len());
                    return Poll::Ready(Some(Ok(Frame::data(data))));
                }
                Some(Err(error)) => return Poll::Ready(Some(Err(error))),
                None => self.data_done = true,
            }
        }
        Poll::Ready(match ready!(self.recv.poll_trailers(cx)) {
            Ok(trailers) => trailers.map(|trailers| Ok(Frame::trailers(trailers))),
            Err(error) => Some(Err(error)),
        })
    }
}

#[cfg(test)]
mod tests {
    use std::convert::Infallible;
    use std::net::{IpAddr, Ipv4Addr, SocketAddr};
    use std::time::{Duration, Instant};

    use bytes::Bytes;
    use http::header::CONTENT_LENGTH;
    use http::{Request, Response};
    use http_body_util::{BodyExt, Full};
    use hyper::service::service_fn;
    use hyper_util::rt::{TokioExecutor, TokioIo};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};
    use tokio::sync::oneshot;
    use vush_core::plan::HttpVersion;
    use vush_core::protocol::{FailureKind, FailureStage};

    use super::*;
    use crate::client::tests::{far_off, hop, pool};
    use crate::client::{Hop, Pool, ResponseBody};
    use crate::executor::IDLE_TIMEOUT;
    use crate::stage::StageMarker;

    /// The `content-length` h2 is handed for `method` with `body`.
    fn content_length(method: &str, body: &'static [u8]) -> Option<String> {
        let request = Request::builder()
            .method(method)
            .uri("https://a.test/p")
            .body(Bytes::from_static(body))
            .unwrap();
        h2_request(&request)
            .headers()
            .get(CONTENT_LENGTH)
            .map(|length| length.to_str().unwrap().to_owned())
    }

    #[test]
    fn content_length_follows_hypers_rule_and_skips_trace() {
        assert_eq!(content_length("GET", b""), None);
        assert_eq!(content_length("POST", b""), Some("0".to_owned()));
        assert_eq!(content_length("POST", b"{\"a\":1}"), Some("7".to_owned()));
        assert_eq!(content_length("DELETE", b""), None);
        assert_eq!(content_length("DELETE", b"abc"), Some("3".to_owned()));
        assert_eq!(content_length("TRACE", b""), None);
    }

    /// The URI and the `host` values of the head h2 is handed for a `GET` to
    /// `uri` with the `Host` values `hosts`.
    fn authority(uri: &str, hosts: &[&str]) -> (String, Vec<String>) {
        let mut request = Request::get(uri);
        for host in hosts {
            request = request.header(HOST, *host);
        }
        let head = h2_request(&request.body(Bytes::new()).unwrap());
        let hosts = head
            .headers()
            .get_all(HOST)
            .iter()
            .map(|host| host.to_str().unwrap().to_owned())
            .collect();
        (head.uri().to_string(), hosts)
    }

    /// RFC 9113 §8.3.1: a `Host` the request sets becomes the authority, in
    /// place of the URL's, with the URL's scheme, path and query, and goes
    /// as no header. With none, the URL's authority stays.
    #[test]
    fn a_host_becomes_the_authority() {
        let none = Vec::<String>::new();
        assert_eq!(
            authority("https://a.test:8443/p?q=1", &["b.test:9000"]),
            ("https://b.test:9000/p?q=1".to_owned(), none.clone())
        );
        assert_eq!(
            authority("http://127.0.0.1:8080/", &["[::1]"]),
            ("http://[::1]/".to_owned(), none.clone())
        );
        assert_eq!(
            authority("http://a.test/p", &[]),
            ("http://a.test/p".to_owned(), none.clone())
        );
        // Only a request that skipped `prepare` can hold one of these.
        assert_eq!(
            authority("http://a.test/p", &["a b"]),
            ("http://a.test/p".to_owned(), none)
        );
    }

    /// The URI h2 is handed with a `Host` as its authority is as long as
    /// `prepare` counts it: the URL's length, less its authority's
    /// (`a.test:8080`, 11 bytes), plus the `Host`'s. At 65,534 bytes, the
    /// most `prepare` lets through, it is still a URI `http` can parse.
    #[test]
    fn a_host_authority_makes_the_uri_as_long_as_prepare_counts() {
        let origin = "http://a.test:8080/";
        for (url_len, host_len) in [(65_524, 21), (65_534, 11), (65_534, 1)] {
            let url = format!("{origin}{}", "p".repeat(url_len - origin.len()));
            let host = "h".repeat(host_len);
            let request = Request::get(url.as_str())
                .header(HOST, host.as_str())
                .body(Bytes::new())
                .unwrap();
            let uri = h2_request(&request).uri().to_string();
            assert_eq!(uri.len(), url_len - 11 + host_len, "{url_len} {host_len}");
            assert!(uri.parse::<Uri>().is_ok(), "{url_len} {host_len}");
        }
    }

    /// An HTTP/2 server with prior knowledge on 127.0.0.1 that answers every
    /// request `200`.
    async fn spawn_h2c() -> SocketAddr {
        let listener = TcpListener::bind((IpAddr::V4(Ipv4Addr::LOCALHOST), 0))
            .await
            .unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((tcp, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let service = service_fn(|_| async {
                        Ok::<_, Infallible>(Response::new(Full::new(Bytes::from_static(b"ok"))))
                    });
                    let _ = hyper::server::conn::http2::Builder::new(TokioExecutor::new())
                        .serve_connection(TokioIo::new(tcp), service)
                        .await;
                });
            }
        });
        addr
    }

    /// Each connection became idle once its hop had read its body to the
    /// end, between `before` and `after`, however long the hops took. So at
    /// `before` + 89 s neither has been idle 90 s, and at `after` + 90 s both
    /// have.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_sweep_closes_an_http2_connection_idle_for_90_s() {
        let (a, b) = (spawn_h2c().await, spawn_h2c().await);
        let pool = pool(HttpVersion::Http2);
        let before = Instant::now();
        for addr in [a, b] {
            let handed = within("a hop before the sweep got no answer", hop(&pool, addr)).await;
            assert!(handed.setup.is_some());
        }
        let after = Instant::now();
        assert_eq!(pool.origins(), 2);

        pool.sweep(before + Duration::from_secs(89));
        assert_eq!(pool.origins(), 2, "both connections were kept");

        pool.sweep(after + IDLE_TIMEOUT + Duration::from_millis(1));
        assert_eq!(pool.origins(), 0);
        for addr in [a, b] {
            let handed = within("a hop after the sweep got no answer", hop(&pool, addr)).await;
            assert!(handed.setup.is_some(), "a new connection");
        }
    }

    /// A link for a connection with no task, whose gate allows no stream.
    fn link() -> Arc<Link> {
        Arc::new(Link {
            gate: Gate::new(0),
            draining: AtomicBool::new(false),
            goaway: AtomicBool::new(false),
            opened: AtomicBool::new(false),
            opening: AtomicUsize::new(0),
        })
    }

    /// Starts an open on `link`, on a thread of its own, that h2 takes, and
    /// holds it inside `open` until the giver is dropped. Gives the giver
    /// and the thread, once the open is inside.
    fn open_in_progress(
        link: &Arc<Link>,
    ) -> (
        std::sync::mpsc::Sender<()>,
        std::thread::JoinHandle<Result<(), ()>>,
    ) {
        let (inside, entered) = std::sync::mpsc::channel();
        let (go, released) = std::sync::mpsc::channel::<()>();
        let link = link.clone();
        let opener = std::thread::spawn(move || {
            link.record_open(|| {
                inside.send(()).unwrap();
                // Ends when the test drops `go`.
                let _ = released.recv();
                Ok(())
            })
        });
        entered.recv().unwrap();
        (go, opener)
    }

    /// Polls `future` once.
    async fn first_poll<F: Future>(mut future: Pin<&mut F>) -> Poll<F::Output> {
        std::future::poll_fn(|cx| Poll::Ready(future.as_mut().poll(cx))).await
    }

    /// Codex's case. A hop's open has handed h2 its request, which h2 may
    /// already have sent, when the connection's task reads the server's
    /// `GOAWAY` and retires the connection. A hop sent on from the gate, for
    /// which the connection is fresh, then asks whether the connection had
    /// opened a stream. It waits while the open is in progress, and once it
    /// ends learns the connection had, so the hop moves rather than failing.
    #[tokio::test]
    async fn a_fresh_hop_after_a_goaway_waits_for_an_open_in_progress() {
        let link = link();
        let (go, opener) = open_in_progress(&link);
        // The task retires the connection meanwhile.
        link.drain(true);
        let mut next = std::pin::pin!(link.unsent(true));
        assert!(
            first_poll(next.as_mut()).await.is_pending(),
            "the hop waits for the open"
        );
        drop(go);
        opener.join().unwrap().unwrap();
        assert_eq!(next.await, None, "the hop moves");
    }

    /// Codex's case. A hop on a reused connection moves whatever the
    /// connection opened, so it moves at once, even while another hop's open
    /// is in progress.
    #[tokio::test]
    async fn a_hop_on_a_reused_connection_moves_at_once() {
        let link = link();
        let (go, opener) = open_in_progress(&link);
        link.drain(true);
        let next = std::pin::pin!(link.unsent(false));
        assert_eq!(first_poll(next).await, Poll::Ready(None));
        drop(go);
        opener.join().unwrap().unwrap();
    }

    /// A connection retired with no `GOAWAY`, because it failed or its task
    /// dropped, never counts as drained, so a hop for which it is fresh
    /// fails at once, even while another hop's open is in progress.
    #[tokio::test]
    async fn a_fresh_hop_fails_at_once_without_a_goaway() {
        let link = link();
        let (go, opener) = open_in_progress(&link);
        link.drain(false);
        let next = std::pin::pin!(link.unsent(true));
        assert_eq!(
            first_poll(next).await,
            Poll::Ready(crate::client::after_unsent(true, false))
        );
        drop(go);
        opener.join().unwrap().unwrap();
    }

    /// Once an open is recorded, the connection opened a stream, so after a
    /// `GOAWAY` a hop for which it is fresh moves at once, even while
    /// another hop's open is in progress.
    #[tokio::test]
    async fn a_recorded_open_moves_a_fresh_hop_at_once() {
        let link = link();
        assert_eq!(link.record_open(|| Ok::<(), ()>(())), Ok(()));
        let (go, opener) = open_in_progress(&link);
        link.drain(true);
        let next = std::pin::pin!(link.unsent(true));
        assert_eq!(first_poll(next).await, Poll::Ready(None));
        drop(go);
        opener.join().unwrap().unwrap();
    }

    /// Codex's case. The count of opens in progress never makes one open
    /// wait for another: a second open on a connection ends while the first
    /// is still in progress. Only h2's `send_request` waits, for the
    /// connection's lock, which this test replaces with a closure.
    #[test]
    fn an_open_never_waits_for_another() {
        let link = link();
        let (go, opener) = open_in_progress(&link);
        let (done, second) = std::sync::mpsc::channel();
        let other = link.clone();
        std::thread::spawn(move || done.send(other.record_open(|| Ok::<(), ()>(()))).unwrap());
        // A guard against a hang, not a timing: the second open waits on
        // nothing.
        let second = second
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("the second open ended while the first was in progress");
        assert_eq!(second, Ok(()));
        drop(go);
        opener.join().unwrap().unwrap();
    }

    /// An open h2 turns down, as it does once the server's `GOAWAY` came,
    /// records nothing, so the connection never counts as having opened a
    /// stream, and a hop for which it is fresh fails rather than moving.
    #[tokio::test]
    async fn an_open_h2_turns_down_records_nothing() {
        let link = link();
        link.drain(true);
        assert_eq!(link.record_open(|| Err::<(), ()>(())), Err(()));
        assert_eq!(
            link.unsent(true).await,
            crate::client::after_unsent(true, false)
        );
    }

    /// A waker that counts how often it is woken.
    #[derive(Default)]
    struct Wakes(AtomicUsize);

    impl Wakes {
        fn count(&self) -> usize {
            self.0.load(Ordering::SeqCst)
        }
    }

    impl std::task::Wake for Wakes {
        fn wake(self: Arc<Self>) {
            self.wake_by_ref();
        }

        fn wake_by_ref(self: &Arc<Self>) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    /// One step of [`Queued`]: an interim response as the exchange maps it,
    /// its status or [`Malformed`], or a [`WAIT`].
    type Step = Option<Result<StatusCode, Malformed>>;

    /// Where [`Queued`] has nothing queued yet.
    const WAIT: Step = None;

    /// An interim response with `status` and sound fields.
    fn interim(status: StatusCode) -> Step {
        Some(Ok(status))
    }

    /// An interim response with malformed fields.
    const MALFORMED: Step = Some(Err(Malformed));

    /// `count` queued `103`s.
    fn hints(count: usize) -> impl Iterator<Item = Step> {
        std::iter::repeat_n(interim(StatusCode::EARLY_HINTS), count)
    }

    /// A stand-in for h2's queue of interim responses: each of `steps` in
    /// turn, a status, [`Malformed`], or `Pending` at a [`WAIT`], then the
    /// final response. It counts every look.
    struct Queued {
        steps: std::collections::VecDeque<Step>,
        looks: usize,
    }

    impl Queued {
        fn new(steps: impl IntoIterator<Item = Step>) -> Self {
            Self {
                steps: steps.into_iter().collect(),
                looks: 0,
            }
        }

        /// As the exchange maps `poll_informational`: the next status or
        /// [`Malformed`], `Pending`, or `None` with the final response next.
        fn next(&mut self) -> Poll<Option<Result<StatusCode, Malformed>>> {
            self.looks += 1;
            match self.steps.pop_front() {
                Some(Some(found)) => Poll::Ready(Some(found)),
                Some(None) => Poll::Pending,
                None => Poll::Ready(None),
            }
        }
    }

    /// Polls [`look_at_interims`] over `queued` once, with `skipped` so far
    /// and `wakes`.
    fn look(queued: &mut Queued, skipped: &mut usize, wakes: &Arc<Wakes>) -> Poll<Interims> {
        let waker = Waker::from(wakes.clone());
        look_at_interims(&mut Context::from_waker(&waker), skipped, |_| queued.next())
    }

    /// A hop skips up to the cap, 16 interim responses, and then finds the
    /// final response.
    #[test]
    fn a_hop_skips_up_to_the_cap_of_interim_responses() {
        let wakes = Arc::new(Wakes::default());
        let mut queued = Queued::new(hints(MAX_INTERIMS));
        let mut skipped = 0;
        assert_eq!(
            look(&mut queued, &mut skipped, &wakes),
            Poll::Ready(Interims::Done)
        );
        assert_eq!(skipped, MAX_INTERIMS);
        assert_eq!(queued.looks, MAX_INTERIMS + 1);
    }

    /// Codex's case. One interim response past the cap fails the hop, at
    /// the 17th look, however many more are queued: a poll looks at no more
    /// than one past the cap.
    #[test]
    fn one_interim_response_past_the_cap_fails_the_hop() {
        let wakes = Arc::new(Wakes::default());
        let mut queued = Queued::new(hints(1_000));
        let mut skipped = 0;
        assert_eq!(
            look(&mut queued, &mut skipped, &wakes),
            Poll::Ready(Interims::TooMany)
        );
        assert_eq!(skipped, MAX_INTERIMS);
        assert_eq!(queued.looks, MAX_INTERIMS + 1);
        assert_eq!(wakes.count(), 0);
    }

    /// The cap counts over the whole exchange, not one poll: 10 interim
    /// responses, a wait, then 7 more fail the hop at the 17th, while 10,
    /// a wait, then 6 more reach the final response. A poll that finds
    /// nothing queued is `Pending` and wakes nothing: h2 keeps the waker.
    #[test]
    fn the_cap_counts_across_polls() {
        let wakes = Arc::new(Wakes::default());
        let mut queued = Queued::new(hints(10).chain([WAIT]).chain(hints(7)));
        let mut skipped = 0;
        assert_eq!(look(&mut queued, &mut skipped, &wakes), Poll::Pending);
        assert_eq!(skipped, 10);
        assert_eq!(
            look(&mut queued, &mut skipped, &wakes),
            Poll::Ready(Interims::TooMany)
        );
        assert_eq!(skipped, MAX_INTERIMS);
        assert_eq!(queued.looks, 18);

        let mut queued = Queued::new(hints(10).chain([WAIT]).chain(hints(6)));
        let mut skipped = 0;
        assert_eq!(look(&mut queued, &mut skipped, &wakes), Poll::Pending);
        assert_eq!(
            look(&mut queued, &mut skipped, &wakes),
            Poll::Ready(Interims::Done)
        );
        assert_eq!(skipped, MAX_INTERIMS);
        assert_eq!(wakes.count(), 0);
    }

    /// A `101` fails the hop as a `101`, under the cap and one past it
    /// alike, and nothing after it is looked at.
    #[test]
    fn a_101_fails_the_hop_under_the_cap_or_past_it() {
        let wakes = Arc::new(Wakes::default());
        let mut queued = Queued::new([
            interim(StatusCode::CONTINUE),
            interim(StatusCode::EARLY_HINTS),
            interim(StatusCode::SWITCHING_PROTOCOLS),
            interim(StatusCode::EARLY_HINTS),
        ]);
        let mut skipped = 0;
        assert_eq!(
            look(&mut queued, &mut skipped, &wakes),
            Poll::Ready(Interims::SwitchingProtocols)
        );
        assert_eq!(queued.looks, 3);

        let mut queued =
            Queued::new(hints(MAX_INTERIMS).chain([interim(StatusCode::SWITCHING_PROTOCOLS)]));
        let mut skipped = 0;
        assert_eq!(
            look(&mut queued, &mut skipped, &wakes),
            Poll::Ready(Interims::SwitchingProtocols)
        );
        assert_eq!(queued.looks, MAX_INTERIMS + 1);
    }

    /// Ruling R95. An interim response with malformed fields fails the hop as
    /// malformed, under the cap and one past it alike, and nothing after it
    /// is looked at.
    #[test]
    fn a_malformed_interim_response_fails_the_hop_under_the_cap_or_past_it() {
        let wakes = Arc::new(Wakes::default());
        let mut queued = Queued::new([
            interim(StatusCode::CONTINUE),
            MALFORMED,
            interim(StatusCode::EARLY_HINTS),
        ]);
        let mut skipped = 0;
        assert_eq!(
            look(&mut queued, &mut skipped, &wakes),
            Poll::Ready(Interims::Malformed)
        );
        assert_eq!(queued.looks, 2);

        let mut queued = Queued::new(hints(MAX_INTERIMS).chain([MALFORMED]));
        let mut skipped = 0;
        assert_eq!(
            look(&mut queued, &mut skipped, &wakes),
            Poll::Ready(Interims::Malformed)
        );
        assert_eq!(queued.looks, MAX_INTERIMS + 1);
    }

    /// Ruling R95. A field section is malformed when a value starts or ends
    /// with a space or a tab, or a field is named `te`, whatever its value.
    /// Spaces and tabs inside a value, and an empty value, are sound.
    #[test]
    fn malformed_fields_are_outer_spaces_and_tabs_or_te() {
        let fields = |pairs: &[(&'static str, &'static str)]| -> HeaderMap {
            pairs
                .iter()
                .map(|(name, value)| {
                    (
                        http::HeaderName::from_static(name),
                        HeaderValue::from_static(value),
                    )
                })
                .collect()
        };
        for bad in [" v", "v ", "\tv", "v\t", " ", "\t"] {
            let section = fields(&[("x-a", "fine"), ("x-b", bad)]);
            assert!(malformed_fields(&section), "{bad:?}");
        }
        assert!(malformed_fields(&fields(&[("te", "trailers")])));
        let sound = fields(&[
            ("x-a", "a b\tc"),
            ("x-b", ""),
            ("set-cookie", "a=1; Path=/"),
        ]);
        assert!(!malformed_fields(&sound));
        assert!(!malformed_fields(&HeaderMap::new()));
    }

    /// How many `103`s [`spawn_queued_interims`] sends on stream 1: far past
    /// [`MAX_INTERIMS`].
    const QUEUED: usize = 100;

    /// The server's answer to stream 3: a `SETTINGS` ACK, for the client's,
    /// then `200` on stream 3, without `END_STREAM`, and a `DATA` frame
    /// `first`.
    #[rustfmt::skip]
    const ACTIVE_3: &[u8] = &[
        // SETTINGS with ACK
        0, 0, 0, 0x4, 0x1, 0, 0, 0, 0,
        // HEADERS on stream 3 with END_HEADERS: `:status: 200` (HPACK index 8)
        0, 0, 1, 0x1, 0x4, 0, 0, 0, 3, 0x88,
        // DATA on stream 3: "first"
        0, 0, 5, 0x0, 0x0, 0, 0, 0, 3, b'f', b'i', b'r', b's', b't',
    ];

    /// A `103` on stream 1: `HEADERS` with END_HEADERS, `:status: 103` as a
    /// literal without indexing on HPACK name index 8.
    #[rustfmt::skip]
    const HINT_ON_1: &[u8] = &[0, 0, 5, 0x1, 0x4, 0, 0, 0, 1, 0x08, 3, b'1', b'0', b'3'];

    /// The barrier: a `DATA` frame `barrier` on stream 3.
    #[rustfmt::skip]
    const BARRIER: &[u8] = &[
        0, 0, 7, 0x0, 0x0, 0, 0, 0, 3, b'b', b'a', b'r', b'r', b'i', b'e', b'r',
    ];

    /// The rest of stream 3: a `DATA` frame `rest` with END_STREAM.
    #[rustfmt::skip]
    const REST: &[u8] = &[0, 0, 4, 0x0, 0x1, 0, 0, 0, 3, b'r', b'e', b's', b't'];

    /// A server of [`spawn_queued_interims`]'s.
    struct QueuedInterims {
        addr: SocketAddr,
        /// Ready once the request on stream 1 arrived.
        opened: oneshot::Receiver<()>,
        /// The error code of the client's first `RST_STREAM` on stream 1, or
        /// `None` if the connection ended first.
        reset: oneshot::Receiver<Option<u32>>,
    }

    /// An HTTP/2 server with prior knowledge on 127.0.0.1, spoken frame by
    /// frame, so its frames go out in order on the socket. Its one
    /// connection takes two requests: stream 1, which it never answers, and
    /// stream 3. Once stream 3's `HEADERS` arrive, it writes at once
    /// [`ACTIVE_3`], so stream 3 is active, then `count` `103`s on stream 1,
    /// then [`BARRIER`] on stream 3. It then reads the client's frames up to
    /// its first `RST_STREAM` on stream 1, reports its code, and ends stream
    /// 3 with [`REST`].
    async fn spawn_queued_interims(count: usize) -> QueuedInterims {
        let listener = TcpListener::bind((IpAddr::V4(Ipv4Addr::LOCALHOST), 0))
            .await
            .unwrap();
        let addr = listener.local_addr().unwrap();
        let (opened_tx, opened) = oneshot::channel();
        let (reset_tx, reset) = oneshot::channel();
        tokio::spawn(async move {
            let Ok((mut tcp, _)) = listener.accept().await else {
                return;
            };
            let code = queue_interims(&mut tcp, count, opened_tx).await;
            let _ = reset_tx.send(code);
            if code.is_some() && tcp.write_all(REST).await.is_ok() {
                // Holds the connection until the client closes it.
                let mut buf = [0; 1024];
                while matches!(tcp.read(&mut buf).await, Ok(n) if n > 0) {}
            }
        });
        QueuedInterims {
            addr,
            opened,
            reset,
        }
    }

    /// [`spawn_queued_interims`]'s connection, up to the client's first
    /// `RST_STREAM` on stream 1, whose error code it gives. It signals
    /// `opened` once the request on stream 1 arrived.
    async fn queue_interims(
        tcp: &mut TcpStream,
        count: usize,
        opened: oneshot::Sender<()>,
    ) -> Option<u32> {
        let mut preface = [0; 24];
        tcp.read_exact(&mut preface).await.ok()?;
        // SETTINGS, empty
        tcp.write_all(&[0, 0, 0, 0x4, 0, 0, 0, 0, 0]).await.ok()?;
        headers_on(tcp, 1).await?;
        let _ = opened.send(());
        headers_on(tcp, 3).await?;
        let mut frames = ACTIVE_3.to_vec();
        for _ in 0..count {
            frames.extend_from_slice(HINT_ON_1);
        }
        frames.extend_from_slice(BARRIER);
        tcp.write_all(&frames).await.ok()?;
        loop {
            let (kind, id, payload) = next_frame(tcp).await?;
            // RST_STREAM (0x3), whose payload is its 4-byte error code
            if kind == 0x3 && id == 1 {
                return Some(u32::from_be_bytes(payload.try_into().ok()?));
            }
        }
    }

    /// Reads the client's frames up to `HEADERS` on stream `id`.
    async fn headers_on(tcp: &mut TcpStream, id: u32) -> Option<()> {
        loop {
            let (kind, on, _) = next_frame(tcp).await?;
            // HEADERS (0x1)
            if kind == 0x1 && on == id {
                return Some(());
            }
        }
    }

    /// The client's next frame: its type, its stream ID and its payload, or
    /// `None` once the connection ends.
    async fn next_frame(tcp: &mut TcpStream) -> Option<(u8, u32, Vec<u8>)> {
        let mut header = [0; 9];
        tcp.read_exact(&mut header).await.ok()?;
        let len = u32::from_be_bytes([0, header[0], header[1], header[2]]);
        let mut payload = vec![0; len as usize];
        tcp.read_exact(&mut payload).await.ok()?;
        let id = u32::from_be_bytes([header[5], header[6], header[7], header[8]]) & 0x7fff_ffff;
        Some((header[3], id, payload))
    }

    /// A guard against a hang, not a timing.
    const HANG: Duration = Duration::from_secs(5);

    /// `future`, which must end within [`HANG`], or a panic with `what`.
    async fn within<F: Future>(what: &str, future: F) -> F::Output {
        tokio::time::timeout(HANG, future)
            .await
            .unwrap_or_else(|_| panic!("{what}"))
    }

    /// Sends a `GET` to `url` through `pool` and gives its head, or its
    /// failure. It owns what the hop lends the pool, so a test can hold the
    /// hop, poll it, or drop it.
    async fn send_get(pool: Pool, url: String) -> Result<Response<ResponseBody>, Failure> {
        let marker = StageMarker::new();
        marker.set(FailureStage::Connect);
        let sent = Arc::new(AtomicU64::new(0));
        let mut handed = None;
        let hop = Hop {
            marker: &marker,
            sent: &sent,
            handed: &mut handed,
            deadline: far_off(),
        };
        let request = Request::get(url).body(Bytes::new()).unwrap();
        pool.send(request, hop).await
    }

    /// The next frame of `body`, which must be data.
    async fn next_data(body: &mut ResponseBody) -> Bytes {
        within("stream 3's body stalled", body.frame())
            .await
            .expect("stream 3's body goes on")
            .expect("stream 3's body arrives whole")
            .into_data()
            .expect("a data frame")
    }

    /// What a test does with the hop on stream 1 once stream 3's body gave
    /// the barrier.
    #[derive(Clone, Copy)]
    enum Then {
        /// Polls it once more.
        Poll,
        /// Drops it, unpolled.
        Drop,
    }

    /// Runs [`spawn_queued_interims`] with [`QUEUED`] `103`s. The hop on
    /// stream 1 is polled until its request is out, then left alone. The
    /// hop on stream 3 reads its head and its first chunk, so it is active,
    /// and then the barrier. h2 reads one connection's frames in order, and
    /// hands a body a `DATA` frame only once it has read it, so once stream
    /// 3's body gives the barrier, every `103` before it is queued on stream
    /// 1, with nothing to look at them. The order comes from the frames on
    /// the socket, never from a timing.
    ///
    /// Then the hop on stream 1 goes as `then` says, and the server must
    /// read `RST_STREAM` with `code` on stream 1. Only then does it send the
    /// rest of stream 3, which must end whole. It pins what happens, not how
    /// long it takes: h2 clears what it queued on stream 1 at once, under
    /// the connection's lock, when the hop resets the stream or lets it go,
    /// and that delay is the h2 limit [`Exchange::poll_interim`] records.
    async fn queued_interims(then: Then, code: u32) {
        let QueuedInterims {
            addr,
            opened,
            reset,
        } = spawn_queued_interims(QUEUED).await;
        let pool = pool(HttpVersion::Http2);
        let url = format!("http://{addr}/");

        let mut first = Box::pin(send_get(pool.clone(), url.clone()));
        // Biased: a hop that has ended always wins, so it fails the test
        // even when the server's signal is ready too. The hop has no
        // deadline, so a hop that stalls before its request goes out would
        // leave both waiting: the guard ends that.
        within("the server never read the request on stream 1", async {
            tokio::select! {
                biased;
                _ = &mut first => panic!("the hop on stream 1 ended before any answer"),
                seen = opened => seen.expect("the server read the request on stream 1"),
            }
        })
        .await;

        let mut body = within("stream 3 got no head", send_get(pool.clone(), url))
            .await
            .unwrap_or_else(|failure| panic!("stream 3 failed: {failure}"))
            .into_body();
        assert_eq!(next_data(&mut body).await, "first");
        assert_eq!(next_data(&mut body).await, "barrier");

        match then {
            Then::Poll => match first_poll(first.as_mut()).await {
                Poll::Ready(Err(failure)) => assert_eq!(
                    failure,
                    Failure {
                        kind: FailureKind::Protocol,
                        stage: FailureStage::Headers,
                        message: "the server sent too many interim responses",
                    }
                ),
                Poll::Ready(Ok(_)) => panic!("the hop on stream 1 got a response"),
                Poll::Pending => panic!("the hop on stream 1 still waits after the barrier"),
            },
            Then::Drop => drop(first),
        }
        let read = within("the server read no reset on stream 1", reset).await;
        assert_eq!(read, Ok(Some(code)));

        assert_eq!(next_data(&mut body).await, "rest");
        let end = within("stream 3 never ended", body.frame()).await;
        assert!(end.is_none(), "stream 3 ended after its rest");
    }

    /// Codex's case, the control. One more poll of the hop on stream 1,
    /// once the barrier has come, looks at the `103`s queued there and
    /// fails it at the 17th, as `protocol` in `headers`, with the cap's own
    /// text, all in that poll. The server reads `RST_STREAM` with
    /// `ENHANCE_YOUR_CALM` (0xb) on stream 1. So the `103`s had reached the
    /// hop's stream by the barrier: with none there, the hop would still
    /// wait.
    #[tokio::test(flavor = "multi_thread")]
    async fn interim_heads_queued_behind_a_barrier_fail_the_next_poll() {
        queued_interims(Then::Poll, 0xb).await;
    }

    /// Codex's case. A hop dropped once the barrier has come, with the
    /// `103`s queued on its stream unseen, as the control shows them,
    /// resets its stream with `CANCEL` (0x8), the reset h2 sends when a
    /// stream is let go, not with the `ENHANCE_YOUR_CALM` a look at them
    /// would send: the hop never read them. Then stream 3, active all
    /// along, gets the rest of its body and ends whole. It pins no timing:
    /// how long the drop takes is h2's (see [`queued_interims`]).
    #[tokio::test(flavor = "multi_thread")]
    async fn a_hop_dropped_with_interim_heads_queued_lets_stream_3_go_on() {
        queued_interims(Then::Drop, 0x8).await;
    }

    /// Sends on its channel when dropped.
    struct OnDrop(Option<oneshot::Sender<()>>);

    impl Drop for OnDrop {
        fn drop(&mut self) {
            if let Some(dropped) = self.0.take() {
                let _ = dropped.send(());
            }
        }
    }

    /// The bytes [`stuck_peer`]'s client uploads: far more than the
    /// client's send buffer and the peer's receive buffer hold.
    const UPLOAD: usize = 32 << 20;

    /// A peer with prior knowledge on 127.0.0.1, with its receive buffer
    /// shrunk before it accepts, so the client fills it fast. Its `SETTINGS`
    /// open a stream's window to its most, and a `WINDOW_UPDATE` does the
    /// same for the connection's, so flow control never stops an upload:
    /// only the socket does. It reads the client's frames up to `HEADERS` on
    /// stream 1, then gives the test its end of the socket, and reads no
    /// more until the test does.
    async fn stuck_peer() -> (SocketAddr, oneshot::Receiver<TcpStream>) {
        let socket = tokio::net::TcpSocket::new_v4().unwrap();
        socket.set_recv_buffer_size(4096).unwrap();
        socket
            .bind((IpAddr::V4(Ipv4Addr::LOCALHOST), 0).into())
            .unwrap();
        let listener = socket.listen(1).unwrap();
        let addr = listener.local_addr().unwrap();
        let (give, stuck) = oneshot::channel();
        tokio::spawn(async move {
            let Ok((mut tcp, _)) = listener.accept().await else {
                return;
            };
            let mut preface = [0; 24];
            if tcp.read_exact(&mut preface).await.is_err() {
                return;
            }
            #[rustfmt::skip]
            const OPEN: &[u8] = &[
                // SETTINGS: INITIAL_WINDOW_SIZE (0x4) at 2^31 - 1
                0, 0, 6, 0x4, 0, 0, 0, 0, 0, 0, 0x4, 0x7f, 0xff, 0xff, 0xff,
                // WINDOW_UPDATE on the connection, to 2^31 - 1 in all
                0, 0, 4, 0x8, 0, 0, 0, 0, 0, 0x7f, 0xff, 0, 0,
            ];
            if tcp.write_all(OPEN).await.is_err() || headers_on(&mut tcp, 1).await.is_none() {
                return;
            }
            let _ = give.send(tcp);
        });
        (addr, stuck)
    }

    /// Ruling R94. Once every handle of an HTTP/2 connection is gone and no
    /// stream is open, the connection has its grace to close, and then its
    /// task drops it, which closes the socket, though the peer has stopped
    /// reading and h2's flush of its `GOAWAY` could never end.
    ///
    /// Here the grace is zero. The hop uploads to a peer that reads nothing
    /// once it has the request's head, so the socket fills, and the hop ends
    /// through its own timeout. The handle went before that, while the
    /// stream was open, and the task kept the connection while it was: the
    /// grace starts only once no stream is left. Once the hop is dropped,
    /// the gate wakes the task, which ends, seen through its `retire`
    /// callback, which it drops. The peer then reads to the socket's close.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_evicted_http2_connection_closes_its_socket_though_the_peer_stopped_reading() {
        let (addr, stuck) = stuck_peer().await;
        let pool = pool(HttpVersion::Http2);
        let uri: Uri = format!("http://{addr}/").parse().unwrap();
        let conn = pool.shared.connector.connect_to(uri.clone()).await.unwrap();
        let info = conn.info();
        let (sender, connection) = handshake(conn).await.unwrap();
        let (dropped, mut task_ended) = oneshot::channel();
        let guard = OnDrop(Some(dropped));
        let conn = start(
            sender,
            connection,
            info,
            None,
            Duration::ZERO,
            move |_, _| {
                let _ = &guard;
            },
        );

        let slot = within("the gate never opened", conn.link.gate.take())
            .await
            .unwrap();
        let head = Request::post(uri).body(()).unwrap();
        let Ok(opened) = conn.open(conn.sender(), head, false) else {
            panic!("h2 takes the request");
        };
        let sent = Arc::new(AtomicU64::new(0));
        let body = Bytes::from(vec![0; UPLOAD]);
        let mut exchange = Exchange::new(opened, body, sent.clone(), slot);
        drop(conn);
        // The hop's own timeout, not a wait for the grace.
        let answered = tokio::time::timeout(Duration::from_millis(500), &mut exchange).await;
        assert!(answered.is_err(), "the peer never answers");
        let mut peer = within("the peer never got the head", stuck).await.unwrap();
        assert!(
            sent.load(Ordering::SeqCst) < UPLOAD as u64,
            "the socket filled, so the upload stalled"
        );
        assert!(task_ended.try_recv().is_err(), "a stream is still open");

        drop(exchange);
        within("the task kept the connection", &mut task_ended)
            .await
            .unwrap();
        let mut rest = Vec::new();
        let _ = within("the socket stayed open", peer.read_to_end(&mut rest)).await;
    }

    /// A peer with prior knowledge on 127.0.0.1 that answers stream 1's
    /// request `200` and reads the client's frames to the connection's end.
    /// It gives whether a `GOAWAY` came before that end.
    async fn closing_peer() -> (SocketAddr, oneshot::Receiver<bool>) {
        let listener = TcpListener::bind((IpAddr::V4(Ipv4Addr::LOCALHOST), 0))
            .await
            .unwrap();
        let addr = listener.local_addr().unwrap();
        let (give, seen) = oneshot::channel();
        tokio::spawn(async move {
            let Ok((mut tcp, _)) = listener.accept().await else {
                return;
            };
            let mut preface = [0; 24];
            // SETTINGS, empty
            if tcp.read_exact(&mut preface).await.is_err()
                || tcp.write_all(&[0, 0, 0, 0x4, 0, 0, 0, 0, 0]).await.is_err()
            {
                return;
            }
            let mut goaway = false;
            while let Some((kind, id, _)) = next_frame(&mut tcp).await {
                match kind {
                    // HEADERS on stream 1, with END_STREAM and END_HEADERS:
                    // `:status: 200` (HPACK index 8).
                    0x1 if id == 1 => {
                        let reply = [0, 0, 1, 0x1, 0x5, 0, 0, 0, 1, 0x88];
                        if tcp.write_all(&reply).await.is_err() {
                            return;
                        }
                    }
                    0x7 => goaway = true,
                    _ => {}
                }
            }
            let _ = give.send(goaway);
        });
        (addr, seen)
    }

    /// Ruling R94. The grace bounds a close, but doesn't cut one short: with
    /// the production grace, a connection whose pool is dropped still sends
    /// its peer a `GOAWAY`, and then closes the socket. Neither waits for
    /// the grace.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_dropped_pool_still_sends_goaway_then_closes() {
        let (addr, seen) = closing_peer().await;
        let pool = pool(HttpVersion::Http2);
        within("the hop got no answer", hop(&pool, addr)).await;
        drop(pool);
        let goaway = within("the socket stayed open", seen).await.unwrap();
        assert!(goaway, "a GOAWAY came before the close");
    }
}
