//! Host lookups on the system's resolver, for the connector.
//!
//! The system's resolver is a blocking call that nothing can cancel, so each
//! lookup runs on tokio's blocking pool until the resolver returns, whether
//! or not a connect still waits for it. A connect that runs out of time
//! stops waiting on schedule, but its lookup goes on. Two bounds keep that
//! work from piling up:
//!
//! - A connect to a host whose lookup still runs waits for that lookup and
//!   starts no other, so a host has at most one lookup running, however
//!   often the connects to it time out.
//! - At most [`MAX_LOOKUPS`] hosts are looked up at once for one connector
//!   and the copies made from it: one shared pool's, or, when each user has
//!   a pool of its own, all of those pools' together. Past that, a connect
//!   fails at once as `dns`.
//!
//! A lookup's result goes to the connects waiting for it when it ends, and
//! nothing keeps it: the next connect to that host starts a new lookup.
//!
//! What remains: dropping a runtime waits for its blocking pool, so it waits
//! for the lookups still running there. They run side by side, so it waits
//! until the slowest returns, which the system's resolver bounds by its own
//! timeouts (on Linux, `timeout` and `attempts` in `resolv.conf`), not the
//! connect's limit.

use std::collections::HashMap;
use std::fmt;
use std::future::Future;
use std::io;
use std::net::{SocketAddr, ToSocketAddrs};
use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::task::{Context, Poll, Waker};

use crate::connector::Resolver;

/// How many hosts one connector and its copies look up at once, at most.
pub(crate) const MAX_LOOKUPS: usize = 64;

/// Looks up a host's addresses, blocking, with port 0. A seam, so a test can
/// hold a lookup.
pub(crate) type Blocking = Arc<dyn Fn(&str) -> io::Result<Vec<SocketAddr>> + Send + Sync>;

/// The system's resolver, with lookups of its own, bounded as the module
/// says.
pub(crate) fn system() -> Resolver {
    resolver(Arc::new(|host| Ok((host, 0).to_socket_addrs()?.collect()))).0
}

/// A resolver whose lookups run `resolve` on the blocking pool, and the
/// lookups it runs. The port asked for is set on each address found.
pub(crate) fn resolver(resolve: Blocking) -> (Resolver, Arc<Lookups>) {
    let lookups = Arc::new(Lookups {
        resolve,
        running: Mutex::default(),
    });
    let shared = lookups.clone();
    let resolver: Resolver = Arc::new(move |host, port| {
        let lookups = shared.clone();
        Box::pin(async move {
            let lookup = lookups.join(host)?;
            let found = Wait { lookup, id: None }
                .await
                .ok_or_else(|| io::Error::other("the lookup failed"))?;
            Ok(found
                .iter()
                .map(|&addr| {
                    let mut addr = addr;
                    addr.set_port(port);
                    addr
                })
                .collect())
        })
    });
    (resolver, lookups)
}

/// The error of a lookup refused because [`MAX_LOOKUPS`] hosts were being
/// looked up.
pub(crate) fn full() -> io::Error {
    io::Error::other(Full)
}

/// Whether `error` is [`full`]'s.
pub(crate) fn is_full(error: &io::Error) -> bool {
    error.get_ref().is_some_and(|inner| inner.is::<Full>())
}

#[derive(Debug)]
struct Full;

impl fmt::Display for Full {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("too many lookups running")
    }
}

impl std::error::Error for Full {}

/// The lookups one resolver runs, by host.
pub(crate) struct Lookups {
    resolve: Blocking,
    running: Mutex<HashMap<String, Arc<Lookup>>>,
}

impl Lookups {
    /// `host`'s running lookup, or a new one started on the blocking pool.
    /// It fails with [`full`] if [`MAX_LOOKUPS`] hosts are being looked up.
    fn join(self: &Arc<Self>, host: String) -> io::Result<Arc<Lookup>> {
        let mut running = lock(&self.running);
        if let Some(lookup) = running.get(&host) {
            return Ok(lookup.clone());
        }
        if running.len() >= MAX_LOOKUPS {
            return Err(full());
        }
        let lookup = Arc::new(Lookup::default());
        running.insert(host.clone(), lookup.clone());
        // Unlocked first: `Ending` locks it when it drops, which can happen
        // inside `spawn_blocking`.
        drop(running);
        let mut ending = Ending {
            lookups: self.clone(),
            host,
            lookup: lookup.clone(),
            found: None,
        };
        // The task runs on without its handle. If the pool never runs it, as
        // when its runtime is shutting down, the task drops with `ending`
        // in it, which ends the lookup as failed.
        drop(tokio::task::spawn_blocking(move || ending.run()));
        Ok(lookup)
    }

    /// How many hosts are being looked up.
    #[cfg(test)]
    fn running(&self) -> usize {
        lock(&self.running).len()
    }

    /// How many connects wait for `host`'s running lookup.
    #[cfg(test)]
    fn waiting(&self, host: &str) -> usize {
        lock(&self.running)
            .get(host)
            .map_or(0, |lookup| match &*lock(&lookup.state) {
                State::Running { waiting, .. } => waiting.len(),
                State::Ended(_) => 0,
            })
    }
}

/// Ends its lookup when it drops: with what the blocking call found, or as
/// failed if the call failed, panicked or never ran. It takes the lookup out
/// of the running ones first, so a connect from then on starts a new one.
struct Ending {
    lookups: Arc<Lookups>,
    host: String,
    lookup: Arc<Lookup>,
    found: Option<Vec<SocketAddr>>,
}

impl Ending {
    /// Runs the blocking call. The lookup ends with what it found once
    /// `self` drops.
    fn run(&mut self) {
        self.found = (self.lookups.resolve)(&self.host).ok();
    }
}

impl Drop for Ending {
    fn drop(&mut self) {
        lock(&self.lookups.running).remove(&self.host);
        self.lookup.end(self.found.take().map(Arc::from));
    }
}

/// One host's lookup, shared by the connects that wait for it.
#[derive(Default)]
struct Lookup {
    state: Mutex<State>,
}

enum State {
    /// Running, with the wakers of the connects waiting, by wait ID.
    Running {
        waiting: HashMap<u64, Waker>,
        next: u64,
    },
    /// Ended, with the addresses found, or `None` if it failed.
    Ended(Option<Arc<[SocketAddr]>>),
}

impl Default for State {
    fn default() -> Self {
        Self::Running {
            waiting: HashMap::new(),
            next: 0,
        }
    }
}

impl Lookup {
    /// Ends the lookup with `found` and wakes every connect waiting.
    fn end(&self, found: Option<Arc<[SocketAddr]>>) {
        let waiting = match std::mem::replace(&mut *lock(&self.state), State::Ended(found)) {
            State::Running { waiting, .. } => waiting,
            State::Ended(_) => HashMap::new(),
        };
        waiting.into_values().for_each(Waker::wake);
    }
}

/// A connect's wait for a lookup. It gives what the lookup found, or `None`
/// if it failed. Dropping it takes its waker out.
struct Wait {
    lookup: Arc<Lookup>,
    id: Option<u64>,
}

impl Future for Wait {
    type Output = Option<Arc<[SocketAddr]>>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        let mut state = lock(&this.lookup.state);
        match &mut *state {
            State::Ended(found) => Poll::Ready(found.clone()),
            State::Running { waiting, next } => {
                let id = *this.id.get_or_insert_with(|| {
                    let id = *next;
                    *next += 1;
                    id
                });
                waiting.insert(id, cx.waker().clone());
                Poll::Pending
            }
        }
    }
}

impl Drop for Wait {
    fn drop(&mut self) {
        if let Some(id) = self.id
            && let State::Running { waiting, .. } = &mut *lock(&self.lookup.state)
        {
            waiting.remove(&id);
        }
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;
    use std::net::Ipv4Addr;
    use std::sync::Condvar;
    use std::task::Waker as TaskWaker;
    use std::time::{Duration, Instant};

    use rustls::RootCertStore;
    use tokio::net::TcpListener;
    use vush_core::plan::HttpVersion;
    use vush_core::protocol::FailureKind;

    use super::*;
    use crate::clock::Frozen;
    use crate::connector::Connector;
    use crate::text;
    use crate::tls::{Verification, client_config};

    /// How long a held lookup waits, in real time, before it returns anyway.
    const HOLD: Duration = Duration::from_secs(60);

    #[derive(Default)]
    struct Held {
        started: Vec<String>,
        released: HashSet<String>,
        all: bool,
    }

    /// Blocking lookups the test holds. Each records its host, then waits
    /// until the test releases that host or every host, or [`HOLD`] passes,
    /// and gives 127.0.0.1. Dropping the gate releases every host, so a
    /// test that fails leaves no lookup for its runtime to wait on.
    #[derive(Clone, Default)]
    struct Gate(Arc<(Mutex<Held>, Condvar)>);

    impl Gate {
        fn blocking(&self) -> Blocking {
            let gate = self.clone();
            Arc::new(move |host| {
                let (held, changed) = &*gate.0;
                let mut held = lock(held);
                held.started.push(host.to_owned());
                changed.notify_all();
                let end = Instant::now() + HOLD;
                while !(held.all || held.released.contains(host)) {
                    let left = end.saturating_duration_since(Instant::now());
                    if left.is_zero() {
                        break;
                    }
                    held = changed
                        .wait_timeout(held, left)
                        .unwrap_or_else(PoisonError::into_inner)
                        .0;
                }
                Ok(vec![SocketAddr::from((Ipv4Addr::LOCALHOST, 0))])
            })
        }

        fn release(&self, host: &str) {
            let (held, changed) = &*self.0;
            lock(held).released.insert(host.to_owned());
            changed.notify_all();
        }

        /// The hosts whose blocking calls have started, in order.
        fn started(&self) -> Vec<String> {
            lock(&self.0.0).started.clone()
        }

        /// Waits until `count` blocking calls have started.
        fn wait_started(&self, count: usize) {
            let (held, changed) = &*self.0;
            let held = changed
                .wait_timeout_while(lock(held), HOLD, |held| held.started.len() < count)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
            assert!(held.started.len() >= count, "the lookups never started");
        }
    }

    impl Drop for Gate {
        fn drop(&mut self) {
            let (held, changed) = &*self.0;
            lock(held).all = true;
            changed.notify_all();
        }
    }

    /// Polls `future` once.
    fn poll_once<F: Future + Unpin>(future: &mut F) -> Poll<F::Output> {
        Pin::new(future).poll(&mut Context::from_waker(TaskWaker::noop()))
    }

    /// A connect that stops waiting leaves its lookup running, and the next
    /// connect to that host waits for it rather than starting another.
    #[tokio::test]
    async fn a_host_has_one_lookup_however_often_its_connects_stop_waiting() {
        let gate = Gate::default();
        let (resolver, lookups) = resolver(gate.blocking());
        let mut first = resolver("held.test".to_owned(), 80);
        assert!(poll_once(&mut first).is_pending());
        gate.wait_started(1);
        drop(first);
        assert_eq!(lookups.running(), 1, "the lookup goes on");
        assert_eq!(lookups.waiting("held.test"), 0, "its wait left");
        let mut second = resolver("held.test".to_owned(), 443);
        assert!(poll_once(&mut second).is_pending());
        assert_eq!(lookups.waiting("held.test"), 1);
        gate.release("held.test");
        let found = second.await.unwrap();
        assert_eq!(found, [SocketAddr::from((Ipv4Addr::LOCALHOST, 443))]);
        assert_eq!(gate.started(), ["held.test"]);
        assert_eq!(lookups.running(), 0);
    }

    /// Past the limit, a new host fails at once, a host already being looked
    /// up is still waited for, and once a lookup ends a new host starts.
    #[tokio::test]
    async fn past_the_limit_a_new_host_fails_at_once_until_a_lookup_ends() {
        let gate = Gate::default();
        let (resolver, lookups) = resolver(gate.blocking());
        let mut first = resolver("host-0.test".to_owned(), 80);
        assert!(poll_once(&mut first).is_pending());
        for n in 1..MAX_LOOKUPS {
            let mut asked = resolver(format!("host-{n}.test"), 80);
            assert!(poll_once(&mut asked).is_pending());
        }
        assert_eq!(lookups.running(), MAX_LOOKUPS);
        let mut refused = resolver("one-more.test".to_owned(), 80);
        match poll_once(&mut refused) {
            Poll::Ready(Err(error)) => assert!(is_full(&error), "{error}"),
            _ => panic!("a new host past the limit fails at once"),
        }
        let mut joined = resolver("host-1.test".to_owned(), 80);
        assert!(poll_once(&mut joined).is_pending());
        assert_eq!(lookups.waiting("host-1.test"), 1);
        gate.release("host-0.test");
        first.await.unwrap();
        assert_eq!(lookups.running(), MAX_LOOKUPS - 1);
        let mut next = resolver("one-more.test".to_owned(), 80);
        assert!(poll_once(&mut next).is_pending());
        assert_eq!(lookups.running(), MAX_LOOKUPS);
    }

    /// A lookup the blocking pool never runs, because its runtime is shutting
    /// down, fails, and frees its host and its place.
    #[test]
    fn a_lookup_the_blocking_pool_never_runs_fails_and_frees_its_place() {
        let gate = Gate::default();
        let (resolver, lookups) = resolver(gate.blocking());
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let handle = runtime.handle().clone();
        runtime.shutdown_background();
        let _entered = handle.enter();
        let mut asked = resolver("never.test".to_owned(), 80);
        assert!(matches!(poll_once(&mut asked), Poll::Ready(Err(_))));
        assert_eq!(lookups.running(), 0);
        assert!(gate.started().is_empty());
    }

    /// The clock is frozen. A connect whose lookup outlives the connect's
    /// limit fails at the limit as a timeout. The next connect to that host
    /// waits for the same lookup, and connects once it ends.
    #[tokio::test(start_paused = true)]
    async fn a_lookup_that_outlives_its_connect_serves_the_next_connect() {
        let _frozen = Frozen::new();
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let gate = Gate::default();
        let (resolver, _lookups) = resolver(gate.blocking());
        let limit = Duration::from_millis(200);
        let tls = client_config(
            Verification::Roots(RootCertStore::empty()),
            HttpVersion::Http1,
        );
        let connector = Connector::with_resolver(tls, HttpVersion::Http1, limit, resolver);
        let url: http::Uri = format!("http://held.test:{port}/").parse().unwrap();
        let mut first = connector.connect_to(url.clone());
        assert!(poll_once(&mut first).is_pending());
        gate.wait_started(1);
        tokio::time::advance(limit).await;
        let error = first.await.err().expect("the connect runs out of time");
        assert_eq!(error.kind, FailureKind::Timeout);
        let mut second = connector.connect_to(url);
        assert!(poll_once(&mut second).is_pending());
        gate.release("held.test");
        let (connected, accepted) = tokio::join!(second, listener.accept());
        connected.expect("the second connect gets the lookup's address");
        accepted.unwrap();
        assert_eq!(gate.started(), ["held.test"]);
    }

    /// The system's resolver finds `localhost`, which the system answers
    /// itself, on a loopback address, with the port asked for on each.
    #[tokio::test]
    async fn the_system_resolver_finds_localhost() {
        let found = system()("localhost".to_owned(), 8080).await.unwrap();
        assert!(
            found.iter().any(|addr| addr.ip().is_loopback()),
            "{found:?}"
        );
        assert!(found.iter().all(|addr| addr.port() == 8080), "{found:?}");
    }

    /// A resolver that is full fails the connect as `dns`, with its own text.
    #[tokio::test]
    async fn a_full_resolver_fails_the_connect_as_dns() {
        let full: Resolver = Arc::new(|_, _| Box::pin(async { Err(full()) }));
        let tls = client_config(
            Verification::Roots(RootCertStore::empty()),
            HttpVersion::Http1,
        );
        let connector =
            Connector::with_resolver(tls, HttpVersion::Http1, Duration::from_secs(5), full);
        let error = connector
            .connect_to("http://full.test/".parse().unwrap())
            .await
            .err()
            .expect("the connect fails");
        assert_eq!(error.kind, FailureKind::Dns);
        assert_eq!(error.message, text::LOOKUPS_FULL);
    }
}
