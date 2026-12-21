//! A runner for the file-level hooks.

use std::fmt;
use std::sync::Arc;

use super::build::{StepTable, Within, build};
use super::report::StepId;
use crate::plan::{PathSegment, PlanPath, Step, WorkloadPlan};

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
                let keys: &[&str] = match within {
                    Within::Root(0) => &["setup"],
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

    /// The file's `setup` and `teardown`, in numbering order.
    fn roots(&self) -> [&[Step]; 2] {
        [self.plan.setup(), self.plan.teardown()]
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
