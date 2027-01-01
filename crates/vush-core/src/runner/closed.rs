//! The scheduler of a `closed_vus` scenario: its users run at once, each on
//! a task of its own that a spawner the caller supplies starts.

use std::collections::BTreeMap;
use std::future::poll_fn;
use std::mem;
use std::num::{NonZeroU32, NonZeroU64};
use std::pin::pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::task::{Poll, Waker};
use std::thread;
use std::time::Instant;

use super::build::RunnerError;
use super::inputs::{Scopes, Variables};
use super::levels::Levels;
use super::numbers::UserNumbers;
use super::report::{HookEnd, StepSink};
use super::scenario::ScenarioRunner;
use super::step::Timer;
use super::user::{IterationSink, Shared, User};
use super::walk::Yield;
use crate::plan::{ClosedStop, ClosedVusLoad, LoadModel};
use crate::protocol::http::HttpExecutor;

/// The run yields, before its next clock reading in a batch, once it has
/// started this many users since it last yielded, whichever batches they
/// were in. Under the coordinator, the count is the run's (see [`Starts`]).
const STARTS_PER_YIELD: u64 = 1_024;

/// The users started in a run's current poll, by every scheduler of the run.
/// The coordinator sets it to 0 as each of its polls begins, and each
/// scheduler only adds to it, so one poll of the run starts at most
/// [`STARTS_PER_YIELD`] users, however many scenarios start users at once.
/// It is atomic so that the run's future, which holds it, is `Send`.
#[derive(Default)]
pub(super) struct Starts(AtomicU64);

impl Starts {
    /// Sets the count to 0, as a poll of the run begins.
    pub(super) fn reset(&self) {
        self.0.store(0, Ordering::Relaxed);
    }

    /// Counts one start.
    pub(super) fn add(&self) {
        self.0.fetch_add(1, Ordering::Relaxed);
    }

    /// Whether the count has reached [`STARTS_PER_YIELD`], so the next start
    /// must wait for a later poll.
    pub(super) fn full(&self) -> bool {
        self.0.load(Ordering::Relaxed) >= STARTS_PER_YIELD
    }
}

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
    /// user's session or sinks dropped after its hooks and loop returned, or
    /// the spawner dropped it. Only a bug can do this. Such a user isn't
    /// replaced, and its number isn't handed out again in the run.
    pub unfinished: u64,
    /// How many users' `vu_setup` ended [`HookEnd::Failed`], whatever
    /// happened after it, so one user can count here and in `unfinished`.
    /// Such a user ran no iteration, and its number isn't handed out again
    /// in the run.
    pub failed_setups: u64,
    /// How many users' `vu_teardown` ended [`HookEnd::Failed`], whatever
    /// happened after it, so one user can count here, in `failed_setups` and
    /// in `unfinished`. A failed `vu_teardown` alone doesn't hold back the
    /// user's number.
    pub failed_teardowns: u64,
}

/// The scheduler of one `closed_vus` scenario. It runs the scenario's users
/// at once, each on a task of its own.
///
/// - **Numbers.** Users take their numbers from the scenario's
///   [`UserNumbers`], so holders never pass its block. A user's place is its
///   number's position in the block, from 1, and a level of `k` users means
///   the block's first `k` numbers. A place whose user a failed `vu_setup`
///   retired stays empty, so the level then runs fewer than `k` users.
/// - **A fixed load** starts its `vus` users at time zero, in number order,
///   and starts no user after. With `iterations`, each user runs that many
///   and ends, except that one whose `vu_setup` fails runs none. With
///   `duration`, users have no limit and stop at its end.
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
///   ones finish their last and run `vu_teardown`. The users running at
///   level `k` are the first `k` numbers once the stopping ones have ended,
///   whichever ended first, less any a failed `vu_setup` retired.
/// - **Stopping.** A user told to stop starts no new iteration, finishes the
///   one it is in, and then runs `vu_teardown`. One told to stop during
///   `vu_setup` finishes it, runs no iteration, and runs `vu_teardown`. No
///   stop cuts a hook short. A user also stops once the clock reaches the
///   scenario's end: time zero plus `duration`, or the end of the ramp's
///   last stage. So no iteration starts at or after the end, and the run can
///   end up to the longer of an iteration and a `vu_setup`, plus a
///   `vu_teardown`, after it. The scheduler starts no user once its clock
///   reads the end (it checks before each start), and a user spawned just
///   before the end runs no hook and no iteration if the end has come by
///   the time its own stop reads the clock. An end too far to add to the
///   clock is never reached. The run itself returns before the end once
///   every user has ended and none can start again (see
///   [`run`](Self::run)).
/// - **A level change during a batch.** The clock reading before each start
///   also shows whether the next level change has come. If it has, the batch
///   takes the new level from that reading, stops the places above it, and
///   goes on starting the new level's users. So every pass of a batch either
///   starts a user or ends the batch.
/// - **Yields.** The run yields after every 1,024 starts, counted across
///   batches, so the runtime can run other tasks, including the users just
///   started, before it goes on. A wait that is already over, such as one
///   for a level change that has passed, lets the next batch come in the
///   same poll, and its starts count toward the same 1,024. So one poll
///   starts at most 1,024 users. The part after a yield takes its level
///   from its first clock reading, as every start does. Under a
///   [`Coordinator`](super::Coordinator), every scheduler of the run counts
///   into one count instead, which the coordinator sets to 0 as each of its
///   polls begins, so one poll of the whole run starts at most 1,024 users.
/// - **Users.** Each user is a new [`User`] with a new session from the
///   executor and no variables, even one that takes a number another user
///   left. Its sinks come from [`UserSinks`], and its step sink gets the
///   reports of its hooks' steps too. Unless its stop already holds, it runs
///   [`User::run_vu_setup`], its loop, and then [`User::run_vu_teardown`].
///   One whose `vu_setup` fails runs no iteration, still runs `vu_teardown`,
///   and is retired: it isn't replaced, and its number isn't handed out
///   again in the run. Any other gives its number back for a later user once
///   its hooks and loop have returned and its session and sinks have dropped
///   without a panic.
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
    /// The size of the block: the load's peak users.
    size: u64,
}

impl<E: HttpExecutor, T: Timer> ClosedLoad<E, T> {
    /// The scheduler of the runner's scenario. A scenario whose load isn't
    /// `closed_vus` gives [`RunnerError::NotClosed`]; then one that a
    /// `max_request_rate` applies to, at file level or its own, gives
    /// [`RunnerError::RequestRate`], since no budget keeps to one until
    /// Phase 5. It runs nothing, reads no clock and sends nothing.
    pub fn new(team: Team<E, T>) -> Result<Self, RunnerError> {
        let LoadModel::ClosedVus(load) = &team.runner.scenario().load else {
            return Err(RunnerError::NotClosed);
        };
        let plan = team.runner.plan();
        if plan.max_request_rate().is_some() || team.runner.scenario().max_request_rate.is_some() {
            return Err(RunnerError::RequestRate);
        }
        let index = team.runner.index();
        let numbers = UserNumbers::new(plan, index)?;
        let first = plan
            .first_user_number(index)
            .ok_or(RunnerError::NoScenario)?;
        let levels = Levels::new(load);
        let size = u64::from(team.runner.scenario().load.peak_users());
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
            size,
        })
    }

    /// Runs the scenario's users, starting each user's task with `spawn` and
    /// giving it its sinks from `sinks`, and gives how many users didn't end
    /// cleanly or had a hook fail (see [`ClosedEnd`]).
    ///
    /// Time zero is the timer's time as the run is first polled. The run
    /// sleeps on the timer until the next level change, the scenario's end
    /// or a user's end, whichever is first. Each wake takes its level from
    /// one reading of the clock, made after it has taken the users that
    /// ended, so a late wake catches up in one step. It also reads the clock
    /// once before each user it starts, and after every 1,024 starts,
    /// counted across batches, it yields before that reading, so one poll
    /// starts at most 1,024 users. A reading that reaches the end ends the
    /// batch. One that reaches the next level change gives the batch its new
    /// level, and stops the places above it, before the batch goes on. It
    /// returns once every user it started has ended, its `vu_teardown`
    /// included, and either the end has passed (at once for `iterations`) or
    /// no user can start again: for a fixed load after its first wake, and
    /// for a ramp once every place is retired by a failed `vu_setup` or an
    /// unfinished user. So it can return up to the longer of an iteration
    /// and a `vu_setup`, plus a `vu_teardown`, after the end, with the timer
    /// waking on time. A hook or iteration ends at its limit only once the
    /// timer wakes it, so each late wake adds its lateness.
    ///
    /// Dropping the future tells every user to stop: each finishes the
    /// `vu_setup` or iteration it is in on its own task, runs `vu_teardown`,
    /// and ends. One that hasn't started `vu_setup` runs neither hook. The
    /// future is `Send`.
    pub async fn run<P: Spawn, U: UserSinks>(self, spawn: &P, sinks: Arc<U>) -> ClosedEnd
    where
        T: 'static,
    {
        self.drive(spawn, sinks, None).await
    }

    /// Runs the users as [`run`](Self::run) does, but counts each start into
    /// `starts`, which every scheduler of the run shares, and yields before a
    /// start while `starts` is at 1,024 or more. It never sets `starts` back
    /// to 0: the coordinator does, as each poll of the run begins.
    pub(super) async fn run_sharing<P: Spawn, U: UserSinks>(
        self,
        spawn: &P,
        sinks: Arc<U>,
        starts: &Starts,
    ) -> ClosedEnd
    where
        T: 'static,
    {
        self.drive(spawn, sinks, Some(starts)).await
    }

    /// The run of [`run`](Self::run), counting its starts into `shared` when
    /// it is given, and otherwise into a count of its own, which it sets back
    /// to 0 after each of its yields.
    async fn drive<P: Spawn, U: UserSinks>(
        self,
        spawn: &P,
        sinks: Arc<U>,
        shared: Option<&Starts>,
    ) -> ClosedEnd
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
            size,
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
        // The users started since the run last yielded, counted across
        // batches: a wait that is already over lets the next wake, and its
        // batch, come in the same poll. Under the coordinator, the users the
        // whole run started in its current poll.
        let own = Starts::default();
        let starts = shared.unwrap_or(&own);
        loop {
            mem::swap(&mut ended, &mut signals.ended().users);
            for ending in ended.drain(..) {
                roster.ended(ending, &mut numbers);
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
                    // Lets the runtime run other tasks, including the users
                    // just started, so one poll starts at most
                    // `STARTS_PER_YIELD` users. The loop only guards against
                    // a count still full after the yield: under the join, a
                    // yield ends the run's poll, and the next one sets a
                    // shared count back to 0 first.
                    while starts.full() {
                        Yield::default().await;
                        if shared.is_none() {
                            own.reset();
                        }
                    }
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
                            ending: Ending {
                                id,
                                returned: false,
                                setup_failed: false,
                                teardown_failed: false,
                            },
                            signals: Arc::clone(&signals),
                        },
                    };
                    spawn.spawn(seat.run(limit, end));
                    starts.add();
                }
            }
            first_wake = false;
            let passed = !bounded || end.is_some_and(|end| now >= end);
            // No user can start again: a fixed load starts users on its first
            // wake only, and a ramp starts none once every place of its block
            // is retired.
            let spent = !ramp || roster.retired == size;
            if (passed || spent) && roster.is_empty() {
                return ClosedEnd {
                    unfinished: roster.unfinished,
                    failed_setups: roster.failed_setups,
                    failed_teardowns: roster.failed_teardowns,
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
///
/// The waker is copied, and the one it replaces dropped, outside the lock.
/// A waker's own code can end a user's task, as a runtime's waker can free
/// a task as its last copy drops, and the task's guard takes the lock. The
/// check for ended users and the store of the new waker share one hold of
/// the lock, so no end falls between them.
async fn wait<F: Future<Output = ()>>(signals: &Signals, sleep: Option<F>) {
    let mut sleep = pin!(sleep);
    poll_fn(|context| {
        let fresh = context.waker().clone();
        let old = {
            let mut ended = signals.ended();
            if !ended.users.is_empty() {
                return Poll::Ready(());
            }
            ended.waker.replace(fresh)
        };
        drop(old);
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
    /// How many users ended and kept their number, so their place stays
    /// empty.
    retired: u64,
    /// How many users ended without returning, as [`Guard`] tells it.
    unfinished: u64,
    /// How many users' `vu_setup` failed.
    failed_setups: u64,
    /// How many users' `vu_teardown` failed.
    failed_teardowns: u64,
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

    /// Takes the end of a user. One that returned, as [`Guard`] tells it,
    /// and whose `vu_setup` didn't fail gives its number back. Any other
    /// keeps it taken for the rest of the run. One that didn't return counts
    /// as unfinished, and each failed hook counts whether it returned or not.
    fn ended(&mut self, ending: Ending, numbers: &mut UserNumbers) {
        if self.running.remove(&ending.id).is_none() {
            self.stopping = self
                .stopping
                .checked_sub(1)
                .expect("a user that ends while not running was told to stop, and ends once");
        }
        if ending.returned && !ending.setup_failed {
            numbers.give_back(ending.id);
        } else {
            self.retired += 1;
        }
        self.unfinished += u64::from(!ending.returned);
        self.failed_setups += u64::from(ending.setup_failed);
        self.failed_teardowns += u64::from(ending.teardown_failed);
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
    /// How each ended user ended.
    users: Vec<Ending>,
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
        // Nothing polls the run any more. The waker drops after the lock is
        // let go, since its own code can end a user's task, whose guard
        // takes the lock.
        let waker = self.0.ended().waker.take();
        drop(waker);
    }
}

/// How one user's task ended, as far as it got.
#[derive(Clone, Copy)]
struct Ending {
    /// The user's number.
    id: NonZeroU32,
    /// Whether the task returned: the user's hooks and loop, as far as it
    /// runs them. The user's session and sinks drop after it is set.
    returned: bool,
    /// Whether the user's `vu_setup` failed, set as the hook ends.
    setup_failed: bool,
    /// Whether the user's `vu_teardown` failed, set as the hook ends.
    teardown_failed: bool,
}

/// Tells the run that a user's task ended, as it drops, whether the task
/// returned, panicked or was dropped. The user returned only if its task did
/// and the guard doesn't drop in an unwind, which after the task's last step
/// can only come from the user's session or sinks panicking as they drop.
struct Guard {
    ending: Ending,
    signals: Arc<Signals>,
}

impl Drop for Guard {
    fn drop(&mut self) {
        let waker = {
            let mut ended = self.signals.ended();
            let mut ending = self.ending;
            ending.returned &= !thread::panicking();
            ended.users.push(ending);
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
    /// Runs a new user: its `vu_setup`, its loop with `limit` as its
    /// `iterations`, until it reaches the limit or stops, and its
    /// `vu_teardown`. It stops once its own flag or the run's is set, or the
    /// clock reaches `end`. One whose stop already holds runs none of them,
    /// and one whose `vu_setup` fails runs no loop.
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
        let mut user = User::new(self.guard.ending.id, team.executor.new_session());
        if !stop() {
            let setup = user.run_vu_setup(&shared, &mut self.steps).await;
            let setup_failed = matches!(setup, HookEnd::Failed { .. });
            self.guard.ending.setup_failed = setup_failed;
            if !setup_failed {
                user.run_closed(&shared, limit, &stop, &mut self.steps, &mut self.ends)
                    .await;
            }
            let teardown = user.run_vu_teardown(&shared, &mut self.steps).await;
            self.guard.ending.teardown_failed = matches!(teardown, HookEnd::Failed { .. });
        }
        self.guard.ending.returned = true;
    }
}
