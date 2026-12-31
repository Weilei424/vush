//! A runner for one scenario's steps.

use std::fmt;
use std::sync::Arc;

use super::build::{RunnerError, StepTable, Within, build, scenario_path};
use super::hook::{run_hook, run_user_hook};
use super::inputs::{Iteration, NONE, Scopes, Variables};
use super::report::{HookEnd, IterationEnd, StepId, StepSink};
use super::step::Timer;
use super::walk::{List, Own, Settings, State, walk};
use crate::plan::{PathSegment, PlanPath, Scenario, StatePolicy, Step, WorkloadPlan};
use crate::protocol::http::HttpExecutor;

/// The index of the scenario's `steps` among its top-level lists.
const STEPS: usize = 0;
/// The index of the scenario's `setup` among its top-level lists.
const SETUP: usize = 1;
/// The index of the scenario's `teardown` among its top-level lists.
const TEARDOWN: usize = 2;
/// The index of the scenario's `vu_setup` among its top-level lists.
const VU_SETUP: usize = 3;
/// The index of the scenario's `vu_teardown` among its top-level lists.
const VU_TEARDOWN: usize = 4;

/// One scenario of a plan, with its steps and hooks numbered, ready to run.
/// It is read-only, so many users can share it.
pub struct ScenarioRunner {
    plan: Arc<WorkloadPlan>,
    index: usize,
    state: StatePolicy,
    table: StepTable,
}

impl ScenarioRunner {
    /// Builds a runner for scenario `scenario` of `plan`, numbering its
    /// steps: first its `steps`, then its `setup`, its `teardown`, its
    /// `vu_setup` and its `vu_teardown`, each at any depth, from 0 in
    /// pre-order. Every step a plan holds can run, `if` included, so the only
    /// error is a plan with no scenario at that index.
    pub fn new(plan: Arc<WorkloadPlan>, scenario: usize) -> Result<Self, RunnerError> {
        let found = plan
            .scenarios()
            .get(scenario)
            .ok_or(RunnerError::NoScenario)?;
        let table = build(&[
            &found.steps,
            &found.setup,
            &found.teardown,
            &found.vu_setup,
            &found.vu_teardown,
        ]);
        let state = found.state;
        Ok(Self {
            plan,
            index: scenario,
            state,
            table,
        })
    }

    /// The plan this runner reads.
    pub fn plan(&self) -> &WorkloadPlan {
        &self.plan
    }

    /// The scenario this runner runs.
    pub fn scenario(&self) -> &Scenario {
        self.plan
            .scenarios()
            .get(self.index)
            .expect("`new` checked that the plan has this scenario")
    }

    /// What the scenario's `state` says about a user's variables and session
    /// between iterations. [`User`](super::User) applies it.
    pub fn state(&self) -> StatePolicy {
        self.state
    }

    /// The index of the scenario this runner runs, in its plan.
    pub(crate) fn index(&self) -> usize {
        self.index
    }

    /// The step numbered `id`, for a request's `name` and for diagnostics.
    /// A number past the last gives `None`.
    pub fn step(&self, id: StepId) -> Option<&Step> {
        self.table.find(&self.roots(), id.index(), |_, _| {})
    }

    /// The scenario's `steps`, `setup`, `teardown`, `vu_setup` and
    /// `vu_teardown`, in numbering order.
    fn roots(&self) -> [&[Step]; 5] {
        let scenario = self.scenario();
        [
            &scenario.steps,
            &scenario.setup,
            &scenario.teardown,
            &scenario.vu_setup,
            &scenario.vu_teardown,
        ]
    }

    /// The place of the step numbered `id` in its list, without the step's
    /// kind, spelled as `vush validate` spells it: a `repeat`'s steps as
    /// `scenarios[0].steps[1].repeat.steps[0]`, and an `if`'s branches as
    /// `scenarios[0].steps[2].if.then[0]` and
    /// `scenarios[0].steps[2].if.else[1]`. A hook's steps are spelled the
    /// same way under `setup`, `teardown`, `vu_setup` and `vu_teardown`:
    /// `scenarios[0].setup[1]`, `scenarios[0].teardown[0].repeat.steps[0]` and
    /// `scenarios[0].vu_setup[0]`. A number past the last gives `None`.
    pub fn path(&self, id: StepId) -> Option<PlanPath> {
        let mut segments = Vec::new();
        self.table
            .find(&self.roots(), id.index(), |within, position| {
                // `find` enters the top-level list first, so its segments
                // start the path.
                let keys: &[&str] = match within {
                    Within::Root(root) => {
                        let key = ["steps", "setup", "teardown", "vu_setup", "vu_teardown"][root];
                        segments.extend(scenario_path(self.index, key));
                        &[]
                    }
                    Within::Repeat => &["repeat", "steps"],
                    Within::Then => &["if", "then"],
                    Within::Else => &["if", "else"],
                };
                for &key in keys {
                    segments.push(PathSegment::Key(key.to_owned()));
                }
                segments.push(PathSegment::Index(position));
            })?;
        Some(PlanPath::new(segments))
    }

    /// Runs one iteration of the scenario's `steps`, and gives how it ended.
    ///
    /// - **The caller's part.** `executor` must be the scenario's executor,
    ///   which for a plan is `vush_http::Executors::scenario(index)`,
    ///   `iteration.user.session` a session that executor made, and `timer`
    ///   the clock that executor reads, tokio's for `vush_http`: every
    ///   deadline the runner gives `send` is an instant on `timer`'s clock.
    ///   The runner can't check any of these: a session from another
    ///   executor fails `send` as `invalid_request`. [`Coordinator`] does
    ///   this for a whole run.
    /// - **References.** A request's `${...}` references, and those of its
    ///   `expect` text, read the user's variables, `iteration.scopes` and
    ///   `iteration.vu`. The whole request and that text are filled in
    ///   once, before the first attempt, so a check reads the variables as
    ///   they were before the step. Every retry sends that same request, and
    ///   the step is judged once, on its last attempt's response. A
    ///   step with a reference that can't be filled fails as
    ///   `unset_variable`: nothing is sent, and its report has no record. A
    ///   reference can't be filled when its name has no value, when text is
    ///   wanted and its value is `null`, which has none, or when it would
    ///   nest a `json` body past 128 levels.
    ///   A step whose request and `expect` text together would fill in more
    ///   than [`MAX_FILLED_SIZE`](crate::plan::MAX_FILLED_SIZE) from their
    ///   templates fails the same way, and nothing is sent.
    ///   The plan's `base_url` is read only for a request that uses `path`.
    /// - **Conditions.** An `if` judges its `when` once, as it starts,
    ///   against the variables as they are then, so it sees what the steps
    ///   before it wrote or cleared. A comparison reads its `var` from the
    ///   same values as a reference, and fills its value as a check's is
    ///   filled. `all` and `any` judge left to right and stop at the first
    ///   condition that decides them, so a condition past it is never read.
    ///   When `when` holds, the `if` runs its `then` steps, and otherwise
    ///   its `else` steps; an empty `else` moves on to the step after the
    ///   `if`. A comparison other than `exists` on a variable with no value,
    ///   or one whose value can't be filled, can't be judged: the iteration
    ///   ends at once as `Failed`, naming the `if`, with `unset_variable`.
    ///   So does a `when` that would fill in more than `MAX_FILLED_SIZE`, a
    ///   budget of its own, apart from the steps around it. No branch step
    ///   runs, no variable changes and nothing is reported.
    /// - **Checks.** A step's final response is judged by its status, then
    ///   its `body_contains`, then each of its `expect.json` checks in
    ///   order, and the first that fails gives the step's category. Its
    ///   `extract` comes after them.
    /// - **Variables.** A step's `extract` takes its values from the step's
    ///   final response, once its checks passed. A step that passes writes
    ///   all of them to `iteration.user.variables`, and one that fails, for
    ///   any reason, required or not, clears every variable it extracts. Both
    ///   happen before the step is reported. A step that never started
    ///   changes none. The variables stay with the user, so the next
    ///   iteration reads them, unless [`User`](super::User) restores its
    ///   copy of the state first, under `reset_each_iteration`.
    /// - **Reports.** `sink` is called synchronously, once for each request
    ///   step that started, as soon as the step is judged and before the
    ///   next step starts. `wait`, `repeat` and `if` aren't reported. A sink
    ///   must not wait or block.
    /// - **Endings.** The iteration is `Completed` when its `steps` ran to
    ///   the end, even if optional steps failed. A failed required step ends
    ///   it at once, wherever it is, as `Failed` naming that step and its
    ///   category (unless it fails as `deadline`; see Limits).
    /// - **Limits.** A `repeat`'s `deadline` is a hard limit on everything
    ///   inside it, timed on `timer`'s clock from when the `repeat` starts:
    ///   attempts, retry delays and `wait`s end by it. A delay or `wait` it
    ///   bounds is armed at an instant, so one armed late still ends by it.
    ///   A request step it cuts short that would fail fails as `deadline`,
    ///   required or not, and ends the iteration as `Failed`, naming the
    ///   outermost `repeat` whose deadline passed. A step that passed stays
    ///   passed. A `wait` it shortens, or a step due with no time left, ends
    ///   the iteration the same way. So does a step that ends after the
    ///   limit, even a loop's last, unless a required step's own failure
    ///   ended the iteration first. A request step's end is read before its
    ///   report, and that reading decides whether the step ended past the
    ///   limit and which `repeat` the ending names. The time the sink takes
    ///   counts against the step due next. A loop whose last step ends
    ///   exactly at its limit finishes normally. An `if` due with no time
    ///   left doesn't start, so the limit ends the iteration before its
    ///   `when` is judged. The branch an `if` chose keeps to the limit around
    ///   the `if`, and has no deadline of its own, so an `if` is never the
    ///   `repeat` a limit's ending names. The iteration's `steps` have no
    ///   limit of their own.
    /// - **Cancelling.** Dropping the future cancels the iteration: the step
    ///   in progress is dropped without a report and changes no variable, the
    ///   executor and the session stay usable, and the reports already made
    ///   stay with the sink.
    /// - **Threads.** The future is `Send` when the executor's and the
    ///   timer's futures are, and the sink is `Send`.
    ///
    /// [`Coordinator`]: super::Coordinator
    pub async fn run_iteration<E: HttpExecutor, T: Timer, S: StepSink>(
        &self,
        executor: &E,
        timer: &T,
        iteration: Iteration<'_, E::Session>,
        sink: &mut S,
    ) -> IterationEnd {
        let Iteration { vu, user, scopes } = iteration;
        let mut state = State {
            session: &mut user.session,
            own: Own::User(vu),
            store: &mut user.variables,
            scopes,
        };
        walk(&self.list(STEPS), executor, timer, &mut state, sink, None).await
    }

    /// Runs the scenario's `setup` once, and gives how it ended. Its steps
    /// run by every rule [`run_iteration`](Self::run_iteration) gives an
    /// iteration's `steps`: requests, `wait`, `repeat`, `if`, `required`,
    /// retries, checks, `extract`, and a yield every 16 started steps.
    ///
    /// - **The caller's part.** `executor` must be the scenario's executor,
    ///   which for a plan is `vush_http::Executors::scenario(index)`, and
    ///   `timer` the clock that executor reads: every deadline the runner
    ///   gives `send` is an instant on `timer`'s clock. The run makes its
    ///   own session, so it can't be handed a user's, and never shares its
    ///   cookies with them or with the `teardown`. Its requests join the
    ///   plan's `base_url` and follow the scenario's merged `http.redirects`.
    ///   The other `http` settings, such as `timeout`, `cookies` and `pool`,
    ///   belong to the executor, which is why it must be the scenario's.
    ///   [`Coordinator`] does this for a whole run.
    /// - **Values.** `${scenario.x}` reads `scenario`, the store passed in,
    ///   `${global.x}` reads `global`, read only, and `${env.X}` reads `env`.
    ///   A step reads `scenario` as it is when the step starts, so it sees
    ///   what earlier steps wrote or cleared. A step that passes writes every
    ///   name it extracts into `scenario`, and one that fails, for any
    ///   reason, clears them there. A value larger than the scenario's
    ///   merged `limits.max_variable_size` fails its step as `extract`. A
    ///   step that never started changes nothing. A user's own `${x}`,
    ///   `${vu.id}` and `${vu.iteration}` have no value here.
    ///   `WorkloadPlan::new` refuses them, so this is only a fallback: a
    ///   request that reads one fails as `unset_variable`, and a `when`
    ///   judges one as a missing variable. A step that would fill in more
    ///   than [`MAX_FILLED_SIZE`](crate::plan::MAX_FILLED_SIZE) from its
    ///   templates fails as `unset_variable` too, and nothing is sent.
    /// - **Limits.** The run reads `timer` once, as it starts, and the
    ///   scenario's merged `limits.hook_timeout` after that reading, lowered to
    ///   [`MAX_DURATION`](crate::plan::MAX_DURATION), is a hard limit on the
    ///   whole run, with every rule a `repeat`'s `deadline` has. When that is
    ///   still too long to add to the clock, the limit is found by halving it
    ///   until it fits, so it stays finite. A step due with no time left, a
    ///   request step it cuts short that would fail, required or not, a `wait`
    ///   it shortens, and a step that ends past it all end the run as `Failed`
    ///   with `deadline`, except a required step that failed on its own, which
    ///   ends the run with its own failure. A step that passed stays passed,
    ///   and one that ends exactly at the limit doesn't end the run. The ending
    ///   names the outermost `repeat` whose own deadline has passed by the
    ///   reading that ended the run. When none has, it names the step of the
    ///   `setup` itself that was running or due, which may be a request, a
    ///   `wait`, a `repeat` or an `if`: an `if` stays the running step while
    ///   its branch runs.
    /// - **Endings.** The run is `Completed` when the `setup` ran to the end,
    ///   even if optional steps failed. It is `Failed` at its first failed
    ///   required step, at an `if` whose `when` can't be judged or would
    ///   fill in more than its own budget of `MAX_FILLED_SIZE`
    ///   (`unset_variable`, naming the `if`), and at its limit (`deadline`).
    ///   An empty `setup` completes at once: it makes no session, reads no
    ///   clock, reports nothing and leaves `scenario` untouched.
    /// - **Reports.** `sink` is called synchronously, once for each request
    ///   step that started, as soon as the step is judged and before the
    ///   next step starts. `wait`, `repeat` and `if` aren't reported. A sink
    ///   must not wait or block. The reports carry this runner's numbers,
    ///   where the `setup` is numbered after the `steps` and before the
    ///   `teardown`.
    /// - **Cancelling.** Dropping the future cancels the run: the step in
    ///   progress is dropped without a report and changes no value, the
    ///   session is dropped, the executor stays usable, the reports already
    ///   made stay with the sink, and every value already written stays in
    ///   `scenario`.
    /// - **Threads.** The future is `Send` when the executor's and the
    ///   timer's futures are, and the sink is `Send`.
    ///
    /// [`Coordinator`]: super::Coordinator
    pub async fn run_setup<E: HttpExecutor, T: Timer, S: StepSink>(
        &self,
        executor: &E,
        timer: &T,
        env: &Variables,
        global: &Variables,
        scenario: &mut Variables,
        sink: &mut S,
    ) -> HookEnd {
        let scopes = Scopes {
            env,
            global,
            scenario: &NONE,
        };
        let list = self.list(SETUP);
        run_hook(
            &list,
            executor,
            timer,
            Own::Scenario,
            scenario,
            scopes,
            sink,
        )
        .await
    }

    /// Runs the scenario's `teardown` once, and gives how it ended, by every
    /// rule [`run_setup`](Self::run_setup) gives the `setup`, with a session
    /// of its own.
    ///
    /// `scenario` should be the store the `setup` wrote, so the `teardown`
    /// reads what the `setup` left, even when it failed or was cancelled
    /// partway, and what its own earlier steps wrote. Its steps are
    /// numbered after the `setup`'s. Read `teardown` for `setup` in
    /// `run_setup`'s rules; the `teardown` writes into, and reads, the same
    /// store its `setup` filled.
    pub async fn run_teardown<E: HttpExecutor, T: Timer, S: StepSink>(
        &self,
        executor: &E,
        timer: &T,
        env: &Variables,
        global: &Variables,
        scenario: &mut Variables,
        sink: &mut S,
    ) -> HookEnd {
        let scopes = Scopes {
            env,
            global,
            scenario: &NONE,
        };
        let list = self.list(TEARDOWN);
        run_hook(
            &list,
            executor,
            timer,
            Own::Scenario,
            scenario,
            scopes,
            sink,
        )
        .await
    }

    /// Runs the `vu_setup` of the user in `iteration` once, on its session
    /// and variables. [`User::run_vu_setup`](super::User::run_vu_setup) gives
    /// the rules.
    pub(super) async fn run_vu_setup<E: HttpExecutor, T: Timer, S: StepSink>(
        &self,
        executor: &E,
        timer: &T,
        iteration: Iteration<'_, E::Session>,
        sink: &mut S,
    ) -> HookEnd {
        let list = self.list(VU_SETUP);
        run_on_user(&list, executor, timer, iteration, sink).await
    }

    /// The same for the user's `vu_teardown`.
    pub(super) async fn run_vu_teardown<E: HttpExecutor, T: Timer, S: StepSink>(
        &self,
        executor: &E,
        timer: &T,
        iteration: Iteration<'_, E::Session>,
        sink: &mut S,
    ) -> HookEnd {
        let list = self.list(VU_TEARDOWN);
        run_on_user(&list, executor, timer, iteration, sink).await
    }

    /// What the walk runs for top-level list `root`, one of `STEPS`, `SETUP`,
    /// `TEARDOWN`, `VU_SETUP` and `VU_TEARDOWN`, with the plan's `base_url`
    /// and the scenario's merged settings.
    pub(super) fn list(&self, root: usize) -> List<'_> {
        let scenario = self.scenario();
        List {
            table: &self.table,
            steps: self.roots()[root],
            first: self.table.start(root),
            settings: Settings {
                base_url: self.plan.base_url(),
                redirects: scenario.http.redirects,
                max_variable_size: scenario.limits.max_variable_size.0,
                hook_timeout: scenario.limits.hook_timeout,
            },
        }
    }
}

/// Runs the hook `list` on the user's state in `iteration`.
async fn run_on_user<E: HttpExecutor, T: Timer, S: StepSink>(
    list: &List<'_>,
    executor: &E,
    timer: &T,
    iteration: Iteration<'_, E::Session>,
    sink: &mut S,
) -> HookEnd {
    let Iteration { vu, user, scopes } = iteration;
    let mut state = State {
        session: &mut user.session,
        own: Own::User(vu),
        store: &mut user.variables,
        scopes,
    };
    run_user_hook(list, executor, timer, &mut state, sink).await
}

impl fmt::Debug for ScenarioRunner {
    /// Shows the scenario's index and how many steps were numbered, never
    /// the plan.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ScenarioRunner")
            .field("scenario", &self.index)
            .field("steps", &self.table.len())
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use std::num::{NonZeroU32, NonZeroU64};
    use std::time::Duration;

    use super::*;
    use crate::plan::{
        ClosedStop, ClosedVusLoad, Comparison, Condition, Expect, HttpSettings, IfStep, LoadModel,
        PlanDraft, RepeatStep, RequestStep, RequestTarget, ResourceLimits, StatePolicy,
    };

    fn get(path: &str) -> Step {
        Step::Request(Box::new(RequestStep {
            name: None,
            method: "GET".parse().unwrap(),
            target: RequestTarget::Url(format!("http://127.0.0.1{path}").parse().unwrap()),
            query: vec![],
            headers: vec![],
            body: None,
            timeout: Duration::from_secs(30),
            required: true,
            retry: None,
            expect: Expect::default(),
            extract: vec![],
        }))
    }

    fn repeat(count: u32, steps: Vec<Step>) -> Step {
        Step::Repeat(RepeatStep {
            count: NonZeroU32::new(count).unwrap(),
            deadline: Duration::from_secs(10),
            steps,
        })
    }

    fn branch(then: Vec<Step>, otherwise: Vec<Step>) -> Step {
        Step::If(IfStep {
            when: Condition::Compare {
                var: "env.FLAG".parse().unwrap(),
                op: Comparison::Exists(true),
            },
            then,
            otherwise,
        })
    }

    fn runner(steps: Vec<Step>, setup: Vec<Step>, teardown: Vec<Step>) -> ScenarioRunner {
        let scenario = Scenario {
            name: "s0".to_owned(),
            load: LoadModel::ClosedVus(ClosedVusLoad::Fixed {
                vus: NonZeroU32::MIN,
                stop: ClosedStop::IterationsPerVu(NonZeroU64::MIN),
            }),
            http: HttpSettings::default(),
            limits: ResourceLimits::default(),
            max_request_rate: None,
            state: StatePolicy::Persist,
            setup,
            teardown,
            vu_setup: vec![],
            vu_teardown: vec![],
            steps,
        };
        let draft = PlanDraft {
            name: "p".to_owned(),
            base_url: None,
            http: HttpSettings::default(),
            limits: ResourceLimits::default(),
            max_request_rate: None,
            setup: vec![],
            teardown: vec![],
            thresholds: vec![],
            scenarios: vec![scenario],
        };
        ScenarioRunner::new(Arc::new(WorkloadPlan::new(draft).unwrap()), 0).unwrap()
    }

    fn spelled(runner: &ScenarioRunner, id: usize) -> Option<String> {
        runner.path(StepId::new(id)).map(|path| path.to_string())
    }

    #[test]
    fn hook_steps_are_numbered_after_steps() {
        let runner = runner(
            vec![get("/a"), repeat(2, vec![get("/b")])],
            vec![get("/s"), branch(vec![get("/t")], vec![get("/e")])],
            vec![repeat(1, vec![get("/x"), get("/y")])],
        );
        let expected = [
            "scenarios[0].steps[0]",
            "scenarios[0].steps[1]",
            "scenarios[0].steps[1].repeat.steps[0]",
            "scenarios[0].setup[0]",
            "scenarios[0].setup[1]",
            "scenarios[0].setup[1].if.then[0]",
            "scenarios[0].setup[1].if.else[0]",
            "scenarios[0].teardown[0]",
            "scenarios[0].teardown[0].repeat.steps[0]",
            "scenarios[0].teardown[0].repeat.steps[1]",
        ];
        for (id, path) in expected.iter().enumerate() {
            assert_eq!(spelled(&runner, id).as_deref(), Some(*path));
        }
        assert_eq!(runner.path(StepId::new(10)), None);
        assert_eq!(runner.step(StepId::new(3)), Some(&get("/s")));
        assert_eq!(runner.step(StepId::new(9)), Some(&get("/y")));
        assert_eq!(runner.step(StepId::new(10)), None);
        assert_eq!(
            format!("{runner:?}"),
            "ScenarioRunner { scenario: 0, steps: 10 }"
        );
    }

    #[test]
    fn an_empty_setup_leaves_the_teardown_right_after_the_steps() {
        let runner = runner(
            vec![get("/a"), repeat(2, vec![get("/b")])],
            vec![],
            vec![get("/x")],
        );
        assert_eq!(
            spelled(&runner, 3).as_deref(),
            Some("scenarios[0].teardown[0]")
        );
        assert_eq!(runner.step(StepId::new(3)), Some(&get("/x")));
        assert_eq!(runner.table.start(1), 3);
        assert_eq!(runner.table.start(2), 3);
    }

    #[test]
    fn a_scenario_setup_nested_1000_deep_builds_on_a_small_stack() {
        let segments = std::thread::Builder::new()
            .stack_size(2 * 1024 * 1024)
            .spawn(|| {
                let mut steps = vec![get("/deep")];
                for _ in 0..1000 {
                    steps = vec![repeat(1, steps)];
                }
                let deep = runner(vec![get("/a")], steps, vec![]);
                let last = StepId::new(deep.table.len() - 1);
                deep.path(last).map(|path| path.segments().len())
            })
            .expect("the thread starts")
            .join()
            .expect("no stack overflow");
        assert_eq!(segments, Some(3004));
    }
}
