//! A user: its number, its count of iterations and its own state.

use std::fmt;
use std::num::{NonZeroU32, NonZeroU64};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use super::inputs::{Iteration, Scopes, UserState, Vu};
use super::report::{HookEnd, IterationEnd, StepSink};
use super::scenario::ScenarioRunner;
use super::step::Timer;
use super::walk::Yield;
use crate::plan::StatePolicy;
use crate::protocol::http::HttpExecutor;

/// What the users of one scenario share. `executor`, the users' sessions and
/// `timer` follow the rules for the caller that
/// [`ScenarioRunner::run_iteration`] gives.
pub struct Shared<'a, E: HttpExecutor, T: Timer> {
    /// The runner of the users' scenario.
    pub runner: &'a ScenarioRunner,
    /// The scenario's executor.
    pub executor: &'a E,
    /// The clock the executor reads.
    pub timer: &'a T,
    /// The values shared between users.
    pub scopes: Scopes<'a>,
}

/// Tells a user's loop whether to stop. [`User::run_closed`] asks before each
/// iteration.
pub trait Stop {
    /// Whether the loop must start no further iteration.
    fn stopped(&self) -> bool;
}

/// A flag stops the loop once it is `true`.
impl Stop for AtomicBool {
    fn stopped(&self) -> bool {
        self.load(Ordering::Acquire)
    }
}

/// A closure is a stop.
impl<F: Fn() -> bool> Stop for F {
    fn stopped(&self) -> bool {
        self()
    }
}

/// The times of the arrival an iteration of an `iteration_rate` load ran
/// for, on the load's clock. Lateness is `made − scheduled`, and the wait
/// for a user `started − made`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Arrival {
    /// When the schedule has the arrival.
    pub scheduled: Instant,
    /// When the scheduler made it: the clock reading of the wake that found
    /// it due.
    pub made: Instant,
    /// When its user started the iteration, read by the user's task as the
    /// iteration began.
    pub started: Instant,
}

/// Where a user's loop tells how each iteration ended.
///
/// The loop calls it synchronously, once for each iteration that ended, before
/// the next one starts: [`ended`](Self::ended) under a closed load, and
/// [`arrived`](Self::arrived) under an `iteration_rate` one. A sink must not
/// wait or block: it aggregates in memory, or hands endings on without
/// waiting. It returns nothing, so it changes the run only through what it
/// shares with the caller, such as a [`Stop`].
pub trait IterationSink {
    /// Takes the ending of the iteration that ran as `vu`.
    fn ended(&mut self, vu: Vu, end: IterationEnd);

    /// Takes the ending of the iteration that ran as `vu` for `arrival`.
    /// By default it calls [`ended`](Self::ended) and drops the times, so a
    /// sink that needs no times implements only that.
    fn arrived(&mut self, vu: Vu, arrival: Arrival, end: IterationEnd) {
        let _ = arrival;
        self.ended(vu, end);
    }
}

/// A closure is a sink.
impl<F: FnMut(Vu, IterationEnd)> IterationSink for F {
    fn ended(&mut self, vu: Vu, end: IterationEnd) {
        self(vu, end);
    }
}

/// Why a user's loop ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoopEnd {
    /// The user has started as many iterations as its limit.
    Limit,
    /// The stop told the loop to start no more.
    Stopped,
}

/// One virtual user: its number (`vu.id`), how many iterations it has started
/// (`vu.iteration`) and its [`UserState`]. It runs one iteration at a time.
pub struct User<S> {
    id: NonZeroU32,
    iterations: u64,
    state: UserState<S>,
    /// Under `reset_each_iteration`, the state the user's first iteration
    /// started from. Boxed, so that a user that persists doesn't grow by
    /// the size of a state.
    saved: Option<Box<UserState<S>>>,
}

impl<S> User<S> {
    /// A user numbered `id` that has started no iteration and has no
    /// variables. `session` is its own, from `HttpExecutor::new_session`.
    pub fn new(id: NonZeroU32, session: S) -> Self {
        User {
            id,
            iterations: 0,
            state: UserState::new(session),
            saved: None,
        }
    }

    /// The user's number.
    pub fn id(&self) -> NonZeroU32 {
        self.id
    }

    /// How many iterations the user has started.
    pub fn iterations(&self) -> u64 {
        self.iterations
    }

    /// The user's session and variables.
    pub fn state(&self) -> &UserState<S> {
        &self.state
    }

    /// Runs the user's next iteration of the scenario's `steps`, and gives
    /// how it ended, as [`ScenarioRunner::run_iteration`] does.
    ///
    /// The count goes up as the iteration starts, so failed and cancelled
    /// iterations count. It stops at `u64::MAX`. `&mut self` means a user
    /// runs one iteration at a time. Cancelling follows the runner's rule.
    ///
    /// The scenario's `state` says what the iteration starts with. Under
    /// `persist`, it is what the last iteration left. Under
    /// `reset_each_iteration`, it is the variables and session the user's
    /// first iteration started with: they are copied before that iteration's
    /// first step, and copied back before the first step of each later one,
    /// however the one before it ended. What the session's `clone` shares
    /// with the copy, such as a connection pool, isn't reset, and neither
    /// are the user's number and count.
    pub async fn run_iteration<E: HttpExecutor<Session = S>, T: Timer, K: StepSink>(
        &mut self,
        shared: &Shared<'_, E, T>,
        sink: &mut K,
    ) -> IterationEnd {
        let vu = self.start_iteration();
        reset_for::<E>(self, shared.runner.state());
        self.run_numbered(vu, shared, sink).await
    }

    /// Runs the scenario's `vu_setup` for this user, and gives how it ended.
    /// The caller runs it at most once, before the user's first iteration.
    /// `User` doesn't enforce that.
    ///
    /// - **State.** It runs on the user's own session and variables, so what
    ///   it leaves there, such as a login's cookies and token, is what the
    ///   iterations start with. A step that passes writes what it extracts
    ///   into the variables, and one that fails clears them there, as in an
    ///   iteration.
    /// - **Values.** `${vu.id}` is the user's number, and `${vu.iteration}`
    ///   the count of iterations it has started. The hook leaves that count
    ///   unchanged. `shared.scopes` gives the values shared between users.
    /// - **Limits.** The scenario's merged `limits.hook_timeout`, counted from
    ///   the hook's start, is a hard limit on the whole hook, by the rules
    ///   [`ScenarioRunner::run_setup`] gives.
    /// - **Endings.** `Completed` when the list ran to the end, even if
    ///   optional steps failed. `Failed` at its first failed required step,
    ///   at an `if` whose `when` can't be judged, and at its limit
    ///   (`deadline`). An empty list completes at once: it reads no clock and
    ///   reports nothing.
    /// - **Reports.** `sink` gets one for each request step that started,
    ///   numbered as [`ScenarioRunner::path`] spells it.
    /// - **Cancelling.** Dropping the future drops the step in progress
    ///   without a report, and changes no variable. The user's session stays
    ///   usable, and keeps what the executor had already stored in it, such
    ///   as the cookies of a response whose head had arrived.
    /// - **Threads.** The future is `Send` when `sink` is `Send`.
    pub async fn run_vu_setup<E: HttpExecutor<Session = S>, T: Timer, K: StepSink>(
        &mut self,
        shared: &Shared<'_, E, T>,
        sink: &mut K,
    ) -> HookEnd {
        let iteration = self.between_iterations(shared);
        shared
            .runner
            .run_vu_setup(shared.executor, shared.timer, iteration, sink)
            .await
    }

    /// Runs the scenario's `vu_teardown` for this user, and gives how it
    /// ended. The caller runs it at most once, after the user's last
    /// iteration and only after [`run_vu_setup`](Self::run_vu_setup). `User`
    /// doesn't enforce either.
    ///
    /// It runs by every rule `run_vu_setup` gives, with a `hook_timeout` of
    /// its own. It reads the session and variables as they are, so what the
    /// last iteration left, also under `reset_each_iteration`, and
    /// `${vu.iteration}` is the count of iterations the user started.
    ///
    /// - **Threads.** The future is `Send` when `sink` is `Send`.
    pub async fn run_vu_teardown<E: HttpExecutor<Session = S>, T: Timer, K: StepSink>(
        &mut self,
        shared: &Shared<'_, E, T>,
        sink: &mut K,
    ) -> HookEnd {
        let iteration = self.between_iterations(shared);
        shared
            .runner
            .run_vu_teardown(shared.executor, shared.timer, iteration, sink)
            .await
    }

    /// Runs the user's iterations one at a time, as
    /// [`run_iteration`](Self::run_iteration) does, until the user reaches
    /// `limit` or `stop` says to stop. `ends` gets each iteration's numbers
    /// and ending.
    ///
    /// - **Checks.** Before each iteration, in order: a count that has reached
    ///   `limit` gives [`LoopEnd::Limit`], then a `stop` that is stopped gives
    ///   [`LoopEnd::Stopped`]. `limit` counts every iteration the user has
    ///   started, also outside this loop.
    /// - **Yields.** The loop yields once after every iteration and not before
    ///   the first, so one poll runs at most one iteration that never waits,
    ///   and a `stop` set between polls is seen.
    /// - **Stopping.** A stop during an iteration lets it finish.
    /// - **Cancelling.** Only dropping the future cuts an iteration short, and
    ///   `ends` gets nothing for it. The iteration still counts.
    /// - **Threads.** The future is `Send` when `sink` and `ends` are `Send`
    ///   and `stop` is `Sync`.
    pub async fn run_closed<E, T, P, K, N>(
        &mut self,
        shared: &Shared<'_, E, T>,
        limit: Option<NonZeroU64>,
        stop: &P,
        sink: &mut K,
        ends: &mut N,
    ) -> LoopEnd
    where
        E: HttpExecutor<Session = S>,
        T: Timer,
        P: Stop,
        K: StepSink,
        N: IterationSink,
    {
        let mut first = true;
        loop {
            if !first {
                Yield::default().await;
            }
            first = false;
            if limit.is_some_and(|limit| self.iterations >= limit.get()) {
                return LoopEnd::Limit;
            }
            if stop.stopped() {
                return LoopEnd::Stopped;
            }
            let vu = self.start_iteration();
            reset_for::<E>(self, shared.runner.state());
            let end = self.run_numbered(vu, shared, sink).await;
            ends.ended(vu, end);
        }
    }

    /// What a per-user hook runs on: the user's state, with the count of
    /// iterations started as `vu.iteration`. It counts nothing.
    fn between_iterations<'a, E: HttpExecutor<Session = S>, T: Timer>(
        &'a mut self,
        shared: &Shared<'a, E, T>,
    ) -> Iteration<'a, S> {
        Iteration {
            vu: Vu {
                id: self.id,
                iteration: self.iterations,
            },
            user: &mut self.state,
            scopes: shared.scopes,
        }
    }

    /// Counts an iteration as started, and gives the numbers it runs as.
    fn start_iteration(&mut self) -> Vu {
        let vu = Vu {
            id: self.id,
            iteration: self.iterations,
        };
        self.iterations = self.iterations.saturating_add(1);
        vu
    }

    /// Gets the state ready for the iteration about to run, as `policy` says.
    /// Under `reset_each_iteration`, the first call keeps a copy of the state
    /// and each later call copies it back.
    fn reset_state(&mut self, policy: StatePolicy)
    where
        S: Clone,
    {
        match policy {
            StatePolicy::Persist => {}
            StatePolicy::ResetEachIteration => match &self.saved {
                Some(saved) => self.state.clone_from(saved),
                None => self.saved = Some(Box::new(self.state.clone())),
            },
        }
    }

    /// Runs the iteration that [`start_iteration`](Self::start_iteration)
    /// numbered `vu`.
    async fn run_numbered<E: HttpExecutor<Session = S>, T: Timer, K: StepSink>(
        &mut self,
        vu: Vu,
        shared: &Shared<'_, E, T>,
        sink: &mut K,
    ) -> IterationEnd {
        let iteration = Iteration {
            vu,
            user: &mut self.state,
            scopes: shared.scopes,
        };
        shared
            .runner
            .run_iteration(shared.executor, shared.timer, iteration, sink)
            .await
    }
}

/// [`User::reset_state`] for a user of executor `E`. A method bound by
/// `E: HttpExecutor<Session = S>` doesn't get `S: Clone` from it, and this
/// function does.
fn reset_for<E: HttpExecutor>(user: &mut User<E::Session>, policy: StatePolicy) {
    user.reset_state(policy);
}

/// Shows the number and the count, and never the state: a session holds
/// cookies and variables hold values.
impl<S> fmt::Debug for User<S> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("User")
            .field("id", &self.id)
            .field("iterations", &self.iterations)
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plan::ResourceLimits;
    use crate::protocol::JsonValue;
    use crate::runner::Stored;

    #[test]
    fn the_count_stops_at_u64_max() {
        let mut user = User::new(NonZeroU32::MIN, ());
        user.iterations = u64::MAX - 1;
        assert_eq!(user.start_iteration().iteration, u64::MAX - 1);
        assert_eq!(user.start_iteration().iteration, u64::MAX);
        assert_eq!(user.start_iteration().iteration, u64::MAX);
        assert_eq!(user.iterations(), u64::MAX);
    }

    /// Runs the reset step under `reset_each_iteration`.
    fn reset(user: &mut User<u32>) {
        user.reset_state(StatePolicy::ResetEachIteration);
    }

    fn text(value: &str) -> JsonValue {
        JsonValue::String(value.to_owned())
    }

    #[test]
    fn reset_restores_the_state_the_first_iteration_started_from() {
        let mut user = User::new(NonZeroU32::MIN, 0_u32);
        user.state.session = 7;
        user.state.variables.set("a", text("1")).unwrap();
        reset(&mut user);
        for _ in 0..2 {
            user.state.session = 9;
            user.state.variables.remove("a");
            user.state.variables.set("b", text("2")).unwrap();
            reset(&mut user);
            assert_eq!(user.state.session, 7);
            assert_eq!(
                user.state.variables.get("a"),
                Some(Stored::Scalar(&text("1")))
            );
            assert_eq!(user.state.variables.get("b"), None);
        }
    }

    #[test]
    fn persist_keeps_no_copy() {
        let mut user = User::new(NonZeroU32::MIN, 0_u32);
        user.reset_state(StatePolicy::Persist);
        user.state.session = 9;
        user.state.variables.set("a", text("1")).unwrap();
        user.reset_state(StatePolicy::Persist);
        assert!(user.saved.is_none());
        assert_eq!(user.state.session, 9);
        assert_eq!(
            user.state.variables.get("a"),
            Some(Stored::Scalar(&text("1")))
        );
    }

    #[test]
    fn a_full_state_is_restored_exactly() {
        let limits = ResourceLimits::default();
        let size = usize::try_from(limits.max_variable_size.0).unwrap();
        let count = limits.max_variables;
        assert_eq!((count, size), (256, 64 * 1024));
        let value = text(&"v".repeat(size));
        let mut user = User::new(NonZeroU32::MIN, 0_u32);
        for i in 0..count {
            user.state
                .variables
                .set(format!("v{i}"), value.clone())
                .unwrap();
        }
        reset(&mut user);
        let expected = user.state.variables.clone();
        for i in 0..10 {
            user.state.variables.remove(&format!("v{i}"));
            user.state
                .variables
                .set(format!("v{}", i + 10), text("over"))
                .unwrap();
        }
        user.state.variables.set("extra", text("more")).unwrap();
        reset(&mut user);
        assert_eq!(user.state.variables, expected);
    }
}
