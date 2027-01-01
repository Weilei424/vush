//! The run coordinator, on the simulated runtime: what it refuses, the order
//! of a run's hooks and users, the stores, what each failure stops, and
//! cancelling.

use std::collections::BTreeSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{MutexGuard, PoisonError};
use std::thread;

use vush_core::plan::RateSchedule;
use vush_core::runner::{
    ArrivalEnd, ClosedEnd, Coordinator, CoordinatorError, HookRun, IterationSink, LoadEnd, RunEnd,
    RunSinks, ScenarioEnd, StepSink, UserSinks,
};

use super::arrivals::arriving;
use super::closed::{by_user, closed, counted, hooked, ms, secs, short_hooks, timed};
use super::sim::Sim;
use super::*;

/// The scopes of the scenarios' scribes, in plan order, which are also the
/// scenarios' names.
const SCOPES: [&str; 16] = [
    "s0", "s1", "s2", "s3", "s4", "s5", "s6", "s7", "s8", "s9", "s10", "s11", "s12", "s13", "s14",
    "s15",
];

/// A load whose users all ended cleanly, with no failed hook.
const CLEAN: ClosedEnd = ClosedEnd {
    unfinished: 0,
    failed_setups: 0,
    failed_teardowns: 0,
};

/// A scenario that ran every part, each without a failure.
const RAN: ScenarioEnd = ScenarioEnd {
    setup: Some(HookEnd::Completed),
    users: Some(LoadEnd::Closed(CLEAN)),
    teardown: Some(HookEnd::Completed),
};

/// A scenario that never started.
const UNSTARTED: ScenarioEnd = ScenarioEnd {
    setup: None,
    users: None,
    teardown: None,
};

/// A mutex's value, also after a task panicked holding it.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// One request a scribe was sent.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Sent {
    /// The scribe's scope: `file`, or its scenario's name.
    scope: &'static str,
    /// The request's path.
    path: String,
    /// The request's `X-Send` header, or empty.
    value: String,
    /// When it was sent, as time since zero.
    at: Duration,
}

/// Every request the scribes of one run were sent, in order. Clones share
/// it.
#[derive(Clone, Default)]
struct Ledger(Arc<Mutex<Vec<Sent>>>);

impl Ledger {
    fn push(&self, sent: Sent) {
        lock(&self.0).push(sent);
    }

    /// Every request sent, in order.
    fn sent(&self) -> Vec<Sent> {
        lock(&self.0).clone()
    }

    /// The requests the scribe of `scope` was sent to `path`.
    fn to(&self, scope: &str, path: &str) -> Vec<Sent> {
        let mut sent = self.sent();
        sent.retain(|sent| sent.scope == scope && sent.path == path);
        sent
    }

    /// When each of those was sent.
    fn times(&self, scope: &str, path: &str) -> Vec<Duration> {
        self.to(scope, path).iter().map(|sent| sent.at).collect()
    }

    /// The `X-Send` value of each of those.
    fn values(&self, scope: &str, path: &str) -> Vec<String> {
        self.to(scope, path)
            .into_iter()
            .map(|sent| sent.value)
            .collect()
    }
}

/// An executor that writes each request into a ledger and answers at once,
/// taking no time: `500` for `/fail`, and `200` with an `X-Echo` header that
/// repeats the request's `X-Send` for any other path.
struct Scribe {
    scope: &'static str,
    sim: Sim,
    ledger: Ledger,
}

impl HttpExecutor for Scribe {
    type Session = ();

    fn new_session(&self) {}

    async fn send(&self, _session: &mut (), request: &HttpRequest, _deadline: Instant) -> HttpHop {
        let path = match &request.url {
            RequestUrl::Absolute(url) => url
                .strip_prefix("http://127.0.0.1")
                .expect("the tests send to 127.0.0.1")
                .to_owned(),
            RequestUrl::Joined { path, .. } => path.clone(),
        };
        let value = request
            .headers
            .iter()
            .find(|(name, _)| name == "X-Send")
            .map(|(_, value)| value.clone())
            .unwrap_or_default();
        let (status, headers) = if path == "/fail" {
            (500, Vec::new())
        } else {
            (200, vec![("X-Echo".to_owned(), value.clone().into_bytes())])
        };
        self.ledger.push(Sent {
            scope: self.scope,
            path,
            value,
            at: self.sim.elapsed(),
        });
        HttpHop {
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
                headers,
                body: Vec::new(),
                truncated: false,
                encoded: false,
            }),
        }
    }

    fn follow(
        &self,
        _request: &HttpRequest,
        _response: &HttpResponse,
    ) -> Result<Option<HttpRequest>, Failure> {
        Ok(None)
    }
}

/// `step`, with the header `X-Send: value`, whose references are filled.
fn saying(step: Step, value: &str) -> Step {
    with(step, |request| {
        request.headers.push(("X-Send".to_owned(), tpl(value)));
    })
}

/// A plan with these file hooks and `scenarios`.
fn file_plan(setup: Vec<Step>, teardown: Vec<Step>, scenarios: Vec<Scenario>) -> Arc<WorkloadPlan> {
    let mut draft = draft(None, scenarios);
    draft.setup = setup;
    draft.teardown = teardown;
    Arc::new(WorkloadPlan::new(draft).unwrap())
}

/// `found`, with this `setup` and `teardown`.
fn around(found: Scenario, setup: Vec<Step>, teardown: Vec<Step>) -> Scenario {
    Scenario {
        setup,
        teardown,
        ..found
    }
}

/// `found`, named `name`, so that each scenario of a plan has its own name.
fn named(found: Scenario, name: &str) -> Scenario {
    Scenario {
        name: name.to_owned(),
        ..found
    }
}

/// A scenario named `name` of one user's one iteration, and no hooks.
fn plain(name: &str) -> Scenario {
    closed(name, counted(1, 1), vec![wait(secs(1))])
}

/// A scenario named `name` of 2 users that each run `steps` twice, with
/// every hook a scenario has, each one request.
fn every_hook(name: &str, steps: Vec<Step>) -> Scenario {
    let found = Scenario {
        vu_setup: vec![get("/vs")],
        vu_teardown: vec![get("/vt")],
        ..closed(name, counted(2, 2), steps)
    };
    around(found, vec![get("/ss")], vec![get("/st")])
}

/// The coordinator of `plan` on `sim`, given `executors` scenario
/// executors: the file's scribe (`file`) and one per scenario (`s0`, `s1`,
/// …), sharing one ledger, with `sim` as the timer and `env` holding
/// `E = "e"`.
fn build(
    plan: Arc<WorkloadPlan>,
    sim: &Sim,
    executors: usize,
) -> (Result<Coordinator<Scribe, Sim>, CoordinatorError>, Ledger) {
    let ledger = Ledger::default();
    let scribe = |scope| {
        Arc::new(Scribe {
            scope,
            sim: sim.clone(),
            ledger: ledger.clone(),
        })
    };
    let scenarios = SCOPES[..executors].iter().map(|&scope| scribe(scope));
    let built = Coordinator::new(
        plan,
        scribe("file"),
        scenarios.collect(),
        Arc::new(sim.clone()),
        Arc::new(vars(&[("E", s("e"))])),
    );
    (built, ledger)
}

/// The coordinator of `plan` on `sim`, with one executor per scenario.
fn coordinator(plan: Arc<WorkloadPlan>, sim: &Sim) -> (Coordinator<Scribe, Sim>, Ledger) {
    let count = plan.scenarios().len();
    let (built, ledger) = build(plan, sim, count);
    (
        built.expect("the plan's scenarios are all closed_vus"),
        ledger,
    )
}

/// One user start: the scenario's index, the time since zero and the user's
/// number.
type Start = (usize, Duration, u32);

/// One iteration's ending: the scenario's index, the user's number, and
/// whether it completed.
type End = (usize, u32, bool);

/// A recording [`RunSinks`]: it keeps each hook run and each user start, with
/// the simulated time, and each iteration's ending. It can be told to panic,
/// once, as one user's iteration sink drops.
#[derive(Clone)]
struct Sinks {
    sim: Sim,
    hooks: Arc<Mutex<Vec<(HookRun, Duration)>>>,
    starts: Arc<Mutex<Vec<Start>>>,
    ends: Arc<Mutex<Vec<End>>>,
    /// The scenario's index and the number of the user whose iteration sink
    /// panics as it drops.
    drop_panic_on: Option<(usize, u32)>,
    /// Whether that sink has panicked, which it does once.
    drop_panicked: Arc<AtomicBool>,
}

impl Sinks {
    fn new(sim: &Sim) -> Sinks {
        Sinks {
            sim: sim.clone(),
            hooks: Arc::default(),
            starts: Arc::default(),
            ends: Arc::default(),
            drop_panic_on: None,
            drop_panicked: Arc::default(),
        }
    }

    /// Each hook run, in the order they started.
    fn hooks(&self) -> Vec<HookRun> {
        lock(&self.hooks).iter().map(|&(run, _)| run).collect()
    }

    /// How many users started.
    fn started(&self) -> usize {
        lock(&self.starts).len()
    }

    /// Each iteration's ending, in the order they ended.
    fn ends(&self) -> Vec<End> {
        lock(&self.ends).clone()
    }
}

/// A step sink that drops every report.
struct Quiet;

impl StepSink for Quiet {
    fn report(&mut self, _report: StepReport) {}
}

/// One scenario's user sinks.
struct Users {
    scenario: usize,
    sinks: Sinks,
}

impl UserSinks for Users {
    type Steps = Quiet;
    type Ends = Ends;

    fn sinks(&self, id: NonZeroU32) -> (Quiet, Ends) {
        let start = (self.scenario, self.sinks.sim.elapsed(), id.get());
        lock(&self.sinks.starts).push(start);
        let ends = Ends {
            scenario: self.scenario,
            id: id.get(),
            sinks: self.sinks.clone(),
        };
        (Quiet, ends)
    }
}

/// One user's iteration sink.
struct Ends {
    scenario: usize,
    id: u32,
    sinks: Sinks,
}

impl IterationSink for Ends {
    fn ended(&mut self, vu: Vu, end: IterationEnd) {
        let completed = end == IterationEnd::Completed;
        lock(&self.sinks.ends).push((self.scenario, vu.id.get(), completed));
    }
}

impl Drop for Ends {
    fn drop(&mut self) {
        // Not while unwinding, where a second panic would abort.
        if self.sinks.drop_panic_on == Some((self.scenario, self.id))
            && !thread::panicking()
            && !self.sinks.drop_panicked.swap(true, Ordering::SeqCst)
        {
            panic!("user {}'s sink panics as it drops", self.id);
        }
    }
}

impl RunSinks for Sinks {
    type Hooks = Quiet;
    type Users = Users;

    fn hook(&self, run: HookRun) -> Quiet {
        lock(&self.hooks).push((run, self.sim.elapsed()));
        Quiet
    }

    fn users(&self, scenario: usize) -> Arc<Users> {
        Arc::new(Users {
            scenario,
            sinks: self.clone(),
        })
    }
}

/// What a run left: how it ended, when `run` returned, its sinks and its
/// ledger.
struct Ran {
    end: RunEnd,
    at: Duration,
    sinks: Sinks,
    ledger: Ledger,
}

/// Runs `plan` on `sim` with `sinks`, and the tasks to their ends.
fn run_on(sim: &Sim, sinks: Sinks, plan: Arc<WorkloadPlan>) -> Ran {
    let (coordinator, ledger) = coordinator(plan, sim);
    let (end, at) = sim.run(async {
        let end = coordinator.run(sim, &sinks).await;
        (end, sim.elapsed())
    });
    Ran {
        end,
        at,
        sinks,
        ledger,
    }
}

/// Runs `plan` on a new runtime with plain sinks, and checks that no task
/// panicked.
fn run_plan(plan: Arc<WorkloadPlan>) -> Ran {
    let sim = Sim::new();
    let ran = run_on(&sim, Sinks::new(&sim), plan);
    assert_eq!(sim.panics(), 0);
    ran
}

/// The step a hook run failed at and why, or `None` when it completed.
fn failure(end: &HookEnd) -> Option<(usize, StepFailure)> {
    match end {
        HookEnd::Completed => None,
        HookEnd::Failed { step, failure } => Some((step.index(), *failure)),
    }
}

/// A scenario named `name` whose load is `request_rate`.
fn request_rated(name: &str) -> Scenario {
    let schedule = RateSchedule::Fixed {
        rate: "1/s".parse().unwrap(),
        duration: secs(1),
    };
    Scenario {
        load: LoadModel::RequestRate {
            schedule,
            vus: NonZeroU32::new(2).unwrap(),
        },
        ..plain(name)
    }
}

/// A scenario named `name` of `steps` whose load is `iteration_rate`: `10/s`
/// for 1 s, on at most `max_vus` users, with room to queue every arrival for
/// up to 1 s.
fn arrival(name: &str, max_vus: u32, steps: Vec<Step>) -> Scenario {
    Scenario {
        load: arriving("10/s", secs(1), max_vus, 1_000, secs(1)),
        ..named(scenario(steps), name)
    }
}

/// An arrival load's end with every count 0.
const NO_ARRIVALS: ArrivalEnd = ArrivalEnd {
    started: 0,
    queue_full: 0,
    expired_before_start: 0,
    no_users: 0,
    users: 0,
    unfinished: 0,
    failed_setups: 0,
    failed_teardowns: 0,
};

/// `found`, with a `max_request_rate`.
fn rated(found: Scenario) -> Scenario {
    Scenario {
        max_request_rate: Some("5/s".parse().unwrap()),
        ..found
    }
}

/// What `new` refuses of a plan of `scenarios`, with a file-level
/// `max_request_rate` when `rate` is set, given `executors` scenario
/// executors. It checks that nothing was sent.
fn refused(rate: bool, scenarios: Vec<Scenario>, executors: usize) -> Option<CoordinatorError> {
    let mut draft = draft(None, scenarios);
    if rate {
        draft.max_request_rate = Some("5/s".parse().unwrap());
    }
    let plan = Arc::new(WorkloadPlan::new(draft).unwrap());
    let (built, ledger) = build(plan, &Sim::new(), executors);
    assert_eq!(ledger.sent(), []);
    built.err()
}

#[test]
fn a_request_rate_scenario_is_refused() {
    let refused = refused(false, vec![plain("s0"), request_rated("s1")], 2);
    assert_eq!(
        refused,
        Some(CoordinatorError::RequestRateLoad { scenario: 1 })
    );
    assert_eq!(
        CoordinatorError::RequestRateLoad { scenario: 1 }.to_string(),
        "the scenario at index 1 is request_rate, which can't run yet"
    );
}

#[test]
fn an_arrival_scenario_under_max_request_rate_is_refused() {
    let found = rated(arrival("s0", 2, vec![wait(ms(50))]));
    assert_eq!(
        refused(false, vec![found], 1),
        Some(CoordinatorError::RequestRate { scenario: Some(0) })
    );
}

#[test]
fn an_arrival_scenario_runs_beside_a_closed_one() {
    let s0 = closed("s0", counted(2, 1), vec![wait(ms(300))]);
    let s1 = arrival("s1", 2, vec![wait(ms(50))]);
    let ran = run_plan(file_plan(vec![], vec![], vec![s0, s1]));
    let arrived = ScenarioEnd {
        users: Some(LoadEnd::Arrivals(ArrivalEnd {
            started: 10,
            users: 1,
            ..NO_ARRIVALS
        })),
        ..RAN
    };
    assert_eq!(ran.end.scenarios, [RAN, arrived]);
    assert!(!ran.end.failed());
    // The arrival load's end, where its idle user is stopped.
    assert_eq!(ran.at, secs(1));
}

#[test]
fn a_failed_arrival_login_fails_the_run() {
    let found = short_hooks(Scenario {
        vu_setup: by_user(1, vec![wait(secs(5))], vec![]),
        ..arrival("s0", 1, vec![wait(ms(50))])
    });
    let ran = run_plan(file_plan(vec![], vec![], vec![found]));
    assert!(ran.end.failed());
    // The only place is retired at 1 s, so every arrival queued by then is
    // left with no user.
    assert_eq!(
        ran.end.scenarios[0].users,
        Some(LoadEnd::Arrivals(ArrivalEnd {
            no_users: 10,
            users: 1,
            failed_setups: 1,
            ..NO_ARRIVALS
        }))
    );
    assert_eq!(ran.at, secs(1));
}

#[test]
fn an_arrival_load_fails_on_its_users_not_its_dropped_arrivals() {
    let dropped = ArrivalEnd {
        queue_full: 1,
        expired_before_start: 1,
        no_users: 1,
        ..NO_ARRIVALS
    };
    assert!(!LoadEnd::Arrivals(dropped).failed());
    for end in [
        ArrivalEnd {
            unfinished: 1,
            ..dropped
        },
        ArrivalEnd {
            failed_setups: 1,
            ..dropped
        },
        ArrivalEnd {
            failed_teardowns: 1,
            ..dropped
        },
    ] {
        assert!(LoadEnd::Arrivals(end).failed(), "{end:?}");
    }
}

#[test]
fn a_request_rate_is_refused_at_either_level() {
    assert_eq!(
        refused(true, vec![plain("s0"), plain("s1")], 2),
        Some(CoordinatorError::RequestRate { scenario: None })
    );
    assert_eq!(
        refused(false, vec![plain("s0"), rated(plain("s1"))], 2),
        Some(CoordinatorError::RequestRate { scenario: Some(1) })
    );
    assert_eq!(
        CoordinatorError::RequestRate { scenario: None }.to_string(),
        "max_request_rate is set at file level, and no budget can keep to it yet"
    );
    assert_eq!(
        CoordinatorError::RequestRate { scenario: Some(1) }.to_string(),
        "max_request_rate is set on the scenario at index 1, and no budget can keep to it yet"
    );
}

#[test]
fn the_wrong_number_of_executors_is_refused() {
    let two = || vec![plain("s0"), plain("s1")];
    assert_eq!(
        refused(false, two(), 1),
        Some(CoordinatorError::Executors {
            expected: 2,
            given: 1
        })
    );
    assert_eq!(
        refused(false, two(), 3),
        Some(CoordinatorError::Executors {
            expected: 2,
            given: 3
        })
    );
    assert_eq!(
        CoordinatorError::Executors {
            expected: 2,
            given: 1
        }
        .to_string(),
        "expected 2 scenario executors, one per scenario, and got 1"
    );
}

#[test]
fn refusals_come_in_their_order() {
    assert_eq!(
        refused(true, vec![request_rated("s0"), plain("s1")], 2),
        Some(CoordinatorError::RequestRate { scenario: None })
    );
    assert_eq!(
        refused(false, vec![rated(request_rated("s0")), plain("s1")], 2),
        Some(CoordinatorError::RequestRateLoad { scenario: 0 })
    );
    assert_eq!(
        refused(false, vec![rated(plain("s0")), request_rated("s1")], 2),
        Some(CoordinatorError::RequestRate { scenario: Some(0) })
    );
    assert_eq!(
        refused(false, vec![plain("s0"), request_rated("s1")], 1),
        Some(CoordinatorError::RequestRateLoad { scenario: 1 })
    );
}

/// A plan whose file `setup` fails at its only request, and whose file
/// `teardown` sends `env.E`, with two scenarios that have every hook.
fn failing_file_setup() -> Arc<WorkloadPlan> {
    file_plan(
        vec![get("/fail")],
        vec![saying(get("/ft"), "${env.E}")],
        vec![
            every_hook("s0", vec![get("/u")]),
            every_hook("s1", vec![get("/u")]),
        ],
    )
}

#[test]
fn run_end_fails_on_any_failed_hook_or_user() {
    // `StepId` has no public constructor, so the failed ending comes from a
    // real run.
    let failed = run_plan(failing_file_setup()).end.file_setup;
    assert!(failure(&failed).is_some());
    let clean = RunEnd {
        file_setup: HookEnd::Completed,
        scenarios: vec![RAN],
        file_teardown: HookEnd::Completed,
    };
    assert!(!clean.failed());
    let changes: [&dyn Fn(&mut RunEnd); 7] = [
        &|end| end.file_setup = failed.clone(),
        &|end| end.file_teardown = failed.clone(),
        &|end| end.scenarios[0].setup = Some(failed.clone()),
        &|end| end.scenarios[0].teardown = Some(failed.clone()),
        &|end| {
            end.scenarios[0].users = Some(LoadEnd::Closed(ClosedEnd {
                unfinished: 1,
                ..CLEAN
            }));
        },
        &|end| {
            end.scenarios[0].users = Some(LoadEnd::Closed(ClosedEnd {
                failed_setups: 1,
                ..CLEAN
            }));
        },
        &|end| {
            end.scenarios[0].users = Some(LoadEnd::Closed(ClosedEnd {
                failed_teardowns: 1,
                ..CLEAN
            }));
        },
    ];
    for (index, change) in changes.iter().enumerate() {
        let mut end = clean.clone();
        change(&mut end);
        assert!(end.failed(), "change {index}");
    }
    let unstarted = RunEnd {
        scenarios: vec![UNSTARTED],
        ..clean
    };
    assert!(!unstarted.failed());
}

#[test]
fn a_run_goes_file_setup_scenarios_then_file_teardown() {
    let stage = |name, pause| {
        around(
            closed(name, counted(1, 1), vec![get("/u"), wait(pause)]),
            vec![get("/ss")],
            vec![get("/st")],
        )
    };
    let plan = file_plan(
        vec![get("/fs")],
        vec![get("/ft")],
        vec![stage("s0", secs(1)), stage("s1", secs(3))],
    );
    let ran = run_plan(plan);
    let sent = ran.ledger.sent();
    let trail: Vec<_> = sent
        .iter()
        .map(|sent| (sent.scope, sent.path.as_str(), sent.at))
        .collect();
    let zero = Duration::ZERO;
    assert_eq!(trail.len(), 8, "{trail:?}");
    assert_eq!(
        trail[..3],
        [
            ("file", "/fs", zero),
            ("s0", "/ss", zero),
            ("s1", "/ss", zero)
        ]
    );
    // The users run on tasks of their own, both at time zero.
    let mut users = trail[3..5].to_vec();
    users.sort_unstable();
    assert_eq!(users, [("s0", "/u", zero), ("s1", "/u", zero)]);
    assert_eq!(
        trail[5..],
        [
            ("s0", "/st", secs(1)),
            ("s1", "/st", secs(3)),
            ("file", "/ft", secs(3)),
        ]
    );
    assert_eq!(
        ran.sinks.hooks(),
        [
            HookRun::FileSetup,
            HookRun::ScenarioSetup(0),
            HookRun::ScenarioSetup(1),
            HookRun::ScenarioTeardown(0),
            HookRun::ScenarioTeardown(1),
            HookRun::FileTeardown,
        ]
    );
    assert!(!ran.end.failed());
}

#[test]
fn scenarios_run_side_by_side() {
    let stage = |name| {
        around(
            closed(name, counted(1, 1), vec![get("/u")]),
            vec![wait(secs(1)), get("/ss")],
            vec![],
        )
    };
    let ran = run_plan(file_plan(vec![], vec![], vec![stage("s0"), stage("s1")]));
    assert_eq!(ran.ledger.times("s0", "/ss"), [secs(1)]);
    assert_eq!(ran.ledger.times("s1", "/ss"), [secs(1)]);
    assert_eq!(ran.at, secs(1));
}

#[test]
fn users_read_global_and_their_own_scenarios_store() {
    let stage = |name: &str| {
        let users = vec![saying(get("/u"), "${global.g}/${scenario.v}/${vu.id}")];
        let setup = saying(get("/ss"), &format!("{name}-${{global.g}}"));
        let teardown = vec![
            takes(saying(get("/st"), "${scenario.v}+"), "v", "X-Echo"),
            saying(get("/st2"), "${scenario.v}"),
        ];
        around(
            closed(name, counted(2, 1), users),
            vec![takes(setup, "v", "X-Echo")],
            teardown,
        )
    };
    let plan = file_plan(
        vec![takes(saying(get("/fs"), "g-${env.E}"), "g", "X-Echo")],
        vec![saying(get("/ft"), "${global.g}")],
        vec![stage("s0"), stage("s1")],
    );
    let ran = run_plan(plan);
    let users =
        |scope| -> BTreeSet<String> { ran.ledger.values(scope, "/u").into_iter().collect() };
    let set = |values: [&str; 2]| -> BTreeSet<String> { values.map(str::to_owned).into() };
    assert_eq!(users("s0"), set(["g-e/s0-g-e/1", "g-e/s0-g-e/2"]));
    assert_eq!(users("s1"), set(["g-e/s1-g-e/3", "g-e/s1-g-e/4"]));
    assert_eq!(ran.ledger.values("s0", "/st2"), ["s0-g-e+"]);
    assert_eq!(ran.ledger.values("s1", "/st2"), ["s1-g-e+"]);
    assert_eq!(ran.ledger.values("file", "/ft"), ["g-e"]);
    assert!(!ran.end.failed());
}

#[test]
fn a_failed_file_setup_starts_no_scenario() {
    let ran = run_plan(failing_file_setup());
    assert_eq!(failure(&ran.end.file_setup), Some((0, StepFailure::Status)));
    assert_eq!(
        ran.end,
        RunEnd {
            scenarios: vec![UNSTARTED; 2],
            file_teardown: HookEnd::Completed,
            ..ran.end.clone()
        }
    );
    assert!(ran.end.failed());
    let sent = ran.ledger.sent();
    let trail: Vec<_> = sent
        .iter()
        .map(|sent| (sent.scope, sent.path.as_str(), sent.value.as_str()))
        .collect();
    assert_eq!(trail, [("file", "/fail", ""), ("file", "/ft", "e")]);
    assert_eq!(
        ran.sinks.hooks(),
        [HookRun::FileSetup, HookRun::FileTeardown]
    );
    assert_eq!(ran.sinks.started(), 0);
}

#[test]
fn a_failed_scenario_setup_starts_none_of_its_users() {
    let stage = |name, setup| {
        around(
            closed(name, counted(1, 1), vec![get("/u")]),
            vec![setup],
            vec![get("/st")],
        )
    };
    let plan = file_plan(
        vec![],
        vec![],
        vec![stage("s0", get("/fail")), stage("s1", get("/ss"))],
    );
    let ran = run_plan(plan);
    let [s0, s1] = &ran.end.scenarios[..] else {
        panic!("two scenarios ran");
    };
    // The setup's step is numbered after the scenario's one step.
    assert_eq!(
        s0.setup.as_ref().map(failure),
        Some(Some((1, StepFailure::Status)))
    );
    assert_eq!(s0.users, None);
    assert_eq!(s0.teardown, Some(HookEnd::Completed));
    assert_eq!(*s1, RAN);
    assert!(ran.ledger.to("s0", "/u").is_empty());
    assert_eq!(ran.ledger.to("s1", "/u").len(), 1);
    assert_eq!(ran.ledger.to("s0", "/st").len(), 1);
    assert!(ran.end.failed());
}

#[test]
fn a_failed_teardown_stops_no_other_teardown() {
    let stage = |name, teardown| around(plain(name), vec![], vec![teardown]);
    let plan = file_plan(
        vec![],
        vec![get("/ft")],
        vec![stage("s0", get("/fail")), stage("s1", get("/st"))],
    );
    let ran = run_plan(plan);
    assert_eq!(ran.ledger.to("s1", "/st").len(), 1);
    assert_eq!(ran.ledger.to("file", "/ft").len(), 1);
    let s0 = &ran.end.scenarios[0];
    assert!(s0.teardown.as_ref().and_then(failure).is_some());
    assert_eq!(ran.end.scenarios[1], RAN);
    assert_eq!(ran.end.file_teardown, HookEnd::Completed);
    assert!(ran.end.failed());
}

#[test]
fn an_early_scenario_ends_without_waiting_for_the_other() {
    // Each of s0's users fails its `vu_setup` at 1 s, long before the load's
    // 60 s end.
    let retiring = short_hooks(hooked(
        timed(2, secs(60)),
        vec![wait(secs(1))],
        vec![wait(secs(5))],
        vec![],
    ));
    let s0 = around(named(retiring, "s0"), vec![], vec![get("/st")]);
    let s1 = around(
        closed("s1", counted(1, 1), vec![wait(secs(5))]),
        vec![],
        vec![get("/st")],
    );
    let ran = run_plan(file_plan(vec![], vec![get("/ft")], vec![s0, s1]));
    assert_eq!(
        ran.end.scenarios[0].users,
        Some(LoadEnd::Closed(ClosedEnd {
            failed_setups: 2,
            ..CLEAN
        }))
    );
    assert_eq!(ran.ledger.times("s0", "/st"), [secs(1)]);
    assert_eq!(ran.ledger.times("s1", "/st"), [secs(5)]);
    assert_eq!(ran.ledger.times("file", "/ft"), [secs(5)]);
    assert!(ran.end.failed());
}

#[test]
fn an_unfinished_user_fails_the_run() {
    let sim = Sim::new();
    let sinks = Sinks {
        drop_panic_on: Some((0, 1)),
        ..Sinks::new(&sim)
    };
    let s0 = around(plain("s0"), vec![get("/ss")], vec![get("/st")]);
    let plan = file_plan(vec![get("/fs")], vec![get("/ft")], vec![s0]);
    let ran = run_on(&sim, sinks, plan);
    assert_eq!(
        ran.end,
        RunEnd {
            file_setup: HookEnd::Completed,
            scenarios: vec![ScenarioEnd {
                users: Some(LoadEnd::Closed(ClosedEnd {
                    unfinished: 1,
                    ..CLEAN
                })),
                ..RAN
            }],
            file_teardown: HookEnd::Completed,
        }
    );
    assert!(ran.end.failed());
    assert_eq!(sim.panics(), 1);
}

#[test]
fn a_clean_run_has_every_ending() {
    let plan = file_plan(
        vec![get("/fs")],
        vec![get("/ft")],
        vec![
            every_hook("s0", vec![get("/u")]),
            every_hook("s1", vec![get("/fail")]),
        ],
    );
    let ran = run_plan(plan);
    assert_eq!(
        ran.end,
        RunEnd {
            file_setup: HookEnd::Completed,
            scenarios: vec![RAN; 2],
            file_teardown: HookEnd::Completed,
        }
    );
    // Every iteration of s1 failed, and the run didn't: that is for
    // thresholds.
    let ends = ran.sinks.ends();
    let of = |index| -> Vec<bool> {
        let of = ends.iter().filter(|&&(scenario, ..)| scenario == index);
        of.map(|&(.., completed)| completed).collect()
    };
    assert_eq!(of(0), [true; 4]);
    assert_eq!(of(1), [false; 4]);
    assert!(!ran.end.failed());
}

#[test]
fn empty_setups_count_as_started() {
    let s0 = around(plain("s0"), vec![], vec![get("/st")]);
    let ran = run_plan(file_plan(vec![], vec![get("/ft")], vec![s0]));
    assert_eq!(ran.ledger.to("s0", "/st").len(), 1);
    assert_eq!(ran.ledger.to("file", "/ft").len(), 1);
    assert_eq!(ran.end.file_setup, HookEnd::Completed);
    assert_eq!(ran.end.scenarios[0].setup, Some(HookEnd::Completed));
}

/// Runs `plan` on a new runtime with plain sinks, drops the run once the
/// clock reaches `until`, and runs the tasks to their ends. It checks that
/// the run was dropped and that no task panicked, and gives the ledger and
/// the sinks.
fn dropped_at(plan: Arc<WorkloadPlan>, until: Duration) -> (Ledger, Sinks) {
    let sim = Sim::new();
    let sinks = Sinks::new(&sim);
    let (coordinator, ledger) = coordinator(plan, &sim);
    assert_eq!(sim.run_until(coordinator.run(&sim, &sinks), until), None);
    assert_eq!(sim.panics(), 0);
    (ledger, sinks)
}

#[test]
fn dropping_the_run_stops_its_users_and_runs_no_teardown() {
    let users = hooked(
        timed(2, secs(10)),
        vec![wait(secs(1))],
        vec![],
        vec![get("/vt")],
    );
    let s0 = around(users, vec![], vec![get("/st")]);
    let plan = file_plan(vec![], vec![get("/ft")], vec![s0]);
    let (ledger, _sinks) = dropped_at(plan, secs(3));
    // The users' tasks have run to their ends: each stopped and ran its
    // `vu_teardown`.
    let times = ledger.times("s0", "/vt");
    assert_eq!(times.len(), 2, "{times:?}");
    assert!(times.iter().all(|&at| at <= secs(4)), "{times:?}");
    assert_eq!(ledger.to("s0", "/st"), []);
    assert_eq!(ledger.to("file", "/ft"), []);
}

#[test]
fn dropping_the_run_in_a_hook_runs_no_later_hook() {
    // In the file `setup`.
    let plan = file_plan(
        vec![wait(secs(5)), get("/fs")],
        vec![get("/ft")],
        vec![every_hook("s0", vec![get("/u")])],
    );
    let (ledger, sinks) = dropped_at(plan, secs(1));
    assert_eq!(ledger.sent(), []);
    assert_eq!(sinks.hooks(), [HookRun::FileSetup]);

    // In a scenario's `teardown`.
    let s0 = around(plain("s0"), vec![], vec![wait(secs(5)), get("/st")]);
    let plan = file_plan(vec![], vec![get("/ft")], vec![s0]);
    let (ledger, sinks) = dropped_at(plan, secs(2));
    assert_eq!(sinks.hooks().last(), Some(&HookRun::ScenarioTeardown(0)));
    assert_eq!(ledger.to("s0", "/st"), []);
    assert_eq!(ledger.to("file", "/ft"), []);
}

#[test]
fn sixteen_scenarios_run_side_by_side() {
    let stage = |name| {
        around(
            closed(name, counted(1, 1), vec![get("/u"), wait(secs(1))]),
            vec![wait(secs(1))],
            vec![get("/st")],
        )
    };
    let scenarios = SCOPES.into_iter().map(stage).collect();
    let ran = run_plan(file_plan(vec![], vec![], scenarios));
    for name in SCOPES {
        assert_eq!(ran.ledger.times(name, "/u"), [secs(1)], "{name}");
        assert_eq!(ran.ledger.times(name, "/st"), [secs(2)], "{name}");
    }
    assert_eq!(ran.ledger.sent().len(), 32);
    assert_eq!(ran.end.scenarios, [RAN; 16]);
    assert_eq!(ran.at, secs(2));
}

/// Polls by hand the run of one scenario for each of `counts`, of that many
/// users, with no hooks, whose one step waits 1 ms, until every user has
/// started, and gives how many users each poll started. Then it runs the rest on the simulated
/// runtime, checks that every scenario ran cleanly, and gives how many users
/// started in all.
fn starts_per_poll(counts: &[u32]) -> (Vec<usize>, usize) {
    let sim = Sim::new();
    let sinks = Sinks::new(&sim);
    let scenarios = SCOPES[..counts.len()]
        .iter()
        .zip(counts)
        .map(|(name, &vus)| closed(name, counted(vus, 1), vec![wait(ms(1))]))
        .collect();
    let (coordinator, _ledger) = coordinator(file_plan(vec![], vec![], scenarios), &sim);
    let total = counts
        .iter()
        .map(|&vus| usize::try_from(vus).unwrap())
        .sum();
    let mut run = pin!(coordinator.run(&sim, &sinks));
    let wakes = Arc::new(Wakes::default());
    let waker = Waker::from(Arc::clone(&wakes));
    let mut context = Context::from_waker(&waker);
    let mut parts = Vec::new();
    let mut started = 0;
    while started < total {
        assert!(parts.len() < 16, "{parts:?}");
        assert!(run.as_mut().poll(&mut context).is_pending());
        let now = sinks.started();
        parts.push(now - started);
        started = now;
    }
    // Every poll but the last stopped at a yield, which asks for the next.
    // The last waits for the users.
    assert_eq!(wakes.0.load(Ordering::SeqCst), parts.len() - 1);
    let end = sim.run(run.as_mut());
    assert_eq!(end.scenarios, vec![RAN; counts.len()]);
    assert!(!end.failed());
    assert_eq!(sim.panics(), 0);
    (parts, sinks.started())
}

#[test]
fn one_poll_of_the_run_starts_at_most_1024_users() {
    assert_eq!(
        starts_per_poll(&[1_025; 4]),
        (vec![1_024, 1_024, 1_024, 1_024, 4], 4_100)
    );
}

#[test]
fn scenarios_under_1024_users_share_one_poll_budget() {
    assert_eq!(starts_per_poll(&[600; 4]), (vec![1_024, 1_024, 352], 2_400));
}

/// The first scenario yields with one user left, and the next poll resumes it
/// before the second scenario. Its one start stays in that poll's count.
#[test]
fn a_resumed_scheduler_never_resets_the_shared_count() {
    assert_eq!(
        starts_per_poll(&[1_025, 2_000, 500]),
        (vec![1_024, 1_024, 1_024, 453], 3_525)
    );
}

#[test]
fn the_run_future_is_send() {
    fn is_send<F: Future + Send>(_: &F) {}
    let sim = Sim::new();
    let sinks = Sinks::new(&sim);
    let (coordinator, _ledger) = coordinator(file_plan(vec![], vec![], vec![plain("s0")]), &sim);
    is_send(&coordinator.run(&sim, &sinks));
}
