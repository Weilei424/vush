//! Vush's own connection pool.
//!
//! A pool groups its connections by origin: the URI's scheme and authority,
//! compared as `http`'s types compare them. It serves one version mode,
//! `http1`, `http2` or `auto`. Each origin holds its idle HTTP/1.1
//! connections and the hops waiting for one, and at most one HTTP/2
//! connection that takes new streams. Plaintext `auto` speaks HTTP/1.1, and
//! over TLS ALPN picks the version of each connection.
//!
//! - **Checkout under `http1` and `auto`.** A hop takes the origin's HTTP/2
//!   connection, unless it is draining or has been idle for
//!   [`IDLE_TIMEOUT`]. Otherwise it takes the idle HTTP/1.1 connection
//!   returned last, skipping any that is closed or idle for
//!   [`IDLE_TIMEOUT`] or more, and waits until hyper is ready for a request.
//!   With neither, it starts a connect of its own on a task, and takes
//!   whichever comes first: that connect's connection, an HTTP/1.1 one
//!   another hop returns to the origin, or a place at the gate of an HTTP/2
//!   one another hop's connect makes. A connect the hop didn't take still
//!   finishes. An HTTP/1.1 connection then goes to the longest-waiting hop
//!   or to the idle list. The first HTTP/2 connection becomes the origin's,
//!   and every hop waiting then takes a place at its gate. A later one,
//!   made while the origin has one, closes without serving a stream.
//! - **Checkout under `http2`.** A hop takes the origin's connection, unless
//!   it is draining or has been idle for [`IDLE_TIMEOUT`]. With none, it
//!   waits on the origin's connect in progress, or starts one on a task of
//!   its own. The connect serves every hop waiting on it, even when the hop
//!   that started it is dropped, and each gets the connect's own failure. A
//!   hop that stops waiting leaves it, and a connect no hop waits on still
//!   finishes and stores its connection. The hops take their places at the
//!   connection's gate in the order they asked.
//! - **Fresh connections.** A connection is fresh for a hop when it came
//!   from a connect the hop started, or, under `http2`, waited on. Under
//!   `http1` and `auto`, a connection names the hop whose connect made it,
//!   by an owner ID the hop keeps for its whole `send`, so a hop sent on to
//!   another connection still owns the connects it started. It is fresh
//!   for that hop alone, however the hop takes it, even once other hops
//!   have sent requests on it. Each wait has an ID of its own: its connect
//!   gives the hop its result only while that wait lasts, and a connect
//!   from an earlier wait gives its connection to the pool and drops its
//!   failure. A connect whose task ends before it gives its result, dropped
//!   with its runtime or by a panic, lets its wait's hop go, or under
//!   `http2` every hop waiting on it, and they connect anew.
//! - **Sending over HTTP/1.1.** The hop hands hyper a copy of its request,
//!   with hyper's `try_send_request`. In the same poll, just before, it
//!   moves to `headers`, and its [`Handed`] names the connection from then
//!   on. hyper may commit to the request at any moment after, on the
//!   connection's own task, where the hop can't see it, so the hand-over is
//!   the last point at which the hop knows its request unsent.
//! - **Sending over HTTP/2.** The hop waits at the connection's stream gate,
//!   in `connect` and naming no connection. In the poll that gives it a
//!   slot, it hands h2 its request, so a hop that ends while it waits never
//!   sends it.
//! - **Deadlines.** Just before it hands its request over, in the same poll,
//!   a hop checks its deadline. A hop past it hands nothing over, names no
//!   connection, and fails as `timeout` in `connect`: its HTTP/1.1
//!   connection, unused, goes back to the pool, and its HTTP/2 slot to the
//!   next hop at the gate. So a hop whose timer would fire in the poll that
//!   gives it a connection or a slot never sends its request. The copy of
//!   the request that hyper or h2 is handed is built before the check, and
//!   under HTTP/2 before the wait at the gate, so a deadline that passes
//!   while the copy is made stops the request too: only the hand-over
//!   follows the check. Under HTTP/2, so is the clone of the connection's
//!   sender that the copy goes on, since h2 locks the connection to make
//!   it. The one wait left after the check is h2's own: `send_request`
//!   takes the same lock as part of the hand-over, and a hop that waits for
//!   it there past its deadline still hands its request over. A hop whose
//!   deadline passes after the hand-over is in `headers` and names its
//!   connection, even when hyper then finds the hop gone before it takes the
//!   request, and drops it unsent: an over-count of requests maybe sent,
//!   never an under-count.
//! - **Unsent requests.** A request that never reached its connection, because
//!   the connection closed, died, or was retired by a `GOAWAY`, goes to
//!   another connection, or fails the hop as `connection_closed` in
//!   `connect`, as [`after_unsent`] says. A request hyper hands back unsent
//!   first takes its hop back to `connect`, naming no connection. A
//!   `GOAWAY`, a connection error, or the connection's task dropping with
//!   its runtime retires an HTTP/2 connection: it leaves its origin and its
//!   gate closes, while its open streams go on.
//! - **Returning.** When an HTTP/1.1 body yields its end, its connection goes
//!   to the longest-waiting hop, or else to the idle list. One still writing
//!   its request, because the server answered early, goes back from a task
//!   once hyper is ready. A body dropped before its end drops its
//!   connection, which hyper then closes. An HTTP/2 stream's slot frees at
//!   the end of its body.
//!
//! An HTTP/2 connection is idle while no stream is open on it and no hop
//! waits at its gate. A connection with hops waiting isn't idle, even while
//! its server allows no stream, as a new connection's allows none until the
//! server's first `SETTINGS`: the hops' own deadlines bound their wait.
//!
//! A task started with the first connection the pool stores on a runtime
//! sweeps the pool every [`IDLE_TIMEOUT`]. Like every task the pool starts,
//! it holds the pool weakly, so dropping the pool drops its connections,
//! which hyper and h2 then close. Dropping the pool also ends the sweep at
//! once, so no task sleeps on for a pool that is gone. If the task drops with
//! its runtime, the next connection stored on a runtime starts another, whose
//! first pass comes [`IDLE_TIMEOUT`] later. Until then nothing sweeps, so a
//! connection idle on another runtime closes only at the next checkout of its
//! origin. Vush's CLI runs one runtime.
//!
//! However the pool lets an HTTP/2 connection go (by the sweep, at a checkout,
//! as a spare, by a retire, or with the pool), it has
//! [`CLOSE_GRACE`](self::h2::CLOSE_GRACE) to close once no stream is left on
//! it, and then its own task drops it, which closes the socket even when the
//! peer has stopped reading. An HTTP/1.1 connection needs no such bound: hyper
//! shuts it down once it is dropped, and its writes, its flushes and its
//! shutdown fail once one waits past the connector's write-stall limit.
//!
//! A pool's lock is never held across an `.await`, or while calling into
//! hyper or h2: connections are checked, cloned and dropped outside it.

mod gate;
mod h1;
mod h2;
mod handoff;
mod origin;

use std::pin::Pin;
use std::sync::atomic::AtomicU64;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::task::{Context, Poll, ready};
use std::time::Instant;

use bytes::Bytes;
use http::{Request, Response, Uri};
use hyper::body::{Body, Frame, Incoming, SizeHint};
use tokio::runtime::Handle;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;
use vush_core::plan::HttpVersion;
use vush_core::protocol::{ConnectionSetup, Failure, FailureKind, FailureStage};

use self::gate::Take;
use self::h2::{Exchange, H2Body, H2Conn, h2_request};
pub(crate) use self::h2::{NoContentRefused, TooManyInterims};
use self::origin::{H1Conn, Key, Lent, State, close_h2};
use crate::body::CountingBody;
use crate::classify::{classify, timeout};
use crate::connector::{ConnInfo, Connector};
use crate::executor::IDLE_TIMEOUT;
use crate::stage::StageMarker;
use crate::text;

/// The error of a response body.
pub(crate) type BoxError = Box<dyn std::error::Error + Send + Sync>;

/// What a hop lends the pool for one `send`.
pub(crate) struct Hop<'a> {
    /// The hop's stage. The pool moves it to `headers` when it hands the
    /// request over, to hyper under HTTP/1.1 or to h2 under HTTP/2, and
    /// back to `connect` when hyper hands the request back unsent.
    pub marker: &'a StageMarker,
    /// The body bytes handed to hyper or h2 so far.
    pub sent: &'a Arc<AtomicU64>,
    /// The connection the request is handed to, set by the pool.
    pub handed: &'a mut Option<Handed>,
    /// The hop's deadline: the std `Instant` the executor times the hop
    /// against, the caller's deadline capped at `MAX_DURATION` after the
    /// hop's start (see `Executor::send`). The pool checks it just before it
    /// hands the request over, and a hop past it hands nothing over and
    /// fails as `timeout` in `connect`.
    pub deadline: Instant,
}

impl Hop<'_> {
    /// Whether the hop's deadline has passed, so it must hand nothing over.
    fn expired(&self) -> bool {
        crate::clock::now() >= self.deadline
    }
}

/// The connection a request was handed to.
pub(crate) struct Handed {
    pub info: Arc<ConnInfo>,
    /// The connection's setup, if this hop was the first to hand it a
    /// request: under HTTP/2, the hop whose request opened its first stream.
    pub setup: Option<ConnectionSetup>,
}

/// What follows for a request that never reached its connection: `None` to
/// try another connection, or the hop's failure. `drained` is for a
/// connection that turned the request down because of a `GOAWAY`, after it
/// had opened at least one stream, so it is always false under HTTP/1.1.
///
/// A drained connection moves the hop. Otherwise a connection fresh for the
/// hop fails it, as `connection_closed` in `connect`, so a server that
/// always breaks, or that answers every new connection with `GOAWAY`, can't
/// make the hop reconnect until its deadline, and a reused one moves it.
pub(super) fn after_unsent(fresh: bool, drained: bool) -> Option<Failure> {
    (fresh && !drained).then_some(Failure {
        kind: FailureKind::ConnectionClosed,
        stage: FailureStage::Connect,
        message: text::CONNECTION_CLOSED,
    })
}

/// A pool of connections. Clones share it.
#[derive(Clone)]
pub(crate) struct Pool {
    shared: Arc<Shared>,
}

/// A pool for connections from `connector`, which must have been built for
/// `version`.
pub(crate) fn new_pool(connector: Connector, version: HttpVersion) -> Pool {
    Pool {
        shared: Arc::new(Shared {
            connector,
            version,
            state: Mutex::default(),
        }),
    }
}

/// What a pool's clones share. It holds hosts, so it has no `Debug`.
struct Shared {
    connector: Connector,
    version: HttpVersion,
    state: Mutex<State>,
}

impl Pool {
    /// Sends `request` on a connection to its origin and waits for the head.
    /// `hop.sent` counts the body bytes handed over, and `hop.handed` names
    /// the connection from the moment the request is handed to it, with the
    /// connection's setup if no hop took it first. The hop's marker moves to
    /// `headers` then: under HTTP/1.1 when the pool hands hyper the request,
    /// and under HTTP/2 when h2 takes it. So `headers` means handed over,
    /// and maybe sent, and `connect` means unsent.
    ///
    /// A connect failure is the connector's own. A failure after the
    /// request was handed over is classified in `headers`.
    pub(crate) async fn send(
        &self,
        request: Request<Bytes>,
        hop: Hop<'_>,
    ) -> Result<Response<ResponseBody>, Failure> {
        let Some(key) = origin(request.uri()) else {
            // `prepare` makes every URL absolute, with a host.
            return Err(Failure {
                kind: FailureKind::InvalidRequest,
                stage: FailureStage::Prepare,
                message: text::URL_NO_HOST,
            });
        };
        if self.shared.version == HttpVersion::Http2 {
            self.send_h2(key, request, hop).await
        } else {
            self.send_any(key, request, hop).await
        }
    }

    /// Sends `request` under `http1` or `auto`, on whichever connection
    /// [`Pool::checkout`] gives, HTTP/1.1 or HTTP/2, and on another while
    /// one turns it down unsent and [`after_unsent`] allows.
    async fn send_any(
        &self,
        key: Key,
        request: Request<Bytes>,
        mut hop: Hop<'_>,
    ) -> Result<Response<ResponseBody>, Failure> {
        // The hop's owner ID, kept for all its checkouts.
        let mut owner = None;
        loop {
            let (lent, fresh) = self.checkout(&key, request.uri(), &mut owner).await?;
            let head = match lent {
                Lent::H1(conn) => self.try_h1(&key, conn, fresh, &request, &mut hop).await?,
                Lent::H2(conn, take) => {
                    self.try_h2(&key, (conn, take), fresh, &request, &mut hop)
                        .await?
                }
            };
            if let Some(head) = head {
                return Ok(head);
            }
        }
    }

    /// Sends `request` under `http2`, on the origin's connection, and on
    /// another while one turns it down unsent and [`after_unsent`] allows.
    async fn send_h2(
        &self,
        key: Key,
        request: Request<Bytes>,
        mut hop: Hop<'_>,
    ) -> Result<Response<ResponseBody>, Failure> {
        loop {
            let (conn, take, fresh) = self.checkout_h2(&key, request.uri()).await?;
            if let Some(head) = self
                .try_h2(&key, (conn, take), fresh, &request, &mut hop)
                .await?
            {
                return Ok(head);
            }
        }
    }

    /// Sends `request` on the HTTP/1.1 connection `conn`, once hyper is
    /// ready for it, and waits for the head. hyper is handed a copy, shaped
    /// for HTTP/1.1 (see [`h1_request`]). A hop whose deadline has passed by
    /// then hands it nothing and fails as `timeout` in `connect`, and the
    /// connection, unused, goes back to the pool. Otherwise, in the same
    /// poll, the hop moves to `headers` and names the connection, then hands
    /// hyper the copy, which hyper may send from then on. A copy hyper hands
    /// back unsent takes the hop back to `connect`, naming no connection. It
    /// gives `None` when the request never reached the connection and
    /// [`after_unsent`] sends the hop on to another.
    async fn try_h1(
        &self,
        key: &Key,
        conn: H1Conn,
        fresh: bool,
        request: &Request<Bytes>,
        hop: &mut Hop<'_>,
    ) -> Result<Option<Response<ResponseBody>>, Failure> {
        let held = Held {
            pool: self,
            key,
            conn: Some(conn),
        };
        let Some(mut conn) = held.ready().await else {
            // It closed before it took the request.
            return after_unsent(fresh, false).map_or(Ok(None), Err);
        };
        let copy = h1_request(request, hop);
        if hop.expired() {
            self.put(key.clone(), conn);
            return Err(timeout(FailureStage::Connect));
        }
        // Before hyper has the copy, in the poll that hands it over: hyper
        // may commit to it on the connection's own task at any moment after.
        *hop.handed = Some(Handed {
            info: conn.info.clone(),
            setup: conn.info.take_setup(),
        });
        hop.marker.set(FailureStage::Headers);
        match conn.sender.send(copy).await {
            Ok(head) => {
                let lease = Lease {
                    pool: Arc::downgrade(&self.shared),
                    key: key.clone(),
                    conn,
                };
                Ok(Some(head.map(|body| {
                    ResponseBody::H1(H1Body {
                        body,
                        lease: Some(lease),
                    })
                })))
            }
            Err(h1::Refused::Unsent) => {
                // Known unsent, so the hop is back in `connect`.
                *hop.handed = None;
                hop.marker.unsent();
                after_unsent(fresh, false).map_or(Ok(None), Err)
            }
            Err(h1::Refused::Failed(error)) => Err(classify(&error, FailureStage::Headers)),
        }
    }

    /// Sends `request` on the HTTP/2 connection `conn` and waits for the
    /// head. The hop builds the head h2 is handed (see [`h2_request`]), and
    /// the clone of the connection's sender it goes on, first, then waits at
    /// the connection's gate for `take`, in `connect`, and hands h2 the head
    /// in the poll that gives it a slot. A hop whose deadline has passed by
    /// then, while the head was built, while the clone waited for h2's lock,
    /// or while the hop waited at the gate, hands h2 nothing and fails as
    /// `timeout` in `connect`, and its slot goes to the next hop. h2's
    /// `send_request` takes the same lock as part of the hand-over, and no
    /// check can follow it: a hop that waits for it there past its deadline
    /// still hands its request over. The body goes out inside the hop,
    /// counted into `hop.sent`. It gives `None` when the request never
    /// reached h2 and [`after_unsent`] sends the hop on to another
    /// connection.
    async fn try_h2(
        &self,
        key: &Key,
        (conn, take): (Arc<H2Conn>, Take),
        fresh: bool,
        request: &Request<Bytes>,
        hop: &mut Hop<'_>,
    ) -> Result<Option<Response<ResponseBody>>, Failure> {
        // Built before the deadline check, so time spent copying the
        // request's headers counts against the deadline. Each call builds
        // its own, because h2 takes the head, and a hop sent on to another
        // connection calls this again.
        let head = h2_request(request);
        // Before the check too: h2 locks the connection to clone its
        // sender, so a clone can wait for whatever holds that lock.
        let sender = conn.sender();
        let end_of_stream = request.body().is_empty();
        let Ok(slot) = take.await else {
            // The connection was retired while the hop waited.
            return conn.link.unsent(fresh).await.map_or(Ok(None), Err);
        };
        // In the same poll as the slot, with no `.await` in between, so the
        // hop can't end before h2 takes the request, or take it once its
        // deadline has passed.
        if hop.expired() {
            drop(slot);
            return Err(timeout(FailureStage::Connect));
        }
        let opened = match conn.open(sender, head, end_of_stream) {
            Ok(opened) => opened,
            Err(refused) => {
                // Closed first, so the slot goes to no other hop.
                self.retire(key, &conn.link, refused.goaway);
                drop(slot);
                return conn.link.unsent(fresh).await.map_or(Ok(None), Err);
            }
        };
        // Only the hop whose request opened the connection's first stream
        // takes the setup. Taken by whichever hop came first to this line,
        // it could go to a later stream when hops hand h2 their requests
        // from several threads.
        let setup = if opened.is_first() {
            conn.info.take_setup()
        } else {
            None
        };
        *hop.handed = Some(Handed {
            info: conn.info.clone(),
            setup,
        });
        hop.marker.set(FailureStage::Headers);
        drop(conn);
        let body = request.body().clone();
        let exchange = Exchange::new(opened, body, hop.sent.clone(), slot);
        let head = exchange
            .await
            .map_err(|error| classify(&*error, FailureStage::Headers))?;
        Ok(Some(head.map(ResponseBody::H2)))
    }

    /// Starts the task that sweeps the pool every [`IDLE_TIMEOUT`], and
    /// returns its handle. It holds the pool weakly, and dropping the pool
    /// ends it at once: the pool keeps the sender whose drop wakes it. Its
    /// guard clears the pool's flag when the task's future drops: when it
    /// ends, or with its runtime, even before its first poll.
    fn start_sweeping(&self, runtime: &Handle) -> JoinHandle<()> {
        let sweeping = Sweeping {
            pool: Arc::downgrade(&self.shared),
        };
        let (stop, mut stopped) = oneshot::channel();
        // Dropped outside the lock, as the statement ends the guard first.
        let _earlier = self.lock().keep_sweep_stop(stop);
        // The guard moves into the future, so it drops with it.
        runtime.spawn(async move {
            loop {
                tokio::select! {
                    biased;
                    // Completes only when the sender drops.
                    _ = &mut stopped => return,
                    () = tokio::time::sleep(IDLE_TIMEOUT) => {}
                }
                let Some(pool) = Pool::upgrade(&sweeping.pool) else {
                    return;
                };
                pool.sweep(crate::clock::pool_now());
            }
        })
    }

    /// Closes every idle HTTP/1.1 connection idle for [`IDLE_TIMEOUT`] by
    /// `at`, and every HTTP/2 connection idle since then, with no stream
    /// open and no hop waiting at its gate, and drops the origins left with
    /// nothing.
    pub(crate) fn sweep(&self, at: Instant) {
        let (closed, stale) = self.lock().sweep(at);
        // Dropped outside the lock, where hyper and h2 close them.
        drop(closed);
        stale.into_iter().for_each(close_h2);
    }

    /// How many origins the pool holds.
    #[cfg(test)]
    fn origins(&self) -> usize {
        self.lock().origins()
    }

    /// Whether the pool's sweep is running.
    #[cfg(test)]
    fn sweeping(&self) -> bool {
        self.lock().sweeping()
    }

    /// The pool `shared` points to, if it is still there.
    fn upgrade(shared: &Weak<Shared>) -> Option<Self> {
        shared.upgrade().map(|shared| Self { shared })
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.shared
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }
}

/// The sweep's hold on its pool. Dropped with the sweep's future, it clears
/// the pool's flag, so the next connection stored on a runtime starts a new
/// sweep. With the pool gone, it does nothing.
struct Sweeping {
    pool: Weak<Shared>,
}

impl Drop for Sweeping {
    fn drop(&mut self) {
        if let Some(pool) = Pool::upgrade(&self.pool) {
            // Drops nothing under the lock.
            pool.lock().sweep_ended();
        }
    }
}

/// The origin of `uri`, if it has a scheme and an authority.
fn origin(uri: &Uri) -> Option<Key> {
    Some((uri.scheme()?.clone(), uri.authority()?.clone()))
}

/// The copy of `request` an HTTP/1.1 connection is handed, shaped by
/// [`h1::shape`]. Its body counts into `hop.sent` as hyper pulls it. The hop
/// keeps `request`, so that if the connection hands the copy back unsent,
/// another connection can take it, under HTTP/1.1 or HTTP/2.
fn h1_request(request: &Request<Bytes>, hop: &Hop<'_>) -> Request<CountingBody> {
    let body = CountingBody::new(request.body().clone(), hop.sent.clone());
    let mut copy = Request::new(body);
    *copy.method_mut() = request.method().clone();
    *copy.uri_mut() = request.uri().clone();
    *copy.version_mut() = request.version();
    *copy.headers_mut() = request.headers().clone();
    h1::shape(&mut copy);
    copy
}

/// A connection a hop holds until hyper is ready for its request. If the
/// hop is dropped first, the connection goes back to the pool.
struct Held<'a> {
    pool: &'a Pool,
    key: &'a Key,
    conn: Option<H1Conn>,
}

impl Held<'_> {
    /// The connection, once hyper is ready for a request, or `None` when it
    /// closed first.
    async fn ready(mut self) -> Option<H1Conn> {
        let ready = match &mut self.conn {
            Some(conn) => conn.sender.ready().await.is_ok(),
            None => false,
        };
        let conn = self.conn.take();
        if ready { conn } else { None }
    }
}

impl Drop for Held<'_> {
    fn drop(&mut self) {
        if let Some(conn) = self.conn.take() {
            self.pool.put(self.key.clone(), conn);
        }
    }
}

/// A response's body. An HTTP/1.1 connection goes back to the pool at the
/// end of its body, and an HTTP/2 stream's slot frees then.
pub(crate) enum ResponseBody {
    /// An HTTP/1.1 body.
    H1(H1Body),
    /// An HTTP/2 body.
    H2(H2Body),
}

/// An HTTP/1.1 body, with its connection until the end.
pub(crate) struct H1Body {
    body: Incoming,
    lease: Option<Lease>,
}

/// The connection a hop is reading a response on, and where it goes back.
struct Lease {
    pool: Weak<Shared>,
    key: Key,
    conn: H1Conn,
}

impl Lease {
    /// Gives the connection back once its body was read to the end. A
    /// connection still writing its request, because the server answered
    /// early, goes back from a task once hyper is ready, so no hop waits
    /// behind a write the server may never read. If the stall limit fails
    /// that write, the task drops the connection.
    fn give_back(self) {
        let Self {
            pool,
            key,
            mut conn,
        } = self;
        if !conn.info.write_waiting() {
            if let Some(pool) = Pool::upgrade(&pool) {
                pool.put(key, conn);
            }
            return;
        }
        // A body is read inside its hop, on the runtime.
        let Ok(runtime) = Handle::try_current() else {
            return;
        };
        runtime.spawn(async move {
            if conn.sender.ready().await.is_ok()
                && let Some(pool) = Pool::upgrade(&pool)
            {
                pool.put(key, conn);
            }
        });
    }
}

impl Body for ResponseBody {
    type Data = Bytes;
    type Error = BoxError;

    fn poll_frame(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, BoxError>>> {
        match self.get_mut() {
            Self::H1(h1) => {
                let polled = ready!(Pin::new(&mut h1.body).poll_frame(cx));
                match &polled {
                    None => {
                        if let Some(lease) = h1.lease.take() {
                            lease.give_back();
                        }
                    }
                    // A failed body drops its connection.
                    Some(Err(_)) => h1.lease = None,
                    Some(Ok(_)) => {}
                }
                Poll::Ready(polled.map(|frame| frame.map_err(BoxError::from)))
            }
            Self::H2(h2) => h2.poll_frame(cx),
        }
    }

    fn size_hint(&self) -> SizeHint {
        match self {
            Self::H1(h1) => h1.body.size_hint(),
            // The executor reads every frame, so it needs no hint.
            Self::H2(_) => SizeHint::default(),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::convert::Infallible;
    use std::net::{IpAddr, Ipv4Addr, SocketAddr};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
    use std::time::{Duration, Instant};

    use bytes::Bytes;
    use http::{Request, Response};
    use http_body_util::{BodyExt, Full};
    use hyper::client::conn::http1::Connection;
    use hyper::service::service_fn;
    use hyper_util::rt::{TokioExecutor, TokioIo};
    use rustls::RootCertStore;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};
    use vush_core::plan::HttpVersion;
    use vush_core::protocol::{Failure, FailureKind, FailureStage};

    use super::*;
    use crate::connector::{Conn, Connector};
    use crate::executor::IDLE_TIMEOUT;
    use crate::stage::StageMarker;
    use crate::tls::{Verification, client_config};

    #[test]
    fn an_unsent_request_fails_only_on_a_fresh_connection() {
        assert_eq!(
            after_unsent(true, false),
            Some(Failure {
                kind: FailureKind::ConnectionClosed,
                stage: FailureStage::Connect,
                message: "the connection closed before the response was complete",
            })
        );
        assert_eq!(after_unsent(false, false), None);
    }

    /// A connection that turned the request down because of a `GOAWAY`, after
    /// it had opened a stream, moves the hop either way.
    #[test]
    fn a_drained_connection_always_moves_the_hop() {
        assert_eq!(after_unsent(true, true), None);
        assert_eq!(after_unsent(false, true), None);
    }

    /// An HTTP/1.1 server on 127.0.0.1 that answers every request `200`.
    async fn spawn_h1() -> SocketAddr {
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
                    let _ = hyper::server::conn::http1::Builder::new()
                        .serve_connection(TokioIo::new(tcp), service)
                        .await;
                });
            }
        });
        addr
    }

    /// A deadline an hour from now on the clock the pool reads: far past
    /// any time a test moves its clock on, so the hop never reaches it.
    pub(super) fn far_off() -> Instant {
        crate::clock::now() + Duration::from_secs(3600)
    }

    /// A `version` pool for plaintext servers.
    pub(super) fn pool(version: HttpVersion) -> Pool {
        let tls = client_config(Verification::Roots(RootCertStore::empty()), version);
        let connector = Connector::new(tls, version, Duration::from_secs(5));
        new_pool(connector, version)
    }

    /// A plaintext server on 127.0.0.1 that answers every request `200`, with
    /// the count of requests that reached it: over HTTP/1.1, or under
    /// `http2` over HTTP/2 with prior knowledge and a limit of one stream.
    pub(super) async fn spawn_counted(version: HttpVersion) -> (SocketAddr, Arc<AtomicUsize>) {
        let listener = TcpListener::bind((IpAddr::V4(Ipv4Addr::LOCALHOST), 0))
            .await
            .unwrap();
        let addr = listener.local_addr().unwrap();
        let requests = Arc::new(AtomicUsize::new(0));
        let counted = requests.clone();
        tokio::spawn(async move {
            while let Ok((tcp, _)) = listener.accept().await {
                let counted = counted.clone();
                tokio::spawn(async move {
                    let service = service_fn(move |_| {
                        counted.fetch_add(1, Ordering::SeqCst);
                        async { Ok::<_, Infallible>(Response::new(Full::new(Bytes::new()))) }
                    });
                    let io = TokioIo::new(tcp);
                    let _ = if version == HttpVersion::Http2 {
                        hyper::server::conn::http2::Builder::new(TokioExecutor::new())
                            .max_concurrent_streams(1)
                            .serve_connection(io, service)
                            .await
                    } else {
                        hyper::server::conn::http1::Builder::new()
                            .serve_connection(io, service)
                            .await
                    };
                });
            }
        });
        (addr, requests)
    }

    /// Sends a `GET` to `url` through `pool`, timed against `deadline`, and
    /// reads the body to its end, which gives the connection back. It gives
    /// the hop's outcome and what the request was handed to, if anything.
    pub(super) async fn try_hop(
        pool: &Pool,
        url: &str,
        deadline: Instant,
    ) -> (Result<(), Failure>, Option<Handed>) {
        let marker = StageMarker::new();
        marker.set(FailureStage::Connect);
        try_hop_marked(pool, url, deadline, &marker).await
    }

    /// [`try_hop`], with the hop's stage in `marker`, which the caller sets
    /// to `connect` first.
    async fn try_hop_marked(
        pool: &Pool,
        url: &str,
        deadline: Instant,
        marker: &StageMarker,
    ) -> (Result<(), Failure>, Option<Handed>) {
        let request = Request::get(url).body(Bytes::new()).unwrap();
        try_request(pool, request, deadline, marker).await
    }

    /// [`try_hop_marked`], sending `request` as it is.
    async fn try_request(
        pool: &Pool,
        request: Request<Bytes>,
        deadline: Instant,
        marker: &StageMarker,
    ) -> (Result<(), Failure>, Option<Handed>) {
        let sent = Arc::new(AtomicU64::new(0));
        let mut handed = None;
        let hop = Hop {
            marker,
            sent: &sent,
            handed: &mut handed,
            deadline,
        };
        let outcome = match pool.send(request, hop).await {
            Ok(response) => {
                let mut body = response.into_body();
                while let Some(frame) = body.frame().await {
                    frame.expect("the body arrives whole");
                }
                Ok(())
            }
            Err(failure) => Err(failure),
        };
        (outcome, handed)
    }

    /// Sends a `GET` to `addr` through `pool` and reads the body to its end,
    /// which gives the connection back. It gives what the request was
    /// handed to.
    pub(super) async fn hop(pool: &Pool, addr: SocketAddr) -> Handed {
        let (outcome, handed) = try_hop(pool, &format!("http://{addr}/"), far_off()).await;
        outcome.expect("the hop succeeds");
        handed.expect("the request was handed to a connection")
    }

    /// A hop whose deadline has passed by the time its connection is free
    /// hands it nothing: it fails as `timeout` in `connect`, names no
    /// connection, and its marker stays in `connect`. Under HTTP/1.1 the
    /// connection, unused, goes back to the pool, where the next hop takes
    /// it. Under HTTP/2 the slot goes on, so the next hop gets the server's
    /// one stream.
    async fn an_expired_hop_hands_nothing_over(version: HttpVersion) {
        let (addr, requests) = spawn_counted(version).await;
        let pool = pool(version);
        let url = format!("http://{addr}/");
        let first = hop(&pool, addr).await;
        assert_eq!(requests.load(Ordering::SeqCst), 1);

        // Passed by the time the pool checks it.
        let marker = StageMarker::new();
        marker.set(FailureStage::Connect);
        let (outcome, handed) = try_hop_marked(&pool, &url, Instant::now(), &marker).await;
        assert_eq!(
            outcome,
            Err(Failure {
                kind: FailureKind::Timeout,
                stage: FailureStage::Connect,
                message: "the hop ran out of time",
            }),
            "{version:?}"
        );
        assert!(handed.is_none(), "{version:?}: no connection is named");
        assert_eq!(marker.get(), FailureStage::Connect, "{version:?}");

        let next = tokio::time::timeout(Duration::from_secs(5), hop(&pool, addr))
            .await
            .unwrap_or_else(|_| panic!("{version:?}: the next hop got no connection"));
        assert_eq!(next.info.id, first.info.id, "{version:?}");
        assert!(next.setup.is_none(), "{version:?}");
        assert_eq!(
            requests.load(Ordering::SeqCst),
            2,
            "{version:?}: the expired hop's request never reached the server"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_expired_hop_hands_an_http1_connection_nothing() {
        an_expired_hop_hands_nothing_over(HttpVersion::Http1).await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_expired_hop_hands_an_http2_stream_nothing() {
        an_expired_hop_hands_nothing_over(HttpVersion::Http2).await;
    }

    /// Polls `future` once.
    async fn poll_once<F: Future + Unpin>(future: &mut F) -> Poll<F::Output> {
        std::future::poll_fn(|cx| Poll::Ready(Pin::new(&mut *future).poll(cx))).await
    }

    /// hyper's future for an HTTP/1.1 connection the test drives by hand.
    type ByHand = Pin<Box<Connection<Conn, CountingBody>>>;

    /// An HTTP/1.1 connection to `listener`, made by `pool`'s connector, that
    /// no task serves: the test drives hyper's connection future by hand.
    /// It gives the connection, as if no hop's connect had made it, its
    /// future, and the server's end. The future has been polled once, so
    /// hyper is ready for a request: its sender is ready only once the
    /// connection's task has asked for one. Nothing polls it again until the
    /// test does.
    async fn by_hand(pool: &Pool, listener: &TcpListener) -> (H1Conn, ByHand, TcpStream) {
        let addr = listener.local_addr().unwrap();
        let conn = pool
            .shared
            .connector
            .connect_to(format!("http://{addr}/").parse().unwrap())
            .await
            .unwrap();
        let (server, _) = listener.accept().await.unwrap();
        let info = conn.info();
        let (sender, connection) = h1::unspawned(conn).await.unwrap();
        let mut connection = Box::pin(connection);
        assert!(poll_once(&mut connection).await.is_pending());
        (H1Conn::new(sender, info, u64::MAX), connection, server)
    }

    /// A listener on 127.0.0.1 that serves nothing by itself.
    async fn listener() -> TcpListener {
        TcpListener::bind((IpAddr::V4(Ipv4Addr::LOCALHOST), 0))
            .await
            .unwrap()
    }

    /// Codex's case, made deterministic. hyper's connection task commits to
    /// an HTTP/1.1 request on its own, when it takes the request from its
    /// channel, at a moment the hop can't see. So the hop is in `headers`,
    /// and names its connection, from the poll that hands hyper the
    /// request. Here the connection's task is driven by hand: the hop takes
    /// the idle connection, hands hyper its request and waits for its head,
    /// and the task hasn't run since. The hop is then dropped, as its
    /// timeout would drop it, and hyper finds the request cancelled when it
    /// takes it, so it closes the connection and sends nothing: a hop
    /// reported as maybe sent that wasn't, an over-count.
    #[tokio::test]
    async fn an_http1_hop_is_in_headers_once_hyper_is_handed_its_request() {
        let listener = listener().await;
        let pool = pool(HttpVersion::Http1);
        let (conn, mut connection, mut server) = by_hand(&pool, &listener).await;
        let id = conn.info.id;
        let url = format!("http://{}/", listener.local_addr().unwrap());
        pool.put(origin(&url.parse().unwrap()).unwrap(), conn);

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
        let request = Request::get(&url).body(Bytes::new()).unwrap();
        let mut sending = Box::pin(pool.send(request, hop));
        assert!(
            poll_once(&mut sending).await.is_pending(),
            "the hop waits for its head"
        );
        assert_eq!(marker.get(), FailureStage::Headers);
        drop(sending);
        let handed = handed.expect("the hop names its connection");
        assert_eq!(handed.info.id, id);

        // A guard against a hang, not a timing.
        tokio::time::timeout(Duration::from_secs(5), &mut connection)
            .await
            .expect("hyper closed the connection")
            .expect("a cancelled request closes the connection cleanly");
        let mut bytes = Vec::new();
        // A guard against a hang, not a timing.
        tokio::time::timeout(Duration::from_secs(5), server.read_to_end(&mut bytes))
            .await
            .expect("the server saw the connection close")
            .unwrap();
        assert!(bytes.is_empty(), "hyper sent {} bytes", bytes.len());
    }

    /// A request hyper hands back unsent was never sent, so the hop goes
    /// back to `connect` and names no connection before it moves on, or, on
    /// a connection fresh for it, before it fails as `connection_closed` in
    /// `connect`. Here the hop hands hyper its request, and the connection's
    /// task, driven by hand, drops with the request still in its channel, as
    /// it does with its runtime, so hyper hands the request back.
    #[tokio::test]
    async fn a_request_handed_back_unsent_takes_the_hop_back_to_connect() {
        for fresh in [false, true] {
            let listener = listener().await;
            let pool = pool(HttpVersion::Http1);
            let (conn, connection, _server) = by_hand(&pool, &listener).await;
            let url = format!("http://{}/", listener.local_addr().unwrap());
            let key = origin(&url.parse().unwrap()).unwrap();
            let request = Request::get(&url).body(Bytes::new()).unwrap();

            let marker = StageMarker::new();
            marker.set(FailureStage::Connect);
            let sent = Arc::new(AtomicU64::new(0));
            let mut handed = None;
            let mut hop = Hop {
                marker: &marker,
                sent: &sent,
                handed: &mut handed,
                deadline: far_off(),
            };
            let mut sending = Box::pin(pool.try_h1(&key, conn, fresh, &request, &mut hop));
            assert!(poll_once(&mut sending).await.is_pending(), "{fresh}");
            assert_eq!(marker.get(), FailureStage::Headers, "{fresh}: handed over");
            drop(connection);
            let failure = match sending.await {
                Ok(Some(_)) => panic!("{fresh}: the request was answered"),
                Ok(None) => None,
                Err(failure) => Some(failure),
            };
            assert_eq!(failure, after_unsent(fresh, false), "{fresh}");
            assert_eq!(marker.get(), FailureStage::Connect, "{fresh}");
            assert!(handed.is_none(), "{fresh}: no connection is named");
        }
    }

    /// An HTTP/2 server with prior knowledge on 127.0.0.1, spoken frame by
    /// frame, that answers every request `200` with no body. It records the
    /// stream ID of each request's `HEADERS` frame as it arrives, so no
    /// head, however large, can reach it uncounted. Its `SETTINGS` are
    /// empty: no limit on streams or on a header list.
    async fn spawn_h2_frames() -> (SocketAddr, Arc<Mutex<Vec<u32>>>) {
        let listener = TcpListener::bind((IpAddr::V4(Ipv4Addr::LOCALHOST), 0))
            .await
            .unwrap();
        let addr = listener.local_addr().unwrap();
        let streams = Arc::new(Mutex::new(Vec::new()));
        let seen = streams.clone();
        tokio::spawn(async move {
            while let Ok((tcp, _)) = listener.accept().await {
                tokio::spawn(serve_frames(tcp, seen.clone()));
            }
        });
        (addr, streams)
    }

    /// One connection of [`spawn_h2_frames`]'s.
    async fn serve_frames(mut tcp: TcpStream, seen: Arc<Mutex<Vec<u32>>>) {
        const HEADERS: u8 = 0x1;
        const SETTINGS: u8 = 0x4;
        const CONTINUATION: u8 = 0x9;
        const ACK: u8 = 0x1;
        const END_HEADERS: u8 = 0x4;
        let mut preface = [0; 24];
        if tcp.read_exact(&mut preface).await.is_err() {
            return;
        }
        // SETTINGS, empty
        if tcp
            .write_all(&[0, 0, 0, SETTINGS, 0, 0, 0, 0, 0])
            .await
            .is_err()
        {
            return;
        }
        loop {
            let mut header = [0; 9];
            if tcp.read_exact(&mut header).await.is_err() {
                return;
            }
            let len =
                usize::from(header[0]) << 16 | usize::from(header[1]) << 8 | usize::from(header[2]);
            let mut payload = vec![0; len];
            if tcp.read_exact(&mut payload).await.is_err() {
                return;
            }
            let (kind, flags) = (header[3], header[4]);
            let id = [header[5] & 0x7f, header[6], header[7], header[8]];
            if kind == HEADERS {
                seen.lock().unwrap().push(u32::from_be_bytes(id));
            }
            let reply: &[u8] = match kind {
                SETTINGS if flags & ACK == 0 => &[0, 0, 0, SETTINGS, ACK, 0, 0, 0, 0],
                // HEADERS on the request's stream with END_STREAM and
                // END_HEADERS: `:status: 200` (HPACK index 8).
                HEADERS | CONTINUATION if flags & END_HEADERS != 0 => {
                    &[0, 0, 1, HEADERS, 0x5, id[0], id[1], id[2], id[3], 0x88]
                }
                _ => continue,
            };
            if tcp.write_all(reply).await.is_err() {
                return;
            }
        }
    }

    /// How many values the request's one header holds in
    /// [`a_deadline_that_passes_while_the_http2_head_is_built_sends_nothing`],
    /// so that copying them takes a few milliseconds.
    const VALUES: usize = 100_000;

    /// Codex's case. A hop builds the head h2 is handed, a copy of its
    /// request, before it checks its deadline, so a deadline that passes
    /// while the copy is made stops the request. The copy of a header with
    /// [`VALUES`] values takes about `copy`, measured here, and the hop's
    /// deadline is a quarter of that after it starts, on a connection whose
    /// gate is open. It fails as `timeout` in `connect` and names no
    /// connection, and the server never sees its stream: the next hop's
    /// request is the connection's second.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_deadline_that_passes_while_the_http2_head_is_built_sends_nothing() {
        let (addr, streams) = spawn_h2_frames().await;
        let pool = pool(HttpVersion::Http2);
        // The connection is made and its gate open, so the hop never waits.
        hop(&pool, addr).await;

        let mut request = Request::get(format!("http://{addr}/"))
            .body(Bytes::new())
            .unwrap();
        let name = http::HeaderName::from_static("x-many");
        for _ in 0..VALUES {
            request
                .headers_mut()
                .append(&name, http::HeaderValue::from_static("v"));
        }
        let copy = (0..5)
            .map(|_| {
                let start = Instant::now();
                let head = h2_request(&request);
                let took = start.elapsed();
                drop(head);
                took
            })
            .min()
            .unwrap();

        let marker = StageMarker::new();
        marker.set(FailureStage::Connect);
        let deadline = Instant::now() + copy / 4;
        let (outcome, handed) = try_request(&pool, request, deadline, &marker).await;
        assert_eq!(
            outcome,
            Err(Failure {
                kind: FailureKind::Timeout,
                stage: FailureStage::Connect,
                message: "the hop ran out of time",
            })
        );
        assert!(handed.is_none(), "no connection is named");
        assert_eq!(marker.get(), FailureStage::Connect);

        hop(&pool, addr).await;
        assert_eq!(
            *streams.lock().unwrap(),
            [1, 3],
            "the expired hop's request never reached the server"
        );
    }

    /// The bytes of a header value, made with `Bytes::from_owner`. Its drop,
    /// the value's last, says that it started, then blocks until the test
    /// drops the sender of `release`, or for at most [`HANG`]. A test that
    /// fails before it lets the value go drops the sender only after its
    /// runtime has shut down, and the shutdown waits for the thread this
    /// drop blocks, so without the bound a failing test would hang.
    struct Holding {
        bytes: Vec<u8>,
        entered: Option<tokio::sync::oneshot::Sender<()>>,
        release: std::sync::mpsc::Receiver<()>,
    }

    impl AsRef<[u8]> for Holding {
        fn as_ref(&self) -> &[u8] {
            &self.bytes
        }
    }

    impl Drop for Holding {
        fn drop(&mut self) {
            if let Some(entered) = self.entered.take() {
                let _ = entered.send(());
            }
            // An error once the test drops the sender.
            let _ = self.release.recv_timeout(HANG);
        }
    }

    /// A guard against a hang, not a timing.
    const HANG: Duration = Duration::from_secs(5);

    /// Codex's case. h2 locks the connection to clone a sender, so a hop
    /// clones its sender before its deadline check, and a hop whose deadline
    /// passes while the clone waits for that lock hands nothing over.
    ///
    /// The test holds the lock with a stream of its own, whose one header
    /// value blocks in its drop: h2 encodes a stream's head on the
    /// connection's task, under the lock, and drops each value there. The
    /// value is 4 KiB, over three quarters of h2's 4 KiB compression table,
    /// so h2 never keeps it in the table, and the head is built for the
    /// test, so h2 holds the value's last reference. A thread of the
    /// blocking pool hands h2 that head, on a sender it keeps: h2 takes the
    /// lock more than once to take a request, and once more to drop a
    /// sender, so the connection's task may block on the value between, and
    /// the test's own thread must never wait for the lock.
    ///
    /// The test then waits for the hop to reach its clone, which the
    /// connection's test-only `cloning` sender tells it, and only once that
    /// has happened and the deadline has passed does it let the value go.
    /// Had the hop cloned after its check, either the check found time left,
    /// so the hop hands its request over once the lock is free and the test
    /// fails, or it found none, so the hop never clones and the test fails
    /// waiting for it, however late the hop runs.
    ///
    /// The hop fails as `timeout` in `connect` and names no connection, its
    /// marker stays in `connect`, and the server never sees its stream: the
    /// next hop's stream is the connection's third, after the test's own.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_deadline_that_passes_while_the_http2_sender_is_cloned_sends_nothing() {
        let (addr, streams) = spawn_h2_frames().await;
        let pool = pool(HttpVersion::Http2);
        // The connection is made and its gate open, so no hop waits there.
        tokio::time::timeout(HANG, hop(&pool, addr))
            .await
            .expect("the first hop ended");

        let uri: Uri = format!("http://{addr}/").parse().unwrap();
        let key = origin(&uri).unwrap();
        let (conn, take, _) = tokio::time::timeout(HANG, pool.checkout_h2(&key, &uri))
            .await
            .expect("the checkout ended")
            .unwrap();
        let Ok(slot) = tokio::time::timeout(HANG, take)
            .await
            .expect("the take ended")
        else {
            panic!("the gate is open");
        };
        let (entered_tx, entered) = tokio::sync::oneshot::channel();
        let (release, release_rx) = std::sync::mpsc::channel::<()>();
        let held = Holding {
            bytes: vec![b'a'; 4096],
            entered: Some(entered_tx),
            release: release_rx,
        };
        let value = http::HeaderValue::from_maybe_shared(Bytes::from_owner(held)).unwrap();
        let head = Request::get(uri.clone())
            .header("x-hold", value)
            .body(())
            .unwrap();
        let holding = {
            let conn = conn.clone();
            tokio::task::spawn_blocking(move || {
                let mut sender = conn.sender();
                let holder = sender.send_request(head, true).ok();
                (sender, holder)
            })
        };
        tokio::time::timeout(HANG, entered)
            .await
            .expect("h2 dropped the value")
            .unwrap();

        let (cloning, reached) = std::sync::mpsc::channel();
        *conn.cloning.lock().unwrap() = Some(cloning);
        let deadline = Instant::now() + Duration::from_millis(200);
        let late = {
            let pool = pool.clone();
            tokio::spawn(async move {
                let marker = StageMarker::new();
                marker.set(FailureStage::Connect);
                let url = format!("http://{addr}/");
                let (outcome, handed) = try_hop_marked(&pool, &url, deadline, &marker).await;
                (outcome, handed.is_none(), marker.get())
            })
        };
        tokio::task::spawn_blocking(move || reached.recv_timeout(HANG))
            .await
            .unwrap()
            .expect("the hop reached its clone");
        while Instant::now() < deadline {
            tokio::task::yield_now().await;
        }
        drop(release);
        let (outcome, unnamed, stage) = tokio::time::timeout(HANG, late)
            .await
            .expect("the hop ended")
            .unwrap();
        assert_eq!(
            outcome,
            Err(Failure {
                kind: FailureKind::Timeout,
                stage: FailureStage::Connect,
                message: "the hop ran out of time",
            })
        );
        assert!(unnamed, "no connection is named");
        assert_eq!(stage, FailureStage::Connect);

        let (sender, holder) = tokio::time::timeout(HANG, holding)
            .await
            .expect("h2 took the test's stream")
            .unwrap();
        assert!(holder.is_some(), "h2 takes the test's stream");
        drop((sender, holder, slot));
        tokio::time::timeout(HANG, hop(&pool, addr))
            .await
            .expect("the last hop ended");
        assert_eq!(
            *streams.lock().unwrap(),
            [1, 3, 5],
            "the expired hop's request never reached the server"
        );
    }

    /// Each connection became idle once its hop had read its body to the
    /// end, between `before` and `after`, however long the hops took. So at
    /// `before` + 89 s neither has been idle 90 s, and at `after` + 90 s both
    /// have.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_sweep_closes_connections_idle_for_90_s() {
        let (a, b) = (spawn_h1().await, spawn_h1().await);
        let pool = pool(HttpVersion::Http1);
        let before = Instant::now();
        for addr in [a, b] {
            assert!(hop(&pool, addr).await.setup.is_some());
        }
        let after = Instant::now();
        assert_eq!(pool.origins(), 2);

        pool.sweep(before + Duration::from_secs(89));
        assert_eq!(pool.origins(), 2, "both connections were kept");

        pool.sweep(after + IDLE_TIMEOUT + Duration::from_millis(1));
        assert_eq!(pool.origins(), 0);
        for addr in [a, b] {
            assert!(hop(&pool, addr).await.setup.is_some(), "a new connection");
        }
    }

    /// Dropping the pool ends its sweep at once, not at the next pass: the
    /// paused clock would advance to that pass, and it doesn't move.
    #[tokio::test(start_paused = true)]
    async fn a_dropped_pool_ends_its_sweep_at_once() {
        let pool = pool(HttpVersion::Http1);
        let before = tokio::time::Instant::now();
        let sweep = pool.start_sweeping(&Handle::current());
        drop(pool);
        assert!(sweep.await.is_ok());
        assert_eq!(tokio::time::Instant::now(), before);
    }

    /// The sweep of a pool that is still there goes on from pass to pass,
    /// and ends only once the pool drops.
    #[tokio::test(start_paused = true)]
    async fn a_live_pools_sweep_keeps_running() {
        let pool = pool(HttpVersion::Http1);
        let sweep = pool.start_sweeping(&Handle::current());
        tokio::time::sleep(IDLE_TIMEOUT * 3 + Duration::from_millis(1)).await;
        assert!(!sweep.is_finished());
        let before = tokio::time::Instant::now();
        drop(pool);
        assert!(sweep.await.is_ok());
        assert_eq!(tokio::time::Instant::now(), before);
    }

    fn runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap()
    }

    /// A pool that outlives the runtime its sweep ran on starts a new sweep
    /// with the next connection it stores on another. The sweep's task drops
    /// with its runtime, and the flag goes with it.
    #[test]
    fn a_sweep_dropped_with_its_runtime_starts_again() {
        let pool = pool(HttpVersion::Http1);
        let first = runtime();
        first.block_on(async {
            assert!(!pool.sweeping());
            hop(&pool, spawn_h1().await).await;
            assert!(pool.sweeping(), "the first stored connection starts it");
        });
        drop(first);
        assert!(!pool.sweeping(), "the sweep ended with its runtime");

        runtime().block_on(async {
            hop(&pool, spawn_h1().await).await;
            assert!(pool.sweeping(), "a connection stored on the next starts it");
        });
    }

    /// Reusing an HTTP/1.1 connection starts its idle clock again. Both
    /// connections are idle at `t0`, and only `b`'s is used after it, so a
    /// sweep 90 s after `t0` closes `a`'s and keeps `b`'s, which the next hop
    /// to `b` takes.
    #[tokio::test(flavor = "multi_thread")]
    async fn reuse_restarts_an_http1_connections_idle_clock() {
        let (a, b) = (spawn_h1().await, spawn_h1().await);
        let pool = pool(HttpVersion::Http1);
        for addr in [a, b] {
            assert!(hop(&pool, addr).await.setup.is_some());
        }
        let t0 = Instant::now();
        assert!(
            hop(&pool, b).await.setup.is_none(),
            "b's connection was reused"
        );

        pool.sweep(t0 + IDLE_TIMEOUT);
        assert_eq!(pool.origins(), 1, "only a's connection was closed");
        assert!(
            hop(&pool, b).await.setup.is_none(),
            "b's connection was kept"
        );
        assert!(hop(&pool, a).await.setup.is_some(), "a new connection to a");
    }
}
