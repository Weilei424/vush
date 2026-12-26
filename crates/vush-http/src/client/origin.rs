//! The pool's origins: what each one holds, and how a hop gets a connection
//! from one.
//!
//! An origin holds its idle HTTP/1.1 connections and the hops waiting for a
//! connection, at most one HTTP/2 connection that takes new streams, and,
//! under `http2`, the hops waiting on its connect in progress. The pool's
//! module docs give the rules. The pool's lock guards every origin. It is
//! held only to change them, and connections are closed outside it.
//!
//! Every change that can leave an origin with nothing drops it, in the same
//! lock: a connect that finishes or is let go, a hop that stops waiting or
//! takes the last idle connection, a connection given to the last waiting
//! hop, and an HTTP/2 connection retired. The sweep drops the origins its
//! closing leaves with nothing. So no origin with nothing outlives the lock,
//! even in a pool whose connects all fail, which stores no connection and
//! never starts its sweep, or in one used across runtimes that end before
//! their sweeps run. An origin with nothing is the same to every rule as no
//! origin. An origin with a connect in progress under `http2` isn't empty.

use std::collections::{BTreeMap, HashMap};
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Weak};
use std::task::{Context, Poll};
use std::time::Instant;

use http::Uri;
use http::uri::{Authority, Scheme};
use tokio::runtime::Handle;
use tokio::sync::oneshot;
use vush_core::protocol::{Failure, FailureStage};

use super::gate::{Gate, Take};
use super::h1;
use super::h2::{self, H2Conn, Link};
use super::handoff::{Giver, Taker, handoff};
use super::{Pool, Shared};
use crate::classify::{classify, connector_failure};
use crate::connector::{Conn, ConnInfo};
use crate::executor::IDLE_TIMEOUT;

/// An origin: a URI's scheme and authority.
pub(super) type Key = (Scheme, Authority);

/// The origins of a pool, under its lock.
#[derive(Default)]
pub(super) struct State {
    origins: HashMap<Key, Origin>,
    /// The ID of the next wait. Under `http1` and `auto`, a hop's first
    /// wait's ID is also its owner ID (see [`Pool::checkout`]).
    next_waiter: u64,
    /// Whether the sweep's task is running: set when it starts, and cleared
    /// when it ends or drops with its runtime. A connection stored on a newer
    /// runtime while an older runtime's sweep still runs starts none, so if
    /// that older runtime then ends and nothing more is stored, nothing sweeps
    /// the newer runtime's idle connections. Vush's CLI runs one runtime.
    sweeping: bool,
    /// The sender that stops the newest sweep's task. Nothing is sent on it:
    /// the task ends when it drops, which it does with the pool.
    sweep_stop: Option<oneshot::Sender<()>>,
}

#[derive(Default)]
struct Origin {
    /// Idle connections, in the order they were returned: the last was
    /// returned last, and the first has been idle longest.
    idle: Vec<Idle>,
    /// Hops waiting for a connection under `http1` or `auto`, each with a
    /// connect of its own, by wait ID (see [`State`]'s `next_waiter`). IDs
    /// grow in the order the hops asked, so the longest-waiting comes first,
    /// and a hop that stops waiting is found by its ID, not by a scan.
    waiters: BTreeMap<u64, Giver<Offer>>,
    /// The HTTP/2 connection that takes new streams.
    h2: Option<Arc<H2Conn>>,
    /// While an `http2` connect is in progress, the hops waiting on it, by
    /// wait ID, so in the order they asked. A hop that stops waiting takes
    /// itself out, and the map stays, empty or not, until the connect
    /// settles or is let go, so a later hop joins the connect rather than
    /// starting another.
    connecting: Option<BTreeMap<u64, Giver<Connected>>>,
}

pub(super) struct Idle {
    conn: H1Conn,
    since: Instant,
}

/// An HTTP/1.1 connection: hyper's sender for it, the connector's info, and
/// the owner ID of the hop whose connect made it.
pub(super) struct H1Conn {
    pub(super) sender: h1::Sender,
    pub(super) info: Arc<ConnInfo>,
    owner: u64,
}

#[cfg(test)]
impl H1Conn {
    /// A connection on `sender`, as if a connect of the hop whose owner ID
    /// is `owner` had made it.
    pub(super) fn new(sender: h1::Sender, info: Arc<ConnInfo>, owner: u64) -> Self {
        Self {
            sender,
            info,
            owner,
        }
    }
}

/// A connection a hop under `http1` or `auto` can send on.
pub(super) enum Lent {
    /// An HTTP/1.1 connection.
    H1(H1Conn),
    /// An HTTP/2 connection, with the hop's place at its gate.
    H2(Arc<H2Conn>, Take),
}

impl Lent {
    /// The HTTP/1.1 connection, if it is one, for the pool to place
    /// elsewhere. A place at an HTTP/2 gate passes to the next hop when it
    /// drops.
    fn h1(self) -> Option<H1Conn> {
        match self {
            Self::H1(conn) => Some(conn),
            Self::H2(..) => None,
        }
    }

    /// Whether the connection is fresh for the hop whose owner ID is
    /// `owner`: it came from a connect that hop started. A hop that never
    /// waited has no owner ID, and started no connect.
    fn fresh_for(&self, owner: Option<u64>) -> bool {
        let made_for = match self {
            Self::H1(conn) => Some(conn.owner),
            Self::H2(conn, _) => conn.owner,
        };
        owner.is_some() && made_for == owner
    }
}

/// What a waiting hop is given: a connection, from a connect or from another
/// hop, or a place at the gate of an HTTP/2 one, or the failure of the
/// connect its wait started. Whether the connection is fresh for the hop is
/// [`Lent::fresh_for`]'s to say, however the hop came by it.
type Offer = Result<Lent, Failure>;

/// What a connect under `http1` or `auto` made, as ALPN chose.
enum Made {
    H1(H1Conn),
    H2(Arc<H2Conn>),
}

/// What an HTTP/2 connect gives each hop that waited on it: the connection,
/// with the hop's place at its gate, or the connect's failure.
type Connected = Result<(Arc<H2Conn>, Take), Failure>;

/// What a checkout under `http1` or `auto` found under the lock.
enum Next {
    /// The origin's HTTP/2 connection.
    H2(Arc<H2Conn>),
    /// The idle connection returned last.
    Idle(H1Conn),
    /// No usable connection: the hop is queued as the waiter `id`.
    Wait(u64, Taker<Offer>),
}

/// What an HTTP/2 checkout found under the lock.
enum NextH2 {
    /// The origin's connection.
    Conn(Arc<H2Conn>),
    /// No connection: the hop waits on the origin's connect, as the waiter
    /// `id`, and starts it when `start`.
    Wait {
        id: u64,
        taker: Taker<Connected>,
        start: bool,
    },
}

impl Pool {
    /// A connection for a hop to `key` under `http1` or `auto`, and whether
    /// it is fresh for the hop: from a connect the hop started. The hop
    /// takes the origin's HTTP/2 connection, or else its idle HTTP/1.1
    /// connection returned last. With neither, it starts a connect of its
    /// own, and takes whichever comes first: that connect's connection, an
    /// HTTP/1.1 one another hop returns, or a place at the gate of an HTTP/2
    /// one another hop's connect makes.
    ///
    /// `owner` is the hop's owner ID: its first wait's ID, kept for every
    /// later checkout of its `send`. Every connection a connect of the hop's
    /// makes carries it, so the connection is fresh for the hop however the
    /// hop takes it. Each wait has an ID of its own, which its connect gives
    /// its result to, or lets go if its task ends first. So a connect from
    /// an earlier checkout never ends a later wait: its connection goes to
    /// the pool, and its failure is dropped.
    pub(super) async fn checkout(
        &self,
        key: &Key,
        uri: &Uri,
        owner: &mut Option<u64>,
    ) -> Result<(Lent, bool), Failure> {
        loop {
            let lent = match self.take_or_wait(key) {
                Next::H2(conn) => {
                    let take = conn.link.gate.take();
                    Lent::H2(conn, take)
                }
                Next::Idle(conn) => Lent::H1(conn),
                Next::Wait(id, taker) => {
                    let owned = *owner.get_or_insert(id);
                    self.connect(key.clone(), uri.clone(), id, owned);
                    let wait = Wait {
                        pool: self,
                        key,
                        id,
                        taker,
                    };
                    match wait.await {
                        Some(offer) => offer?,
                        // The wait's connect ended its task before it gave
                        // its result (see `ConnectGuard`), so the hop
                        // connects anew.
                        None => {
                            yield_before_retry().await;
                            continue;
                        }
                    }
                }
            };
            let fresh = lent.fresh_for(*owner);
            return Ok((lent, fresh));
        }
    }

    /// Takes the origin's HTTP/2 connection for `key`, unless it is draining
    /// or has been idle, with no stream open and no hop waiting at its gate,
    /// for [`IDLE_TIMEOUT`]. Otherwise it takes the idle HTTP/1.1 connection
    /// returned last, after dropping the ones idle for [`IDLE_TIMEOUT`] and
    /// any that is closed. With none left, it queues the hop as a waiter, in
    /// the same lock, so no connection returned or made in between is
    /// missed.
    fn take_or_wait(&self, key: &Key) -> Next {
        loop {
            let (next, expired, stale) = {
                let mut state = self.lock();
                let State {
                    origins,
                    next_waiter,
                    ..
                } = &mut *state;
                let origin = origins.entry(key.clone()).or_default();
                let now = crate::clock::pool_now();
                let stale = origin.take_stale_h2(now);
                let expired = origin.expire(now);
                let next = if let Some(conn) = &origin.h2 {
                    Next::H2(conn.clone())
                } else if let Some(idle) = origin.idle.pop() {
                    Next::Idle(idle.conn)
                } else {
                    let id = *next_waiter;
                    *next_waiter += 1;
                    let (giver, taker) = handoff();
                    origin.waiters.insert(id, giver);
                    Next::Wait(id, taker)
                };
                // A hop that takes the last idle connection, perhaps after a
                // stale HTTP/2 one or expired ones were taken out, can leave
                // the origin with nothing.
                state.tidy(key);
                (next, expired, stale)
            };
            // Dropped outside the lock, where hyper and h2 close them.
            drop(expired);
            if let Some(stale) = stale {
                close_h2(stale);
            }
            match next {
                Next::Idle(conn) if conn.sender.is_closed() => {}
                next => return next,
            }
        }
    }

    /// Starts a connect to `uri` for the waiter `starter`, on a task of its
    /// own, so it finishes even when the hop takes another connection or is
    /// dropped. The connection carries `owner`, the hop's owner ID. It
    /// speaks HTTP/2 when ALPN picked it, which never happens under `http1`
    /// or in plaintext, and HTTP/1.1 otherwise.
    fn connect(&self, key: Key, uri: Uri, starter: u64, owner: u64) {
        let connecting = self.shared.connector.connect_to(uri);
        let pool = Arc::downgrade(&self.shared);
        let guard = self.guard(&key, Owed::Starter(starter));
        tokio::spawn(async move {
            let result = match connecting.await {
                Ok(conn) if conn.is_h2() => {
                    open_h2(&pool, &key, conn, Some(owner)).await.map(Made::H2)
                }
                Ok(conn) => open_h1(conn, owner).await.map(Made::H1),
                Err(error) => Err(connector_failure(error)),
            };
            // The result is given in this same poll.
            guard.disarm();
            // A connect that finishes after its pool is gone drops its
            // connection.
            if let Some(pool) = Pool::upgrade(&pool) {
                pool.deliver(key, starter, result);
            }
        });
    }

    /// Gives a finished connect's result to the hop that started it, if it
    /// still waits. Otherwise an HTTP/1.1 connection joins the pool, and a
    /// failure is dropped. An HTTP/2 connection goes to [`Pool::adopt`].
    fn deliver(&self, key: Key, starter: u64, result: Result<Made, Failure>) {
        let result = match result {
            Ok(Made::H2(conn)) => return self.adopt(key, starter, conn),
            Ok(Made::H1(conn)) => Ok(Lent::H1(conn)),
            Err(failure) => Err(failure),
        };
        let unclaimed = {
            let mut state = self.lock();
            let giver = state
                .origins
                .get_mut(&key)
                .and_then(|origin| origin.take_waiter(starter));
            state.tidy(&key);
            match giver {
                Some(giver) => giver
                    .give(result)
                    .err()
                    .and_then(Result::ok)
                    .and_then(Lent::h1),
                None => result.ok().and_then(Lent::h1),
            }
        };
        if let Some(conn) = unclaimed {
            self.put(key, conn);
        }
    }

    /// Takes in an HTTP/2 connection that the connect `starter` started made,
    /// under `auto`.
    ///
    /// - If the origin has no HTTP/2 connection, this one becomes its
    ///   connection, unless it is draining already, and every hop waiting
    ///   for the origin gets a place at its gate, in the order the hops
    ///   asked. It is fresh only for its owner. Their own connects go on,
    ///   and the connections they make join the pool.
    /// - If the origin has one, which another connect made first, this one
    ///   closes without serving a stream, and `starter`, if it still waits,
    ///   gets a place at the gate of the origin's.
    /// - If the origin has none and this one is draining already, it goes
    ///   to `starter` alone, as fresh, and its gate turns the hop away (see
    ///   [`after_unsent`](super::after_unsent)).
    ///
    /// A connection stored on a runtime while no sweep runs starts one.
    fn adopt(&self, key: Key, starter: u64, conn: Arc<H2Conn>) {
        let runtime = Handle::try_current().ok();
        let (offers, unused, stale, start) = {
            let mut state = self.lock();
            let origin = state.origins.entry(key.clone()).or_default();
            let stale = origin.take_stale_h2(crate::clock::pool_now());
            let place = |conn: &Arc<H2Conn>| Lent::H2(conn.clone(), conn.link.gate.take());
            // Places taken under the lock, so no hop that finds the
            // connection gets ahead of these.
            let (offers, unused, stored): (Vec<_>, _, _) = match origin.h2.clone() {
                Some(first) => {
                    let offers = origin
                        .take_waiter(starter)
                        .map(|giver| (giver, Ok(place(&first))))
                        .into_iter()
                        .collect();
                    (offers, Some(conn), false)
                }
                None if conn.link.is_draining() => {
                    let offers = origin
                        .take_waiter(starter)
                        .map(|giver| (giver, Ok(place(&conn))))
                        .into_iter()
                        .collect();
                    (offers, None, false)
                }
                None => {
                    origin.h2 = Some(conn.clone());
                    let offers = std::mem::take(&mut origin.waiters)
                        .into_values()
                        .map(|giver| (giver, Ok(place(&conn))))
                        .collect();
                    (offers, None, true)
                }
            };
            state.tidy(&key);
            (
                offers,
                unused,
                stale,
                stored && state.claim_sweep(runtime.as_ref()),
            )
        };
        // Closed outside the lock, where h2 closes them once their last
        // handles are gone.
        stale.into_iter().chain(unused).for_each(close_h2);
        // A hop that stopped waiting drops its offer, and its place at the
        // gate passes to the next.
        for (giver, offer) in offers {
            drop(giver.give(offer));
        }
        if start && let Some(runtime) = runtime {
            self.start_sweeping(&runtime);
        }
    }

    /// A guard for a connect to `key` that owes its result to `owed`.
    fn guard(&self, key: &Key, owed: Owed) -> ConnectGuard {
        ConnectGuard {
            pool: Arc::downgrade(&self.shared),
            key: key.clone(),
            owed,
            armed: true,
        }
    }

    /// Lets go the hops a connect to `key` owed its result to, when its task
    /// ended without giving it: their givers are taken out of the origin
    /// and dropped outside the lock, which ends each hop's wait with
    /// nothing.
    fn let_go(&self, key: &Key, owed: Owed) {
        let gone = {
            let mut state = self.lock();
            let origin = state.origins.get_mut(key);
            let gone = match owed {
                Owed::Starter(id) => (origin.and_then(|origin| origin.take_waiter(id)), None),
                Owed::Waiters => (None, origin.and_then(|origin| origin.connecting.take())),
            };
            state.tidy(key);
            gone
        };
        drop(gone);
    }

    /// Takes the waiter `id` out of the hops waiting on `key`'s `http2`
    /// connect, if it is still there. The connect goes on, and keeps the
    /// origin while it runs.
    fn forget_connect(&self, key: &Key, id: u64) {
        let gone = {
            let mut state = self.lock();
            let gone = state
                .origins
                .get_mut(key)
                .and_then(|origin| origin.take_connect_waiter(id));
            state.tidy(key);
            gone
        };
        drop(gone);
    }

    /// Takes the waiter `id` out of `key`'s queue, if it is still there.
    fn forget(&self, key: &Key, id: u64) {
        let gone = {
            let mut state = self.lock();
            let gone = state
                .origins
                .get_mut(key)
                .and_then(|origin| origin.take_waiter(id));
            state.tidy(key);
            gone
        };
        drop(gone);
    }

    /// Gives `conn` back to `key`'s origin: to the longest-waiting hop, or
    /// else to the idle list. A closed connection is dropped. A connection
    /// stored on a runtime while no sweep runs starts one.
    pub(super) fn put(&self, key: Key, conn: H1Conn) {
        if conn.sender.is_closed() {
            return;
        }
        // A hop dropped outside a runtime can return a connection. The sweep
        // then starts with the next one stored on a runtime.
        let runtime = Handle::try_current().ok();
        let start = {
            let mut state = self.lock();
            state.place(key, conn) && state.claim_sweep(runtime.as_ref())
        };
        if start && let Some(runtime) = runtime {
            self.start_sweeping(&runtime);
        }
    }

    /// A connection for a hop to `key` under `http2`, the hop's place at its
    /// gate, and whether the connection is fresh for the hop: from the
    /// connect it waited on. With no connection taking streams, the hop
    /// waits on the origin's connect in progress, or starts one. A hop that
    /// stops waiting takes itself out, and the connect goes on.
    pub(super) async fn checkout_h2(
        &self,
        key: &Key,
        uri: &Uri,
    ) -> Result<(Arc<H2Conn>, Take, bool), Failure> {
        loop {
            let (next, stale) = {
                let mut state = self.lock();
                let State {
                    origins,
                    next_waiter,
                    ..
                } = &mut *state;
                let origin = origins.entry(key.clone()).or_default();
                let stale = origin.take_stale_h2(crate::clock::pool_now());
                let next = match &origin.h2 {
                    Some(conn) => NextH2::Conn(conn.clone()),
                    None => {
                        let id = *next_waiter;
                        *next_waiter += 1;
                        let (giver, taker) = handoff();
                        let start = origin.connecting.is_none();
                        origin.connecting.get_or_insert_default().insert(id, giver);
                        NextH2::Wait { id, taker, start }
                    }
                };
                (next, stale)
            };
            if let Some(stale) = stale {
                close_h2(stale);
            }
            match next {
                NextH2::Conn(conn) => {
                    let take = conn.link.gate.take();
                    return Ok((conn, take, false));
                }
                NextH2::Wait { id, taker, start } => {
                    if start {
                        self.connect_h2(key.clone(), uri.clone());
                    }
                    let wait = ConnectWait {
                        pool: self,
                        key,
                        id,
                        taker,
                    };
                    match wait.await {
                        Some(Ok((conn, take))) => return Ok((conn, take, true)),
                        Some(Err(failure)) => return Err(failure),
                        // The connect's task ended before it gave its result
                        // (see `ConnectGuard`), so the hop connects anew.
                        None => yield_before_retry().await,
                    }
                }
            }
        }
    }

    /// Starts `key`'s `http2` connect, on a task of its own, so it finishes,
    /// and serves every hop waiting on it, even when the hop that started it
    /// is dropped.
    fn connect_h2(&self, key: Key, uri: Uri) {
        let connecting = self.shared.connector.connect_to(uri);
        let pool = Arc::downgrade(&self.shared);
        let guard = self.guard(&key, Owed::Waiters);
        tokio::spawn(async move {
            let result = match connecting.await {
                Ok(conn) => open_h2(&pool, &key, conn, None).await,
                Err(error) => Err(connector_failure(error)),
            };
            // The result is given in this same poll.
            guard.disarm();
            // A connect that finishes after its pool is gone drops its
            // connection.
            if let Some(pool) = Pool::upgrade(&pool) {
                pool.settle(key, result);
            }
        });
    }

    /// Gives a finished `http2` connect's result to every hop still waiting
    /// on it. The connection becomes the origin's, unless it is draining
    /// already, even when no hop waits, and each hop gets its place at the
    /// connection's gate, in the order the hops asked. A connection stored
    /// on a runtime while no sweep runs starts one.
    fn settle(&self, key: Key, result: Result<Arc<H2Conn>, Failure>) {
        let runtime = Handle::try_current().ok();
        let (offers, replaced, start) = {
            let mut state = self.lock();
            let origin = state.origins.entry(key.clone()).or_default();
            let waiters = origin.connecting.take().unwrap_or_default();
            // Only one connect runs at a time, so nothing is replaced.
            let (stored, replaced) = match &result {
                Ok(conn) if !conn.link.is_draining() => (true, origin.h2.replace(conn.clone())),
                _ => (false, None),
            };
            // Places taken under the lock, so no hop that finds the
            // connection gets ahead of these.
            let offers: Vec<_> = waiters
                .into_values()
                .map(|giver| {
                    let offer = match &result {
                        Ok(conn) => Ok((conn.clone(), conn.link.gate.take())),
                        Err(failure) => Err(*failure),
                    };
                    (giver, offer)
                })
                .collect();
            state.tidy(&key);
            (
                offers,
                replaced,
                stored && state.claim_sweep(runtime.as_ref()),
            )
        };
        drop(replaced);
        // A hop that stopped waiting drops its offer, and its place at the
        // gate passes to the next.
        for (giver, offer) in offers {
            drop(giver.give(offer));
        }
        if start && let Some(runtime) = runtime {
            self.start_sweeping(&runtime);
        }
    }

    /// Stops an HTTP/2 connection taking streams, in an order that lets no
    /// hop find it again: it is marked draining, leaves its origin, which is
    /// dropped if that leaves it with nothing, and then its gate closes,
    /// which sends the hops waiting there on. `goaway` says whether the
    /// server's `GOAWAY` was the cause.
    pub(super) fn retire(&self, key: &Key, link: &Arc<Link>, goaway: bool) {
        link.drain(goaway);
        let gone = {
            let mut state = self.lock();
            let gone = state
                .origins
                .get_mut(key)
                .and_then(|origin| origin.take_h2(link));
            state.tidy(key);
            gone
        };
        // Dropped outside the lock, where h2 may close it.
        drop(gone);
        link.gate.close();
    }
}

#[cfg(test)]
impl Pool {
    /// How many hops the `http2` connect in progress to `uri`'s origin has
    /// registered, or `None` with no connect in progress.
    fn connect_waiters(&self, uri: &Uri) -> Option<usize> {
        let key = super::origin(uri)?;
        let state = self.lock();
        state
            .origins
            .get(&key)?
            .connecting
            .as_ref()
            .map(BTreeMap::len)
    }

    /// How many takes the gate of the HTTP/2 connection stored for `uri`'s
    /// origin has made, or `None` with none stored.
    fn stored_h2_takes(&self, uri: &Uri) -> Option<u64> {
        let key = super::origin(uri)?;
        let state = self.lock();
        let conn = state.origins.get(&key)?.h2.as_ref()?;
        Some(conn.link.gate.takes())
    }

    /// How many slots the gate of the HTTP/2 connection stored for `uri`'s
    /// origin has open, with its takes granted but not yet polled, or `None`
    /// with none stored.
    fn stored_h2_open(&self, uri: &Uri) -> Option<usize> {
        let key = super::origin(uri)?;
        let state = self.lock();
        let conn = state.origins.get(&key)?.h2.as_ref()?;
        Some(conn.link.gate.open())
    }
}

impl State {
    /// Takes out every idle HTTP/1.1 connection idle for [`IDLE_TIMEOUT`] by
    /// `at`, and every HTTP/2 connection idle since then, with no stream
    /// open and no hop waiting at its gate, for the caller to drop outside
    /// the lock, and drops the origins left with nothing.
    pub(super) fn sweep(&mut self, at: Instant) -> (Vec<Idle>, Vec<Arc<H2Conn>>) {
        let (mut closed, mut stale) = (Vec::new(), Vec::new());
        self.origins.retain(|_, origin| {
            closed.append(&mut origin.expire(at));
            stale.extend(origin.take_stale_h2(at));
            !origin.is_empty()
        });
        (closed, stale)
    }

    /// How many origins there are.
    #[cfg(test)]
    pub(super) fn origins(&self) -> usize {
        self.origins.len()
    }

    /// Whether the sweep's task is running, as the flag says.
    #[cfg(test)]
    pub(super) fn sweeping(&self) -> bool {
        self.sweeping
    }

    /// Drops `key`'s origin if it holds nothing. It holds no connection or
    /// giver then, so it can drop under the lock.
    fn tidy(&mut self, key: &Key) {
        if self.origins.get(key).is_some_and(Origin::is_empty) {
            self.origins.remove(key);
        }
    }

    /// Gives `conn` to the longest-waiting hop for `key`, or else stores it
    /// as idle from now. It gives whether the connection was stored. A hop
    /// given it may have been all the origin held, as the origin doesn't
    /// hold the hop's own connect, so the origin is then dropped.
    fn place(&mut self, key: Key, mut conn: H1Conn) -> bool {
        let origin = self.origins.entry(key.clone()).or_default();
        let stored = loop {
            let Some((_, giver)) = origin.waiters.pop_first() else {
                origin.idle.push(Idle {
                    conn,
                    since: crate::clock::pool_now(),
                });
                break true;
            };
            match giver.give(Ok(Lent::H1(conn))) {
                Ok(()) => break false,
                // The hop stopped waiting, so the next one gets it.
                Err(offer) => match offer.ok().and_then(Lent::h1) {
                    Some(back) => conn = back,
                    None => break false,
                },
            }
        };
        self.tidy(&key);
        stored
    }

    /// Whether a connection just stored starts the pool's sweep: one stored
    /// on a runtime while no sweep runs does.
    fn claim_sweep(&mut self, runtime: Option<&Handle>) -> bool {
        let start = !self.sweeping && runtime.is_some();
        self.sweeping |= start;
        start
    }

    /// Keeps `stop`, which ends a new sweep's task when it drops, and returns
    /// any earlier sweep's, for the caller to drop outside the lock.
    pub(super) fn keep_sweep_stop(
        &mut self,
        stop: oneshot::Sender<()>,
    ) -> Option<oneshot::Sender<()>> {
        self.sweep_stop.replace(stop)
    }

    /// The sweep's task has ended, or dropped with its runtime, so the next
    /// connection stored on a runtime starts another. The stop sender stays
    /// until the next sweep replaces it or the pool drops.
    pub(super) fn sweep_ended(&mut self) {
        self.sweeping = false;
    }
}

impl Origin {
    /// Removes the connections idle for [`IDLE_TIMEOUT`] by `at`. They come
    /// first, because the list is in the order they were returned.
    fn expire(&mut self, at: Instant) -> Vec<Idle> {
        let end = self
            .idle
            .partition_point(|idle| at.saturating_duration_since(idle.since) >= IDLE_TIMEOUT);
        self.idle.drain(..end).collect()
    }

    /// Takes the waiter `id` out of the queue, if it is still there.
    fn take_waiter(&mut self, id: u64) -> Option<Giver<Offer>> {
        self.waiters.remove(&id)
    }

    /// Takes the waiter `id` out of the hops waiting on the `http2` connect
    /// in progress, if it is still there. The map stays, even empty.
    fn take_connect_waiter(&mut self, id: u64) -> Option<Giver<Connected>> {
        self.connecting.as_mut()?.remove(&id)
    }

    /// Takes out the HTTP/2 connection if it can't take a stream: it is
    /// draining, or it has been idle, with no stream open and no hop waiting
    /// at its gate, for [`IDLE_TIMEOUT`] by `at`. A connection whose hops
    /// wait at its gate isn't idle, even while its server allows no stream.
    fn take_stale_h2(&mut self, at: Instant) -> Option<Arc<H2Conn>> {
        let stale = self
            .h2
            .as_ref()
            .is_some_and(|conn| conn.link.is_draining() || idle_too_long(&conn.link.gate, at));
        if stale { self.h2.take() } else { None }
    }

    /// Takes out the HTTP/2 connection if it is the one `link` belongs to.
    fn take_h2(&mut self, link: &Arc<Link>) -> Option<Arc<H2Conn>> {
        let this = self
            .h2
            .as_ref()
            .is_some_and(|conn| Arc::ptr_eq(&conn.link, link));
        if this { self.h2.take() } else { None }
    }

    /// Whether the origin holds nothing, so it can be dropped.
    fn is_empty(&self) -> bool {
        self.idle.is_empty()
            && self.waiters.is_empty()
            && self.h2.is_none()
            && self.connecting.is_none()
    }
}

/// Whom a connect in progress owes its result.
#[derive(Clone, Copy)]
enum Owed {
    /// The hop that started it, the waiter with this ID, under `http1` and
    /// `auto`.
    Starter(u64),
    /// Every hop waiting on the origin's connect in progress, under `http2`.
    Waiters,
}

/// A connect's hold on the hops it owes its result. Its task disarms it in
/// the poll that gives the result. A task that ends first, dropped with its
/// runtime or by a panic, drops it armed, which lets those hops go (see
/// [`Pool::let_go`]). Each then connects anew, instead of waiting until its
/// deadline on a connect that never ends, and under `http2` no later hop to
/// the origin waits on it either.
struct ConnectGuard {
    pool: Weak<Shared>,
    key: Key,
    owed: Owed,
    armed: bool,
}

impl ConnectGuard {
    /// The connect gives its result now, so its hops aren't let go.
    fn disarm(mut self) {
        self.armed = false;
    }
}

impl Drop for ConnectGuard {
    fn drop(&mut self) {
        if self.armed
            && let Some(pool) = Pool::upgrade(&self.pool)
        {
            pool.let_go(&self.key, self.owed);
        }
    }
}

/// Yields once before a hop whose connect was let go connects anew. A
/// runtime that is shutting down drops each new task at once, and with it
/// the connect's guard, so without the yield the hop would retry within one
/// poll, without end.
async fn yield_before_retry() {
    tokio::task::yield_now().await;
}

/// Runs hyper's HTTP/1.1 handshake on `conn`, made by a connect of the hop
/// whose owner ID is `owner`. A failure is in `connect`.
async fn open_h1(conn: Conn, owner: u64) -> Result<H1Conn, Failure> {
    let info = conn.info();
    h1::handshake(conn)
        .await
        .map(|sender| H1Conn {
            sender,
            info,
            owner,
        })
        .map_err(|error| classify(&error, FailureStage::Connect))
}

/// Runs h2's handshake on `conn` and starts the connection's task, which
/// retires it from `key`'s origin in `pool` when it drains or ends. With
/// the pool gone, no hop waits at its gate. `owner` is the owner ID of the
/// hop whose connect made it, under `http1` and `auto`. A failure is in
/// `connect`.
async fn open_h2(
    pool: &Weak<Shared>,
    key: &Key,
    conn: Conn,
    owner: Option<u64>,
) -> Result<Arc<H2Conn>, Failure> {
    let info = conn.info();
    let (sender, connection) = h2::handshake(conn)
        .await
        .map_err(|error| classify(&error, FailureStage::Connect))?;
    let (pool, key) = (pool.clone(), key.clone());
    Ok(h2::start(
        sender,
        connection,
        info,
        owner,
        h2::CLOSE_GRACE,
        move |link, goaway| {
            if let Some(pool) = Pool::upgrade(&pool) {
                pool.retire(&key, link, goaway);
            }
        },
    ))
}

/// Whether `gate` has been idle, with no stream open and no hop waiting at
/// it, for [`IDLE_TIMEOUT`] by `at`.
fn idle_too_long(gate: &Gate, at: Instant) -> bool {
    gate.idle_since()
        .is_some_and(|since| at.saturating_duration_since(since) >= IDLE_TIMEOUT)
}

/// Closes an HTTP/2 connection already out of its origin: it is marked
/// draining and its gate closes. h2 closes it once its last handle and its
/// streams are gone.
pub(super) fn close_h2(conn: Arc<H2Conn>) {
    conn.link.drain(false);
    conn.link.gate.close();
}

/// A hop's wait for a connection. Dropping it, once the hop got one or
/// ended, takes the hop out of the queue, and a connection given to it but
/// not taken goes back to the pool.
struct Wait<'a> {
    pool: &'a Pool,
    key: &'a Key,
    id: u64,
    taker: Taker<Offer>,
}

impl Future for Wait<'_> {
    type Output = Option<Offer>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Offer>> {
        Pin::new(&mut self.taker).poll(cx)
    }
}

impl Drop for Wait<'_> {
    fn drop(&mut self) {
        let given = self.taker.close();
        self.pool.forget(self.key, self.id);
        if let Some(conn) = given.and_then(Result::ok).and_then(Lent::h1) {
            self.pool.put(self.key.clone(), conn);
        }
    }
}

/// A hop's wait on its origin's `http2` connect. Dropping it, once the hop
/// got the connect's result or ended, takes the hop out of the connect's
/// waiters, so the connect makes it no place at its gate, and a result given
/// to it but not taken drops outside the lock, where its place at the gate
/// passes to the next hop.
struct ConnectWait<'a> {
    pool: &'a Pool,
    key: &'a Key,
    id: u64,
    taker: Taker<Connected>,
}

impl Future for ConnectWait<'_> {
    type Output = Option<Connected>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Connected>> {
        Pin::new(&mut self.taker).poll(cx)
    }
}

impl Drop for ConnectWait<'_> {
    fn drop(&mut self) {
        let given = self.taker.close();
        self.pool.forget_connect(self.key, self.id);
        drop(given);
    }
}

#[cfg(test)]
mod tests {
    use std::future::Future;
    use std::net::{IpAddr, Ipv4Addr, SocketAddr};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use std::task::Poll;
    use std::time::{Duration, Instant};

    use bytes::Bytes;
    use http::{Request, Response, Uri};
    use rustls::RootCertStore;
    use tokio::net::TcpListener;
    use tokio::runtime::{Builder, Runtime};
    use vush_core::plan::HttpVersion;
    use vush_core::protocol::{Failure, FailureKind, FailureStage};

    use super::Next;
    use crate::client::handoff::{Giver, handoff};
    use crate::client::tests::{far_off, hop, pool, spawn_counted, try_hop};
    use crate::client::{Hop, Pool, new_pool};
    use crate::connector::{Connector, Resolver};
    use crate::executor::IDLE_TIMEOUT;
    use crate::stage::StageMarker;
    use crate::tls::{Verification, client_config};

    fn runtime() -> Runtime {
        Builder::new_multi_thread().enable_all().build().unwrap()
    }

    /// A connector for `version` whose first lookup never ends and whose
    /// later ones fail at once, with the count of lookups. Its limit is far
    /// off, so the first connect never ends by itself.
    fn flaky(version: HttpVersion) -> (Connector, Arc<AtomicUsize>) {
        let calls = Arc::new(AtomicUsize::new(0));
        let counted = calls.clone();
        let resolver: Resolver = Arc::new(move |_, _| {
            let first = counted.fetch_add(1, Ordering::SeqCst) == 0;
            Box::pin(async move {
                if first {
                    std::future::pending().await
                } else {
                    Err(std::io::Error::other("no such host"))
                }
            })
        });
        let tls = client_config(Verification::Roots(RootCertStore::empty()), version);
        let connector = Connector::with_resolver(tls, version, Duration::from_secs(30), resolver);
        (connector, calls)
    }

    /// A connector for `version` whose every lookup fails at once.
    fn failing(version: HttpVersion) -> Connector {
        let resolver: Resolver =
            Arc::new(|_, _| Box::pin(async { Err(std::io::Error::other("no such host")) }));
        let tls = client_config(Verification::Roots(RootCertStore::empty()), version);
        Connector::with_resolver(tls, version, Duration::from_secs(30), resolver)
    }

    /// A connector for `version` whose first lookup gives `addr` once the
    /// test gives to the giver, and whose later ones give `later` at once,
    /// or never end if it is `None`, with the count of lookups. Its limit is
    /// far off.
    fn held(
        version: HttpVersion,
        addr: SocketAddr,
        later: Option<SocketAddr>,
    ) -> (Connector, Giver<()>, Arc<AtomicUsize>) {
        let (go, wait) = handoff::<()>();
        let wait = Mutex::new(Some(wait));
        let calls = Arc::new(AtomicUsize::new(0));
        let counted = calls.clone();
        let resolver: Resolver = Arc::new(move |_, _| {
            // Claimed before it is counted, so a lookup the test sees
            // counted has its giver, or none.
            let wait = wait.lock().unwrap().take();
            counted.fetch_add(1, Ordering::SeqCst);
            Box::pin(async move {
                match (wait, later) {
                    (Some(wait), _) => {
                        wait.await;
                        Ok(vec![addr])
                    }
                    (None, Some(later)) => Ok(vec![later]),
                    (None, None) => std::future::pending().await,
                }
            })
        });
        let tls = client_config(Verification::Roots(RootCertStore::empty()), version);
        let connector = Connector::with_resolver(tls, version, Duration::from_secs(30), resolver);
        (connector, go, calls)
    }

    /// The URL of the origin [`held`] resolves.
    const HELD: &str = "http://held.vush.test/";

    /// Polls `future` once.
    async fn poll_once<F: Future + Unpin>(future: &mut F) -> Poll<F::Output> {
        std::future::poll_fn(|cx| Poll::Ready(std::pin::Pin::new(&mut *future).poll(cx))).await
    }

    /// Codex's reproduction. Under `http2`, three hops in turn wait on the
    /// origin's connect, whose lookup pends, and are dropped. Each takes
    /// itself out, so the connect runs on with no hop registered, and a
    /// fourth hop joins it rather than starting another. When it ends, its
    /// gate makes one take, the fourth hop's, which gets the connection. The
    /// connection is stored.
    #[tokio::test(flavor = "multi_thread")]
    async fn hops_that_stop_waiting_on_an_http2_connect_leave_no_registration() {
        let (addr, requests) = spawn_counted(HttpVersion::Http2).await;
        let (connector, go, lookups) = held(HttpVersion::Http2, addr, Some(addr));
        let pool = new_pool(connector, HttpVersion::Http2);
        let uri: Uri = HELD.parse().unwrap();
        for _ in 0..3 {
            let mut hop = Box::pin(try_hop(&pool, HELD, far_off()));
            assert!(poll_once(&mut hop).await.is_pending());
            drop(hop);
        }
        assert_eq!(pool.connect_waiters(&uri), Some(0));

        let mut fourth = Box::pin(try_hop(&pool, HELD, far_off()));
        assert!(poll_once(&mut fourth).await.is_pending());
        assert_eq!(pool.connect_waiters(&uri), Some(1));
        assert!(go.give(()).is_ok(), "the lookup waits");
        let (outcome, handed) = tokio::time::timeout(Duration::from_secs(5), fourth)
            .await
            .expect("the fourth hop got the connection");
        assert_eq!(outcome, Ok(()));
        let handed = handed.expect("the request was handed to a connection");
        assert!(handed.setup.is_some(), "the connection's first request");
        assert_eq!(pool.stored_h2_takes(&uri), Some(1), "the fourth hop's take");
        assert_eq!(lookups.load(Ordering::SeqCst), 1, "one connect");
        assert_eq!(requests.load(Ordering::SeqCst), 1);
    }

    /// A connect whose one hop stopped waiting still ends and stores its
    /// connection, with no take made for that hop. The next hop takes it, as
    /// the connection's first request, with no new connect.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_connect_no_hop_waits_on_still_stores_its_connection() {
        let (addr, requests) = spawn_counted(HttpVersion::Http2).await;
        let (connector, go, lookups) = held(HttpVersion::Http2, addr, Some(addr));
        let pool = new_pool(connector, HttpVersion::Http2);
        let uri: Uri = HELD.parse().unwrap();
        let mut hop = Box::pin(try_hop(&pool, HELD, far_off()));
        assert!(poll_once(&mut hop).await.is_pending());
        drop(hop);
        assert!(go.give(()).is_ok(), "the lookup waits");

        tokio::time::timeout(Duration::from_secs(5), async {
            while pool.stored_h2_takes(&uri).is_none() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the connect stored its connection");
        assert_eq!(
            pool.stored_h2_takes(&uri),
            Some(0),
            "no take for the hop that left"
        );
        let (outcome, handed) = try_hop(&pool, HELD, far_off()).await;
        assert_eq!(outcome, Ok(()));
        let handed = handed.expect("the request was handed to a connection");
        assert!(handed.setup.is_some(), "the connection's first request");
        assert_eq!(lookups.load(Ordering::SeqCst), 1, "no new connect");
        assert_eq!(requests.load(Ordering::SeqCst), 1);
    }

    /// A plaintext HTTP/2 server with prior knowledge on 127.0.0.1 that
    /// accepts one connection and starts h2's server on it only once the
    /// test gives to the giver, so its first `SETTINGS` go out only then.
    /// Until then, the client's preface and `SETTINGS` wait unread. It then
    /// answers every request `200`. It gives the count of connections
    /// accepted.
    async fn spawn_late_h2() -> (SocketAddr, Giver<()>, Arc<AtomicUsize>) {
        let listener = TcpListener::bind((IpAddr::V4(Ipv4Addr::LOCALHOST), 0))
            .await
            .unwrap();
        let addr = listener.local_addr().unwrap();
        let (go, wait) = handoff::<()>();
        let accepted = Arc::new(AtomicUsize::new(0));
        let counted = accepted.clone();
        tokio::spawn(async move {
            let Ok((tcp, _)) = listener.accept().await else {
                return;
            };
            counted.fetch_add(1, Ordering::SeqCst);
            if wait.await.is_none() {
                return;
            }
            let Ok(mut connection) = ::h2::server::handshake(tcp).await else {
                return;
            };
            while let Some(Ok((_, mut respond))) = connection.accept().await {
                let _ = respond.send_response(Response::new(()), true);
            }
        });
        (addr, go, accepted)
    }

    /// Codex's scenario. A new HTTP/2 connection's gate is at 0 until the
    /// server's first `SETTINGS`, which this server holds back, and a hop
    /// whose deadline is far off waits there. No stream is open, but a hop
    /// waits, so a sweep 91 s on keeps the connection, and the hop still
    /// waits. Once the server sends its `SETTINGS`, the hop takes a stream
    /// on that connection, as its first request.
    ///
    /// It also pins the zero start: while the server holds its `SETTINGS`,
    /// the gate has granted the hop nothing. A connection that assumed a
    /// stream before them would have granted it one when the connect gave
    /// the hop its place, and with no `SETTINGS` nothing would withdraw it.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_sweep_keeps_an_http2_connection_whose_hops_wait() {
        let (addr, go, accepted) = spawn_late_h2().await;
        let pool = pool(HttpVersion::Http2);
        let url = format!("http://{addr}/");
        let uri: Uri = url.parse().unwrap();
        let mut hop = Box::pin(try_hop(&pool, &url, far_off()));
        assert!(poll_once(&mut hop).await.is_pending());
        tokio::time::timeout(Duration::from_secs(5), async {
            while pool.stored_h2_takes(&uri) != Some(1) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the hop waits at the new connection's gate");
        assert_eq!(
            pool.stored_h2_open(&uri),
            Some(0),
            "the gate granted a stream before the server's SETTINGS"
        );

        pool.sweep(Instant::now() + IDLE_TIMEOUT + Duration::from_secs(1));
        assert_eq!(
            pool.stored_h2_takes(&uri),
            Some(1),
            "the sweep kept the connection"
        );
        assert!(
            poll_once(&mut hop).await.is_pending(),
            "the hop still waits"
        );

        assert!(go.give(()).is_ok(), "the server waits");
        let (outcome, handed) = tokio::time::timeout(Duration::from_secs(5), hop)
            .await
            .expect("the hop got a stream");
        assert_eq!(outcome, Ok(()));
        let handed = handed.expect("the request was handed to a connection");
        assert!(handed.setup.is_some(), "the connection's first request");
        assert_eq!(
            pool.stored_h2_takes(&uri),
            Some(1),
            "on the connection the sweep kept"
        );
        assert_eq!(accepted.load(Ordering::SeqCst), 1);
    }

    /// Sends a `GET` to `url` through `pool` and gives its failure, if any.
    async fn failure(pool: &Pool, url: &str) -> Option<Failure> {
        let marker = StageMarker::new();
        let sent = Arc::default();
        let mut handed = None;
        let request = Request::get(url).body(Bytes::new()).unwrap();
        let hop = Hop {
            marker: &marker,
            sent: &sent,
            handed: &mut handed,
            deadline: far_off(),
        };
        pool.send(request, hop).await.err()
    }

    /// Hops to three hosts whose connects all fail leave no origin behind.
    /// The pool never stores a connection, so its sweep never starts and
    /// can't drop them.
    #[tokio::test(flavor = "multi_thread")]
    async fn failed_connects_leave_no_origin_behind() {
        for version in [HttpVersion::Http1, HttpVersion::Http2, HttpVersion::Auto] {
            let pool = new_pool(failing(version), version);
            for host in ["a", "b", "c"] {
                let failed = failure(&pool, &format!("http://{host}.vush.test/")).await;
                assert_eq!(
                    failed.map(|failure| failure.kind),
                    Some(FailureKind::Dns),
                    "{version:?}"
                );
            }
            assert_eq!(pool.origins(), 0, "{version:?}");
        }
    }

    /// A hop dropped while it waits for its connect leaves no origin behind
    /// under `http1` and `auto`, where the origin doesn't hold the connect.
    /// Under `http2`, the origin holds its connect in progress, which later
    /// hops wait on, so it stays.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_hop_that_stops_waiting_leaves_no_origin_behind() {
        for (version, left) in [
            (HttpVersion::Http1, 0),
            (HttpVersion::Auto, 0),
            (HttpVersion::Http2, 1),
        ] {
            // Its first lookup never ends.
            let (connector, _) = flaky(version);
            let pool = new_pool(connector, version);
            let mut hop = Box::pin(failure(&pool, "http://flaky.vush.test/"));
            let polled = std::future::poll_fn(|cx| Poll::Ready(hop.as_mut().poll(cx))).await;
            assert!(polled.is_pending(), "{version:?}");
            drop(hop);
            assert_eq!(pool.origins(), left, "{version:?}");
        }
    }

    /// A hop starts its connect on a runtime that then shuts down, which
    /// drops the connect's task before it settles. The hop doesn't wait on
    /// it until its deadline: it starts one connect anew, whose lookup fails
    /// at once. Under `http2`, this frees the origin's connect in progress,
    /// which every later hop would otherwise have waited on. Letting the hop
    /// go leaves no origin behind.
    #[test]
    fn a_hop_whose_connect_was_dropped_connects_again() {
        for version in [HttpVersion::Http2, HttpVersion::Auto] {
            let (connector, lookups) = flaky(version);
            let pool = new_pool(connector, version);
            let marker = StageMarker::new();
            let sent = Arc::default();
            let mut handed = None;
            let request = Request::get("http://flaky.vush.test/")
                .body(Bytes::new())
                .unwrap();
            let hop = Hop {
                marker: &marker,
                sent: &sent,
                handed: &mut handed,
                deadline: far_off(),
            };
            let mut hop = Box::pin(pool.send(request, hop));

            let doomed = runtime();
            doomed.block_on(async {
                let polled = std::future::poll_fn(|cx| Poll::Ready(hop.as_mut().poll(cx))).await;
                assert!(polled.is_pending(), "{version:?}");
                // The connect's task runs until its lookup, which never ends.
                tokio::time::timeout(Duration::from_secs(5), async {
                    while lookups.load(Ordering::SeqCst) == 0 {
                        tokio::task::yield_now().await;
                    }
                })
                .await
                .expect("the connect looked the host up");
            });
            drop(doomed);
            assert_eq!(pool.origins(), 0, "{version:?}: the let-go left its origin");

            let outcome = runtime()
                .block_on(async { tokio::time::timeout(Duration::from_secs(5), hop).await })
                .unwrap_or_else(|_| panic!("{version:?}: the hop waited on the dropped connect"));
            assert_eq!(
                outcome.err(),
                Some(Failure {
                    kind: FailureKind::Dns,
                    stage: FailureStage::Connect,
                    message: "the host name didn't resolve",
                }),
                "{version:?}"
            );
            assert_eq!(lookups.load(Ordering::SeqCst), 2, "{version:?}");
        }
    }

    /// Codex's scenario. One pool serves eight origins over HTTP/2, each
    /// from a short-lived runtime of its own, which is dropped before any
    /// sweep runs. Each drop drops the connection's task, which retires the
    /// connection, and that leaves its origin with nothing, so the pool
    /// keeps no origin.
    #[test]
    fn retired_http2_connections_leave_no_origin_behind() {
        // The servers run on a runtime that outlives the others.
        let servers = runtime();
        let pool = pool(HttpVersion::Http2);
        for _ in 0..8 {
            let (addr, _) = servers.block_on(spawn_counted(HttpVersion::Http2));
            let short = runtime();
            short.block_on(async {
                assert!(hop(&pool, addr).await.setup.is_some());
            });
            drop(short);
        }
        assert_eq!(pool.origins(), 0);
    }

    /// Under `http1`, a hop waits on a connect of its own, whose lookup
    /// waits, and the origin doesn't hold that connect. The connection a
    /// second hop returns goes to it, which leaves the origin with nothing,
    /// so the origin is dropped then. The first hop then goes on that
    /// connection.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_connection_given_to_the_last_waiter_leaves_no_origin_behind() {
        let (addr, _) = spawn_counted(HttpVersion::Http1).await;
        let (connector, go, lookups) = held(HttpVersion::Http1, addr, Some(addr));
        let pool = new_pool(connector, HttpVersion::Http1);
        let mut waiting = Box::pin(try_hop(&pool, HELD, far_off()));
        assert!(poll_once(&mut waiting).await.is_pending());
        tokio::time::timeout(Duration::from_secs(5), async {
            while lookups.load(Ordering::SeqCst) == 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the first hop's connect looked the host up");

        let (outcome, handed) = try_hop(&pool, HELD, far_off()).await;
        assert_eq!(outcome, Ok(()));
        let returned = handed.expect("the request was handed to a connection");
        assert!(returned.setup.is_some(), "from the second hop's connect");
        assert_eq!(pool.origins(), 0, "the waiter took the returned connection");

        let (outcome, handed) = tokio::time::timeout(Duration::from_secs(5), waiting)
            .await
            .expect("the first hop got the returned connection");
        assert_eq!(outcome, Ok(()));
        let handed = handed.expect("the request was handed to a connection");
        assert_eq!(handed.info.id, returned.info.id);
        drop(go);
    }

    /// A checkout that takes an origin's last idle HTTP/1.1 connection
    /// leaves the origin with nothing, so the origin is dropped then. The
    /// connection's return makes it again.
    #[tokio::test(flavor = "multi_thread")]
    async fn taking_the_last_idle_connection_leaves_no_origin_behind() {
        let (addr, _) = spawn_counted(HttpVersion::Http1).await;
        let pool = pool(HttpVersion::Http1);
        hop(&pool, addr).await;
        assert_eq!(pool.origins(), 1, "the connection is idle");

        let uri: Uri = format!("http://{addr}/").parse().unwrap();
        let key = crate::client::origin(&uri).unwrap();
        let Next::Idle(conn) = pool.take_or_wait(&key) else {
            panic!("the checkout didn't take the idle connection");
        };
        assert_eq!(pool.origins(), 0);
        pool.put(key, conn);
        assert_eq!(pool.origins(), 1);
    }

    /// Ruling R122. A pool's idle times are on std's clock, which every
    /// runtime shares, not on tokio's, which a test can pause on one runtime
    /// and move on its own. A connection made and returned on one runtime is
    /// reused at once from another whose paused clock is twice the idle limit
    /// ahead, under HTTP/1.1 and under HTTP/2.
    #[test]
    fn a_runtime_whose_clock_is_ahead_reuses_an_idle_connection() {
        for version in [HttpVersion::Http1, HttpVersion::Http2] {
            let running = runtime();
            let ahead = Builder::new_current_thread()
                .enable_all()
                .start_paused(true)
                .build()
                .unwrap();
            ahead.block_on(tokio::time::advance(2 * IDLE_TIMEOUT));
            let (addr, _) = running.block_on(spawn_counted(version));
            let pool = pool(version);
            let first = running.block_on(hop(&pool, addr));
            // Frozen, so a connect the hop wrongly starts finishes, and the
            // test fails on the connection, not on the connect's limit.
            let again = ahead.block_on(async {
                let _frozen = crate::clock::Frozen::new();
                hop(&pool, addr).await
            });
            assert_eq!(again.info.id, first.info.id, "{version:?}");
        }
    }

    /// Ruling R122, the other way round. A connection made and returned on a
    /// runtime whose paused clock is twice the idle limit ahead is idle from
    /// std's now, so a sweep at std's now plus the idle limit closes it,
    /// under HTTP/1.1 and under HTTP/2.
    #[test]
    fn a_connection_returned_on_a_runtime_whose_clock_is_ahead_still_ages() {
        for version in [HttpVersion::Http1, HttpVersion::Http2] {
            let running = runtime();
            let ahead = Builder::new_current_thread()
                .enable_all()
                .start_paused(true)
                .build()
                .unwrap();
            ahead.block_on(tokio::time::advance(2 * IDLE_TIMEOUT));
            let (addr, _) = running.block_on(spawn_counted(version));
            let pool = pool(version);
            // Frozen, so the connect's I/O with the server on `running`
            // finishes before the connect's limit.
            ahead.block_on(async {
                let _frozen = crate::clock::Frozen::new();
                hop(&pool, addr).await
            });
            assert_eq!(pool.origins(), 1, "{version:?}");
            pool.sweep(Instant::now() + IDLE_TIMEOUT + Duration::from_millis(1));
            assert_eq!(pool.origins(), 0, "{version:?}");
        }
    }

    /// Ruling R123. The pool's sweep sleeps on the timer of the runtime that
    /// stored its first idle connection, and sweeps at std's now, not at
    /// that runtime's. Here that runtime's paused clock is twice the idle
    /// limit ahead, so a sweep at its now would find even a connection just
    /// returned idle past the limit: without that head start, the test
    /// would pass with the sweep on tokio's clock. The first connection's
    /// idle time is set back by the limit, as no test can wait 90 s, and the
    /// second is returned just before the clock moves to the sweep's first
    /// tick. The tick closes the first and keeps the second.
    #[tokio::test(start_paused = true)]
    async fn a_timed_sweep_on_a_runtime_whose_clock_is_ahead_keeps_a_fresh_connection() {
        let _frozen = crate::clock::Frozen::new();
        tokio::time::advance(2 * IDLE_TIMEOUT).await;
        let (old, _) = spawn_counted(HttpVersion::Http1).await;
        let (fresh, _) = spawn_counted(HttpVersion::Http1).await;
        let pool = pool(HttpVersion::Http1);
        // Storing it starts the sweep, whose first tick is one limit away.
        hop(&pool, old).await;
        for origin in pool.lock().origins.values_mut() {
            for idle in &mut origin.idle {
                idle.since = idle
                    .since
                    .checked_sub(IDLE_TIMEOUT)
                    .expect("the system has been up longer than the idle limit");
            }
        }
        hop(&pool, fresh).await;
        assert_eq!(pool.origins(), 2);
        tokio::time::advance(IDLE_TIMEOUT).await;
        for _ in 0..1000 {
            if pool.origins() < 2 {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert_eq!(
            pool.origins(),
            1,
            "the tick keeps only the fresh connection"
        );
    }

    /// Ruling R119. A hop that stops waiting leaves by its wait ID, and a
    /// connection returned goes to the longest-waiting hop left: of three
    /// hops queued in turn, the first is forgotten while its taker is still
    /// there, so it would take the connection if it were still queued, and
    /// is let go; the second gets the connection, and the third still waits.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_returned_connection_goes_to_the_longest_waiting_hop_left() {
        let (addr, _) = spawn_counted(HttpVersion::Http1).await;
        let pool = pool(HttpVersion::Http1);
        let uri: Uri = format!("http://{addr}/").parse().unwrap();
        let key = crate::client::origin(&uri).unwrap();
        let mut waits: Vec<_> = (0..3)
            .map(|_| match pool.take_or_wait(&key) {
                Next::Wait(id, taker) => (id, taker),
                _ => panic!("the origin has no connection"),
            })
            .collect();
        let (first, mut forgotten) = waits.remove(0);
        pool.forget(&key, first);
        let let_go = poll_once(&mut forgotten).await;
        assert!(matches!(let_go, Poll::Ready(None)), "the first is let go");

        pool.put(key.clone(), returned(HttpVersion::Http1, addr).await);
        let given = poll_once(&mut waits[0].1).await;
        assert!(
            matches!(given, Poll::Ready(Some(Ok(super::Lent::H1(_))))),
            "the second hop gets the connection"
        );
        assert!(
            poll_once(&mut waits[1].1).await.is_pending(),
            "the third waits"
        );
        assert_eq!(pool.origins(), 1, "the third is still queued");
    }

    /// Codex's case, set up: under `version`, a hop to [`HELD`] waits on a
    /// connect of its own, whose lookup waits for the giver, and takes a
    /// connection another hop returns instead, which is reused for it, as
    /// it would be when that connection turned the request down unsent and
    /// sent the hop on. The connector's later lookups never end, and the
    /// returned connection is to `addr`. Gives the pool, the origin, the
    /// hop's owner ID, the giver, and the count of lookups.
    async fn sent_on(
        version: HttpVersion,
        addr: SocketAddr,
    ) -> (Pool, super::Key, Option<u64>, Giver<()>, Arc<AtomicUsize>) {
        let (connector, go, lookups) = held(version, addr, None);
        let pool = new_pool(connector, version);
        let uri: Uri = HELD.parse().unwrap();
        let key = crate::client::origin(&uri).unwrap();
        let mut owner = None;

        let mut first = Box::pin(pool.checkout(&key, &uri, &mut owner));
        assert!(poll_once(&mut first).await.is_pending(), "{version:?}");
        looked_up(&lookups, 1).await;
        pool.put(key.clone(), returned(version, addr).await);
        let (_, fresh) = first.await.unwrap();
        assert!(!fresh, "{version:?}: the returned connection is reused");
        assert!(owner.is_some(), "{version:?}: the hop waited");
        (pool, key, owner, go, lookups)
    }

    /// An HTTP/1.1 connection to `addr`, made outside any pool, as if by a
    /// connect no hop of the pool it is put in started.
    async fn returned(version: HttpVersion, addr: SocketAddr) -> super::H1Conn {
        let plain = Connector::new(
            client_config(Verification::Roots(RootCertStore::empty()), version),
            version,
            Duration::from_secs(30),
        );
        let conn = plain
            .connect_to(format!("http://{addr}/").parse().unwrap())
            .await
            .unwrap();
        super::open_h1(conn, u64::MAX).await.unwrap()
    }

    /// A connector for `version` whose first `gates` lookups each give
    /// `addr` once the test gives to their giver, in the order they come,
    /// and whose later ones fail at once, with the count of lookups. Its
    /// limit is far off.
    fn gated(
        version: HttpVersion,
        addr: SocketAddr,
        gates: usize,
    ) -> (Connector, Vec<Giver<()>>, Arc<AtomicUsize>) {
        let (givers, mut waits): (Vec<_>, Vec<_>) = (0..gates).map(|_| handoff::<()>()).unzip();
        waits.reverse();
        let waits = Mutex::new(waits);
        let calls = Arc::new(AtomicUsize::new(0));
        let counted = calls.clone();
        let resolver: Resolver = Arc::new(move |_, _| {
            // Claimed before it is counted, so a lookup the test sees
            // counted has its gate, or none.
            let wait = waits.lock().unwrap().pop();
            counted.fetch_add(1, Ordering::SeqCst);
            Box::pin(async move {
                match wait {
                    Some(wait) => {
                        wait.await;
                        Ok(vec![addr])
                    }
                    None => Err(std::io::Error::other("no such host")),
                }
            })
        });
        let tls = client_config(Verification::Roots(RootCertStore::empty()), version);
        let connector = Connector::with_resolver(tls, version, Duration::from_secs(30), resolver);
        (connector, givers, calls)
    }

    /// Codex's case. A hop waits on a first connect, whose task runs on a
    /// runtime of its own, takes a connection another hop returns instead,
    /// and is sent on from it, so it waits again, on a second connect. The
    /// first runtime then shuts down, which drops the first connect's task,
    /// and that lets go the first wait, which has ended. The second wait
    /// stays: its origin keeps it, and the hop starts no third connect,
    /// whose lookup would fail. Once the second connect ends, the hop takes
    /// its connection, as fresh.
    #[test]
    fn a_first_connect_let_go_leaves_the_second_wait() {
        let main = runtime();
        let (addr, _) = main.block_on(spawn_counted(HttpVersion::Http1));
        let (connector, mut gates, lookups) = gated(HttpVersion::Http1, addr, 2);
        let pool = new_pool(connector, HttpVersion::Http1);
        let uri: Uri = HELD.parse().unwrap();
        let key = crate::client::origin(&uri).unwrap();
        let mut owner = None;

        let mut first = Box::pin(pool.checkout(&key, &uri, &mut owner));
        let doomed = runtime();
        doomed.block_on(async {
            assert!(poll_once(&mut first).await.is_pending());
            looked_up(&lookups, 1).await;
        });
        pool.put(
            key.clone(),
            main.block_on(returned(HttpVersion::Http1, addr)),
        );
        let (_, fresh) = main.block_on(first).unwrap();
        assert!(!fresh, "the returned connection is reused");
        let mut again = Box::pin(pool.checkout(&key, &uri, &mut owner));
        main.block_on(async {
            assert!(poll_once(&mut again).await.is_pending());
            looked_up(&lookups, 2).await;
        });

        drop(doomed);
        assert_eq!(pool.origins(), 1, "the second wait is still queued");
        let second = gates.remove(1);
        assert!(second.give(()).is_ok(), "the second lookup waits");
        let (_, fresh) = main
            .block_on(async { tokio::time::timeout(Duration::from_secs(5), again).await })
            .expect("the second connect reached the hop")
            .unwrap();
        assert!(fresh, "the hop started the second connect");
        assert_eq!(lookups.load(Ordering::SeqCst), 2, "no third connect");
        drop(gates);
    }

    /// Waits until `lookups` reaches `count`.
    async fn looked_up(lookups: &AtomicUsize, count: usize) {
        tokio::time::timeout(Duration::from_secs(5), async {
            while lookups.load(Ordering::SeqCst) < count {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the connect looked the host up");
    }

    /// Codex's case over HTTP/1.1, under `http1` and plaintext `auto`. A hop
    /// sent on from a reused connection (see [`sent_on`]) still owns the
    /// connect it started first, and takes that connect's connection as
    /// fresh, so if it too turned the request down, the hop would fail in
    /// `connect`, not connect again. That holds when the connect ends while
    /// the hop waits again, on a second connect whose lookup never ends, and
    /// when it ends before the hop checks out again, so that the hop takes
    /// its connection from the idle list.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_hop_sent_on_still_owns_its_http1_connect() {
        for version in [HttpVersion::Http1, HttpVersion::Auto] {
            for waits in [true, false] {
                let (addr, _) = spawn_counted(HttpVersion::Http1).await;
                let (pool, key, mut owner, go, lookups) = sent_on(version, addr).await;
                let uri: Uri = HELD.parse().unwrap();
                let fresh = if waits {
                    let mut again = Box::pin(pool.checkout(&key, &uri, &mut owner));
                    assert!(poll_once(&mut again).await.is_pending(), "{version:?}");
                    looked_up(&lookups, 2).await;
                    assert!(go.give(()).is_ok(), "{version:?}: the first lookup waits");
                    let checked = tokio::time::timeout(Duration::from_secs(5), again).await;
                    checked
                        .expect("the first connect reached the hop")
                        .unwrap()
                        .1
                } else {
                    assert!(go.give(()).is_ok(), "{version:?}: the first lookup waits");
                    tokio::time::timeout(Duration::from_secs(5), async {
                        while pool.origins() == 0 {
                            tokio::task::yield_now().await;
                        }
                    })
                    .await
                    .expect("the first connect's connection went idle");
                    let (_, fresh) = pool.checkout(&key, &uri, &mut owner).await.unwrap();
                    assert_eq!(
                        lookups.load(Ordering::SeqCst),
                        1,
                        "{version:?}: no new connect"
                    );
                    fresh
                };
                assert!(fresh, "{version:?}, waits {waits}: the hop started it");
            }
        }
    }

    /// Codex's case over HTTP/2, under `auto`. A hop sent on from a reused
    /// connection (see [`sent_on`]) still owns the connect it started first,
    /// here one that makes an HTTP/2 connection, with prior knowledge so no
    /// TLS is needed. The hop takes a place at its gate as fresh, whether
    /// the connection reaches the pool while the hop waits again, on a
    /// second connect whose lookup never ends, or before it checks out
    /// again, so that the hop finds it as its origin's connection.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_hop_sent_on_still_owns_its_http2_connect() {
        for waits in [true, false] {
            let (addr, _) = spawn_counted(HttpVersion::Http1).await;
            let (h2_addr, _) = spawn_counted(HttpVersion::Http2).await;
            let (pool, key, mut owner, _go, lookups) = sent_on(HttpVersion::Auto, addr).await;
            let uri: Uri = HELD.parse().unwrap();
            let id = owner.unwrap();
            let prior = Connector::new(
                client_config(
                    Verification::Roots(RootCertStore::empty()),
                    HttpVersion::Http2,
                ),
                HttpVersion::Http2,
                Duration::from_secs(30),
            );
            let conn = prior
                .connect_to(format!("http://{h2_addr}/").parse().unwrap())
                .await
                .unwrap();
            // Spoken to with prior knowledge, as under `http2`.
            let weak = Arc::downgrade(&pool.shared);
            let made = super::open_h2(&weak, &key, conn, Some(id)).await.unwrap();
            let fresh = if waits {
                let mut again = Box::pin(pool.checkout(&key, &uri, &mut owner));
                assert!(poll_once(&mut again).await.is_pending());
                looked_up(&lookups, 2).await;
                // As the hop's first connect gives it when it ends.
                pool.deliver(key.clone(), id, Ok(super::Made::H2(made)));
                let checked = tokio::time::timeout(Duration::from_secs(5), again).await;
                checked.expect("the connection reached the hop").unwrap().1
            } else {
                pool.deliver(key.clone(), id, Ok(super::Made::H2(made)));
                let (_, fresh) = pool.checkout(&key, &uri, &mut owner).await.unwrap();
                assert_eq!(lookups.load(Ordering::SeqCst), 1, "no new connect");
                fresh
            };
            assert!(fresh, "waits {waits}: the hop started it");
        }
    }

    /// What [`spawn_early_answerer`]'s server read and served.
    struct EarlyAnswerer {
        addr: SocketAddr,
        /// Lets the server read the rest of the first request's body.
        resume: Giver<()>,
        /// The first request's body bytes the server read, once it read
        /// them all.
        read: crate::client::handoff::Taker<u64>,
    }

    /// Serves one plaintext HTTP/1.1 connection. It reads the first
    /// request's head and answers `200` with an empty body at once, before
    /// reading the body, then reads nothing more until `resume`. Then it
    /// reads the rest of the declared body, and serves each later request
    /// on the connection the same way, reading its body first. Its receive
    /// buffer is small, so a large upload stalls while it doesn't read.
    async fn spawn_early_answerer() -> EarlyAnswerer {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let socket = tokio::net::TcpSocket::new_v4().unwrap();
        socket.set_recv_buffer_size(64 * 1024).unwrap();
        socket.bind((Ipv4Addr::LOCALHOST, 0).into()).unwrap();
        let listener = socket.listen(16).unwrap();
        let addr = listener.local_addr().unwrap();
        let (resume, resumed) = handoff::<()>();
        let (read_tx, read) = handoff::<u64>();
        tokio::spawn(async move {
            let Ok((mut stream, _)) = listener.accept().await else {
                return;
            };
            const ANSWER: &[u8] = b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\n\r\n";
            let mut buf = vec![0; 64 * 1024];
            let mut seen = Vec::new();
            // Taken by the first request.
            let (mut resumed, mut read_tx) = (Some(resumed), Some(read_tx));
            loop {
                // The head, and any body bytes after it.
                let end = loop {
                    if let Some(end) = seen.windows(4).position(|w| w == b"\r\n\r\n") {
                        break end + 4;
                    }
                    match stream.read(&mut buf).await {
                        Ok(0) | Err(_) => return,
                        Ok(got) => seen.extend_from_slice(&buf[..got]),
                    }
                };
                let head = String::from_utf8_lossy(&seen[..end]).to_lowercase();
                let declared: u64 = head
                    .lines()
                    .find_map(|line| line.strip_prefix("content-length:"))
                    .map_or(0, |value| value.trim().parse().unwrap());
                let mut body = (seen.len() - end) as u64;
                seen.clear();
                if let Some(resumed) = resumed.take()
                    && (stream.write_all(ANSWER).await.is_err() || resumed.await.is_none())
                {
                    return;
                }
                while body < declared {
                    match stream.read(&mut buf).await {
                        Ok(0) | Err(_) => return,
                        Ok(got) => body += got as u64,
                    }
                }
                if let Some(read_tx) = read_tx.take() {
                    if read_tx.give(body).is_err() {
                        return;
                    }
                    continue;
                }
                if stream.write_all(ANSWER).await.is_err() {
                    return;
                }
            }
        });
        EarlyAnswerer { addr, resume, read }
    }

    /// Codex's case. A server answers a 32 MiB upload at once, before it
    /// reads the body, so the hop ends while its connection is still
    /// writing, and the connection goes back to the pool only once hyper is
    /// ready. The server then reads the whole body. hyper finishes the
    /// write in a flush that nothing polls it again after, so the connection
    /// would not go back until something woke its task. The next hop, which
    /// waits from before the server reads on, on a connect of its own whose
    /// lookup never ends, takes it once the write is done.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_connection_goes_back_once_an_early_answered_upload_ends() {
        let server = spawn_early_answerer().await;
        let (connector, go, lookups) = held(HttpVersion::Http1, server.addr, None);
        assert!(go.give(()).is_ok(), "the first lookup waits");
        let pool = new_pool(connector, HttpVersion::Http1);

        const UPLOAD: usize = 32 << 20;
        let marker = StageMarker::new();
        marker.set(FailureStage::Connect);
        let sent = Arc::default();
        let mut handed = None;
        let request = Request::post(HELD)
            .body(Bytes::from(vec![0; UPLOAD]))
            .unwrap();
        let hop = Hop {
            marker: &marker,
            sent: &sent,
            handed: &mut handed,
            deadline: far_off(),
        };
        let response = pool.send(request, hop).await.expect("the early answer");
        let mut body = response.into_body();
        while let Some(frame) = http_body_util::BodyExt::frame(&mut body).await {
            frame.expect("the body arrives whole");
        }
        let first = handed.expect("the request was handed to a connection");
        assert!(
            first.info.write_waiting(),
            "the upload still waits when the answer ends"
        );

        // The next hop waits, behind the write, on a connect of its own
        // whose lookup never ends.
        let mut next = Box::pin(try_hop(&pool, HELD, far_off()));
        assert!(poll_once(&mut next).await.is_pending());
        looked_up(&lookups, 2).await;

        assert!(server.resume.give(()).is_ok(), "the server waits");
        let read = tokio::time::timeout(Duration::from_secs(10), server.read)
            .await
            .expect("the server read the whole upload");
        assert_eq!(read, Some(UPLOAD as u64));

        let (outcome, next) = tokio::time::timeout(Duration::from_secs(5), next)
            .await
            .expect("the next hop got the connection back");
        assert_eq!(outcome, Ok(()));
        assert_eq!(next.expect("handed").info.id, first.info.id);
    }
}
