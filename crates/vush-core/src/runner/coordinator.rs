//! The coordinator: one future that runs a whole file, from the file `setup`
//! through every scenario, side by side, to the file `teardown`.

use std::fmt;
use std::future::poll_fn;
use std::pin::Pin;
use std::sync::Arc;

use super::arrivals::{ArrivalEnd, ArrivalLoad};
use super::closed::{ClosedEnd, ClosedLoad, Spawn, Starts, Team, UserSinks};
use super::file::FileRunner;
use super::inputs::Variables;
use super::join::Join;
use super::report::{HookEnd, StepSink};
use super::scenario::ScenarioRunner;
use super::step::Timer;
use crate::plan::{LoadModel, WorkloadPlan};
use crate::protocol::http::HttpExecutor;

/// Runs a whole file: the file `setup`, then every scenario side by side,
/// each with its `setup`, its users and its `teardown`, then the file
/// `teardown`, in the order and with the failure policy that
/// `docs/config-schema.md` gives.
///
/// - **Executors.** The file-level hooks run on the file's executor, and
///   each scenario's hooks and users on that scenario's, which for a plan are
///   the ones `vush_http::Executors` builds for it. Every one of them reads
///   the coordinator's timer.
/// - **Stores.** The file `setup` writes a new `global` store, and every
///   scenario's hooks and users read it. A scenario's `setup` writes a new
///   store of its own, its users read it, and its `teardown` reads and
///   writes it. The file `teardown` reads and writes `global`. A reader gets
///   a store by shared reference or as an `Arc`, so no scenario hook or user
///   writes `global`, no user writes its scenario's store, and no scenario
///   sees another's. Every hook and user reads the `env` values.
/// - **Failures.** A failed file `setup` starts no scenario, and the file
///   `teardown` still runs. A failed scenario `setup` starts none of its
///   users, its `teardown` still runs, and the other scenarios go on. A
///   failed `teardown` stops no other. A user's failed `vu_setup` or
///   `vu_teardown`, or a user that ends uncleanly, counts in its scenario's
///   [`LoadEnd`], as its load gives it. [`RunEnd::failed`] tells whether any
///   of these happened.
/// - **Loads.** A `closed_vus` scenario runs through a [`ClosedLoad`] and an
///   `iteration_rate` one through an [`ArrivalLoad`]. A `request_rate` load
///   can't run yet, and no `max_request_rate` is kept to yet, so
///   [`new`](Self::new) refuses a plan that needs either.
pub struct Coordinator<E: HttpExecutor, T: Timer> {
    /// The file-level hooks.
    file: FileRunner,
    /// Each scenario's runner, in plan order.
    runners: Vec<Arc<ScenarioRunner>>,
    /// The file's executor.
    file_executor: Arc<E>,
    /// Each scenario's executor, in plan order.
    executors: Vec<Arc<E>>,
    /// The clock every executor reads.
    timer: Arc<T>,
    /// The `env.` values.
    env: Arc<Variables>,
}

impl<E: HttpExecutor, T: Timer> Coordinator<E, T> {
    /// The coordinator of `plan`, with `file` as the file's executor,
    /// `scenarios` holding each scenario's executor in plan order, `timer` as
    /// the clock those executors read, and `env` as the `env.` values.
    ///
    /// It refuses, in this order, and stops at the first: a file-level
    /// `max_request_rate`; then, scenario by scenario in plan order, a
    /// `request_rate` load, then a scenario `max_request_rate`; then a
    /// count of `scenarios` that isn't the plan's count of scenarios. It
    /// builds the file's runner and one runner per scenario, and runs
    /// nothing, reads no clock and sends nothing.
    pub fn new(
        plan: Arc<WorkloadPlan>,
        file: Arc<E>,
        scenarios: Vec<Arc<E>>,
        timer: Arc<T>,
        env: Arc<Variables>,
    ) -> Result<Self, CoordinatorError> {
        if plan.max_request_rate().is_some() {
            return Err(CoordinatorError::RequestRate { scenario: None });
        }
        for (index, scenario) in plan.scenarios().iter().enumerate() {
            if matches!(scenario.load, LoadModel::RequestRate { .. }) {
                return Err(CoordinatorError::RequestRateLoad { scenario: index });
            }
            if scenario.max_request_rate.is_some() {
                return Err(CoordinatorError::RequestRate {
                    scenario: Some(index),
                });
            }
        }
        let expected = plan.scenarios().len();
        if scenarios.len() != expected {
            return Err(CoordinatorError::Executors {
                expected,
                given: scenarios.len(),
            });
        }
        let runners = (0..expected)
            .map(|index| {
                let runner = ScenarioRunner::new(Arc::clone(&plan), index)
                    .expect("the plan has a scenario at every index below its count");
                Arc::new(runner)
            })
            .collect();
        Ok(Self {
            file: FileRunner::new(plan),
            runners,
            file_executor: file,
            executors: scenarios,
            timer,
            env,
        })
    }

    /// Runs the whole file, and gives how each hook and each scenario's users
    /// ended.
    ///
    /// 1. **The file `setup`** runs on the file's executor, reading `env` and
    ///    writing a new `global` store, with the sink
    ///    `sinks.hook(HookRun::FileSetup)`.
    /// 2. **If it completed, every scenario at once.** Each scenario's
    ///    lifecycle is one future, and the run joins them. Its `setup` runs on
    ///    its executor, reading `env` and `global` and writing a new store of
    ///    its own, with the sink `sinks.hook(HookRun::ScenarioSetup(i))`. If
    ///    that completed, its users run through [`ClosedLoad`] or
    ///    [`ArrivalLoad`], as its load model says, with `sinks.users(i)`, its
    ///    runner and executor, the timer, and `env`, `global` and its store,
    ///    each read-only. A load whose users have all ended, and that can
    ///    start no more, ends then, without waiting for the other
    ///    scenarios. Its `teardown` runs whenever its `setup` ran, on its
    ///    executor, reading `env` and `global` and reading and writing
    ///    its store, with the sink `sinks.hook(HookRun::ScenarioTeardown(i))`.
    /// 3. **The file `teardown`** runs once every scenario has ended, or at
    ///    once if the file `setup` failed, on the file's executor, reading
    ///    and writing `global`, with the sink
    ///    `sinks.hook(HookRun::FileTeardown)`. It always runs.
    ///
    /// Each hook runs as its runner gives it, with its own session and its
    /// `hook_timeout`, and gets its sink as it starts. An empty hook completes
    /// at once, so an empty `setup` counts as started and its `teardown`
    /// runs.
    ///
    /// How long it lasts, with the timer waking on time: each hook ends
    /// within its `hook_timeout`, the file's for the file hooks and the
    /// scenario's merged value for a scenario's hooks and its users'. A
    /// scenario lasts at most its `setup`, then its load, then its
    /// `teardown`. Its load starts as its `setup` completes. Under
    /// `closed_vus`, its users end as [`ClosedLoad::run`] says, up to the
    /// longer of an iteration and a `vu_setup`, plus a `vu_teardown`, after
    /// its `duration` or last stage. Under `iteration_rate`, they end as
    /// [`ArrivalLoad::run`] says, up to the longer of its `max_wait` plus an
    /// iteration and a `vu_setup`, plus a `vu_teardown`, after its `duration`
    /// or last stage: with iterations shorter than `hook_timeout`, the
    /// scenario lasts at most its schedule's duration, plus its `max_wait`,
    /// plus four of its `hook_timeout`s. A scenario whose `setup` fails runs
    /// no load. The run lasts at most the file `setup`, then the longest
    /// scenario, then the file `teardown`, so a scenario still in its `setup`
    /// keeps it going whatever the others have done.
    ///
    /// That counts each scenario from the file `setup`'s end, as though the
    /// join polled every scenario then. It polls them in plan order and
    /// stops after one that yields, so a scenario's first poll can wait for
    /// one poll of the run per scenario before it. On a clock only timers
    /// move, that takes no time. On a real one it takes as long as those
    /// polls and the users' tasks they spawned, which adds to the bound as a
    /// late wake does.
    ///
    /// - **Taking the stores back.** The coordinator lends `global` to the
    ///   scenarios, and each scenario's store to its users, as an `Arc`.
    ///   Once the readers have ended, it takes the store back for the
    ///   `teardown`. By then no reader holds it, so it moves: a user's task
    ///   drops its share before it reports its end, and the load's run drops
    ///   its own before it returns. If a reader ever did still hold it,
    ///   the coordinator would copy it rather than fail.
    /// - **The join.** Each scenario's future has a waker of its own, so a
    ///   wake polls only the scenarios that woke, each at most once a poll,
    ///   in the order they woke, and a poll stops right after a scenario that
    ///   woke itself, as a hook's and a scheduler's yields do. The run's
    ///   schedulers share one count of the users started, and the arrivals
    ///   handed out or queued, in its current poll, which the run sets to 0
    ///   as each poll begins, and each yields before the next once the count
    ///   is at 1,024. So one poll of the run starts at most 1,024 users,
    ///   however many scenarios start users at once.
    /// - **Cancelling.** Dropping the future cancels the run. The hook
    ///   running in each scenario is dropped, as its runner's cancelling
    ///   rules give, and so is each scenario's load future, which
    ///   tells its users to stop: each finishes the `vu_setup` or iteration
    ///   it is in and runs its `vu_teardown`, on its own task. No file or
    ///   scenario `teardown` runs.
    /// - **Threads.** The future is `Send` when the executor's and the
    ///   timer's futures are, as the runners' are.
    pub async fn run<P: Spawn, S: RunSinks>(self, spawn: &P, sinks: &S) -> RunEnd
    where
        T: 'static,
    {
        let mut global = Variables::new();
        let file_setup = {
            let mut sink = sinks.hook(HookRun::FileSetup);
            self.file
                .run_setup(
                    &*self.file_executor,
                    &*self.timer,
                    &self.env,
                    &mut global,
                    &mut sink,
                )
                .await
        };
        let scenarios = if file_setup == HookEnd::Completed {
            let shared = Arc::new(global);
            let ends = {
                let starts = Starts::default();
                let mut join =
                    Join::new((0..self.runners.len()).map(|index| {
                        self.scenario(index, Arc::clone(&shared), spawn, sinks, &starts)
                    }));
                poll_fn(|context| {
                    starts.reset();
                    Pin::new(&mut join).poll(context)
                })
                .await
            };
            global = Arc::unwrap_or_clone(shared);
            ends
        } else {
            let unstarted = ScenarioEnd {
                setup: None,
                users: None,
                teardown: None,
            };
            vec![unstarted; self.runners.len()]
        };
        let file_teardown = {
            let mut sink = sinks.hook(HookRun::FileTeardown);
            self.file
                .run_teardown(
                    &*self.file_executor,
                    &*self.timer,
                    &self.env,
                    &mut global,
                    &mut sink,
                )
                .await
        };
        RunEnd {
            file_setup,
            scenarios,
            file_teardown,
        }
    }

    /// Runs the lifecycle of the scenario at `index`: its `setup`, its users
    /// if that completed, and its `teardown`. `starts` is the run's count, for
    /// its current poll, of the users started and the arrivals queued or
    /// handed to a user.
    async fn scenario<P: Spawn, S: RunSinks>(
        &self,
        index: usize,
        global: Arc<Variables>,
        spawn: &P,
        sinks: &S,
        starts: &Starts,
    ) -> ScenarioEnd
    where
        T: 'static,
    {
        let runner = &self.runners[index];
        let executor = &self.executors[index];
        let mut store = Variables::new();
        let setup = {
            let mut sink = sinks.hook(HookRun::ScenarioSetup(index));
            runner
                .run_setup(
                    &**executor,
                    &*self.timer,
                    &self.env,
                    &global,
                    &mut store,
                    &mut sink,
                )
                .await
        };
        let users = if setup == HookEnd::Completed {
            let shared = Arc::new(store);
            let team = Team {
                runner: Arc::clone(runner),
                executor: Arc::clone(executor),
                timer: Arc::clone(&self.timer),
                env: Arc::clone(&self.env),
                global: Arc::clone(&global),
                scenario: Arc::clone(&shared),
            };
            let end = if matches!(runner.scenario().load, LoadModel::ClosedVus(_)) {
                let load = ClosedLoad::new(team).expect("new refused every max_request_rate");
                LoadEnd::Closed(load.run_sharing(spawn, sinks.users(index), starts).await)
            } else {
                let load = ArrivalLoad::new(team)
                    .expect("new refused every request_rate load, and every max_request_rate");
                LoadEnd::Arrivals(load.run_sharing(spawn, sinks.users(index), starts).await)
            };
            store = Arc::unwrap_or_clone(shared);
            Some(end)
        } else {
            None
        };
        let teardown = {
            let mut sink = sinks.hook(HookRun::ScenarioTeardown(index));
            runner
                .run_teardown(
                    &**executor,
                    &*self.timer,
                    &self.env,
                    &global,
                    &mut store,
                    &mut sink,
                )
                .await
        };
        ScenarioEnd {
            setup: Some(setup),
            users,
            teardown: Some(teardown),
        }
    }
}

/// Why [`Coordinator::new`] refused a plan. Its text holds an index or a
/// count, never a value from the plan.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CoordinatorError {
    /// The scenario at this index is `request_rate`, which can't run yet.
    RequestRateLoad {
        /// The scenario's index in the plan.
        scenario: usize,
    },
    /// `scenarios` doesn't hold one executor per scenario.
    Executors {
        /// The plan's count of scenarios.
        expected: usize,
        /// How many executors were given.
        given: usize,
    },
    /// A `max_request_rate` is set: on the scenario at this index, or at
    /// file level for `None`. Phase 5 builds the budget that keeps to it.
    RequestRate {
        /// The scenario's index in the plan, or `None` at file level.
        scenario: Option<usize>,
    },
}

impl fmt::Display for CoordinatorError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::RequestRateLoad { scenario } => write!(
                f,
                "the scenario at index {scenario} is request_rate, which can't run yet"
            ),
            Self::Executors { expected, given } => write!(
                f,
                "expected {expected} scenario executors, one per scenario, and got {given}"
            ),
            Self::RequestRate { scenario: None } => f.write_str(
                "max_request_rate is set at file level, and no budget can keep to it yet",
            ),
            Self::RequestRate {
                scenario: Some(scenario),
            } => write!(
                f,
                "max_request_rate is set on the scenario at index {scenario}, and no budget can keep to it yet"
            ),
        }
    }
}

impl std::error::Error for CoordinatorError {}

/// Which hook run a step sink is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HookRun {
    /// The file `setup`.
    FileSetup,
    /// The file `teardown`.
    FileTeardown,
    /// The `setup` of the scenario at this index.
    ScenarioSetup(usize),
    /// The `teardown` of the scenario at this index.
    ScenarioTeardown(usize),
}

/// Hands out the sinks of a run's hooks and users. It is `Sync`, since the
/// run's future holds `&S` across its awaits and must be `Send`.
pub trait RunSinks: Sync {
    /// Where one hook run's step reports go.
    type Hooks: StepSink + Send;
    /// A scenario's user sinks.
    type Users: UserSinks;

    /// A step sink for one hook run, called as that run starts.
    fn hook(&self, run: HookRun) -> Self::Hooks;

    /// The user sinks of the scenario at index `scenario`, called as its
    /// users start.
    fn users(&self, scenario: usize) -> Arc<Self::Users>;
}

/// How a run ended: each hook's ending, and each scenario's. It holds step
/// numbers and failure categories only, never a stored value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunEnd {
    /// How the file `setup` ended.
    pub file_setup: HookEnd,
    /// How each scenario ended, in plan order.
    pub scenarios: Vec<ScenarioEnd>,
    /// How the file `teardown` ended.
    pub file_teardown: HookEnd,
}

impl RunEnd {
    /// Whether the run failed: a hook failed, a user's `vu_setup` or
    /// `vu_teardown` included, or a user ended uncleanly
    /// ([`LoadEnd::failed`]). A failed iteration doesn't fail the run, and
    /// nor does a dropped or expired arrival: those are for thresholds.
    pub fn failed(&self) -> bool {
        let failed = |end: &HookEnd| matches!(end, HookEnd::Failed { .. });
        failed(&self.file_setup)
            || failed(&self.file_teardown)
            || self.scenarios.iter().any(|scenario| {
                scenario.setup.as_ref().is_some_and(failed)
                    || scenario.teardown.as_ref().is_some_and(failed)
                    || scenario.users.is_some_and(|users| users.failed())
            })
    }
}

/// How one scenario of a run ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScenarioEnd {
    /// How its `setup` ended. `None` when the file `setup` failed, so the
    /// scenario never started.
    pub setup: Option<HookEnd>,
    /// How its users ended. `None` when its `setup` failed or never ran.
    pub users: Option<LoadEnd>,
    /// How its `teardown` ended. `None` only when its `setup` never ran.
    pub teardown: Option<HookEnd>,
}

/// How a scenario's load ended, by its load model.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoadEnd {
    /// A `closed_vus` load.
    Closed(ClosedEnd),
    /// An `iteration_rate` load.
    Arrivals(ArrivalEnd),
}

impl LoadEnd {
    /// Whether the load fails its run: a user ended uncleanly, or a user's
    /// `vu_setup` or `vu_teardown` failed. Dropped and expired arrivals don't
    /// fail it.
    pub fn failed(&self) -> bool {
        let (unfinished, failed_setups, failed_teardowns) = match self {
            Self::Closed(end) => (end.unfinished, end.failed_setups, end.failed_teardowns),
            Self::Arrivals(end) => (end.unfinished, end.failed_setups, end.failed_teardowns),
        };
        unfinished > 0 || failed_setups > 0 || failed_teardowns > 0
    }
}
