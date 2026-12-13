//! The scenario runner over the real executor and servers inside the test
//! process.

use std::num::{NonZeroU32, NonZeroU64};
use std::pin::pin;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use vush_core::plan::{
    ClosedStop, ClosedVusLoad, Expect, HttpSettings, HttpVersion, LoadModel, PlanDraft, RepeatStep,
    RequestStep, RequestTarget, ResourceLimits, Scenario, StatePolicy, Step, WorkloadPlan,
};
use vush_core::protocol::http::HttpExecutor;
use vush_core::protocol::{FailureKind, FailureStage, Outcome};
use vush_core::runner::{
    Iteration, IterationEnd, ScenarioRunner, Scopes, StepFailure, StepReport, UserState, Variables,
    Vu,
};

use crate::common::{
    Frozen, RealClock, executor, expire, method, reply, spawn_h1, spawn_silent_after_head, until,
};

/// A required `GET` of `url`, with a timeout far past any test's clock.
fn get_step(url: String) -> Step {
    Step::Request(Box::new(RequestStep {
        name: None,
        method: method("GET"),
        target: RequestTarget::Url(url.parse().unwrap()),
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

fn optional(step: Step) -> Step {
    let Step::Request(mut request) = step else {
        panic!("not a request step");
    };
    request.required = false;
    Step::Request(request)
}

/// A runner of one scenario with `steps`.
fn runner(steps: Vec<Step>) -> ScenarioRunner {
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
        setup: vec![],
        teardown: vec![],
        vu_setup: vec![],
        vu_teardown: vec![],
        steps,
    };
    let draft = PlanDraft {
        name: "scenarios".to_owned(),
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

/// Serves `500` to `/two` and `200` to the rest, and records each path.
async fn spawn_recording() -> (std::net::SocketAddr, Arc<Mutex<Vec<String>>>) {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let log = seen.clone();
    let addr = spawn_h1(move |request| {
        let path = request.uri().path().to_owned();
        let status = if path == "/two" { 500 } else { 200 };
        log.lock().unwrap().push(path);
        async move { reply(status, &[], "x") }
    })
    .await;
    (addr, seen)
}

async fn run_once(
    runner: &ScenarioRunner,
    executor: &vush_http::Executor,
    reports: &mut Vec<StepReport>,
) -> IterationEnd {
    let mut user = UserState::new(executor.new_session());
    let empty = Variables::new();
    let iteration = Iteration {
        vu: Vu {
            id: NonZeroU32::MIN,
            iteration: 0,
        },
        user: &mut user,
        scopes: Scopes {
            env: &empty,
            global: &empty,
            scenario: &empty,
        },
    };
    runner
        .run_iteration(executor, &RealClock, iteration, &mut |report| {
            reports.push(report);
        })
        .await
}

fn failures(reports: &[StepReport]) -> Vec<Option<StepFailure>> {
    reports.iter().map(|report| report.failure).collect()
}

/// A required step that answers `500` ends the iteration: the third step
/// is never sent.
#[tokio::test(flavor = "multi_thread")]
async fn a_failed_required_step_stops_the_iteration_on_the_wire() {
    let (addr, seen) = spawn_recording().await;
    let runner = runner(
        ["one", "two", "three"]
            .map(|path| get_step(format!("http://{addr}/{path}")))
            .into(),
    );
    let executor = executor(HttpVersion::Http1);
    let mut reports = Vec::new();
    let end = run_once(&runner, &executor, &mut reports).await;

    assert_eq!(reports.len(), 2);
    let IterationEnd::Failed { step, failure } = end else {
        panic!("expected Failed, got {end:?}");
    };
    assert_eq!(step, reports[1].step);
    assert_eq!(failure, StepFailure::Status);
    assert_eq!(failures(&reports), [None, Some(StepFailure::Status)]);
    assert_eq!(*seen.lock().unwrap(), ["/one", "/two"]);
}

/// An optional step's failure is reported, and the iteration goes on over
/// the same connection.
#[tokio::test(flavor = "multi_thread")]
async fn an_optional_failure_lets_the_next_step_run_on_the_wire() {
    let (addr, seen) = spawn_recording().await;
    let steps = vec![
        get_step(format!("http://{addr}/one")),
        optional(get_step(format!("http://{addr}/two"))),
        get_step(format!("http://{addr}/three")),
    ];
    let runner = runner(steps);
    let executor = executor(HttpVersion::Http1);
    let mut reports = Vec::new();
    let end = run_once(&runner, &executor, &mut reports).await;

    assert_eq!(end, IterationEnd::Completed);
    assert_eq!(failures(&reports), [None, Some(StepFailure::Status), None]);
    assert_eq!(*seen.lock().unwrap(), ["/one", "/two", "/three"]);
    let connections: Vec<_> = reports
        .iter()
        .flat_map(|report| report.record.as_ref().unwrap().attempts())
        .flat_map(|attempt| attempt.hops())
        .map(|hop| hop.connection)
        .collect();
    assert_eq!(connections.len(), 3);
    assert!(connections[0].is_some());
    assert!(connections.iter().all(|c| *c == connections[0]));
}

/// A `repeat`'s deadline cuts a request whose server sent nothing back.
/// The clock is frozen, and the test moves it to the deadline only once the
/// server has read the request's head.
#[tokio::test(start_paused = true)]
async fn a_repeat_deadline_cuts_a_silent_response() {
    let _frozen = Frozen::new();
    let mut silent = spawn_silent_after_head().await;
    let deadline = Duration::from_millis(300);
    let runner = runner(vec![Step::Repeat(RepeatStep {
        count: NonZeroU32::MIN,
        deadline,
        steps: vec![get_step(format!("http://{}/", silent.addr))],
    })]);
    let executor = executor(HttpVersion::Auto);
    let mut reports = Vec::new();
    let mut user = UserState::new(executor.new_session());
    let empty = Variables::new();
    let iteration = Iteration {
        vu: Vu {
            id: NonZeroU32::MIN,
            iteration: 0,
        },
        user: &mut user,
        scopes: Scopes {
            env: &empty,
            global: &empty,
            scenario: &empty,
        },
    };
    let end = {
        let mut sink = |report| reports.push(report);
        let mut running = pin!(runner.run_iteration(&executor, &RealClock, iteration, &mut sink));
        until(&mut running, silent.head_read()).await;
        expire(running, deadline).await
    };

    let IterationEnd::Failed { step, failure } = end else {
        panic!("expected Failed, got {end:?}");
    };
    assert_eq!(step.index(), 0);
    assert_eq!(failure, StepFailure::Deadline);
    assert_eq!(failures(&reports), [Some(StepFailure::Deadline)]);
    let attempts = reports[0].record.as_ref().unwrap().attempts();
    assert_eq!(
        attempts.last().unwrap().outcome(),
        Outcome::Failed {
            kind: FailureKind::Timeout,
            stage: FailureStage::Headers
        }
    );
}
