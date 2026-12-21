//! File-level and scenario hook runs: what they read and write, their
//! sessions, settings, limits and endings.

use std::sync::atomic::AtomicU32;

use super::*;

/// A one-scenario plan's `base_url`, file hooks and file settings, and its
/// scenario, whose hooks, settings and steps a test sets.
struct Hooks {
    base_url: Option<&'static str>,
    setup: Vec<Step>,
    teardown: Vec<Step>,
    limits: ResourceLimits,
    http: HttpSettings,
    scenario: Scenario,
}

impl Hooks {
    /// No hooks, a `hook_timeout` of 10 s at both levels, and one step in
    /// the scenario.
    fn new() -> Self {
        let limits = ResourceLimits {
            hook_timeout: Duration::from_secs(10),
            ..ResourceLimits::default()
        };
        let mut found = scenario(vec![get("/step")]);
        found.limits = limits.clone();
        Self {
            base_url: None,
            setup: vec![],
            teardown: vec![],
            limits,
            http: HttpSettings::default(),
            scenario: found,
        }
    }

    /// The plan's file runner, and its scenario's runner.
    fn runners(self) -> (FileRunner, ScenarioRunner) {
        let mut draft = draft(self.base_url, vec![self.scenario]);
        draft.setup = self.setup;
        draft.teardown = self.teardown;
        draft.limits = self.limits;
        draft.http = self.http;
        let plan = Arc::new(WorkloadPlan::new(draft).unwrap());
        let file = FileRunner::new(Arc::clone(&plan));
        (file, ScenarioRunner::new(plan, 0).unwrap())
    }
}

/// Runs `file`'s `setup` on `executor` and `timer`, and keeps its reports.
fn file_setup<E: HttpExecutor>(
    file: &FileRunner,
    executor: &E,
    timer: &impl Timer,
    env: &Variables,
    global: &mut Variables,
) -> (HookEnd, Vec<StepReport>) {
    let mut reports = Vec::new();
    let mut sink = |report: StepReport| reports.push(report);
    let end = block_on(file.run_setup(executor, timer, env, global, &mut sink));
    (end, reports)
}

/// Runs `file`'s `teardown` on `executor` and `timer`, and keeps its
/// reports.
fn file_teardown<E: HttpExecutor>(
    file: &FileRunner,
    executor: &E,
    timer: &impl Timer,
    env: &Variables,
    global: &mut Variables,
) -> (HookEnd, Vec<StepReport>) {
    let mut reports = Vec::new();
    let mut sink = |report: StepReport| reports.push(report);
    let end = block_on(file.run_teardown(executor, timer, env, global, &mut sink));
    (end, reports)
}

/// Runs `scenario`'s `setup` on `executor` and `timer`, with `store` as its
/// `scenario.` values, and keeps its reports.
fn scenario_setup<E: HttpExecutor>(
    scenario: &ScenarioRunner,
    executor: &E,
    timer: &impl Timer,
    env: &Variables,
    global: &Variables,
    store: &mut Variables,
) -> (HookEnd, Vec<StepReport>) {
    let mut reports = Vec::new();
    let mut sink = |report: StepReport| reports.push(report);
    let end = block_on(scenario.run_setup(executor, timer, env, global, store, &mut sink));
    (end, reports)
}

/// Runs `scenario`'s `teardown` on `executor` and `timer`, with `store` as
/// its `scenario.` values, and keeps its reports.
fn scenario_teardown<E: HttpExecutor>(
    scenario: &ScenarioRunner,
    executor: &E,
    timer: &impl Timer,
    env: &Variables,
    global: &Variables,
    store: &mut Variables,
) -> (HookEnd, Vec<StepReport>) {
    let mut reports = Vec::new();
    let mut sink = |report: StepReport| reports.push(report);
    let end = block_on(scenario.run_teardown(executor, timer, env, global, store, &mut sink));
    (end, reports)
}

/// The step a hook run failed at and why, or `None` when it completed.
fn hook_ending(end: HookEnd) -> Option<(usize, StepFailure)> {
    match end {
        HookEnd::Completed => None,
        HookEnd::Failed { step, failure } => Some((step.index(), failure)),
    }
}

/// `step`, which also sends the header `name` as `value`.
fn sending(step: Step, name: &str, value: &str) -> Step {
    with(step, |r| r.headers.push((name.to_owned(), tpl(value))))
}

/// The headers of a request that sent only `name`, as `value`.
fn only_header(name: &str, value: &str) -> Vec<(String, String)> {
    vec![(name.to_owned(), value.to_owned())]
}

/// `step`, made optional.
fn optional(step: Step) -> Step {
    with(step, |r| r.required = false)
}

/// An executor whose sessions are numbered from 1 as they are made. Each
/// `send` records its session's number and is answered by `fake`, and
/// `follow` answers a `302` with the same request again.
struct Sessions {
    fake: Fake,
    made: AtomicU32,
    used: Mutex<Vec<u32>>,
}

impl Sessions {
    fn new(replies: Vec<Reply>) -> Self {
        Self {
            fake: Fake::new(replies),
            made: AtomicU32::new(0),
            used: Mutex::new(Vec::new()),
        }
    }

    /// How many sessions were made.
    fn made(&self) -> u32 {
        self.made.load(Ordering::SeqCst)
    }

    /// The session of each `send`, in order.
    fn used(&self) -> Vec<u32> {
        self.used.lock().unwrap().clone()
    }
}

impl HttpExecutor for Sessions {
    type Session = u32;

    fn new_session(&self) -> u32 {
        self.made.fetch_add(1, Ordering::SeqCst) + 1
    }

    async fn send(&self, session: &mut u32, request: &HttpRequest, deadline: Instant) -> HttpHop {
        self.used.lock().unwrap().push(*session);
        self.fake.send(&mut (), request, deadline).await
    }

    fn follow(
        &self,
        request: &HttpRequest,
        response: &HttpResponse,
    ) -> Result<Option<HttpRequest>, Failure> {
        if response.status == 302 {
            Ok(Some(request.clone()))
        } else {
            self.fake.follow(request, response)
        }
    }
}

/// A timer for runs that read no clock: each of its methods panics.
struct NoClock;

impl Timer for NoClock {
    async fn sleep(&self, _: Duration) {
        panic!("an empty hook reads no clock")
    }

    async fn sleep_until(&self, _: Instant) {
        panic!("an empty hook reads no clock")
    }

    fn now(&self) -> Instant {
        panic!("an empty hook reads no clock")
    }
}

/// `{var: env.NAME, exists: true}`.
fn when_env(name: &str) -> Condition {
    Condition::Compare {
        var: VarRef::Env(name.to_owned()),
        op: Comparison::Exists(true),
    }
}

/// Proof 1.
#[test]
fn file_setup_writes_global_values() {
    let mut hooks = Hooks::new();
    hooks.setup = vec![takes(get("/login"), "token", "X-Token")];
    let (file, _) = hooks.runners();
    let fake = Fake::new(vec![answer(200, &[("X-Token", "t-1")], "")]);
    let mut global = Variables::new();
    let (end, reports) = file_setup(&file, &fake, &fake.timer(), &Variables::new(), &mut global);
    assert_eq!(end, HookEnd::Completed);
    assert_eq!(global, vars(&[("token", s("t-1"))]));
    assert_eq!(fake.paths(), ["/login"]);
    assert_eq!(ids(&reports), [0]);
    assert_eq!(failures(&reports), [None]);
}

/// Proof 2: a scenario's `setup` reads `global.` and `env.` values and
/// writes `scenario.` ones, and an iteration given both stores reads them.
#[test]
fn a_scenario_setup_reads_global_and_writes_scenario() {
    let mut hooks = Hooks::new();
    hooks.setup = vec![takes(get("/login"), "token", "X-Token")];
    hooks.scenario.setup = vec![takes(
        header_step("Bearer ${global.token}"),
        "currency",
        "X-Currency",
    )];
    hooks.scenario.steps = vec![sending(
        sending(get("/buy"), "Authorization", "Bearer ${global.token}"),
        "X-Pay",
        "${scenario.currency}-${env.REGION}",
    )];
    let (file, scenario) = hooks.runners();
    let fake = Fake::new(vec![
        answer(200, &[("X-Token", "t-1")], ""),
        answer(200, &[("X-Currency", "EUR")], ""),
        ok(200, Duration::ZERO),
    ]);
    let timer = fake.timer();
    let env = vars(&[("REGION", s("eu"))]);
    let mut global = Variables::new();
    let mut store = Variables::new();

    let (end, _) = file_setup(&file, &fake, &timer, &env, &mut global);
    assert_eq!(end, HookEnd::Completed);
    let (end, reports) = scenario_setup(&scenario, &fake, &timer, &env, &global, &mut store);
    assert_eq!(end, HookEnd::Completed);
    assert_eq!(ids(&reports), [1]);
    assert_eq!(
        fake.requests()[1].headers,
        only_header("Authorization", "Bearer t-1")
    );
    assert_eq!(store, vars(&[("currency", s("EUR"))]));

    let mut user = UserState::new(());
    let scopes = Scopes {
        env: &env,
        global: &global,
        scenario: &store,
    };
    let (end, _) = run_as(&scenario, &fake, &timer, &mut user, FIRST, scopes);
    assert_eq!(end, IterationEnd::Completed);
    assert_eq!(fake.paths(), ["/login", "/a", "/buy"]);
    assert_eq!(
        fake.requests()[2].headers,
        [
            ("Authorization".to_owned(), "Bearer t-1".to_owned()),
            ("X-Pay".to_owned(), "EUR-eu".to_owned()),
        ]
    );
}

/// Proof 3: each teardown reads a value its setup wrote and one an earlier
/// teardown step wrote.
#[test]
fn teardowns_read_what_setup_and_earlier_teardown_steps_wrote() {
    let setup = || vec![takes(get("/s"), "a", "X-A")];
    let teardown = |both: &str| vec![takes(get("/t"), "b", "X-B"), sending(get("/u"), "X", both)];
    let replies = || {
        vec![
            answer(200, &[("X-A", "A")], ""),
            answer(200, &[("X-B", "B")], ""),
            ok(200, Duration::ZERO),
        ]
    };
    let mut hooks = Hooks::new();
    hooks.setup = setup();
    hooks.teardown = teardown("${global.a}-${global.b}");
    hooks.scenario.setup = setup();
    hooks.scenario.teardown = teardown("${scenario.a}-${scenario.b}");
    let (file, scenario) = hooks.runners();
    let none = Variables::new();

    let fake = Fake::new(replies());
    let timer = fake.timer();
    let mut global = Variables::new();
    let (end, _) = file_setup(&file, &fake, &timer, &none, &mut global);
    assert_eq!(end, HookEnd::Completed);
    let (end, reports) = file_teardown(&file, &fake, &timer, &none, &mut global);
    assert_eq!(end, HookEnd::Completed);
    assert_eq!(ids(&reports), [1, 2]);
    assert_eq!(fake.paths(), ["/s", "/t", "/u"]);
    assert_eq!(fake.requests()[2].headers, only_header("X", "A-B"));

    let fake = Fake::new(replies());
    let timer = fake.timer();
    let mut store = Variables::new();
    let (end, _) = scenario_setup(&scenario, &fake, &timer, &none, &none, &mut store);
    assert_eq!(end, HookEnd::Completed);
    let (end, reports) = scenario_teardown(&scenario, &fake, &timer, &none, &none, &mut store);
    assert_eq!(end, HookEnd::Completed);
    assert_eq!(ids(&reports), [2, 3]);
    assert_eq!(fake.paths(), ["/s", "/t", "/u"]);
    assert_eq!(fake.requests()[2].headers, only_header("X", "A-B"));
}

/// Proof 4.
#[test]
fn a_required_failure_ends_a_hook_and_an_optional_one_doesnt() {
    let mut hooks = Hooks::new();
    hooks.setup = vec![
        optional(takes(get("/a"), "a", "X-A")),
        get("/b"),
        get("/c"),
        get("/d"),
    ];
    let (file, _) = hooks.runners();
    let fake = Fake::new(vec![
        ok(500, Duration::ZERO),
        ok(200, Duration::ZERO),
        ok(500, Duration::ZERO),
    ]);
    let mut global = vars(&[("a", s("old"))]);
    let (end, reports) = file_setup(&file, &fake, &fake.timer(), &Variables::new(), &mut global);
    assert_eq!(hook_ending(end), Some((2, StepFailure::Status)));
    assert_eq!(
        failures(&reports),
        [Some(StepFailure::Status), None, Some(StepFailure::Status)]
    );
    assert_eq!(fake.paths(), ["/a", "/b", "/c"]);
    assert_eq!(global.get("a"), None);

    let mut hooks = Hooks::new();
    hooks.setup = vec![optional(get("/a"))];
    let (file, _) = hooks.runners();
    let fake = Fake::new(vec![ok(500, Duration::ZERO)]);
    let mut global = Variables::new();
    let (end, reports) = file_setup(&file, &fake, &fake.timer(), &Variables::new(), &mut global);
    assert_eq!(failures(&reports), [Some(StepFailure::Status)]);
    assert_eq!(end, HookEnd::Completed);
}

/// Proof 5.
#[test]
fn a_teardown_after_a_failed_setup_sees_what_it_wrote() {
    let mut hooks = Hooks::new();
    hooks.setup = vec![takes(get("/a"), "a", "X-A"), get("/b")];
    hooks.teardown = vec![sending(get("/t"), "X", "${global.a}")];
    let (file, _) = hooks.runners();
    let fake = Fake::new(vec![
        answer(200, &[("X-A", "A")], ""),
        ok(500, Duration::ZERO),
        ok(200, Duration::ZERO),
    ]);
    let timer = fake.timer();
    let none = Variables::new();
    let mut global = Variables::new();
    let (end, _) = file_setup(&file, &fake, &timer, &none, &mut global);
    assert_eq!(hook_ending(end), Some((1, StepFailure::Status)));
    let (end, _) = file_teardown(&file, &fake, &timer, &none, &mut global);
    assert_eq!(end, HookEnd::Completed);
    assert_eq!(fake.paths(), ["/a", "/b", "/t"]);
    assert_eq!(fake.requests()[2].headers, only_header("X", "A"));
}

/// Runs a file `setup` of `steps` on a fresh fake with no replies, and
/// gives how it ended and the timer's sleeps.
fn setup_of_waits(steps: Vec<Step>, env: &Variables) -> (HookEnd, Vec<Duration>) {
    let mut hooks = Hooks::new();
    hooks.setup = steps;
    let (file, _) = hooks.runners();
    let fake = Fake::new(vec![]);
    let timer = fake.timer();
    let (end, reports) = file_setup(&file, &fake, &timer, env, &mut Variables::new());
    assert!(reports.is_empty());
    (end, timer.sleeps())
}

/// Proof 6: a `wait` longer than `hook_timeout` is cut there, and ends the
/// run naming it.
#[test]
fn hook_timeout_cuts_a_wait() {
    let secs = Duration::from_secs;
    let (end, sleeps) = setup_of_waits(vec![wait(secs(20))], &Variables::new());
    assert_eq!(hook_ending(end), Some((0, StepFailure::Deadline)));
    assert_eq!(sleeps, [secs(10)]);
}

/// Runs a file `setup` of `first`, then `/after`, where `first` times out
/// in `body` just as the hook's 10 s limit passes, and checks that `first`
/// fails as `deadline`, keeps its `timeout` and ends the run.
fn cut_at_the_hook_limit(first: Step) {
    let secs = Duration::from_secs;
    let mut hooks = Hooks::new();
    hooks.setup = vec![first, get("/after")];
    let (file, _) = hooks.runners();
    let fake = Fake::new(vec![fail(
        FailureKind::Timeout,
        FailureStage::Body,
        secs(10),
    )]);
    let mut global = Variables::new();
    let (end, reports) = file_setup(&file, &fake, &fake.timer(), &Variables::new(), &mut global);
    assert_eq!(fake.timeouts(), [secs(10)]);
    assert_eq!(fake.paths(), ["/a"]);
    assert_eq!(failures(&reports), [Some(StepFailure::Deadline)]);
    assert_eq!(
        outcomes(&reports[0]).last(),
        Some(&Outcome::Failed {
            kind: FailureKind::Timeout,
            stage: FailureStage::Body,
        })
    );
    assert_eq!(hook_ending(end), Some((0, StepFailure::Deadline)));
}

/// Proof 6: a request `hook_timeout` cuts short fails as `deadline` and
/// ends the run, required or not.
#[test]
fn hook_timeout_cuts_a_request_required_or_optional() {
    cut_at_the_hook_limit(get("/a"));
    cut_at_the_hook_limit(optional(get("/a")));
}

/// The latest instant `now` can be moved to: add the largest step that
/// fits, then halve it.
fn latest_instant(now: Instant) -> Instant {
    let mut at = now;
    let mut step = Duration::MAX;
    while !step.is_zero() {
        match at.checked_add(step) {
            Some(next) => at = next,
            None => step /= 2,
        }
    }
    at
}

/// Proof 6: when `hook_timeout` is too long to add to the clock, the limit
/// is still finite. Here the clock is 5 s from its end, so the 10 s limit
/// is halved to 5 s, and a 20 s `wait` is cut there.
#[test]
fn a_hook_limit_near_the_clocks_end_stays_finite() {
    let secs = Duration::from_secs;
    let mut hooks = Hooks::new();
    hooks.setup = vec![wait(secs(20))];
    let (file, _) = hooks.runners();
    let fake = Fake::new(vec![]);
    let timer = fake.timer();
    let now = fake.clock.now();
    fake.clock.advance(latest_instant(now) - secs(5) - now);
    let (end, _) = file_setup(
        &file,
        &fake,
        &timer,
        &Variables::new(),
        &mut Variables::new(),
    );
    assert_eq!(hook_ending(end), Some((0, StepFailure::Deadline)));
    assert_eq!(timer.sleeps(), [secs(5)]);
}

/// Proof 6: a step whose last response its checks accept stays passed when
/// `hook_timeout` cuts its retries short. A step due after it, with no time
/// left, ends the run as `deadline`.
#[test]
fn a_passed_step_stays_passed_when_hook_timeout_cuts_its_retries() {
    let secs = Duration::from_secs;
    let step = || {
        with(retrying(get("/a"), secs(5)), |r| {
            r.expect.status = StatusMatch::OneOf(vec![503]);
        })
    };
    for after in [false, true] {
        let mut hooks = Hooks::new();
        hooks.setup = vec![step()];
        if after {
            hooks.setup.push(get("/after"));
        }
        let (file, _) = hooks.runners();
        let fake = Fake::new(vec![ok(503, secs(9))]);
        let timer = fake.timer();
        let (end, reports) = file_setup(
            &file,
            &fake,
            &timer,
            &Variables::new(),
            &mut Variables::new(),
        );
        assert_eq!(failures(&reports), [None], "{after}");
        assert_eq!(timer.sleeps(), [secs(1)], "{after}");
        if after {
            assert_eq!(fake.paths(), ["/a"]);
            assert_eq!(hook_ending(end), Some((1, StepFailure::Deadline)));
        } else {
            assert_eq!(end, HookEnd::Completed);
        }
    }
}

/// Runs a file `setup` of `first`, then `/after`, where `first` fails as an
/// invalid request that comes back at 12 s, past the hook's 10 s limit. It
/// checks that only `/a` was sent and that its report failed as
/// `no_response`, and returns how the run ended.
fn invalid_request_past_the_limit(first: Step) -> Option<(usize, StepFailure)> {
    let secs = Duration::from_secs;
    let mut hooks = Hooks::new();
    hooks.setup = vec![first, get("/after")];
    let (file, _) = hooks.runners();
    let fake = Fake::new(vec![
        fail(FailureKind::InvalidRequest, FailureStage::Prepare, secs(12)),
        ok(200, Duration::ZERO),
    ]);
    let (end, reports) = file_setup(
        &file,
        &fake,
        &fake.timer(),
        &Variables::new(),
        &mut Variables::new(),
    );
    assert_eq!(fake.paths(), ["/a"]);
    assert_eq!(failures(&reports), [Some(StepFailure::NoResponse)]);
    hook_ending(end)
}

/// Proof 6: a required step's own failure that comes back past
/// `hook_timeout` ends the run with its own category, and an optional
/// step's ends it as `deadline`.
#[test]
fn a_required_steps_own_failure_past_hook_timeout_keeps_its_category() {
    assert_eq!(
        invalid_request_past_the_limit(get("/a")),
        Some((0, StepFailure::NoResponse))
    );
    assert_eq!(
        invalid_request_past_the_limit(optional(get("/a"))),
        Some((0, StepFailure::Deadline))
    );
}

/// Proof 6: when only `hook_timeout` has run out, the ending names the
/// step of the hook's own list. When a `repeat`'s own deadline has passed,
/// it names the outermost such `repeat`.
#[test]
fn a_hook_timeout_ending_names_the_list_step_unless_a_repeat_ran_out() {
    let secs = Duration::from_secs;
    for (inner, named, slept) in [(60, 0, 10), (5, 1, 5), (10, 1, 10)] {
        let nested = repeat(
            1,
            secs(60),
            vec![repeat(1, secs(inner), vec![wait(secs(20))])],
        );
        let (end, sleeps) = setup_of_waits(vec![nested], &Variables::new());
        assert_eq!(
            hook_ending(end),
            Some((named, StepFailure::Deadline)),
            "{inner}"
        );
        assert_eq!(sleeps, [secs(slept)], "{inner}");
    }
}

/// Proof 6: an `if` is the running step of the hook's list while its branch
/// runs, so `hook_timeout` alone names it.
#[test]
fn a_hook_timeout_ending_can_name_an_if() {
    let secs = Duration::from_secs;
    let mut hooks = Hooks::new();
    hooks.setup = vec![
        get("/a"),
        Step::If(IfStep {
            when: when_env("FLAG"),
            then: vec![wait(secs(20))],
            otherwise: vec![],
        }),
    ];
    let (file, _) = hooks.runners();
    let fake = Fake::new(vec![ok(200, secs(1))]);
    let timer = fake.timer();
    let env = vars(&[("FLAG", s("on"))]);
    let (end, _) = file_setup(&file, &fake, &timer, &env, &mut Variables::new());
    assert_eq!(hook_ending(end), Some((1, StepFailure::Deadline)));
    assert_eq!(timer.sleeps(), [secs(9)]);
}

/// Proof 6.
#[test]
fn a_hook_that_ends_at_its_limit_completes() {
    let secs = Duration::from_secs;
    let (end, sleeps) = setup_of_waits(vec![wait(secs(10))], &Variables::new());
    assert_eq!(end, HookEnd::Completed);
    assert_eq!(sleeps, [secs(10)]);
}

/// Proof 6: the limit counts from the run's start, not from when the plan
/// or the runner was built, nor from when the clock started.
#[test]
fn the_hook_limit_counts_from_the_runs_start() {
    let secs = Duration::from_secs;
    for (duration, ending, slept) in [(9, None, 9), (11, Some((0, StepFailure::Deadline)), 10)] {
        let mut hooks = Hooks::new();
        hooks.setup = vec![wait(secs(duration))];
        let (file, _) = hooks.runners();
        let fake = Fake::new(vec![]);
        let timer = fake.timer();
        fake.clock.advance(secs(3600));
        let (end, _) = file_setup(
            &file,
            &fake,
            &timer,
            &Variables::new(),
            &mut Variables::new(),
        );
        assert_eq!(hook_ending(end), ending, "{duration}");
        assert_eq!(timer.sleeps(), [secs(slept)], "{duration}");
    }
}

/// Proof 6: a scenario's `hook_timeout` bounds its hooks, and the file's
/// bounds the file hooks.
#[test]
fn a_scenario_hook_timeout_overrides_the_files() {
    let secs = Duration::from_secs;
    let mut hooks = Hooks::new();
    hooks.scenario.limits.hook_timeout = secs(2);
    hooks.setup = vec![wait(secs(5))];
    hooks.scenario.setup = vec![wait(secs(5))];
    let (file, scenario) = hooks.runners();
    let none = Variables::new();

    let fake = Fake::new(vec![]);
    let timer = fake.timer();
    let (end, _) = scenario_setup(
        &scenario,
        &fake,
        &timer,
        &none,
        &none,
        &mut Variables::new(),
    );
    assert_eq!(hook_ending(end), Some((1, StepFailure::Deadline)));
    assert_eq!(timer.sleeps(), [secs(2)]);

    let fake = Fake::new(vec![]);
    let timer = fake.timer();
    let (end, _) = file_setup(&file, &fake, &timer, &none, &mut Variables::new());
    assert_eq!(end, HookEnd::Completed);
    assert_eq!(timer.sleeps(), [secs(5)]);
}

/// Proof 7 and focus 5: each run makes one session and sends every request
/// on it, so a setup's session is never its teardown's.
#[test]
fn each_hook_run_makes_one_session() {
    let mut hooks = Hooks::new();
    hooks.setup = vec![get("/a"), get("/b")];
    hooks.teardown = vec![get("/c")];
    hooks.scenario.setup = vec![get("/d")];
    let (file, scenario) = hooks.runners();
    let sessions = Sessions::new((0..6).map(|_| ok(200, Duration::ZERO)).collect());
    let timer = sessions.fake.timer();
    let none = Variables::new();
    let mut global = Variables::new();

    let (end, _) = file_setup(&file, &sessions, &timer, &none, &mut global);
    assert_eq!(end, HookEnd::Completed);
    assert_eq!(sessions.made(), 1);
    assert_eq!(sessions.used(), [1, 1]);

    let (end, reports) = file_teardown(&file, &sessions, &timer, &none, &mut global);
    assert_eq!(end, HookEnd::Completed);
    assert_eq!(sessions.made(), 2);
    assert_eq!(sessions.used(), [1, 1, 2]);
    assert_eq!(ids(&reports), [2]);

    let (end, _) = file_setup(&file, &sessions, &timer, &none, &mut global);
    assert_eq!(end, HookEnd::Completed);
    assert_eq!(sessions.used(), [1, 1, 2, 3, 3]);

    let mut store = Variables::new();
    let (end, _) = scenario_setup(&scenario, &sessions, &timer, &none, &global, &mut store);
    assert_eq!(end, HookEnd::Completed);
    assert_eq!(sessions.made(), 4);
    assert_eq!(sessions.used(), [1, 1, 2, 3, 3, 4]);
    assert_eq!(sessions.fake.paths(), ["/a", "/b", "/c", "/a", "/b", "/d"]);
}

/// Proof 7: an empty hook completes at once. `NoClock` panics if the run
/// reads the clock, and `Sessions` counts any session it makes.
#[test]
fn an_empty_hook_makes_no_session_reads_no_clock_and_reports_nothing() {
    let (file, scenario) = Hooks::new().runners();
    let sessions = Sessions::new(vec![]);
    let env = vars(&[("E", s("e"))]);
    let filled_global = vars(&[("g", s("g"))]);
    let filled_scenario = vars(&[("x", s("x"))]);
    let mut global = filled_global.clone();
    let mut store = filled_scenario.clone();
    let done = (HookEnd::Completed, vec![]);

    assert_eq!(
        file_setup(&file, &sessions, &NoClock, &env, &mut global),
        done
    );
    assert_eq!(
        file_teardown(&file, &sessions, &NoClock, &env, &mut global),
        done
    );
    assert_eq!(
        scenario_setup(&scenario, &sessions, &NoClock, &env, &global, &mut store),
        done
    );
    assert_eq!(
        scenario_teardown(&scenario, &sessions, &NoClock, &env, &global, &mut store),
        done
    );
    assert_eq!(sessions.made(), 0);
    assert!(sessions.used().is_empty());
    assert_eq!(global, filled_global);
    assert_eq!(store, filled_scenario);
}

/// Proof 8: a file hook follows the file-level `redirects`, and a
/// scenario's hook its scenario's.
#[test]
fn hooks_follow_their_own_redirects() {
    let mut hooks = Hooks::new();
    hooks.http.redirects = 5;
    hooks.scenario.http.redirects = 1;
    hooks.setup = vec![get("/r")];
    hooks.scenario.setup = vec![get("/r")];
    let (file, scenario) = hooks.runners();
    let sessions = Sessions::new(vec![
        ok(302, Duration::ZERO),
        ok(302, Duration::ZERO),
        ok(200, Duration::ZERO),
        ok(302, Duration::ZERO),
        ok(302, Duration::ZERO),
    ]);
    let timer = sessions.fake.timer();
    let none = Variables::new();
    let mut global = Variables::new();

    let (end, _) = file_setup(&file, &sessions, &timer, &none, &mut global);
    assert_eq!(end, HookEnd::Completed);
    assert_eq!(sessions.fake.paths(), ["/r"; 3]);

    let (end, reports) = scenario_setup(
        &scenario,
        &sessions,
        &timer,
        &none,
        &global,
        &mut Variables::new(),
    );
    assert_eq!(hook_ending(end), Some((1, StepFailure::NoResponse)));
    assert_eq!(
        outcomes(&reports[0]).last(),
        Some(&Outcome::Failed {
            kind: FailureKind::TooManyRedirects,
            stage: FailureStage::Prepare,
        })
    );
    assert_eq!(sessions.fake.paths(), ["/r"; 5]);
}

/// Proof 8: a value between the scenario's `max_variable_size` and the
/// file's passes a file hook's `extract` and fails a scenario hook's.
#[test]
fn hooks_bound_extraction_by_their_own_max_variable_size() {
    let mut hooks = Hooks::new();
    hooks.scenario.limits.max_variable_size = ByteSize(4);
    hooks.setup = vec![takes(get("/v"), "v", "X-V")];
    hooks.scenario.setup = vec![takes(get("/v"), "v", "X-V")];
    let (file, scenario) = hooks.runners();
    let fake = Fake::new(vec![
        answer(200, &[("X-V", "12345")], ""),
        answer(200, &[("X-V", "12345")], ""),
    ]);
    let timer = fake.timer();
    let none = Variables::new();
    let mut global = Variables::new();

    let (end, _) = file_setup(&file, &fake, &timer, &none, &mut global);
    assert_eq!(end, HookEnd::Completed);
    assert_eq!(global, vars(&[("v", s("12345"))]));

    let mut store = Variables::new();
    let (end, _) = scenario_setup(&scenario, &fake, &timer, &none, &global, &mut store);
    assert_eq!(hook_ending(end), Some((1, StepFailure::Extract)));
    assert_eq!(store.get("v"), None);
}

/// Proof 11: dropping a setup during its second request keeps the first
/// step's report and value, and the executor serves the teardown.
#[test]
fn dropping_a_setup_keeps_what_it_wrote() {
    let mut hooks = Hooks::new();
    hooks.setup = vec![takes(get("/a"), "a", "X-A"), get("/b")];
    hooks.teardown = vec![get("/c")];
    let (file, _) = hooks.runners();
    let fake = Fake::new(vec![
        answer(200, &[("X-A", "A")], ""),
        Reply::Stall,
        ok(200, Duration::ZERO),
    ]);
    let timer = fake.timer();
    let none = Variables::new();
    let mut global = Variables::new();
    let mut reports = Vec::new();
    let mut sink = |report: StepReport| reports.push(report);
    let mut future = Box::pin(file.run_setup(&fake, &timer, &none, &mut global, &mut sink));
    let poll = future
        .as_mut()
        .poll(&mut Context::from_waker(Waker::noop()));
    assert!(poll.is_pending());
    drop(future);
    assert_eq!(ids(&reports), [0]);
    assert_eq!(failures(&reports), [None]);
    assert_eq!(global, vars(&[("a", s("A"))]));

    let (end, _) = file_teardown(&file, &fake, &timer, &none, &mut global);
    assert_eq!(end, HookEnd::Completed);
    assert_eq!(fake.paths(), ["/a", "/b", "/c"]);
}

/// Proof 12.
#[test]
fn a_hook_nested_1000_deep_runs_on_a_small_stack() {
    let (ends, segments) = std::thread::Builder::new()
        .stack_size(2 * 1024 * 1024)
        .spawn(|| {
            let deep = || {
                let mut steps = vec![get("/deep")];
                for _ in 0..1000 {
                    steps = vec![repeat(1, Duration::from_secs(60), steps)];
                }
                steps
            };
            let mut hooks = Hooks::new();
            hooks.setup = deep();
            hooks.scenario.setup = deep();
            let (file, scenario) = hooks.runners();
            let fake = Fake::new(vec![ok(200, Duration::ZERO), ok(200, Duration::ZERO)]);
            let timer = fake.timer();
            let none = Variables::new();
            let mut global = Variables::new();
            let (file_end, file_reports) = file_setup(&file, &fake, &timer, &none, &mut global);
            let mut store = Variables::new();
            let (scenario_end, scenario_reports) =
                scenario_setup(&scenario, &fake, &timer, &none, &global, &mut store);
            let file_path = file_reports
                .first()
                .and_then(|report| file.path(report.step))
                .map(|path| path.segments().len());
            let scenario_path = scenario_reports
                .first()
                .and_then(|report| scenario.path(report.step))
                .map(|path| path.segments().len());
            ((file_end, scenario_end), (file_path, scenario_path))
        })
        .expect("the thread starts")
        .join()
        .expect("no stack overflow");
    assert_eq!(ends, (HookEnd::Completed, HookEnd::Completed));
    assert_eq!(segments, (Some(3002), Some(3004)));
}

/// Proof 12.
#[test]
fn a_long_hook_loop_yields_every_16_steps() {
    let mut hooks = Hooks::new();
    hooks.setup = vec![repeat(
        1000,
        Duration::from_secs(60),
        vec![wait(Duration::ZERO)],
    )];
    let (file, _) = hooks.runners();
    let fake = Fake::new(vec![]);
    let timer = fake.timer();
    let none = Variables::new();
    let mut global = Variables::new();
    let mut sink = |_: StepReport| {};
    let mut future = pin!(file.run_setup(&fake, &timer, &none, &mut global, &mut sink));
    let wakes = Arc::new(Wakes::default());
    let waker = Waker::from(Arc::clone(&wakes));
    let mut context = Context::from_waker(&waker);
    let mut notes = Vec::new();
    let end = loop {
        if let Poll::Ready(end) = future.as_mut().poll(&mut context) {
            break end;
        }
        notes.push(timer.sleeps().len());
        assert!(notes.len() <= 1000, "the walk yields without end");
    };
    let expected: Vec<usize> = (0..62).map(|k| 16 * k + 15).collect();
    assert_eq!(notes, expected);
    assert_eq!(wakes.0.load(Ordering::SeqCst), 62);
    assert_eq!(timer.sleeps().len(), 1000);
    assert_eq!(end, HookEnd::Completed);
}

#[test]
fn the_hook_futures_are_send() {
    fn assert_send<T: Send>(_: &T) {}
    let mut hooks = Hooks::new();
    hooks.setup = vec![get("/a")];
    hooks.scenario.setup = vec![get("/a")];
    let (file, scenario) = hooks.runners();
    let fake = Fake::new(vec![ok(200, Duration::ZERO), ok(200, Duration::ZERO)]);
    let timer = fake.timer();
    let none = Variables::new();
    let mut global = Variables::new();
    let mut store = Variables::new();
    let mut reports = Vec::new();
    let mut sink = |report: StepReport| reports.push(report);

    let future = file.run_setup(&fake, &timer, &none, &mut global, &mut sink);
    assert_send(&future);
    assert_eq!(block_on(future), HookEnd::Completed);
    let future = scenario.run_setup(&fake, &timer, &none, &global, &mut store, &mut sink);
    assert_send(&future);
    assert_eq!(block_on(future), HookEnd::Completed);
    assert_eq!(ids(&reports), [0, 1]);
}

/// Proof 13: a canary in every store, in a hook's header and in a reply
/// never shows in a report, an ending, a runner or a store. One hook fails
/// as `status` and one as `unset_variable`.
#[test]
fn hook_values_never_reach_reports_endings_or_debug() {
    let mut hooks = Hooks::new();
    // The file `setup` writes the names its `teardown` and the scenario's
    // `setup` read, so the plan holds, but it never runs here.
    hooks.setup = vec![takes(
        takes(get("/g"), "token", "X-Token"),
        "gone",
        "X-Gone",
    )];
    hooks.teardown = vec![header_step("Bearer ${global.gone}")];
    hooks.scenario.setup = vec![takes(
        header_step("Bearer CANARY-7f3a ${global.token} ${scenario.sid} ${env.KEY}"),
        "sid",
        "X-Sid",
    )];
    let (file, scenario) = hooks.runners();
    let fake = Fake::new(vec![answer(
        500,
        &[("X-Sid", "CANARY-7f3a-reply")],
        "CANARY-7f3a body",
    )]);
    let timer = fake.timer();
    let env = vars(&[("KEY", s("CANARY-7f3a-env"))]);
    let mut global = vars(&[("token", s("CANARY-7f3a-global"))]);
    let mut store = vars(&[
        ("sid", s("CANARY-7f3a-scenario")),
        ("kept", s("CANARY-7f3a-kept")),
    ]);

    let (status, mut reports) = scenario_setup(&scenario, &fake, &timer, &env, &global, &mut store);
    assert_eq!(hook_ending(status.clone()), Some((1, StepFailure::Status)));
    let sent = &fake.requests()[0].headers[0].1;
    assert_eq!(sent.matches("CANARY").count(), 4, "the canaries were sent");
    let (unset, more) = file_teardown(&file, &fake, &timer, &env, &mut global);
    assert_eq!(
        hook_ending(unset.clone()),
        Some((1, StepFailure::UnsetVariable))
    );
    reports.extend(more);
    assert_eq!(reports.len(), 2);

    let shown = [
        format!("{reports:?}"),
        format!("{status:?}"),
        format!("{unset:?}"),
        format!("{file:?}"),
        format!("{scenario:?}"),
        format!("{env:?}"),
        format!("{global:?}"),
        format!("{store:?}"),
    ];
    for text in shown {
        assert!(!text.contains("CANARY"), "{text}");
    }
}

/// Focus 1: a user's own `token` and the `global.token` a file hook wrote
/// are two names.
#[test]
fn a_user_name_and_a_global_name_stay_apart() {
    let mut hooks = Hooks::new();
    hooks.setup = vec![takes(get("/login"), "token", "X-Token")];
    hooks.scenario.steps = vec![
        takes(get("/me"), "token", "X-Token"),
        sending(get("/both"), "X", "${token}/${global.token}"),
    ];
    let (file, scenario) = hooks.runners();
    let fake = Fake::new(vec![
        answer(200, &[("X-Token", "g")], ""),
        answer(200, &[("X-Token", "u")], ""),
        ok(200, Duration::ZERO),
    ]);
    let timer = fake.timer();
    let none = Variables::new();
    let mut global = Variables::new();
    let (end, _) = file_setup(&file, &fake, &timer, &none, &mut global);
    assert_eq!(end, HookEnd::Completed);

    let mut user = UserState::new(());
    let scopes = Scopes {
        env: &none,
        global: &global,
        scenario: &none,
    };
    let (end, _) = run_as(&scenario, &fake, &timer, &mut user, FIRST, scopes);
    assert_eq!(end, IterationEnd::Completed);
    assert_eq!(fake.requests()[2].headers, only_header("X", "u/g"));
    assert_eq!(global, vars(&[("token", s("g"))]));
    assert_eq!(user.variables, vars(&[("token", s("u"))]));
}

/// Focus 2: an `if` in a hook judges the hook's own store.
#[test]
fn a_hook_if_reads_the_hooks_own_values() {
    let mut hooks = Hooks::new();
    hooks.setup = vec![takes(get("/login"), "token", "X-Token")];
    hooks.teardown = vec![Step::If(IfStep {
        when: Condition::Compare {
            var: VarRef::Global("token".to_owned()),
            op: Comparison::Exists(true),
        },
        then: vec![get("/logout")],
        otherwise: vec![get("/skip")],
    })];
    let (file, _) = hooks.runners();
    for (login, ending, sent) in [
        (
            ok(500, Duration::ZERO),
            Some((0, StepFailure::Status)),
            "/skip",
        ),
        (answer(200, &[("X-Token", "t")], ""), None, "/logout"),
    ] {
        let fake = Fake::new(vec![login, ok(200, Duration::ZERO)]);
        let timer = fake.timer();
        let none = Variables::new();
        let mut global = Variables::new();
        let (end, _) = file_setup(&file, &fake, &timer, &none, &mut global);
        assert_eq!(hook_ending(end), ending, "{sent}");
        let (end, _) = file_teardown(&file, &fake, &timer, &none, &mut global);
        assert_eq!(end, HookEnd::Completed, "{sent}");
        assert_eq!(fake.paths(), ["/login", sent]);
    }
}

/// Focus 3: a teardown step that fails clears a name its setup wrote.
#[test]
fn a_failed_teardown_step_clears_a_name_its_setup_wrote() {
    let mut hooks = Hooks::new();
    hooks.setup = vec![takes(get("/login"), "token", "X-Token")];
    hooks.teardown = vec![takes(get("/refresh"), "token", "X-Token")];
    let (file, _) = hooks.runners();
    let fake = Fake::new(vec![
        answer(200, &[("X-Token", "t")], ""),
        ok(500, Duration::ZERO),
    ]);
    let timer = fake.timer();
    let none = Variables::new();
    let mut global = Variables::new();
    let (end, _) = file_setup(&file, &fake, &timer, &none, &mut global);
    assert_eq!(end, HookEnd::Completed);
    assert_eq!(global, vars(&[("token", s("t"))]));
    let (end, _) = file_teardown(&file, &fake, &timer, &none, &mut global);
    assert_eq!(hook_ending(end), Some((1, StepFailure::Status)));
    assert_eq!(global.get("token"), None);
}

/// Focus 4: a hook's `path` joins the plan's `base_url`, in a file hook and
/// in a scenario's.
#[test]
fn a_hook_path_joins_the_plans_base_url() {
    let mut hooks = Hooks::new();
    hooks.base_url = Some("http://127.0.0.1");
    hooks.setup = vec![get_path("/admin/login")];
    hooks.scenario.setup = vec![get_path("/admin/seed")];
    let (file, scenario) = hooks.runners();
    let fake = Fake::new(vec![ok(200, Duration::ZERO), ok(200, Duration::ZERO)]);
    let timer = fake.timer();
    let none = Variables::new();
    let mut global = Variables::new();
    let (end, _) = file_setup(&file, &fake, &timer, &none, &mut global);
    assert_eq!(end, HookEnd::Completed);
    let (end, _) = scenario_setup(
        &scenario,
        &fake,
        &timer,
        &none,
        &global,
        &mut Variables::new(),
    );
    assert_eq!(end, HookEnd::Completed);
    let joined = |path: &str| RequestUrl::Joined {
        base: "http://127.0.0.1".to_owned(),
        path: path.to_owned(),
    };
    let urls: Vec<_> = fake.requests().into_iter().map(|r| r.url).collect();
    assert_eq!(urls, [joined("/admin/login"), joined("/admin/seed")]);
}
