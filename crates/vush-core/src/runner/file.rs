//! A runner for the file-level hooks.

use std::fmt;
use std::sync::Arc;

use super::build::{StepTable, Within, build};
use super::hook::run_hook;
use super::inputs::{NONE, Scopes, Variables};
use super::report::{HookEnd, StepId, StepSink};
use super::step::Timer;
use super::walk::{List, Own, Settings};
use crate::plan::{PathSegment, PlanPath, Step, WorkloadPlan};
use crate::protocol::http::HttpExecutor;

/// The index of the file's `setup` among its top-level lists.
const SETUP: usize = 0;
/// The index of the file's `teardown` among its top-level lists.
const TEARDOWN: usize = 1;

/// A plan's file-level `setup` and `teardown`, with their steps numbered,
/// ready to run. It is read-only, so it can be shared. Its hooks take the
/// executor `vush_http::Executors::file()`.
pub struct FileRunner {
    plan: Arc<WorkloadPlan>,
    table: StepTable,
}

impl FileRunner {
    /// Builds a runner for the file-level hooks of `plan`, numbering their
    /// steps: first the `setup`, then the `teardown`, each at any depth, from
    /// 0 in pre-order. It can't fail.
    pub fn new(plan: Arc<WorkloadPlan>) -> Self {
        let table = build(&[plan.setup(), plan.teardown()]);
        Self { plan, table }
    }

    /// The plan this runner reads.
    pub fn plan(&self) -> &WorkloadPlan {
        &self.plan
    }

    /// The step numbered `id`, for a request's `name` and for diagnostics.
    /// A number past the last gives `None`.
    pub fn step(&self, id: StepId) -> Option<&Step> {
        self.table.find(&self.roots(), id.index(), |_, _| {})
    }

    /// The place of the step numbered `id`, spelled as `vush validate`
    /// spells it: `setup[1]`, `teardown[0].repeat.steps[0]` and
    /// `teardown[0].if.else[1]`. A number past the last gives `None`.
    pub fn path(&self, id: StepId) -> Option<PlanPath> {
        let mut segments = Vec::new();
        self.table
            .find(&self.roots(), id.index(), |within, position| {
                // `find` enters the top-level list first, so its segments
                // start the path.
                let keys: &[&str] = match within {
                    Within::Root(SETUP) => &["setup"],
                    Within::Root(_) => &["teardown"],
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

    /// Runs the file-level `setup` once, and gives how it ended. Its steps
    /// run by every rule an iteration's `steps` follow (see
    /// [`ScenarioRunner::run_iteration`]): requests, `wait`, `repeat`, `if`,
    /// `required`, retries, checks, `extract`, and a yield every 16 started
    /// steps.
    ///
    /// - **The caller's part.** `executor` must be the file's executor,
    ///   which for a plan is `vush_http::Executors::file()`, and `timer` the
    ///   clock that executor reads: every deadline the runner gives `send`
    ///   is an instant on `timer`'s clock. The run makes its own session, so
    ///   it can't be handed a user's, and never shares its cookies with
    ///   them or with the `teardown`. Its requests join the plan's
    ///   `base_url` and follow the file-level `http.redirects`. The other
    ///   `http` settings, such as `timeout`, `cookies` and `pool`, belong to
    ///   the executor, which is why it must be the file's. [`Coordinator`]
    ///   does this for a whole run.
    /// - **Values.** `${global.x}` reads `global`, the store passed in, and
    ///   `${env.X}` reads `env`. A step reads `global` as it is when the step
    ///   starts, so it sees what earlier steps wrote or cleared. A step that
    ///   passes writes every name it extracts into `global`, and one that
    ///   fails, for any reason, clears them there. A value larger than the
    ///   file-level `limits.max_variable_size` fails its step as `extract`.
    ///   A step that never started changes nothing. A user's own `${x}`,
    ///   `${vu.id}`, `${vu.iteration}` and `${scenario.x}` have no value
    ///   here. `WorkloadPlan::new` refuses them, so this is only a fallback:
    ///   a request that reads one fails as `unset_variable`, and a `when`
    ///   judges one as a missing variable. A step that would fill in more
    ///   than [`MAX_FILLED_SIZE`](crate::plan::MAX_FILLED_SIZE) from its
    ///   templates fails as `unset_variable` too, and nothing is sent.
    /// - **Limits.** The run reads `timer` once, as it starts, and the
    ///   file-level `limits.hook_timeout` after that reading, lowered to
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
    ///   clock, reports nothing and leaves `global` untouched.
    /// - **Reports.** `sink` is called synchronously, once for each request
    ///   step that started, as soon as the step is judged and before the
    ///   next step starts. `wait`, `repeat` and `if` aren't reported. A sink
    ///   must not wait or block. The reports carry this runner's numbers:
    ///   the `setup`'s from 0, then the `teardown`'s.
    /// - **Cancelling.** Dropping the future cancels the run: the step in
    ///   progress is dropped without a report and changes no value, the
    ///   session is dropped, the executor stays usable, the reports already
    ///   made stay with the sink, and every value already written stays in
    ///   `global`.
    /// - **Threads.** The future is `Send` when the executor's and the
    ///   timer's futures are, and the sink is `Send`.
    ///
    /// [`ScenarioRunner::run_iteration`]: super::ScenarioRunner::run_iteration
    /// [`Coordinator`]: super::Coordinator
    pub async fn run_setup<E: HttpExecutor, T: Timer, S: StepSink>(
        &self,
        executor: &E,
        timer: &T,
        env: &Variables,
        global: &mut Variables,
        sink: &mut S,
    ) -> HookEnd {
        let scopes = Scopes {
            env,
            global: &NONE,
            scenario: &NONE,
        };
        let list = self.list(SETUP);
        run_hook(&list, executor, timer, Own::Global, global, scopes, sink).await
    }

    /// Runs the file-level `teardown` once, and gives how it ended, by every
    /// rule [`run_setup`](Self::run_setup) gives the `setup`, with a session
    /// of its own.
    ///
    /// `global` should be the store the `setup` wrote, so the `teardown`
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
        global: &mut Variables,
        sink: &mut S,
    ) -> HookEnd {
        let scopes = Scopes {
            env,
            global: &NONE,
            scenario: &NONE,
        };
        let list = self.list(TEARDOWN);
        run_hook(&list, executor, timer, Own::Global, global, scopes, sink).await
    }

    /// The file's `setup` and `teardown`, in numbering order.
    fn roots(&self) -> [&[Step]; 2] {
        [self.plan.setup(), self.plan.teardown()]
    }

    /// What the walk runs for top-level list `root`, `SETUP` or `TEARDOWN`,
    /// with the plan's `base_url` and the file-level settings.
    fn list(&self, root: usize) -> List<'_> {
        List {
            table: &self.table,
            steps: self.roots()[root],
            first: self.table.start(root),
            settings: Settings {
                base_url: self.plan.base_url(),
                redirects: self.plan.http().redirects,
                max_variable_size: self.plan.limits().max_variable_size.0,
                hook_timeout: self.plan.limits().hook_timeout,
            },
        }
    }
}

impl fmt::Debug for FileRunner {
    /// Shows how many steps were numbered, never the plan.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FileRunner")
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
        PlanDraft, RepeatStep, RequestStep, RequestTarget, ResourceLimits, Scenario, StatePolicy,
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

    /// A plan whose one scenario has a single step, and these file hooks.
    fn runner(setup: Vec<Step>, teardown: Vec<Step>) -> FileRunner {
        let draft = PlanDraft {
            name: "p".to_owned(),
            base_url: None,
            http: HttpSettings::default(),
            limits: ResourceLimits::default(),
            max_request_rate: None,
            setup,
            teardown,
            thresholds: vec![],
            scenarios: vec![Scenario {
                name: "s0".to_owned(),
                load: LoadModel::ClosedVus(ClosedVusLoad::Fixed {
                    vus: NonZeroU32::MIN,
                    stop: ClosedStop::IterationsPerVu(NonZeroU64::MIN),
                }),
                http: HttpSettings::default(),
                limits: ResourceLimits::default(),
                max_request_rate: None,
                state: StatePolicy::Persist,
                setup: vec![],
                teardown: vec![],
                vu_setup: vec![],
                vu_teardown: vec![],
                steps: vec![get("/a")],
            }],
        };
        FileRunner::new(Arc::new(WorkloadPlan::new(draft).unwrap()))
    }

    fn spelled(runner: &FileRunner, id: usize) -> Option<String> {
        runner.path(StepId::new(id)).map(|path| path.to_string())
    }

    #[test]
    fn file_hooks_are_numbered_setup_then_teardown() {
        let branch = Step::If(IfStep {
            when: Condition::Compare {
                var: "env.FLAG".parse().unwrap(),
                op: Comparison::Exists(true),
            },
            then: vec![get("/t")],
            otherwise: vec![get("/e")],
        });
        let runner = runner(
            vec![get("/s"), Step::Wait(Duration::from_secs(1))],
            vec![branch],
        );
        let expected = [
            "setup[0]",
            "setup[1]",
            "teardown[0]",
            "teardown[0].if.then[0]",
            "teardown[0].if.else[0]",
        ];
        for (id, path) in expected.iter().enumerate() {
            assert_eq!(spelled(&runner, id).as_deref(), Some(*path));
        }
        assert_eq!(runner.step(StepId::new(0)), Some(&get("/s")));
        assert_eq!(runner.step(StepId::new(4)), Some(&get("/e")));
        assert_eq!(runner.path(StepId::new(5)), None);
        assert_eq!(runner.step(StepId::new(5)), None);
        assert_eq!(format!("{runner:?}"), "FileRunner { steps: 5 }");

        let none = self::runner(vec![], vec![]);
        assert_eq!(format!("{none:?}"), "FileRunner { steps: 0 }");
        assert_eq!(none.path(StepId::new(0)), None);
        assert_eq!(none.step(StepId::new(0)), None);
    }

    #[test]
    fn the_file_runner_is_send_and_sync_and_its_debug_hides_the_plan() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<FileRunner>();

        let mut request = get("/s");
        if let Step::Request(step) = &mut request {
            step.headers = vec![(
                "Authorization".to_owned(),
                "Bearer CANARY-7f3a".parse().unwrap(),
            )];
        }
        let shown = format!("{:?}", runner(vec![request], vec![]));
        assert!(!shown.contains("CANARY"));
    }

    #[test]
    fn hook_lists_nested_1000_deep_build_on_a_small_stack() {
        let segments = std::thread::Builder::new()
            .stack_size(2 * 1024 * 1024)
            .spawn(|| {
                let mut steps = vec![get("/deep")];
                for _ in 0..1000 {
                    steps = vec![Step::Repeat(RepeatStep {
                        count: NonZeroU32::MIN,
                        deadline: Duration::from_secs(10),
                        steps,
                    })];
                }
                let deep = runner(vec![], steps);
                let last = StepId::new(deep.table.len() - 1);
                deep.path(last).map(|path| path.segments().len())
            })
            .expect("the thread starts")
            .join()
            .expect("no stack overflow");
        assert_eq!(segments, Some(3002));
    }
}
