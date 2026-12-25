//! The scheduler of a `closed_vus` scenario: its users run at once, each on
//! a task of its own that a spawner the caller supplies starts.

use std::collections::BTreeMap;
use std::future::poll_fn;
use std::mem;
use std::num::{NonZeroU32, NonZeroU64};
use std::pin::pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::task::{Poll, Waker};
use std::thread;
use std::time::Instant;

use super::build::RunnerError;
use super::inputs::{Scopes, Variables};
use super::levels::Levels;
use super::numbers::UserNumbers;
use super::report::StepSink;
use super::scenario::ScenarioRunner;
use super::step::Timer;
use super::user::{IterationSink, Shared, User};
use crate::plan::{ClosedStop, ClosedVusLoad, LoadModel};
use crate::protocol::http::HttpExecutor;

/// Starts the scheduler's tasks on the caller's runtime, so core needs no
/// runtime of its own.
pub trait Spawn: Send + Sync {
    /// Starts `task`, which then runs to its end on its own. Core never waits
    /// on a task handle: a user's task tells the scheduler when it ends, also
    /// when it panics or the spawner drops it.
    fn spawn<F>(&self, task: F)
    where
        F: Future<Output = ()> + Send + 'static;
}

/// What a scenario's users share, owned, so that each user's task can hold
/// it. Each task builds a [`Shared`] from it. `executor`, the sessions it
/// makes and `timer` follow the rules for the caller that
/// [`ScenarioRunner::run_iteration`] gives.
pub struct Team<E: HttpExecutor, T: Timer> {
    /// The runner of the users' scenario.
    pub runner: Arc<ScenarioRunner>,
    /// The scenario's executor.
    pub executor: Arc<E>,
    /// The clock the executor reads.
    pub timer: Arc<T>,
    /// The `env.` values.
    pub env: Arc<Variables>,
    /// The `global.` values.
    pub global: Arc<Variables>,
    /// The `scenario.` values.
    pub scenario: Arc<Variables>,
}

/// Hands each user its own sinks.
pub trait UserSinks: Send + Sync + 'static {
    /// Where a user's step reports go.
    type Steps: StepSink + Send + 'static;
    /// Where a user's iteration endings go.
    type Ends: IterationSink + Send + 'static;

    /// The sinks of the user numbered `id`, called once as the user starts,
    /// before its task is spawned. The task drops them as it ends, before
    /// the scheduler can hand the number to a new user.
    fn sinks(&self, id: NonZeroU32) -> (Self::Steps, Self::Ends);
}

/// How a closed load's run ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClosedEnd {
    /// How many users didn't end cleanly: their task panicked, also as the
    /// user's session or sinks dropped after its loop returned, or the
    /// spawner dropped it. Only a bug can do this. Such a user isn't
    /// replaced, and its number isn't handed out again in the run.
    pub unfinished: u64,
}

/// The scheduler of one `closed_vus` scenario. It runs the scenario's users
/// at once, each on a task of its own.
///
/// - **Numbers.** Users take their numbers from the scenario's
///   [`UserNumbers`], so holders never pass its block. A user's place is its
///   number's position in the block, from 1, and a level of `k` users means
///   the block's first `k` numbers.
/// - **A fixed load** starts its `vus` users at time zero, in number order,
///   and starts no user after. With `iterations`, each user runs that many
///   and ends. With `duration`, users have no limit and stop at its end.
/// - **A ramp** follows `start` and `stages`: within a stage, the level
///   moves by one user each time the straight line from where the stage
///   starts to its `to` reaches a whole number, in whole nanoseconds, and a
///   stage over `0s` jumps at once. As the level falls to `k`, every running
///   user whose place is past `k` is told to stop, the highest first. While
///   a place among the first `k` is free, a user starts in the lowest. A
///   place a stopping user holds isn't free until that user ends, so a ramp
///   that rises while users stop adds no user beside a stopping one on the
///   same number: the new user starts when that one ends. Until then fewer
///   users than the level will start another iteration, while the stopping
///   ones finish their last. The users running at level `k` are the first
///   `k` numbers once the stopping ones have ended, whichever ended first.
/// - **Stopping.** A user told to stop starts no new iteration and finishes
///   the one it is in. A user also stops once the clock reaches the
///   scenario's end: time zero plus `duration`, or the end of the ramp's
///   last stage. So no iteration starts at or after the end, and the run can
///   end up to an iteration after it. The scheduler starts no user once its
///   clock reads the end (it checks before each start), and a user spawned
///   just before the end runs no iteration if the end has come by the time
///   its own stop reads the clock. An end too far to add to the clock is
///   never reached.
/// - **A level change during a batch.** The clock reading before each start
///   also shows whether the next level change has come. If it has, the batch
///   takes the new level from that reading, stops the places above it, and
///   goes on starting the new level's users. So every pass of a batch either
///   starts a user or ends the batch.
/// - **Users.** Each user is a new [`User`] with a new session from the
///   executor and no variables, even one that takes a number another user
///   left. Its sinks come from [`UserSinks`]. A user gives its number back
///   for a later user once its loop has returned and its session and sinks
///   have dropped without a panic.
pub struct ClosedLoad<E: HttpExecutor, T: Timer> {
    team: Arc<Team<E, T>>,
    numbers: UserNumbers,
    levels: Levels,
    /// The block's first number, so that a user's place is its number less
    /// this, plus 1.
    first: u32,
    /// Each user's `iterations`, for a fixed load that has them.
    limit: Option<NonZeroU64>,
    /// Whether the load ramps. A fixed load starts users at time zero only.
    ramp: bool,
}

impl<E: HttpExecutor, T: Timer> ClosedLoad<E, T> {
    /// The scheduler of the runner's scenario. A scenario whose load isn't
    /// `closed_vus` gives [`RunnerError::NotClosed`].
    pub fn new(team: Team<E, T>) -> Result<Self, RunnerError> {
        let LoadModel::ClosedVus(load) = &team.runner.scenario().load else {
            return Err(RunnerError::NotClosed);
        };
        let plan = team.runner.plan();
        let index = team.runner.index();
        let numbers = UserNumbers::new(plan, index)?;
        let first = plan
            .first_user_number(index)
            .ok_or(RunnerError::NoScenario)?;
        let levels = Levels::new(load);
        let (limit, ramp) = match load {
            ClosedVusLoad::Fixed {
                stop: ClosedStop::IterationsPerVu(count),
                ..
            } => (Some(*count), false),
            ClosedVusLoad::Fixed { .. } => (None, false),
            ClosedVusLoad::Ramping { .. } => (None, true),
        };
        Ok(Self {
            team: Arc::new(team),
            numbers,
            levels,
            first,
            limit,
            ramp,
        })
    }

    /// Runs the scenario's users, starting each user's task with `spawn` and
    /// giving it its sinks from `sinks`, and gives how many users didn't end
    /// cleanly (see [`ClosedEnd::unfinished`]).
    ///
    /// Time zero is the timer's time as the run is first polled. The run
    /// sleeps on the timer until the next level change, the scenario's end
    /// or a user's end, whichever is first. Each wake takes its level from
    /// one reading of the clock, made after it has taken the users that
    /// ended, so a late wake catches up in one step. It also reads the clock
    /// once before each user it starts. A reading that reaches the end ends
    /// the batch. One that reaches the next level change gives the batch its
    /// new level, and stops the places above it, before the batch goes on. It
    /// returns once the end has passed, or at once for `iterations`, and every
    /// user it started has ended.
    ///
    /// Dropping the future tells every user to stop: each finishes the
    /// iteration it is in on its own task, and ends. The future is `Send`.
    pub async fn run<P: Spawn, U: UserSinks>(self, spawn: &P, sinks: Arc<U>) -> ClosedEnd
    where
        T: 'static,
    {
        let Self {
            team,
            mut numbers,
            mut levels,
            first,
            limit,
            ramp,
        } = self;
        let signals = Arc::new(Signals::default());
        let _closing = Closing(&signals);
        let zero = team.timer.now();
        // Only `iterations` has no end: such a run is over once its users
        // have ended. An end too far to add to the clock is never reached.
        let bounded = levels.end().is_some();
        let end = levels.end().and_then(|end| zero.checked_add(end));
        let mut roster = Roster::default();
        let mut ended = Vec::new();
        let mut first_wake = true;
        loop {
            mem::swap(&mut ended, &mut signals.ended().users);
            for (id, returned) in ended.drain(..) {
                roster.ended(id, returned, &mut numbers);
            }
            // Read after the users that ended are taken, so each of them
            // ended before `now`, and none that ended at the end or later
            // frees its number to a new user.
            let now = team.timer.now();
            let mut level = levels.at(now.saturating_duration_since(zero));
            roster.stop_from(u64::from(first) + u64::from(level.users));
            let mut next = level.next.and_then(|next| zero.checked_add(next));
            if ramp || first_wake {
                loop {
                    // A long batch of starts can reach the end, or a level
                    // change, partway.
                    let read = team.timer.now();
                    if end.is_some_and(|end| read >= end) {
                        break;
                    }
                    if next.is_some_and(|next| read >= next) {
                        level = levels.at(read.saturating_duration_since(zero));
                        roster.stop_from(u64::from(first) + u64::from(level.users));
                        next = level.next.and_then(|next| zero.checked_add(next));
                    }
                    let Some(id) = numbers.take_first(level.users) else {
                        break;
                    };
                    let (steps, ends) = sinks.sinks(id);
                    let stop = Arc::new(AtomicBool::new(false));
                    roster.running.insert(id, Arc::clone(&stop));
                    let seat = Seat {
                        team: Arc::clone(&team),
                        stop,
                        steps,
                        ends,
                        guard: Guard {
                            id,
                            returned: false,
                            signals: Arc::clone(&signals),
                        },
                    };
                    spawn.spawn(seat.run(limit, end));
                }
            }
            first_wake = false;
            let passed = !bounded || end.is_some_and(|end| now >= end);
            if passed && roster.is_empty() {
                return ClosedEnd {
                    unfinished: roster.unfinished,
                };
            }
            let wake = next.into_iter().chain(end.filter(|&end| now < end)).min();
            wait(&signals, wake.map(|at| team.timer.sleep_until(at))).await;
        }
    }
}

/// Waits until a user's task ends, or until `sleep` completes when there is
/// one. Each poll leaves its own waker for the users' guards, so an end never
/// wakes a waker from an earlier poll.
async fn wait<F: Future<Output = ()>>(signals: &Signals, sleep: Option<F>) {
    let mut sleep = pin!(sleep);
    poll_fn(|context| {
        {
            let mut ended = signals.ended();
            if !ended.users.is_empty() {
                return Poll::Ready(());
            }
            match &mut ended.waker {
                Some(waker) => waker.clone_from(context.waker()),
                slot @ None => *slot = Some(context.waker().clone()),
            }
        }
        match sleep.as_mut().as_pin_mut() {
            Some(sleep) => sleep.poll(context),
            None => Poll::Pending,
        }
    })
    .await;
}

/// The users a run has started and not yet seen end. Each change costs
/// O(log n).
#[derive(Default)]
struct Roster {
    /// The running users not told to stop, by number, each with its stop
    /// flag.
    running: BTreeMap<NonZeroU32, Arc<AtomicBool>>,
    /// How many users were told to stop and haven't ended.
    stopping: u64,
    /// How many users ended without returning, as [`Guard`] tells it.
    unfinished: u64,
}

impl Roster {
    /// Whether every user started has ended.
    fn is_empty(&self) -> bool {
        self.running.is_empty() && self.stopping == 0
    }

    /// Tells every running user numbered `bound` or above to stop, the
    /// highest first.
    fn stop_from(&mut self, bound: u64) {
        while let Some(entry) = self.running.last_entry() {
            if u64::from(entry.key().get()) < bound {
                break;
            }
            entry.remove().store(true, Ordering::Release);
            self.stopping += 1;
        }
    }

    /// Takes the end of user `id`. A user that returned, as [`Guard`] tells
    /// it, gives its number back. Any other keeps it taken for the rest of
    /// the run, and counts as unfinished.
    fn ended(&mut self, id: NonZeroU32, returned: bool, numbers: &mut UserNumbers) {
        if self.running.remove(&id).is_none() {
            self.stopping = self
                .stopping
                .checked_sub(1)
                .expect("a user that ends while not running was told to stop, and ends once");
        }
        if returned {
            numbers.give_back(id);
        } else {
            self.unfinished += 1;
        }
    }
}

/// What a run and its users' tasks share.
#[derive(Default)]
struct Signals {
    /// Set once the run ends or is dropped, to stop every user.
    stopped: AtomicBool,
    /// The users whose tasks ended since the run last looked.
    ended: Mutex<Ended>,
}

#[derive(Default)]
struct Ended {
    /// Each ended user's number, with whether it returned.
    users: Vec<(NonZeroU32, bool)>,
    /// The waker of the run's latest poll, while it waits.
    waker: Option<Waker>,
}

impl Signals {
    /// The list of ended users, also after a thread panicked holding it:
    /// every change to it is a single push or take.
    fn ended(&self) -> MutexGuard<'_, Ended> {
        self.ended.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Stops every user as the run ends, even when it is dropped.
struct Closing<'a>(&'a Signals);

impl Drop for Closing<'_> {
    fn drop(&mut self) {
        self.0.stopped.store(true, Ordering::Release);
        // Nothing polls the run any more.
        self.0.ended().waker = None;
    }
}

/// Tells the run that a user's task ended, as it drops, whether the task
/// returned, panicked or was dropped. The user returned only if its loop did
/// and the guard doesn't drop in an unwind, which after the loop can only come
/// from the user's session or sinks panicking as they drop.
struct Guard {
    id: NonZeroU32,
    /// Whether the user's loop returned. The user's session and sinks drop
    /// after it is set.
    returned: bool,
    signals: Arc<Signals>,
}

impl Drop for Guard {
    fn drop(&mut self) {
        let waker = {
            let mut ended = self.signals.ended();
            let returned = self.returned && !thread::panicking();
            ended.users.push((self.id, returned));
            ended.waker.take()
        };
        if let Some(waker) = waker {
            waker.wake();
        }
    }
}

/// What a user's task owns. Fields drop in order, so the guard drops last,
/// after the user's sinks, also when the task is dropped before it runs.
struct Seat<E: HttpExecutor, T: Timer, S, N> {
    team: Arc<Team<E, T>>,
    /// The user's own stop flag, which the run sets to retire it.
    stop: Arc<AtomicBool>,
    steps: S,
    ends: N,
    guard: Guard,
}

impl<E: HttpExecutor, T: Timer, S: StepSink, N: IterationSink> Seat<E, T, S, N> {
    /// Runs a new user's loop, with `limit` as its `iterations`, until it
    /// reaches the limit or stops. It stops once its own flag or the run's
    /// is set, or the clock reaches `end`.
    async fn run(mut self, limit: Option<NonZeroU64>, end: Option<Instant>) {
        let team = &*self.team;
        let shared = Shared {
            runner: &team.runner,
            executor: &*team.executor,
            timer: &*team.timer,
            scopes: Scopes {
                env: &team.env,
                global: &team.global,
                scenario: &team.scenario,
            },
        };
        let own = &*self.stop;
        let all = &self.guard.signals.stopped;
        let stop = || {
            own.load(Ordering::Acquire)
                || all.load(Ordering::Acquire)
                || end.is_some_and(|end| team.timer.now() >= end)
        };
        // Declared after the seat, so it drops before the guard.
        let mut user = User::new(self.guard.id, team.executor.new_session());
        user.run_closed(&shared, limit, &stop, &mut self.steps, &mut self.ends)
            .await;
        self.guard.returned = true;
    }
}
