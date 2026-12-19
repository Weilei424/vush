//! The scenario runner's public pieces.

use std::collections::VecDeque;
use std::num::{NonZeroU32, NonZeroU64};
use std::pin::pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Wake, Waker};
use std::time::{Duration, Instant};

use vush_core::plan::{
    Body, ByteSize, ClosedStop, ClosedVusLoad, Comparison, Condition, Expect, ExtractSource,
    Extraction, HttpSettings, IfStep, JsonAssertion, JsonNumber, JsonTemplate, LoadModel,
    PlanDraft, RepeatStep, RequestStep, RequestTarget, ResourceLimits, RetryPolicy, Scenario,
    StatePolicy, StatusMatch, Step, Template, VarRef, WorkloadPlan,
};
use vush_core::protocol::http::{
    HttpBody, HttpExecutor, HttpHop, HttpRequest, HttpResponse, RequestUrl, WireVersion,
};
use vush_core::protocol::{
    BodySizes, Failure, FailureKind, FailureStage, HopTiming, JsonValue, Outcome,
};
use vush_core::runner::{
    Iteration, IterationEnd, RunnerError, ScenarioRunner, Scopes, StepFailure, StepReport, Timer,
    Unsupported, UserState, Variables, Vu,
};

#[path = "scenario/checks.rs"]
mod checks;
#[path = "scenario/extraction.rs"]
mod extraction;
#[path = "scenario/variables.rs"]
mod variables;

#[test]
fn step_failure_labels_are_stable() {
    assert_eq!(
        StepFailure::ALL.map(StepFailure::label),
        [
            "unset_variable",
            "no_response",
            "status",
            "body_contains",
            "json",
            "truncated",
            "extract",
            "deadline",
        ]
    );
    for failure in StepFailure::ALL {
        assert_eq!(failure.to_string(), failure.label());
    }
}

fn tpl(text: &str) -> Template {
    text.parse().unwrap()
}

fn request(url: &str) -> RequestStep {
    RequestStep {
        name: None,
        method: "GET".parse().unwrap(),
        target: RequestTarget::Url(tpl(url)),
        query: vec![],
        headers: vec![],
        body: None,
        timeout: Duration::from_secs(30),
        required: true,
        retry: None,
        expect: Expect::default(),
        extract: vec![],
    }
}

fn get(path: &str) -> Step {
    Step::Request(Box::new(request(&format!("http://127.0.0.1{path}"))))
}

fn wait(duration: Duration) -> Step {
    Step::Wait(duration)
}

fn repeat(count: u32, deadline: Duration, steps: Vec<Step>) -> Step {
    Step::Repeat(RepeatStep {
        count: NonZeroU32::new(count).unwrap(),
        deadline,
        steps,
    })
}

fn with(step: Step, change: impl FnOnce(&mut RequestStep)) -> Step {
    let Step::Request(mut request) = step else {
        panic!("not a request step");
    };
    change(&mut request);
    Step::Request(request)
}

fn scenario(steps: Vec<Step>) -> Scenario {
    Scenario {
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
    }
}

fn draft(base_url: Option<&str>, scenarios: Vec<Scenario>) -> PlanDraft {
    PlanDraft {
        name: "p".to_owned(),
        base_url: base_url.map(tpl),
        http: HttpSettings::default(),
        limits: ResourceLimits::default(),
        max_request_rate: None,
        setup: vec![],
        teardown: vec![],
        thresholds: vec![],
        scenarios,
    }
}

fn plan(base_url: Option<&str>, scenarios: Vec<Scenario>) -> Arc<WorkloadPlan> {
    Arc::new(WorkloadPlan::new(draft(base_url, scenarios)).unwrap())
}

fn runner(steps: Vec<Step>) -> ScenarioRunner {
    ScenarioRunner::new(plan(None, vec![scenario(steps)]), 0).unwrap()
}

fn refused(steps: Vec<Step>) -> (Unsupported, String) {
    match ScenarioRunner::new(plan(None, vec![scenario(steps)]), 0) {
        Err(RunnerError::Unsupported { feature, path }) => (feature, path.to_string()),
        other => panic!("expected Unsupported, got {other:?}"),
    }
}

fn header_step(value: &str) -> Step {
    with(get("/a"), |r| {
        r.headers = vec![("Authorization".to_owned(), tpl(value))];
    })
}

fn if_step() -> Step {
    Step::If(IfStep {
        when: Condition::Compare {
            var: VarRef::VuId,
            op: Comparison::Exists(true),
        },
        then: vec![get("/a")],
        otherwise: vec![],
    })
}

fn get_path(path: &str) -> Step {
    with(get("/a"), |r| r.target = RequestTarget::Path(tpl(path)))
}

/// Adds an `expect.json` check to `request`.
fn check_json(request: &mut RequestStep) {
    request.expect.json = vec![JsonAssertion {
        path: "$.a".parse().unwrap(),
        op: Comparison::Exists(true),
    }];
}

/// `step`, which also extracts `var` from `source`.
fn extracting(step: Step, var: &str, source: ExtractSource) -> Step {
    with(step, |r| {
        r.extract.push(Extraction {
            var: var.to_owned(),
            source,
        });
    })
}

/// `step`, which also extracts `var` from the header `header`.
fn takes(step: Step, var: &str, header: &str) -> Step {
    extracting(step, var, ExtractSource::Header(header.to_owned()))
}

/// Adds an `extract` from a header and one from the JSON body to `request`.
fn extract(request: &mut RequestStep) {
    request.extract = vec![
        Extraction {
            var: "etag".to_owned(),
            source: ExtractSource::Header("ETag".to_owned()),
        },
        Extraction {
            var: "token".to_owned(),
            source: ExtractSource::JsonPath("$.token".parse().unwrap()),
        },
    ];
}

#[test]
fn each_unsupported_feature_is_refused_at_its_path() {
    assert_eq!(
        refused(vec![if_step()]),
        (Unsupported::If, "scenarios[0].steps[0].if".to_owned())
    );
    assert_eq!(
        refused(vec![
            get("/a"),
            repeat(1, Duration::from_secs(60), vec![if_step()]),
        ]),
        (
            Unsupported::If,
            "scenarios[0].steps[1].repeat.steps[0].if".to_owned()
        )
    );
}

#[test]
fn only_the_first_refusal_in_plan_order_is_reported() {
    let minute = Duration::from_secs(60);
    let all = with(get("/a"), |r| {
        r.expect.body_contains = Some(tpl("ok"));
        check_json(r);
    });
    assert_eq!(
        refused(vec![all.clone(), if_step(), if_step()]),
        (Unsupported::If, "scenarios[0].steps[1].if".to_owned())
    );
    assert_eq!(
        refused(vec![all, repeat(1, minute, vec![if_step()]), if_step()]),
        (
            Unsupported::If,
            "scenarios[0].steps[1].repeat.steps[0].if".to_owned()
        )
    );
}

#[test]
fn a_missing_scenario_is_no_scenario() {
    let plan = plan(None, vec![scenario(vec![get("/a")])]);
    let error = ScenarioRunner::new(plan, 1).unwrap_err();
    assert_eq!(error, RunnerError::NoScenario);
    assert_eq!(error.to_string(), "the plan has no scenario at that index");
}

#[test]
fn refusals_show_their_path_and_no_value() {
    const CANARY: &str = "CANARY";
    const S: &str = "scenarios[0].steps[0]";
    let step = Step::If(IfStep {
        when: Condition::Compare {
            var: VarRef::VuId,
            op: Comparison::Exists(true),
        },
        then: vec![with(get("/a"), |r| {
            r.target = RequestTarget::Url(tpl("http://127.0.0.1/CANARY"));
            r.expect.body_contains = Some(tpl(CANARY));
            r.expect.json = vec![JsonAssertion {
                path: "$.CANARY".parse().unwrap(),
                op: Comparison::Exists(true),
            }];
        })],
        otherwise: vec![],
    });
    let error = ScenarioRunner::new(plan(None, vec![scenario(vec![step])]), 0).unwrap_err();
    let text = error.to_string();
    assert_eq!(text, format!("{S}.if: an `if` step can't run yet"));
    assert!(!text.contains(CANARY), "{text}");
}

#[test]
fn a_scenario_with_nothing_unsupported_builds() {
    let minute = Duration::from_secs(60);
    let steps = vec![
        with(get("/a"), |r| {
            r.expect.body_contains = Some(tpl("ok ${token}"));
            check_json(r);
        }),
        wait(Duration::from_secs(1)),
        repeat(
            2,
            minute,
            vec![get("/b"), repeat(1, minute, vec![wait(Duration::ZERO)])],
        ),
        header_step("Bearer ${env.TOKEN}"),
        get_path("/${vu.id}"),
        with(header_step("Bearer ${token}"), extract),
    ];
    let built = ScenarioRunner::new(
        plan(Some("http://${env.HOST}"), vec![scenario(steps.clone())]),
        0,
    );
    assert_eq!(
        format!("{:?}", built.unwrap()),
        "ScenarioRunner { scenario: 0, steps: 9 }"
    );
    let mut second = scenario(vec![get("/a")]);
    second.name = "s1".to_owned();
    let plan = plan(Some("http://${env.HOST}"), vec![scenario(steps), second]);
    let runner = ScenarioRunner::new(Arc::clone(&plan), 1).unwrap();
    assert_eq!(runner.scenario().name, "s1");
    assert_eq!(
        format!("{runner:?}"),
        "ScenarioRunner { scenario: 1, steps: 1 }"
    );
    assert!(std::ptr::eq(runner.plan(), &*plan));
}

#[test]
fn the_runner_is_send_and_sync_and_its_debug_hides_the_plan() {
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<ScenarioRunner>();
    let step = with(get("/CANARY"), |r| {
        r.headers = vec![("Authorization".to_owned(), tpl("Bearer CANARY-7f3a"))];
    });
    let text = format!("{:?}", runner(vec![step]));
    assert!(!text.contains("CANARY"), "{text}");
}

/// Polls a future until it is ready. The fakes never wait, so only the
/// walk's yields return `Pending`. It panics after 100,000 of them in a row,
/// as a hang guard.
fn block_on<F: Future>(future: F) -> F::Output {
    let mut future = pin!(future);
    let mut context = Context::from_waker(Waker::noop());
    for _ in 0..100_000 {
        if let Poll::Ready(output) = future.as_mut().poll(&mut context) {
            return output;
        }
    }
    panic!("100,000 polls in a row were pending");
}

/// A simulated clock: a fixed start, plus the time the fakes let pass.
#[derive(Clone)]
struct Clock {
    start: Instant,
    passed: Arc<Mutex<Duration>>,
}

impl Clock {
    fn new() -> Self {
        Self {
            start: Instant::now(),
            passed: Arc::default(),
        }
    }

    fn now(&self) -> Instant {
        self.start + *self.passed.lock().unwrap()
    }

    fn advance(&self, by: Duration) {
        *self.passed.lock().unwrap() += by;
    }
}

/// How the fake answers one `send`.
enum Reply {
    /// Moves the clock by the hop's `timing.total`, and returns the hop.
    Hop(HttpHop),
    /// Never ends.
    Stall,
}

/// A hop that took `took` and ended with a `status` response.
fn ok(status: u16, took: Duration) -> Reply {
    responded(status, Vec::new(), "", took)
}

/// A hop that took no time and ended with a `status` response that has
/// `headers` and `body`.
fn answer(status: u16, headers: &[(&str, &str)], body: &str) -> Reply {
    let headers = headers
        .iter()
        .map(|(name, value)| ((*name).to_owned(), value.as_bytes().to_vec()))
        .collect();
    responded(status, headers, body, Duration::ZERO)
}

/// A hop that took `took` and ended with a `status` response that has
/// `headers`, whose values are raw bytes, and `body`.
fn responded(status: u16, headers: Vec<(String, Vec<u8>)>, body: &str, took: Duration) -> Reply {
    Reply::Hop(HttpHop {
        timing: HopTiming {
            to_headers: None,
            total: took,
            setup: None,
        },
        connection: None,
        sizes: BodySizes::default(),
        outcome: Ok(HttpResponse {
            status,
            version: WireVersion::Http11,
            headers,
            body: body.as_bytes().to_vec(),
            truncated: false,
            encoded: false,
        }),
    })
}

/// A hop that took no time and ended with a `status` response whose body is
/// `body`, marked `truncated` when it was cut at the size limit and
/// `encoded` when it was kept compressed.
fn shaped(status: u16, body: &[u8], truncated: bool, encoded: bool) -> Reply {
    Reply::Hop(HttpHop {
        timing: HopTiming {
            to_headers: None,
            total: Duration::ZERO,
            setup: None,
        },
        connection: None,
        sizes: BodySizes::default(),
        outcome: Ok(HttpResponse {
            status,
            version: WireVersion::Http11,
            headers: Vec::new(),
            body: body.to_vec(),
            truncated,
            encoded,
        }),
    })
}

/// A hop that took `took` and failed as `kind` in `stage`.
fn fail(kind: FailureKind, stage: FailureStage, took: Duration) -> Reply {
    Reply::Hop(failed_hop(kind, stage, took))
}

fn failed_hop(kind: FailureKind, stage: FailureStage, took: Duration) -> HttpHop {
    HttpHop {
        timing: HopTiming {
            to_headers: None,
            total: took,
            setup: None,
        },
        connection: None,
        sizes: BodySizes::default(),
        outcome: Err(Failure {
            kind,
            stage,
            message: "scripted",
        }),
    }
}

/// An executor that answers each `send` with its next reply, and each
/// `follow` with no redirect. Its clock moves only by its hops' times, by
/// the sleeps of a timer from [`Fake::timer`], [`Fake::costly_timer`] or
/// [`Fake::lagging_timer`], and as each `send` of a fake from
/// [`Fake::checking`] starts.
struct Fake {
    replies: Mutex<VecDeque<Reply>>,
    clock: Clock,
    requests: Mutex<Vec<HttpRequest>>,
    /// The time left before each `send`'s deadline as it was called, on the
    /// fake's clock.
    timeouts: Mutex<Vec<Duration>>,
    follow_calls: AtomicUsize,
    /// When set, each `send` first lets this pass, as a thread paused before
    /// the executor reads its clock would see, and then checks its deadline
    /// there, as a real executor does: one at or past it fails as `timeout`
    /// in `prepare`, sends nothing and uses no reply.
    entry: Option<Duration>,
}

impl Fake {
    fn new(replies: Vec<Reply>) -> Self {
        Self {
            replies: Mutex::new(replies.into()),
            clock: Clock::new(),
            requests: Mutex::new(Vec::new()),
            timeouts: Mutex::new(Vec::new()),
            follow_calls: AtomicUsize::new(0),
            entry: None,
        }
    }

    /// The same, where each `send` checks its deadline at entry, `pause`
    /// after it is called (see [`Fake::entry`]).
    fn checking(self, pause: Duration) -> Self {
        Self {
            entry: Some(pause),
            ..self
        }
    }

    /// A timer on this fake's clock.
    fn timer(&self) -> FakeTimer {
        self.costly_timer(Duration::ZERO)
    }

    /// A timer on this fake's clock whose every sleep moves the clock `cost`
    /// further than it was asked to, as a real timer's overhead does.
    fn costly_timer(&self, cost: Duration) -> FakeTimer {
        FakeTimer {
            clock: self.clock.clone(),
            sleeps: Mutex::new(Vec::new()),
            cost,
            lag: Duration::ZERO,
        }
    }

    /// A timer on this fake's clock whose every sleep is armed `lag` after
    /// it is asked for, as a thread paused between deciding a sleep and
    /// arming it would see.
    fn lagging_timer(&self, lag: Duration) -> FakeTimer {
        FakeTimer {
            lag,
            ..self.timer()
        }
    }

    fn requests(&self) -> Vec<HttpRequest> {
        self.requests.lock().unwrap().clone()
    }

    fn timeouts(&self) -> Vec<Duration> {
        self.timeouts.lock().unwrap().clone()
    }

    fn follow_calls(&self) -> usize {
        self.follow_calls.load(Ordering::SeqCst)
    }

    /// Each request's path: an `Absolute` URL without `http://127.0.0.1`, or
    /// a `Joined` path.
    fn paths(&self) -> Vec<String> {
        self.requests()
            .into_iter()
            .map(|request| match request.url {
                RequestUrl::Absolute(url) => url
                    .strip_prefix("http://127.0.0.1")
                    .expect("the tests send to 127.0.0.1")
                    .to_owned(),
                RequestUrl::Joined { path, .. } => path,
            })
            .collect()
    }
}

impl HttpExecutor for Fake {
    type Session = ();

    fn new_session(&self) {}

    async fn send(&self, _session: &mut (), request: &HttpRequest, deadline: Instant) -> HttpHop {
        self.requests.lock().unwrap().push(request.clone());
        let left = deadline.saturating_duration_since(self.clock.now());
        self.timeouts.lock().unwrap().push(left);
        if let Some(pause) = self.entry {
            self.clock.advance(pause);
            if self.clock.now() >= deadline {
                return failed_hop(FailureKind::Timeout, FailureStage::Prepare, Duration::ZERO);
            }
        }
        let reply = self
            .replies
            .lock()
            .unwrap()
            .pop_front()
            .expect("a reply is scripted for every send");
        match reply {
            Reply::Hop(hop) => {
                self.clock.advance(hop.timing.total);
                hop
            }
            Reply::Stall => std::future::pending().await,
        }
    }

    fn follow(
        &self,
        _request: &HttpRequest,
        _response: &HttpResponse,
    ) -> Result<Option<HttpRequest>, Failure> {
        self.follow_calls.fetch_add(1, Ordering::SeqCst);
        Ok(None)
    }
}

/// A timer on a fake's clock: each sleep is armed `lag` after it is asked
/// for, records its duration and moves the clock by it, plus `cost`. A
/// sleep until an instant records the time from its arming to that instant.
struct FakeTimer {
    clock: Clock,
    sleeps: Mutex<Vec<Duration>>,
    cost: Duration,
    lag: Duration,
}

impl FakeTimer {
    fn sleeps(&self) -> Vec<Duration> {
        self.sleeps.lock().unwrap().clone()
    }
}

impl Timer for FakeTimer {
    async fn sleep(&self, duration: Duration) {
        self.clock.advance(self.lag);
        self.sleeps.lock().unwrap().push(duration);
        self.clock.advance(duration + self.cost);
    }

    async fn sleep_until(&self, deadline: Instant) {
        self.clock.advance(self.lag);
        let wait = deadline.saturating_duration_since(self.clock.now());
        self.sleeps.lock().unwrap().push(wait);
        self.clock.advance(wait + self.cost);
    }

    fn now(&self) -> Instant {
        self.clock.now()
    }
}

/// Runs one iteration of `runner` on `fake` and `timer`: user 1's first,
/// with a new user and empty scopes. A closure keeps each report.
fn run(runner: &ScenarioRunner, fake: &Fake, timer: &FakeTimer) -> (IterationEnd, Vec<StepReport>) {
    run_slowly(runner, fake, timer, Duration::ZERO)
}

/// The same, where each report lets `takes` pass on the fake's clock, as a
/// slow sink would.
fn run_slowly(
    runner: &ScenarioRunner,
    fake: &Fake,
    timer: &FakeTimer,
    takes: Duration,
) -> (IterationEnd, Vec<StepReport>) {
    let empty = Variables::new();
    let iteration = Iteration {
        vu: Vu {
            id: NonZeroU32::MIN,
            iteration: 0,
        },
        user: &mut UserState::new(()),
        scopes: Scopes {
            env: &empty,
            global: &empty,
            scenario: &empty,
        },
    };
    collect(runner, fake, timer, iteration, takes)
}

/// Runs one iteration of `runner` on `fake` and `timer` as user `user`, with
/// the numbers `vu` and the values `scopes`.
fn run_as(
    runner: &ScenarioRunner,
    fake: &Fake,
    timer: &FakeTimer,
    user: &mut UserState<()>,
    vu: Vu,
    scopes: Scopes<'_>,
) -> (IterationEnd, Vec<StepReport>) {
    let iteration = Iteration { vu, user, scopes };
    collect(runner, fake, timer, iteration, Duration::ZERO)
}

/// Runs `iteration` and keeps its reports, each of which lets `takes` pass
/// on the fake's clock.
fn collect(
    runner: &ScenarioRunner,
    fake: &Fake,
    timer: &FakeTimer,
    iteration: Iteration<'_, ()>,
    takes: Duration,
) -> (IterationEnd, Vec<StepReport>) {
    let mut reports = Vec::new();
    let end = block_on(
        runner.run_iteration(fake, timer, iteration, &mut |report: StepReport| {
            reports.push(report);
            fake.clock.advance(takes);
        }),
    );
    (end, reports)
}

/// A store that holds `pairs`.
fn vars(pairs: &[(&str, JsonValue)]) -> Variables {
    let mut variables = Variables::new();
    for (name, value) in pairs {
        variables.set(*name, value.clone());
    }
    variables
}

/// A string value.
fn s(text: &str) -> JsonValue {
    JsonValue::String(text.to_owned())
}

/// A user whose variables are `pairs`.
fn user(pairs: &[(&str, JsonValue)]) -> UserState<()> {
    UserState {
        session: (),
        variables: vars(pairs),
    }
}

/// User 1's first iteration.
const FIRST: Vu = Vu {
    id: NonZeroU32::MIN,
    iteration: 0,
};

/// The step an iteration failed at and why, or `None` when it completed.
fn ending(end: IterationEnd) -> Option<(usize, StepFailure)> {
    match end {
        IterationEnd::Completed => None,
        IterationEnd::Failed { step, failure } => Some((step.index(), failure)),
    }
}

fn ids(reports: &[StepReport]) -> Vec<usize> {
    reports.iter().map(|report| report.step.index()).collect()
}

fn failures(reports: &[StepReport]) -> Vec<Option<StepFailure>> {
    reports.iter().map(|report| report.failure).collect()
}

#[test]
fn steps_run_in_order_and_each_request_is_reported() {
    let second = Duration::from_secs(1);
    let fake = Fake::new(vec![ok(200, second), ok(200, second), ok(200, second)]);
    let steps = vec![get("/a"), get("/b"), get("/c")];
    let (end, reports) = run(&runner(steps), &fake, &fake.timer());
    assert_eq!(fake.paths(), ["/a", "/b", "/c"]);
    assert_eq!(ids(&reports), [0, 1, 2]);
    assert_eq!(failures(&reports), [None, None, None]);
    for report in &reports {
        let record = report.record.as_ref().expect("the step made an attempt");
        assert_eq!(record.attempts().len(), 1);
    }
    assert_eq!(end, IterationEnd::Completed);
}

#[test]
fn a_request_is_built_from_its_step() {
    let post = |step: Step| with(step, |r| r.method = "POST".parse().unwrap());
    let json = JsonTemplate::Object(vec![(
        "a".to_owned(),
        JsonTemplate::Array(vec![
            JsonTemplate::Number(JsonNumber::Int(1)),
            JsonTemplate::String(tpl("s")),
            JsonTemplate::Null,
            JsonTemplate::Bool(true),
        ]),
    )]);
    let step = with(post(get("/p")), |r| {
        r.query = vec![("q".to_owned(), tpl("1"))];
        r.headers = vec![("X-A".to_owned(), tpl("b"))];
        r.body = Some(Body::Json(json));
        r.timeout = Duration::from_secs(7);
    });
    let fake = Fake::new(vec![ok(200, Duration::ZERO)]);
    let (end, _) = run(&runner(vec![step]), &fake, &fake.timer());
    assert_eq!(end, IterationEnd::Completed);
    let want = HttpRequest {
        method: "POST".parse().unwrap(),
        url: RequestUrl::Absolute("http://127.0.0.1/p".to_owned()),
        query: vec![("q".to_owned(), "1".to_owned())],
        headers: vec![("X-A".to_owned(), "b".to_owned())],
        body: Some(HttpBody::Json(JsonValue::Object(vec![(
            "a".to_owned(),
            JsonValue::Array(vec![
                JsonValue::Number(JsonNumber::Int(1)),
                JsonValue::String("s".to_owned()),
                JsonValue::Null,
                JsonValue::Bool(true),
            ]),
        )]))),
    };
    assert_eq!(fake.requests(), [want]);
    assert_eq!(fake.timeouts(), [Duration::from_secs(7)]);

    let step = with(post(get_path("/p")), |r| {
        r.body = Some(Body::Form(vec![("u".to_owned(), tpl("v"))]));
    });
    let joined = plan(Some("http://127.0.0.1"), vec![scenario(vec![step])]);
    let fake = Fake::new(vec![ok(200, Duration::ZERO)]);
    let (end, _) = run(
        &ScenarioRunner::new(joined, 0).unwrap(),
        &fake,
        &fake.timer(),
    );
    assert_eq!(end, IterationEnd::Completed);
    let requests = fake.requests();
    assert_eq!(
        requests[0].url,
        RequestUrl::Joined {
            base: "http://127.0.0.1".to_owned(),
            path: "/p".to_owned(),
        }
    );
    assert_eq!(
        requests[0].body,
        Some(HttpBody::Form(vec![("u".to_owned(), "v".to_owned())]))
    );

    let step = with(post(get("/p")), |r| r.body = Some(Body::Text(tpl("hi"))));
    let fake = Fake::new(vec![ok(200, Duration::ZERO)]);
    let (end, _) = run(&runner(vec![step]), &fake, &fake.timer());
    assert_eq!(end, IterationEnd::Completed);
    assert_eq!(
        fake.requests()[0].body,
        Some(HttpBody::Text("hi".to_owned()))
    );
}

#[test]
fn step_numbers_are_pre_order_and_rounds_reuse_them() {
    let minute = Duration::from_secs(60);
    let numbered = runner(vec![
        get("/a"),
        repeat(
            2,
            minute,
            vec![
                get("/b"),
                repeat(1, minute, vec![wait(Duration::ZERO), get("/c")]),
                get("/d"),
            ],
        ),
        get("/e"),
    ]);
    let fake = Fake::new((0..8).map(|_| ok(200, Duration::ZERO)).collect());
    let (end, reports) = run(&numbered, &fake, &fake.timer());
    assert_eq!(end, IterationEnd::Completed);
    assert_eq!(ids(&reports), [0, 2, 5, 6, 2, 5, 6, 7]);
    let c = reports[2].step;
    assert_eq!(
        numbered.path(c).map(|path| path.to_string()).as_deref(),
        Some("scenarios[0].steps[1].repeat.steps[1].repeat.steps[1]")
    );
    assert_eq!(numbered.step(c), Some(&get("/c")));
    assert_eq!(
        numbered
            .path(reports[0].step)
            .map(|path| path.to_string())
            .as_deref(),
        Some("scenarios[0].steps[0]")
    );
    let last = reports[7].step;
    let one = runner(vec![get("/a")]);
    assert_eq!(one.step(last), None);
    assert_eq!(one.path(last), None);
    assert_eq!(
        format!("{numbered:?}"),
        "ScenarioRunner { scenario: 0, steps: 8 }"
    );
}

#[test]
fn without_expect_status_2xx_and_3xx_pass() {
    let statuses = [200, 204, 304, 399];
    let fake = Fake::new(statuses.map(|status| ok(status, Duration::ZERO)).into());
    let steps = statuses.map(|_| get("/a")).into();
    let (end, reports) = run(&runner(steps), &fake, &fake.timer());
    assert_eq!(failures(&reports), [None; 4]);
    assert_eq!(end, IterationEnd::Completed);
}

#[test]
fn without_expect_status_other_statuses_fail() {
    for status in [199, 400, 404, 500, 599, 600, 999] {
        let fake = Fake::new(vec![ok(status, Duration::ZERO)]);
        let (end, reports) = run(&runner(vec![get("/a")]), &fake, &fake.timer());
        assert_eq!(failures(&reports), [Some(StepFailure::Status)], "{status}");
        assert_eq!(ending(end), Some((0, StepFailure::Status)), "{status}");
    }
}

#[test]
fn a_status_list_allows_only_its_codes() {
    let only_200 = with(get("/a"), |r| {
        r.expect.status = StatusMatch::OneOf(vec![200])
    });
    for (redirects, follows) in [(0, 0), (5, 1)] {
        let mut found = scenario(vec![only_200.clone()]);
        found.http.redirects = redirects;
        let limited = ScenarioRunner::new(plan(None, vec![found]), 0).unwrap();
        let fake = Fake::new(vec![ok(302, Duration::ZERO)]);
        let (end, reports) = run(&limited, &fake, &fake.timer());
        assert_eq!(
            failures(&reports),
            [Some(StepFailure::Status)],
            "{redirects}"
        );
        assert_eq!(ending(end), Some((0, StepFailure::Status)), "{redirects}");
        assert_eq!(fake.follow_calls(), follows, "{redirects}");
    }
    let step = with(get("/a"), |r| {
        r.expect.status = StatusMatch::OneOf(vec![200, 404]);
    });
    let fake = Fake::new(vec![ok(404, Duration::ZERO)]);
    let (end, reports) = run(&runner(vec![step]), &fake, &fake.timer());
    assert_eq!(failures(&reports), [None]);
    assert_eq!(end, IterationEnd::Completed);
}

#[test]
fn a_failed_attempt_is_no_response() {
    let fake = Fake::new(vec![fail(
        FailureKind::ConnectionClosed,
        FailureStage::Body,
        Duration::from_secs(1),
    )]);
    let (end, reports) = run(&runner(vec![get("/a")]), &fake, &fake.timer());
    assert_eq!(failures(&reports), [Some(StepFailure::NoResponse)]);
    let record = reports[0]
        .record
        .as_ref()
        .expect("the step made an attempt");
    assert_eq!(
        record.attempts().last().map(|attempt| attempt.outcome()),
        Some(Outcome::Failed {
            kind: FailureKind::ConnectionClosed,
            stage: FailureStage::Body,
        })
    );
    assert_eq!(ending(end), Some((0, StepFailure::NoResponse)));
}

#[test]
fn a_failed_required_step_ends_the_iteration() {
    let fake = Fake::new(vec![ok(500, Duration::ZERO)]);
    let (end, reports) = run(&runner(vec![get("/a"), get("/b")]), &fake, &fake.timer());
    assert_eq!(fake.paths(), ["/a"]);
    assert_eq!(reports.len(), 1);
    assert_eq!(ending(end), Some((0, StepFailure::Status)));
}

#[test]
fn a_required_failure_deep_in_repeats_ends_everything() {
    let minute = Duration::from_secs(60);
    let steps = vec![
        repeat(3, minute, vec![repeat(3, minute, vec![get("/x")])]),
        get("/after"),
    ];
    let fake = Fake::new(vec![
        ok(200, Duration::ZERO),
        ok(200, Duration::ZERO),
        ok(500, Duration::ZERO),
    ]);
    let (end, reports) = run(&runner(steps), &fake, &fake.timer());
    assert_eq!(fake.paths(), ["/x"; 3]);
    assert_eq!(ids(&reports), [2, 2, 2]);
    assert_eq!(ending(end), Some((2, StepFailure::Status)));
}

#[test]
fn an_optional_failure_is_reported_and_the_walk_goes_on() {
    let optional = || with(get("/a"), |r| r.required = false);
    let fake = Fake::new(vec![ok(500, Duration::ZERO), ok(200, Duration::ZERO)]);
    let (end, reports) = run(&runner(vec![optional(), get("/b")]), &fake, &fake.timer());
    assert_eq!(failures(&reports), [Some(StepFailure::Status), None]);
    assert_eq!(end, IterationEnd::Completed);

    let looped = runner(vec![repeat(2, Duration::from_secs(60), vec![optional()])]);
    let fake = Fake::new(vec![ok(500, Duration::ZERO), ok(500, Duration::ZERO)]);
    let (end, reports) = run(&looped, &fake, &fake.timer());
    assert_eq!(
        failures(&reports),
        [Some(StepFailure::Status), Some(StepFailure::Status)]
    );
    assert_eq!(end, IterationEnd::Completed);
}

#[test]
fn a_wait_sleeps_through_the_timer() {
    let fake = Fake::new(vec![]);
    let timer = fake.timer();
    let steps = vec![wait(Duration::from_millis(250)), wait(Duration::ZERO)];
    let (end, reports) = run(&runner(steps), &fake, &timer);
    assert_eq!(timer.sleeps(), [Duration::from_millis(250), Duration::ZERO]);
    assert!(reports.is_empty());
    assert_eq!(end, IterationEnd::Completed);
}

#[test]
fn a_repeat_runs_its_steps_count_times() {
    let fake = Fake::new((0..6).map(|_| ok(200, Duration::ZERO)).collect());
    let steps = vec![repeat(
        3,
        Duration::from_secs(60),
        vec![get("/a"), get("/b")],
    )];
    let (end, _) = run(&runner(steps), &fake, &fake.timer());
    assert_eq!(fake.paths(), ["/a", "/b", "/a", "/b", "/a", "/b"]);
    assert_eq!(end, IterationEnd::Completed);
}

/// A waker that counts its wakes, so a test sees that a yield asks to be
/// polled again. Without the wake, a runtime would never poll the walk again.
#[derive(Default)]
struct Wakes(AtomicUsize);

impl Wake for Wakes {
    fn wake(self: Arc<Self>) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
}

#[test]
fn a_long_loop_yields_every_16_steps() {
    let looped = runner(vec![repeat(
        100,
        Duration::from_secs(60),
        vec![wait(Duration::ZERO)],
    )]);
    let fake = Fake::new(vec![]);
    let timer = fake.timer();
    let mut user = UserState::new(());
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
    let mut sink = |_: StepReport| {};
    let mut future = pin!(looped.run_iteration(&fake, &timer, iteration, &mut sink));
    let wakes = Arc::new(Wakes::default());
    let waker = Waker::from(Arc::clone(&wakes));
    let mut context = Context::from_waker(&waker);
    let mut notes = Vec::new();
    let end = loop {
        if let Poll::Ready(end) = future.as_mut().poll(&mut context) {
            break end;
        }
        notes.push(timer.sleeps().len());
        assert!(notes.len() <= 100, "the walk yields without end");
    };
    assert_eq!(notes, [15, 31, 47, 63, 79, 95]);
    assert_eq!(wakes.0.load(Ordering::SeqCst), 6);
    assert_eq!(timer.sleeps().len(), 100);
    assert_eq!(end, IterationEnd::Completed);
}

#[test]
fn dropping_an_iteration_keeps_its_reports_and_the_user() {
    let two = runner(vec![get("/a"), get("/b")]);
    let fake = Fake::new(vec![ok(200, Duration::ZERO), Reply::Stall]);
    let timer = fake.timer();
    let mut user = UserState::new(());
    let empty = Variables::new();
    let scopes = Scopes {
        env: &empty,
        global: &empty,
        scenario: &empty,
    };
    let first = Iteration {
        vu: Vu {
            id: NonZeroU32::MIN,
            iteration: 0,
        },
        user: &mut user,
        scopes,
    };
    let mut reports = Vec::new();
    let mut sink = |report: StepReport| reports.push(report);
    let mut future = Box::pin(two.run_iteration(&fake, &timer, first, &mut sink));
    let poll = future
        .as_mut()
        .poll(&mut Context::from_waker(Waker::noop()));
    assert!(poll.is_pending());
    drop(future);
    assert_eq!(ids(&reports), [0]);
    assert_eq!(failures(&reports), [None]);

    let fresh = Fake::new(vec![ok(200, Duration::ZERO), ok(200, Duration::ZERO)]);
    let next = Iteration {
        vu: Vu {
            id: NonZeroU32::MIN,
            iteration: 1,
        },
        user: &mut user,
        scopes,
    };
    let end = block_on(two.run_iteration(&fresh, &fresh.timer(), next, &mut |_: StepReport| {}));
    assert_eq!(fresh.paths(), ["/a", "/b"]);
    assert_eq!(end, IterationEnd::Completed);
}

#[test]
fn the_iteration_future_is_send() {
    fn assert_send<T: Send>(_: &T) {}
    let one = runner(vec![get("/a")]);
    let fake = Fake::new(vec![ok(200, Duration::ZERO)]);
    let timer = fake.timer();
    let mut user = UserState::new(());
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
    let mut reports = Vec::new();
    let mut sink = |report: StepReport| reports.push(report);
    let future = one.run_iteration(&fake, &timer, iteration, &mut sink);
    assert_send(&future);
    assert_eq!(block_on(future), IterationEnd::Completed);
    assert_eq!(reports.len(), 1);
}

#[test]
fn a_plan_nested_1000_deep_runs_on_a_small_stack() {
    let (end, reported, segments) = std::thread::Builder::new()
        .stack_size(2 * 1024 * 1024)
        .spawn(|| {
            let mut steps = vec![get("/deep")];
            for _ in 0..1000 {
                steps = vec![repeat(1, Duration::from_secs(60), steps)];
            }
            let deep = runner(steps);
            let fake = Fake::new(vec![ok(200, Duration::ZERO)]);
            let (end, reports) = run(&deep, &fake, &fake.timer());
            let segments = reports
                .first()
                .and_then(|report| deep.path(report.step))
                .map(|path| path.segments().len());
            (end, ids(&reports), segments)
        })
        .expect("the thread starts")
        .join()
        .expect("no stack overflow");
    assert_eq!(end, IterationEnd::Completed);
    assert_eq!(reported, [1000]);
    assert_eq!(segments, Some(3004));
}

/// `step` with a retry of 2 attempts and a `backoff` between them.
fn twice(step: Step, backoff: Duration) -> Step {
    with(step, |r| {
        r.retry = Some(RetryPolicy {
            attempts: 2,
            backoff,
            allow_non_idempotent: false,
        });
    })
}

/// `step` with a retry of 3 attempts and a `backoff` between them.
fn retrying(step: Step, backoff: Duration) -> Step {
    with(step, |r| {
        r.retry = Some(RetryPolicy {
            attempts: 3,
            backoff,
            allow_non_idempotent: false,
        });
    })
}

/// Each attempt's outcome in a report's record.
fn outcomes(report: &StepReport) -> Vec<Outcome> {
    let record = report.record.as_ref().expect("the step made an attempt");
    record
        .attempts()
        .iter()
        .map(|attempt| attempt.outcome())
        .collect()
}

#[test]
fn attempts_are_capped_to_the_time_left() {
    let s = Duration::from_secs;
    let fake = Fake::new(vec![ok(200, s(4)), ok(200, s(1))]);
    let steps = vec![repeat(1, s(10), vec![get("/a"), get("/b")])];
    let (end, _) = run(&runner(steps), &fake, &fake.timer());
    assert_eq!(fake.timeouts(), [s(10), s(6)]);
    assert_eq!(end, IterationEnd::Completed);
}

#[test]
fn a_retry_delay_stops_at_the_limit() {
    let s = Duration::from_secs;
    let fake = Fake::new(vec![ok(503, s(4))]);
    let timer = fake.timer();
    let steps = vec![repeat(1, s(6), vec![retrying(get("/a"), s(5))])];
    let (end, reports) = run(&runner(steps), &fake, &timer);
    assert_eq!(timer.sleeps(), [s(2)]);
    assert_eq!(fake.paths(), ["/a"]);
    assert_eq!(failures(&reports), [Some(StepFailure::Deadline)]);
    assert_eq!(
        outcomes(&reports[0]),
        [Outcome::Response {
            status: 503,
            truncated: false,
        }]
    );
    assert_eq!(ending(end), Some((0, StepFailure::Deadline)));
}

#[test]
fn a_wait_is_cut_at_the_limit() {
    let s = Duration::from_secs;
    let fake = Fake::new(vec![]);
    let timer = fake.timer();
    let steps = vec![repeat(1, s(1), vec![wait(s(5))]), get("/never")];
    let (end, reports) = run(&runner(steps), &fake, &timer);
    assert_eq!(timer.sleeps(), [s(1)]);
    assert!(fake.requests().is_empty());
    assert!(reports.is_empty());
    assert_eq!(ending(end), Some((0, StepFailure::Deadline)));
}

/// Runs `repeat(1, 10 s, [first])` then `/after`, where `first` times out in
/// `body` just as the `repeat`'s deadline passes, and checks that `first`
/// fails as `deadline`, keeps its `timeout` and ends the iteration.
fn cut_at_the_limit(first: Step) {
    let s = Duration::from_secs;
    let fake = Fake::new(vec![fail(FailureKind::Timeout, FailureStage::Body, s(10))]);
    let steps = vec![repeat(1, s(10), vec![first]), get("/after")];
    let (end, reports) = run(&runner(steps), &fake, &fake.timer());
    assert_eq!(fake.timeouts(), [s(10)]);
    assert_eq!(fake.paths(), ["/a"]);
    assert_eq!(failures(&reports), [Some(StepFailure::Deadline)]);
    assert_eq!(
        outcomes(&reports[0]).last(),
        Some(&Outcome::Failed {
            kind: FailureKind::Timeout,
            stage: FailureStage::Body,
        })
    );
    assert_eq!(ending(end), Some((0, StepFailure::Deadline)));
}

#[test]
fn a_cut_request_fails_as_deadline_and_keeps_its_timeout() {
    cut_at_the_limit(get("/a"));
}

#[test]
fn an_optional_step_cut_by_a_limit_still_ends_the_iteration() {
    cut_at_the_limit(with(get("/a"), |r| r.required = false));
}

#[test]
fn no_step_starts_at_the_limit() {
    let s = Duration::from_secs;
    let fake = Fake::new(vec![]);
    let timer = fake.timer();
    let steps = vec![repeat(1, s(10), vec![wait(s(4)), wait(s(6)), get("/a")])];
    let (end, reports) = run(&runner(steps), &fake, &timer);
    assert_eq!(timer.sleeps(), [s(4), s(6)]);
    assert!(fake.requests().is_empty());
    assert!(reports.is_empty());
    assert_eq!(ending(end), Some((0, StepFailure::Deadline)));
}

#[test]
fn the_ending_names_the_outermost_repeat_whose_deadline_passed() {
    let s = Duration::from_secs;
    for (outer, inner, named) in [(5, 60, 0), (60, 5, 1), (5, 5, 0)] {
        let fake = Fake::new(vec![]);
        let timer = fake.timer();
        let steps = vec![repeat(
            1,
            s(outer),
            vec![repeat(1, s(inner), vec![wait(s(10))])],
        )];
        let (end, _) = run(&runner(steps), &fake, &timer);
        assert_eq!(timer.sleeps(), [s(5)], "{outer} {inner}");
        assert_eq!(
            ending(end),
            Some((named, StepFailure::Deadline)),
            "{outer} {inner}"
        );
    }
}

#[test]
fn a_loop_whose_last_wait_ends_at_the_limit_ends_normally() {
    let s = Duration::from_secs;
    let fake = Fake::new(vec![ok(200, Duration::ZERO)]);
    let timer = fake.timer();
    let steps = vec![repeat(2, s(10), vec![wait(s(5))]), get("/after")];
    let (end, _) = run(&runner(steps), &fake, &timer);
    assert_eq!(timer.sleeps(), [s(5), s(5)]);
    assert_eq!(fake.paths(), ["/after"]);
    assert_eq!(end, IterationEnd::Completed);
}

#[test]
fn an_inner_loop_ending_at_its_limit_leaves_the_outer_loop_going() {
    let s = Duration::from_secs;
    let fake = Fake::new(vec![ok(200, Duration::ZERO)]);
    let timer = fake.timer();
    let inner = repeat(1, s(5), vec![wait(s(5))]);
    let steps = vec![repeat(1, s(60), vec![inner, get("/next")])];
    let (end, _) = run(&runner(steps), &fake, &timer);
    assert_eq!(timer.sleeps(), [s(5)]);
    assert_eq!(fake.paths(), ["/next"]);
    assert_eq!(end, IterationEnd::Completed);
}

#[test]
fn a_long_loop_ends_at_its_deadline() {
    let fake = Fake::new(vec![]);
    let timer = fake.costly_timer(Duration::from_millis(1));
    let steps = vec![repeat(
        u32::MAX,
        Duration::from_secs(1),
        vec![wait(Duration::ZERO)],
    )];
    let (end, _) = run(&runner(steps), &fake, &timer);
    assert_eq!(timer.sleeps().len(), 1000);
    assert_eq!(ending(end), Some((0, StepFailure::Deadline)));
}

#[test]
fn a_requests_own_error_at_the_limit_keeps_its_category() {
    let s = Duration::from_secs;
    let fake = Fake::new(vec![fail(
        FailureKind::InvalidRequest,
        FailureStage::Prepare,
        s(10),
    )]);
    let steps = vec![repeat(1, s(10), vec![retrying(get("/a"), Duration::ZERO)])];
    let (end, reports) = run(&runner(steps), &fake, &fake.timer());
    assert_eq!(outcomes(&reports[0]).len(), 1);
    assert_eq!(failures(&reports), [Some(StepFailure::NoResponse)]);
    assert_eq!(ending(end), Some((1, StepFailure::NoResponse)));
}

#[test]
fn a_passed_step_stays_passed_when_its_retries_are_cut() {
    let s = Duration::from_secs;
    let fake = Fake::new(vec![ok(503, s(9))]);
    let timer = fake.timer();
    let step = with(retrying(get("/a"), s(5)), |r| {
        r.expect.status = StatusMatch::OneOf(vec![503]);
    });
    let steps = vec![repeat(1, s(10), vec![step])];
    let (end, reports) = run(&runner(steps), &fake, &timer);
    assert_eq!(timer.sleeps(), [s(1)]);
    assert_eq!(failures(&reports), [None]);
    assert_eq!(end, IterationEnd::Completed);
}

/// A loop's last step that ends after the loop's deadline ends the
/// iteration through the limit, though nothing cut it short. Here a late
/// timer wakes a 9 s `wait` at 11 s, past a 10 s deadline.
#[test]
fn a_last_wait_that_ends_past_the_limit_ends_the_iteration() {
    let s = Duration::from_secs;
    let fake = Fake::new(vec![ok(200, Duration::ZERO)]);
    let timer = fake.costly_timer(s(2));
    let steps = vec![repeat(1, s(10), vec![wait(s(9))]), get("/after")];
    let (end, reports) = run(&runner(steps), &fake, &timer);
    assert_eq!(timer.sleeps(), [s(9)]);
    assert!(fake.requests().is_empty());
    assert!(reports.is_empty());
    assert_eq!(ending(end), Some((0, StepFailure::Deadline)));
}

/// An optional request whose own error comes back past the loop's deadline,
/// as the loop's last step, keeps its own category, and the limit then ends
/// the iteration.
#[test]
fn a_last_optional_request_that_ends_past_the_limit_ends_the_iteration() {
    let s = Duration::from_secs;
    let fake = Fake::new(vec![
        fail(FailureKind::InvalidRequest, FailureStage::Prepare, s(12)),
        ok(200, Duration::ZERO),
    ]);
    let optional = with(get("/a"), |r| r.required = false);
    let steps = vec![repeat(1, s(10), vec![optional]), get("/after")];
    let (end, reports) = run(&runner(steps), &fake, &fake.timer());
    assert_eq!(fake.paths(), ["/a"]);
    assert_eq!(failures(&reports), [Some(StepFailure::NoResponse)]);
    assert_eq!(ending(end), Some((0, StepFailure::Deadline)));
}

/// The gap the step accepts, as a scenario. The time can run out between
/// the step's reading before a retry and the executor's own check as `send`
/// starts. The retry is then recorded as `timeout` in `prepare`, so a step
/// that allows `503` fails as `deadline`. The executor reads the clock 1 s
/// after a send is called. The `503` comes back at 2 s of a 4 s loop, the
/// retry waits 1 s, and its `send` reads 4 s.
#[test]
fn a_retry_refused_as_its_send_starts_fails_the_step_as_deadline() {
    let s = Duration::from_secs;
    let fake = Fake::new(vec![ok(503, s(1)), ok(200, Duration::ZERO)]).checking(s(1));
    let step = with(retrying(get("/a"), s(1)), |r| {
        r.expect.status = StatusMatch::OneOf(vec![503]);
    });
    let steps = vec![repeat(1, s(4), vec![step])];
    let (end, reports) = run(&runner(steps), &fake, &fake.timer());
    assert_eq!(
        outcomes(&reports[0]),
        [
            Outcome::Response {
                status: 503,
                truncated: false,
            },
            Outcome::Failed {
                kind: FailureKind::Timeout,
                stage: FailureStage::Prepare,
            },
        ]
    );
    assert_eq!(failures(&reports), [Some(StepFailure::Deadline)]);
    assert_eq!(ending(end), Some((0, StepFailure::Deadline)));
}

/// Codex's third case, as a scenario. A retry that starts with time left is
/// kept, even when it spends all of that time preparing its request, so a
/// step that allows `503` fails as `deadline`. The `503` comes back at 1 s
/// of a 3 s loop, the retry has no backoff, and its hop fails as `timeout`
/// in `prepare` at 3 s.
#[test]
fn a_retry_that_spends_its_time_preparing_fails_the_step_as_deadline() {
    let s = Duration::from_secs;
    let fake = Fake::new(vec![
        ok(503, s(1)),
        fail(FailureKind::Timeout, FailureStage::Prepare, s(2)),
    ]);
    let step = with(retrying(get("/a"), Duration::ZERO), |r| {
        r.expect.status = StatusMatch::OneOf(vec![503]);
    });
    let steps = vec![repeat(1, s(3), vec![step])];
    let (end, reports) = run(&runner(steps), &fake, &fake.timer());
    assert_eq!(
        outcomes(&reports[0]),
        [
            Outcome::Response {
                status: 503,
                truncated: false,
            },
            Outcome::Failed {
                kind: FailureKind::Timeout,
                stage: FailureStage::Prepare,
            },
        ]
    );
    assert_eq!(failures(&reports), [Some(StepFailure::Deadline)]);
    assert_eq!(ending(end), Some((0, StepFailure::Deadline)));
}

/// Reporting a step doesn't make that step end past its limit: the walk
/// reads the clock once as the step ends, before the report. Here each
/// report takes 2 s. The loop's last request passes at 9 s of 10 s, and its report
/// is done at 11 s, but the loop finishes, and `/after` runs.
#[test]
fn a_slow_report_doesnt_end_the_loop() {
    let s = Duration::from_secs;
    let fake = Fake::new(vec![ok(200, s(9)), ok(200, Duration::ZERO)]);
    let steps = vec![repeat(1, s(10), vec![get("/a")]), get("/after")];
    let (end, reports) = run_slowly(&runner(steps), &fake, &fake.timer(), s(2));
    assert_eq!(fake.paths(), ["/a", "/after"]);
    assert_eq!(failures(&reports), [None, None]);
    assert_eq!(end, IterationEnd::Completed);
}

/// A `deadline` ending names the `repeat` by the clock as the step ended,
/// before its report. Here each report takes 2 s. An inner 10 s loop cuts
/// `/a` short at 10 s, inside an outer 11 s loop, so the ending names the
/// inner loop, though the outer one's deadline has passed by the time the
/// report is done.
#[test]
fn a_deadline_ending_names_the_repeat_as_the_step_ended() {
    let s = Duration::from_secs;
    let fake = Fake::new(vec![fail(FailureKind::Timeout, FailureStage::Body, s(10))]);
    let steps = vec![repeat(1, s(11), vec![repeat(1, s(10), vec![get("/a")])])];
    let (end, reports) = run_slowly(&runner(steps), &fake, &fake.timer(), s(2));
    assert_eq!(failures(&reports), [Some(StepFailure::Deadline)]);
    assert_eq!(ending(end), Some((1, StepFailure::Deadline)));
}

/// A `wait` the limit cuts short wakes at the limit, even when it is armed
/// late. Each sleep here is armed 1 s after it is asked for, and a 20 s
/// `wait` in a 10 s loop wakes at 10 s.
#[test]
fn a_wait_armed_late_wakes_at_the_limit() {
    let s = Duration::from_secs;
    let fake = Fake::new(vec![]);
    let timer = fake.lagging_timer(s(1));
    let start = fake.clock.now();
    let steps = vec![repeat(1, s(10), vec![wait(s(20))]), get("/never")];
    let (end, _) = run(&runner(steps), &fake, &timer);
    assert_eq!(fake.clock.now(), start + s(10));
    assert!(fake.requests().is_empty());
    assert_eq!(ending(end), Some((0, StepFailure::Deadline)));
}
