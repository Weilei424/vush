//! A runner for one scenario's steps.

use std::fmt;
use std::sync::Arc;

use super::build::{RunnerError, StepTable, build, steps_path};
use super::inputs::Iteration;
use super::report::{IterationEnd, StepId, StepSink};
use super::step::Timer;
use super::walk::walk;
use crate::plan::{PathSegment, PlanPath, Scenario, Step, WorkloadPlan};
use crate::protocol::http::HttpExecutor;

/// One scenario of a plan, with its steps numbered and checked, ready to
/// run. It is read-only, so many users can share it.
pub struct ScenarioRunner {
    plan: Arc<WorkloadPlan>,
    index: usize,
    table: StepTable,
}

impl ScenarioRunner {
    /// Builds a runner for scenario `scenario` of `plan`. It refuses what
    /// can't run yet before any traffic is sent.
    pub fn new(plan: Arc<WorkloadPlan>, scenario: usize) -> Result<Self, RunnerError> {
        let found = plan
            .scenarios()
            .get(scenario)
            .ok_or(RunnerError::NoScenario)?;
        let table = build(found, scenario)?;
        Ok(Self {
            plan,
            index: scenario,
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

    /// The step numbered `id`, for a request's `name` and for diagnostics.
    /// A number past the last gives `None`.
    pub fn step(&self, id: StepId) -> Option<&Step> {
        self.table.find(&self.scenario().steps, id.index(), |_| {})
    }

    /// The place of the step numbered `id` in its list, such as
    /// `scenarios[0].steps[1].repeat.steps[0]`, without the step's kind. A
    /// number past the last gives `None`.
    pub fn path(&self, id: StepId) -> Option<PlanPath> {
        let mut segments = steps_path(self.index);
        let mut nested = false;
        self.table
            .find(&self.scenario().steps, id.index(), |position| {
                if nested {
                    segments.push(PathSegment::Key("repeat".to_owned()));
                    segments.push(PathSegment::Key("steps".to_owned()));
                }
                nested = true;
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
    ///   executor fails `send` as `invalid_request`.
    /// - **References.** A request's `${...}` references, and those of its
    ///   `expect` text, read the user's variables, `iteration.scopes` and
    ///   `iteration.vu`. The whole request and that text are filled in
    ///   once, before the first attempt, so a check reads the variables as
    ///   they were before the step. Every retry sends that same request, and
    ///   the step is judged once, on its last attempt's response. A
    ///   step with a reference that can't be filled fails as
    ///   `unset_variable`: nothing is sent, and its report has no record. A
    ///   reference can't be filled when its name has no value, when text is
    ///   wanted and its value has none (a `null`, or a value that can't be
    ///   written as JSON), when it would nest a `json` body past 128 levels,
    ///   or when it is a whole `"${x}"` in `equals` or `not_equals` whose
    ///   value nests past 128 levels or holds a number that isn't finite.
    ///   The plan's `base_url` is read only for a request that uses `path`.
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
    ///   iteration reads them.
    /// - **Reports.** `sink` is called synchronously, once for each request
    ///   step that started, as soon as the step is judged and before the
    ///   next step starts. `wait` and `repeat` aren't reported. A sink must
    ///   not wait or block.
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
    ///   exactly at its limit finishes normally. The iteration's `steps` have
    ///   no limit of their own.
    /// - **Cancelling.** Dropping the future cancels the iteration: the step
    ///   in progress is dropped without a report and changes no variable, the
    ///   executor and the session stay usable, and the reports already made
    ///   stay with the sink.
    /// - **Threads.** The future is `Send` when the executor's and the
    ///   timer's futures are, and the sink is `Send`.
    pub async fn run_iteration<E: HttpExecutor, T: Timer, S: StepSink>(
        &self,
        executor: &E,
        timer: &T,
        mut iteration: Iteration<'_, E::Session>,
        sink: &mut S,
    ) -> IterationEnd {
        walk(self, executor, timer, &mut iteration, sink, None).await
    }

    /// The step table, for the walk.
    pub(super) fn table(&self) -> &StepTable {
        &self.table
    }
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
