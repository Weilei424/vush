//! A simulated runtime for the scheduler's tests, on std only: a spawner
//! that runs its tasks first in, first out, and a clock that moves only when
//! nothing can run, or when a test moves it on as slow work would. It runs the
//! same way every time and never really sleeps.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::task::{Context, Poll, Wake, Waker};
use std::time::{Duration, Instant};

use vush_core::runner::{Spawn, Timer};

/// A spawned task.
type Task = Pin<Box<dyn Future<Output = ()> + Send>>;

/// The id the future given to [`Sim::run`] goes by in the queue. Spawned
/// tasks count from 1.
const MAIN: u64 = 0;

/// The clock's limit, a hang guard: no test runs this long.
const LONGEST: Duration = Duration::from_secs(3_600);

/// The most polls of the main future at one time, a guard against a busy
/// loop.
const MOST_POLLS: u64 = 10_000;

/// The runtime: a spawner, a clock, and the loop that drives both. Clones
/// share one runtime.
#[derive(Clone)]
pub(super) struct Sim {
    inner: Arc<Inner>,
}

struct Inner {
    /// Time zero on the clock.
    start: Instant,
    /// How long after its deadline each sleep wakes.
    lag: Duration,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    /// The clock, as time since `start`.
    now: Duration,
    /// Every spawned task that hasn't ended, by id, except one being polled.
    tasks: HashMap<u64, Task>,
    /// The ids of the woken tasks, in the order they woke, each once.
    queue: VecDeque<u64>,
    /// The ids in `queue`.
    queued: HashSet<u64>,
    /// The id the next spawned task gets.
    next_task: u64,
    /// How many times the main future was polled. A waker from an earlier
    /// poll of it wakes nothing.
    polls: u64,
    /// How many times it was polled since the clock last moved.
    polls_now: u64,
    /// Each pending sleep's waker, by the time it wakes and its own number.
    sleeps: BTreeMap<(Duration, u64), Waker>,
    /// The number the next sleep gets.
    next_sleep: u64,
    /// Whether the main future is being polled.
    in_main: bool,
    /// How many sleeps the main future polled.
    main_sleeps: usize,
    /// How many tasks panicked.
    panics: usize,
}

impl Sim {
    /// A runtime whose sleeps wake at their deadlines.
    pub(super) fn new() -> Sim {
        Sim::lagging(Duration::ZERO)
    }

    /// A runtime whose every sleep wakes `lag` after its deadline.
    pub(super) fn lagging(lag: Duration) -> Sim {
        Sim {
            inner: Arc::new(Inner {
                start: Instant::now(),
                lag,
                state: Mutex::new(State {
                    next_task: MAIN + 1,
                    ..State::default()
                }),
            }),
        }
    }

    /// The time on the clock since zero.
    pub(super) fn elapsed(&self) -> Duration {
        self.state().now
    }

    /// Moves the clock on by `by` from inside a poll, as slow work would.
    /// A sleep whose deadline this passes is ready at its next poll, and is
    /// woken the next time nothing can run.
    pub(super) fn advance(&self, by: Duration) {
        let mut state = self.state();
        let now = state.now.saturating_add(by);
        assert!(now <= LONGEST, "the simulation ran past an hour");
        if now > state.now {
            state.polls_now = 0;
        }
        state.now = now;
    }

    /// How many sleeps the main future registered: polled once, ready or
    /// not, so one already due counts too.
    pub(super) fn main_sleeps(&self) -> usize {
        self.state().main_sleeps
    }

    /// How many tasks panicked and were dropped.
    pub(super) fn panics(&self) -> usize {
        self.state().panics
    }

    /// Drives `main` and every task to their ends, and gives `main`'s output.
    ///
    /// It polls `main` with a new waker on every poll, so a waker kept from
    /// an earlier poll wakes nothing, and polls each woken task in the order
    /// it woke. A task that panics is dropped, as tokio does. When nothing
    /// can run, the clock moves to the earliest sleep, and every sleep due
    /// then wakes. It keeps going after `main` is ready until no task is
    /// left. It panics when nothing can run and nothing sleeps before then,
    /// and, as hang guards, when the clock passes an hour or `main` is
    /// polled 10,000 times at one time.
    pub(super) fn run<F: Future>(&self, main: F) -> F::Output {
        self.drive(main, None)
            .expect("without a time to drop it, main runs to its end")
    }

    /// The same, except that `main` is dropped once the clock reaches
    /// `until` if it is still pending, and then the tasks run to their ends.
    /// `None` when `main` was dropped.
    pub(super) fn run_until<F: Future>(&self, main: F, until: Duration) -> Option<F::Output> {
        self.drive(main, Some(until))
    }

    fn drive<F: Future>(&self, main: F, until: Option<Duration>) -> Option<F::Output> {
        let mut main = Some(Box::pin(main));
        let mut output = None;
        self.wake(MAIN, None);
        loop {
            while let Some(id) = self.next() {
                if id != MAIN {
                    self.poll_task(id);
                } else if let Some(future) = main.as_mut()
                    && let Poll::Ready(out) = self.poll_main(future.as_mut())
                {
                    output = Some(out);
                    main = None;
                }
            }
            let mut state = self.state();
            if main.is_none() && state.tasks.is_empty() {
                return output;
            }
            let Some(&(at, _)) = state.sleeps.keys().next() else {
                panic!("the simulation stalled");
            };
            if let Some(until) = until
                && main.is_some()
                && at >= until
            {
                state.now = state.now.max(until);
                drop(state);
                // Dropping `main` may drop its sleeps and wake tasks, which
                // takes the lock.
                main = None;
                continue;
            }
            let now = state.now.max(at);
            assert!(now <= LONGEST, "the simulation ran past an hour");
            if now > state.now {
                state.polls_now = 0;
            }
            state.now = now;
            let mut due = Vec::new();
            while let Some(entry) = state.sleeps.first_entry() {
                if entry.key().0 > now {
                    break;
                }
                due.push(entry.remove());
            }
            drop(state);
            for waker in due {
                waker.wake();
            }
        }
    }

    /// The next woken task, if any.
    fn next(&self) -> Option<u64> {
        let mut state = self.state();
        let id = state.queue.pop_front()?;
        state.queued.remove(&id);
        Some(id)
    }

    /// Queues task `id`, unless it is queued already. A wake of the main
    /// future counts only from its latest poll.
    fn wake(&self, id: u64, poll: Option<u64>) {
        let mut state = self.state();
        if id == MAIN && poll.is_some_and(|poll| poll != state.polls) {
            return;
        }
        if state.queued.insert(id) {
            state.queue.push_back(id);
        }
    }

    fn poll_main<F: Future>(&self, main: Pin<&mut F>) -> Poll<F::Output> {
        let waker = {
            let mut state = self.state();
            state.polls += 1;
            state.polls_now += 1;
            assert!(state.polls_now <= MOST_POLLS, "main busy-loops");
            state.in_main = true;
            self.waker(MAIN, Some(state.polls))
        };
        let poll = main.poll(&mut Context::from_waker(&waker));
        self.state().in_main = false;
        poll
    }

    fn poll_task(&self, id: u64) {
        let Some(mut task) = self.state().tasks.remove(&id) else {
            return;
        };
        let waker = self.waker(id, None);
        let mut context = Context::from_waker(&waker);
        match catch_unwind(AssertUnwindSafe(|| task.as_mut().poll(&mut context))) {
            Ok(Poll::Pending) => {
                self.state().tasks.insert(id, task);
            }
            Ok(Poll::Ready(())) => {}
            Err(_) => self.state().panics += 1,
        }
    }

    fn waker(&self, id: u64, poll: Option<u64>) -> Waker {
        Waker::from(Arc::new(TaskWaker {
            sim: Arc::downgrade(&self.inner),
            id,
            poll,
        }))
    }

    /// The state, even after a task panicked holding it.
    fn state(&self) -> MutexGuard<'_, State> {
        self.inner
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// A sleep that is ready once the clock reaches `deadline`.
    fn sleep_to(&self, deadline: Duration) -> Sleep {
        Sleep {
            sim: self.clone(),
            deadline,
            key: None,
            polled: false,
        }
    }
}

/// Wakes one task, or one poll of the main future.
struct TaskWaker {
    sim: Weak<Inner>,
    id: u64,
    /// For the main future, the poll this waker was made for.
    poll: Option<u64>,
}

impl Wake for TaskWaker {
    fn wake(self: Arc<Self>) {
        self.wake_by_ref();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        if let Some(inner) = self.sim.upgrade() {
            Sim { inner }.wake(self.id, self.poll);
        }
    }
}

/// A sleep on the simulated clock.
struct Sleep {
    sim: Sim,
    /// When it is ready, as time since zero.
    deadline: Duration,
    /// Its place among the pending sleeps, once it has registered.
    key: Option<(Duration, u64)>,
    /// Whether it has been polled.
    polled: bool,
}

impl Future for Sleep {
    type Output = ();

    fn poll(mut self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<()> {
        let sim = self.sim.clone();
        let mut state = sim.state();
        if !self.polled {
            self.polled = true;
            if state.in_main {
                state.main_sleeps += 1;
            }
        }
        if state.now >= self.deadline {
            if let Some(key) = self.key.take() {
                state.sleeps.remove(&key);
            }
            return Poll::Ready(());
        }
        let key = match self.key {
            Some(key) => key,
            None => {
                let key = (
                    self.deadline.saturating_add(sim.inner.lag),
                    state.next_sleep,
                );
                state.next_sleep += 1;
                self.key = Some(key);
                key
            }
        };
        state.sleeps.insert(key, context.waker().clone());
        Poll::Pending
    }
}

impl Drop for Sleep {
    fn drop(&mut self) {
        if let Some(key) = self.key.take() {
            self.sim.state().sleeps.remove(&key);
        }
    }
}

impl Timer for Sim {
    fn sleep(&self, duration: Duration) -> impl Future<Output = ()> + Send {
        let now = self.elapsed();
        self.sleep_to(now.saturating_add(duration))
    }

    fn sleep_until(&self, deadline: Instant) -> impl Future<Output = ()> + Send {
        self.sleep_to(deadline.saturating_duration_since(self.inner.start))
    }

    fn now(&self) -> Instant {
        self.inner.start + self.elapsed()
    }
}

impl Spawn for Sim {
    fn spawn<F>(&self, task: F)
    where
        F: Future<Output = ()> + Send + 'static,
    {
        let mut state = self.state();
        let id = state.next_task;
        state.next_task += 1;
        state.tasks.insert(id, Box::pin(task));
        state.queued.insert(id);
        state.queue.push_back(id);
    }
}

/// A spawner that drops every task unpolled.
pub(super) struct Dropping;

impl Spawn for Dropping {
    fn spawn<F>(&self, task: F)
    where
        F: Future<Output = ()> + Send + 'static,
    {
        drop(task);
    }
}
