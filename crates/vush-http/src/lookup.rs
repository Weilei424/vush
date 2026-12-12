//! Host lookups on the system's resolver, for the connector.
//!
//! The system's resolver is a blocking call that nothing can cancel, so each
//! lookup runs on tokio's blocking pool until the resolver returns, whether
//! or not a connect still waits for it. A connect that runs out of time
//! stops waiting on schedule, but its lookup goes on. Four bounds keep that
//! work from piling up:
//!
//! - A connect to a host whose lookup still runs waits for that lookup and
//!   starts no other, so a host has at most one lookup running, however
//!   often the connects to it time out.
//! - At most [`MAX_LOOKUPS`] hosts are looked up at once for one connector
//!   and the copies made from it: one shared pool's, or, when each user has
//!   a pool of its own, all of those pools' together. Past that, a connect
//!   fails at once as `dns`.
//! - A lookup still queued for the blocking pool, whose call hasn't started,
//!   ends when its last connect leaves, and frees its host's place then. Its
//!   call never runs. A lookup whose call has started keeps its place until
//!   the call returns.
//! - A lookup that ends while queued leaves its task in tokio's blocking
//!   queue until a thread takes it up and drops it. At most [`MAX_TASKS`]
//!   lookup tasks are on the blocking pool at once for one connector and its
//!   copies, running or queued, counting such tasks. Past that, a connect to a
//!   new host fails at once as `dns` too.
//!
//! A lookup's result goes to the connects waiting for it when it ends, and
//! nothing keeps it: the next connect to that host starts a new lookup.
//!
//! What remains: dropping a runtime waits for its blocking pool, so it waits
//! for the lookup calls still running there. They run side by side, so it
//! waits until the slowest returns, which the system's resolver bounds by its
//! own timeouts (on Linux, `timeout` and `attempts` in `resolv.conf`), not
//! the connect's limit.

use std::collections::HashMap;
use std::fmt;
use std::future::Future;
use std::io;
use std::net::{SocketAddr, ToSocketAddrs};
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::task::{Context, Poll, Waker};

use crate::connector::Resolver;

/// How many hosts one connector and its copies look up at once, at most.
pub(crate) const MAX_LOOKUPS: usize = 64;

/// How many lookup tasks one connector and its copies have on the blocking
/// pool at once, at most: running, or queued, including those of lookups
/// that ended while queued. A task counts from when its lookup is made until
/// its own last step, after it has ended the lookup, if it hadn't already
/// ended, and woken the connects waiting, or after a waker it called
/// panicked. What tokio does after that to finish the task isn't counted.
pub(crate) const MAX_TASKS: usize = 4 * MAX_LOOKUPS;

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
        tasks: AtomicUsize::new(0),
    });
    let shared = lookups.clone();
    let resolver: Resolver = Arc::new(move |host, port| {
        let lookups = shared.clone();
        Box::pin(async move {
            let found = lookups
                .join(host)?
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

/// The lookups one resolver runs, by host. Each lookup here hasn't ended.
///
/// Locks are taken in one order: this map's, then a lookup's.
pub(crate) struct Lookups {
    resolve: Blocking,
    running: Mutex<HashMap<String, Arc<Lookup>>>,
    /// The lookup tasks on the blocking pool, as [`MAX_TASKS`] counts them.
    /// It rises only under the map's lock.
    tasks: AtomicUsize,
}

impl Lookups {
    /// A wait for `host`'s running lookup, or for a new one queued for the
    /// blocking pool. The wait counts as a connect waiting from here, before
    /// its first poll. It fails with [`full`] if [`MAX_LOOKUPS`] hosts are
    /// being looked up, or if a new lookup would make more than
    /// [`MAX_TASKS`] tasks.
    fn join(self: &Arc<Self>, host: String) -> io::Result<Wait> {
        let mut running = lock(&self.running);
        let (lookup, new) = match running.get(&host) {
            Some(lookup) => (lookup.clone(), false),
            None if running.len() >= MAX_LOOKUPS
                || self.tasks.load(Ordering::SeqCst) >= MAX_TASKS =>
            {
                return Err(full());
            }
            None => {
                let lookup = Arc::new(Lookup::default());
                running.insert(host.clone(), lookup.clone());
                self.tasks.fetch_add(1, Ordering::SeqCst);
                (lookup, true)
            }
        };
        let id = lock(&lookup.state).add();
        // Unlocked first: `Ending` locks it when it drops, which can happen
        // inside `spawn_blocking`.
        drop(running);
        if new {
            let mut ending = Ending {
                lookups: self.clone(),
                host: host.clone(),
                lookup: lookup.clone(),
                found: None,
            };
            // The task runs on without its handle. If the pool never runs it,
            // as when its runtime is shutting down, the task drops with
            // `ending` in it, which ends the lookup as failed.
            drop(tokio::task::spawn_blocking(move || ending.run()));
        }
        Ok(Wait {
            lookups: self.clone(),
            host,
            lookup,
            id,
        })
    }

    /// Takes `host`'s entry out, if it is `lookup`'s: a newer lookup of the
    /// host may have taken the place of one that ended.
    fn remove(running: &mut HashMap<String, Arc<Lookup>>, host: &str, lookup: &Arc<Lookup>) {
        if running
            .get(host)
            .is_some_and(|entry| Arc::ptr_eq(entry, lookup))
        {
            running.remove(host);
        }
    }

    /// How many hosts are being looked up.
    #[cfg(test)]
    fn running(&self) -> usize {
        lock(&self.running).len()
    }

    /// How many lookup tasks are on the blocking pool.
    #[cfg(test)]
    fn tasks(&self) -> usize {
        self.tasks.load(Ordering::SeqCst)
    }

    /// How many connects wait for `host`'s running lookup.
    #[cfg(test)]
    fn waiting(&self, host: &str) -> usize {
        lock(&self.running)
            .get(host)
            .map_or(0, |lookup| match &*lock(&lookup.state) {
                State::Live { waiting, .. } => waiting.len(),
                State::Ended(_) => 0,
            })
    }
}

/// Runs a lookup's blocking call, and ends the lookup when it drops: with
/// what the call found, or as failed if the call failed, panicked or never
/// ran. It takes the lookup out of the running ones first, so a connect from
/// then on starts a new one. Last, once every connect waiting is woken, or a
/// waker it calls panics, its drop takes its task out of the count that
/// [`MAX_TASKS`] bounds.
struct Ending {
    lookups: Arc<Lookups>,
    host: String,
    lookup: Arc<Lookup>,
    found: Option<Vec<SocketAddr>>,
}

impl Ending {
    /// Runs the blocking call, unless the lookup already ended because every
    /// connect left while it was queued.
    fn run(&mut self) {
        match &mut *lock(&self.lookup.state) {
            State::Live { started, .. } => *started = true,
            State::Ended(_) => return,
        }
        self.found = (self.lookups.resolve)(&self.host).ok();
    }
}

impl Drop for Ending {
    fn drop(&mut self) {
        // Dropped last, whether the wakes return or one panics: the task
        // counts until it has woken every connect waiting.
        let _task = Task(&self.lookups.tasks);
        Lookups::remove(&mut lock(&self.lookups.running), &self.host, &self.lookup);
        self.lookup.end(self.found.take().map(Arc::from));
    }
}

/// A lookup task's place in the count that [`MAX_TASKS`] bounds. It takes the
/// task out when it drops, on a return or a panic alike.
struct Task<'a>(&'a AtomicUsize);

impl Drop for Task<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

/// One host's lookup, shared by the connects that wait for it.
#[derive(Default)]
struct Lookup {
    state: Mutex<State>,
}

enum State {
    /// Not ended. The connects waiting hold wait IDs here, each with its
    /// waker once polled. `started` says whether the blocking call has
    /// started.
    Live {
        waiting: HashMap<u64, Option<Waker>>,
        next: u64,
        started: bool,
    },
    /// Ended, with the addresses found, or `None` if it failed or every
    /// connect left before its call started.
    Ended(Option<Arc<[SocketAddr]>>),
}

impl Default for State {
    fn default() -> Self {
        Self::Live {
            waiting: HashMap::new(),
            next: 0,
            started: false,
        }
    }
}

impl State {
    /// A new wait ID, counted as a connect waiting, if the lookup hasn't
    /// ended.
    fn add(&mut self) -> Option<u64> {
        match self {
            Self::Live { waiting, next, .. } => {
                let id = *next;
                *next += 1;
                waiting.insert(id, None);
                Some(id)
            }
            Self::Ended(_) => None,
        }
    }
}

impl Lookup {
    /// Ends the lookup with `found`, unless it already ended, and wakes
    /// every connect waiting. If a waker panics, the panic goes on, and the
    /// connects not yet woken see the result only when they are polled again.
    fn end(&self, found: Option<Arc<[SocketAddr]>>) {
        let waiting = {
            let mut state = lock(&self.state);
            match &mut *state {
                State::Live { waiting, .. } => {
                    let waiting = std::mem::take(waiting);
                    *state = State::Ended(found);
                    waiting
                }
                State::Ended(_) => return,
            }
        };
        waiting.into_values().flatten().for_each(Waker::wake);
    }
}

/// A connect's wait for a lookup. It gives what the lookup found, or `None`
/// if it failed. Dropping it takes the connect out; a lookup still queued
/// that it leaves with no connect waiting ends then, and frees its place.
struct Wait {
    lookups: Arc<Lookups>,
    host: String,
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
            State::Live { waiting, next, .. } => {
                let id = *this.id.get_or_insert_with(|| {
                    let id = *next;
                    *next += 1;
                    id
                });
                waiting.insert(id, Some(cx.waker().clone()));
                Poll::Pending
            }
        }
    }
}

impl Drop for Wait {
    fn drop(&mut self) {
        let Some(id) = self.id else {
            return;
        };
        let mut running = lock(&self.lookups.running);
        let mut state = lock(&self.lookup.state);
        let State::Live {
            waiting, started, ..
        } = &mut *state
        else {
            return;
        };
        waiting.remove(&id);
        if *started || !waiting.is_empty() {
            return;
        }
        *state = State::Ended(None);
        Lookups::remove(&mut running, &self.host, &self.lookup);
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;
    use std::net::{Ipv4Addr, Ipv6Addr};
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

    /// How long a test waits, in real time, for what should come at once.
    const GUARD: Duration = Duration::from_secs(10);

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
    #[derive(Default)]
    struct Gate(Arc<(Mutex<Held>, Condvar)>);

    impl Gate {
        fn blocking(&self) -> Blocking {
            // The state only: only the test's own gate releases every host
            // when it drops.
            let shared = self.0.clone();
            Arc::new(move |host| {
                let (held, changed) = &*shared;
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

    /// Waits until `lookups` has `count` tasks. A task leaves the count on
    /// its thread just after waking the connects waiting, so a connect can
    /// see its result first. A guard against a hang, not a timing.
    fn wait_tasks(lookups: &Lookups, count: usize) {
        let end = Instant::now() + GUARD;
        while lookups.tasks() != count && Instant::now() < end {
            std::thread::yield_now();
        }
        assert_eq!(lookups.tasks(), count);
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
        wait_tasks(&lookups, 0);
    }

    /// Every connect waiting for a lookup when it ends gets its result, each
    /// with its own port: two tasks of their own wait for one host.
    #[tokio::test]
    async fn a_lookup_that_ends_wakes_every_connect_waiting() {
        let gate = Gate::default();
        let (resolver, lookups) = resolver(gate.blocking());
        let tasks = [80, 443].map(|port| tokio::spawn(resolver("shared.test".to_owned(), port)));
        for _ in 0..1000 {
            if lookups.waiting("shared.test") == 2 {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert_eq!(lookups.waiting("shared.test"), 2);
        gate.release("shared.test");
        for (task, port) in tasks.into_iter().zip([80, 443]) {
            // A guard against a hang, not a timing.
            let found = tokio::time::timeout(GUARD, task)
                .await
                .expect("each connect waiting is woken")
                .unwrap()
                .unwrap();
            assert_eq!(found, [SocketAddr::from((Ipv4Addr::LOCALHOST, port))]);
        }
        assert_eq!(gate.started(), ["shared.test"]);
    }

    /// Lookups still queued, behind a blocking call that holds the pool's
    /// only thread, end when their connects leave: their places free at
    /// once, so a new host isn't refused, and their calls never run. A host
    /// asked for again gets a new lookup, which keeps its place when the old
    /// one's queued task comes up and ends.
    #[test]
    fn queued_lookups_whose_connects_left_free_their_places_and_never_run() {
        // Made first, so it drops last: a failed test drops the gate first,
        // which releases every call the runtime's drop would wait on.
        let runtime = tokio::runtime::Builder::new_current_thread()
            .max_blocking_threads(1)
            .build()
            .unwrap();
        let gate = Gate::default();
        let (resolver, lookups) = resolver(gate.blocking());
        runtime.block_on(async {
            let busy = gate.blocking();
            let held = tokio::task::spawn_blocking(move || busy("busy.test"));
            gate.wait_started(1);
            for n in 0..MAX_LOOKUPS {
                let mut asked = resolver(format!("host-{n}.test"), 80);
                assert!(poll_once(&mut asked).is_pending());
            }
            assert_eq!(lookups.running(), 0, "every queued lookup ended");
            let mut fresh = resolver("fresh.test".to_owned(), 80);
            assert!(poll_once(&mut fresh).is_pending(), "not refused as full");
            let mut again = resolver("host-0.test".to_owned(), 80);
            assert!(poll_once(&mut again).is_pending());
            gate.release("busy.test");
            held.await.unwrap().unwrap();
            // The blocking pool takes queued tasks in order, so the old tasks for
            // every `host-n` have come up and ended by the time `fresh.test`'s
            // call starts.
            gate.wait_started(2);
            assert_eq!(gate.started(), ["busy.test", "fresh.test"]);
            assert_eq!(lookups.running(), 2, "host-0's new lookup kept its place");
            gate.release("fresh.test");
            fresh.await.unwrap();
            gate.release("host-0.test");
            again.await.unwrap();
            assert_eq!(gate.started(), ["busy.test", "fresh.test", "host-0.test"]);
        });
    }

    /// A connect counts as waiting from the moment it asks: the last other
    /// connect leaving between its ask and its first poll doesn't end the
    /// lookup, though its call hasn't started.
    #[test]
    fn a_connect_waits_from_the_moment_it_asks() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .max_blocking_threads(1)
            .build()
            .unwrap();
        let gate = Gate::default();
        let (resolver, lookups) = resolver(gate.blocking());
        runtime.block_on(async {
            let busy = gate.blocking();
            let held = tokio::task::spawn_blocking(move || busy("busy.test"));
            gate.wait_started(1);
            let mut first = resolver("queued.test".to_owned(), 80);
            assert!(poll_once(&mut first).is_pending());
            let mut asked = lookups.join("queued.test".to_owned()).unwrap();
            drop(first);
            assert_eq!(lookups.running(), 1, "the lookup still has a connect");
            assert!(poll_once(&mut asked).is_pending());
            gate.release("busy.test");
            held.await.unwrap().unwrap();
            gate.release("queued.test");
            assert!(asked.await.is_some());
            assert_eq!(gate.started(), ["busy.test", "queued.test"]);
        });
    }

    /// The tasks of lookups that ended while queued count until the
    /// blocking pool takes them up: behind a blocking call that holds the
    /// pool's only thread, [`MAX_TASKS`] of them refuse a new host, which
    /// is accepted once the pool has taken them up.
    #[test]
    fn tasks_of_lookups_that_ended_while_queued_count_until_taken_up() {
        // Made first, so it drops last: a failed test drops the gate first,
        // which releases every call the runtime's drop would wait on.
        let runtime = tokio::runtime::Builder::new_current_thread()
            .max_blocking_threads(1)
            .build()
            .unwrap();
        let gate = Gate::default();
        let (resolver, lookups) = resolver(gate.blocking());
        runtime.block_on(async {
            let busy = gate.blocking();
            let held = tokio::task::spawn_blocking(move || busy("busy.test"));
            gate.wait_started(1);
            for n in 0..MAX_TASKS {
                let mut asked = resolver(format!("host-{n}.test"), 80);
                assert!(poll_once(&mut asked).is_pending());
            }
            assert_eq!(lookups.running(), 0);
            assert_eq!(lookups.tasks(), MAX_TASKS);
            let mut refused = resolver("fresh.test".to_owned(), 80);
            match poll_once(&mut refused) {
                Poll::Ready(Err(error)) => assert!(is_full(&error), "{error}"),
                _ => panic!("a new host past the task limit fails at once"),
            }
            gate.release("busy.test");
            held.await.unwrap().unwrap();
            // The blocking pool takes queued tasks in order, so every old
            // task has come up and ended by the time this one runs.
            tokio::task::spawn_blocking(|| ()).await.unwrap();
            assert_eq!(lookups.tasks(), 0);
            let mut fresh = resolver("fresh.test".to_owned(), 80);
            assert!(poll_once(&mut fresh).is_pending());
            gate.release("fresh.test");
            fresh.await.unwrap();
            assert_eq!(gate.started(), ["busy.test", "fresh.test"]);
        });
    }

    /// A waker whose wake signals, then holds the waking thread until the
    /// test releases it, or [`HOLD`] passes.
    #[derive(Default)]
    struct HeldWake {
        /// Whether it was woken, and whether it is released.
        state: Mutex<(bool, bool)>,
        changed: Condvar,
    }

    impl std::task::Wake for HeldWake {
        fn wake(self: Arc<Self>) {
            self.wake_by_ref();
        }

        fn wake_by_ref(self: &Arc<Self>) {
            let mut state = lock(&self.state);
            state.0 = true;
            self.changed.notify_all();
            let _held = self
                .changed
                .wait_timeout_while(state, HOLD, |state| !state.1)
                .unwrap_or_else(PoisonError::into_inner);
        }
    }

    impl HeldWake {
        /// Waits until a thread is held in its wake.
        fn wait_woken(&self) {
            let state = self
                .changed
                .wait_timeout_while(lock(&self.state), HOLD, |state| !state.0)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
            assert!(state.0, "never woken");
        }
    }

    /// Releases its waker's held thread when it drops.
    struct Releases(Arc<HeldWake>);

    impl Drop for Releases {
        fn drop(&mut self) {
            lock(&self.0.state).1 = true;
            self.0.changed.notify_all();
        }
    }

    /// A task counts until it has ended its lookup and woken the connects
    /// waiting: while the blocking pool's only thread is held waking a
    /// connect, [`MAX_TASKS`] − 1 more tasks are let in, and no more.
    #[test]
    fn a_task_counts_until_it_has_woken_its_connects() {
        // Made first, so it drops last: a failed test releases the held
        // wake and the gate first, which the runtime's drop would wait on.
        let runtime = tokio::runtime::Builder::new_current_thread()
            .max_blocking_threads(1)
            .build()
            .unwrap();
        let gate = Gate::default();
        let waking = Releases(Arc::new(HeldWake::default()));
        let (resolver, lookups) = resolver(gate.blocking());
        let _entered = runtime.enter();
        let waker = Waker::from(waking.0.clone());
        let mut held = resolver("held.test".to_owned(), 80);
        assert!(
            Pin::new(&mut held)
                .poll(&mut Context::from_waker(&waker))
                .is_pending()
        );
        gate.wait_started(1);
        gate.release("held.test");
        waking.0.wait_woken();
        let mut admitted = 0;
        loop {
            // Dropped at once: its lookup ends while queued, and its task
            // stays.
            let mut asked = resolver(format!("host-{admitted}.test"), 80);
            match poll_once(&mut asked) {
                Poll::Pending => admitted += 1,
                Poll::Ready(Err(error)) => {
                    assert!(is_full(&error), "{error}");
                    break;
                }
                Poll::Ready(Ok(found)) => panic!("{found:?}"),
            }
            assert!(admitted <= MAX_TASKS, "past the task limit");
        }
        assert_eq!(admitted, MAX_TASKS - 1);
        assert_eq!(lookups.tasks(), MAX_TASKS);
    }

    /// A waker whose wake panics.
    struct Panics;

    impl std::task::Wake for Panics {
        fn wake(self: Arc<Self>) {
            panic!("the waker panics");
        }
    }

    /// A task leaves the count even when a waker it calls panics, and its
    /// lookup still ends: the connect whose waker panicked finds the result
    /// when it is polled again.
    #[tokio::test]
    async fn a_task_leaves_the_count_when_a_waker_panics() {
        let gate = Gate::default();
        let (resolver, lookups) = resolver(gate.blocking());
        let waker = Waker::from(Arc::new(Panics));
        let mut held = resolver("held.test".to_owned(), 80);
        assert!(
            Pin::new(&mut held)
                .poll(&mut Context::from_waker(&waker))
                .is_pending()
        );
        assert_eq!(lookups.tasks(), 1);
        gate.release("held.test");
        wait_tasks(&lookups, 0);
        assert_eq!(lookups.running(), 0);
        match poll_once(&mut held) {
            Poll::Ready(Ok(found)) => {
                assert_eq!(found, [SocketAddr::from((Ipv4Addr::LOCALHOST, 80))]);
            }
            _ => panic!("the lookup ended with its result"),
        }
    }

    /// Past the limit, a new host fails at once, a host already being looked
    /// up is still waited for, and once a lookup ends a new host starts.
    #[tokio::test]
    async fn past_the_limit_a_new_host_fails_at_once_until_a_lookup_ends() {
        let gate = Gate::default();
        let (resolver, lookups) = resolver(gate.blocking());
        let mut first = resolver("host-0.test".to_owned(), 80);
        assert!(poll_once(&mut first).is_pending());
        let mut asked: Vec<_> = (1..MAX_LOOKUPS)
            .map(|n| resolver(format!("host-{n}.test"), 80))
            .collect();
        for asked in &mut asked {
            assert!(poll_once(asked).is_pending());
        }
        // Started, so each keeps its place once its connect leaves.
        gate.wait_started(MAX_LOOKUPS);
        drop(asked);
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
        assert_eq!(lookups.tasks(), 0);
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

    /// The system's resolver gives what it finds with the port asked for.
    /// A numeric address keeps the test off the machine's resolver: std reads
    /// it without asking.
    #[tokio::test]
    async fn the_system_resolver_sets_the_port_asked_for() {
        for (host, addr) in [
            ("127.0.0.1", SocketAddr::from((Ipv4Addr::LOCALHOST, 8080))),
            ("::1", SocketAddr::from((Ipv6Addr::LOCALHOST, 8080))),
        ] {
            let found = system()(host.to_owned(), 8080).await.unwrap();
            assert_eq!(found, [addr], "{host}");
        }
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
