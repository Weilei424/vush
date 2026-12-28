//! Hook runs over the real executor and servers inside the test process: the
//! global and scenario stores on the wire, a cookie jar for each run, and the
//! hook timeout against a silent server.

use std::num::{NonZeroU32, NonZeroU64};
use std::path::Path;
use std::pin::pin;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rustls::RootCertStore;
use vush_core::plan::{
    ClosedStop, ClosedVusLoad, Expect, ExtractSource, Extraction, HttpSettings, LoadModel,
    PlanDraft, RequestStep, RequestTarget, ResourceLimits, Scenario, StatePolicy, Step, Template,
    WorkloadPlan,
};
use vush_core::protocol::http::HttpExecutor;
use vush_core::protocol::{FailureKind, FailureStage, JsonValue, Outcome};
use vush_core::runner::{
    FileRunner, HookEnd, Iteration, IterationEnd, ScenarioRunner, Scopes, StepFailure, StepReport,
    Stored, UserState, Variables, Vu,
};
use vush_http::Executors;

use crate::common::{
    Frozen, NO_DIR, RealClock, expire, method, reply, spawn_h1, spawn_silent_after_head, until,
};

fn template(text: &str) -> Template {
    text.parse().unwrap()
}

/// A required request of `verb` to `url`, with nothing else set.
fn request(verb: &str, url: String) -> RequestStep {
    RequestStep {
        name: None,
        method: method(verb),
        target: RequestTarget::Url(url.parse().unwrap()),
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

fn step(verb: &str, url: String) -> Step {
    Step::Request(Box::new(request(verb, url)))
}

/// A request to `url` with the headers `headers` and the extractions
/// `extract` (a variable and a JSON path each).
fn with(verb: &str, url: String, headers: &[(&str, &str)], extract: &[(&str, &str)]) -> Step {
    let mut request = request(verb, url);
    request.headers = headers
        .iter()
        .map(|(name, value)| ((*name).to_owned(), template(value)))
        .collect();
    request.extract = extract
        .iter()
        .map(|(var, path)| Extraction {
            var: (*var).to_owned(),
            source: ExtractSource::JsonPath(path.parse().unwrap()),
        })
        .collect();
    Step::Request(Box::new(request))
}

struct Hooks {
    setup: Vec<Step>,
    teardown: Vec<Step>,
    scenario_setup: Vec<Step>,
    scenario_teardown: Vec<Step>,
    steps: Vec<Step>,
}

fn plan(hook_timeout: Option<Duration>, hooks: Hooks) -> Arc<WorkloadPlan> {
    let mut limits = ResourceLimits::default();
    if let Some(timeout) = hook_timeout {
        limits.hook_timeout = timeout;
    }
    let scenario = Scenario {
        name: "s0".to_owned(),
        load: LoadModel::ClosedVus(ClosedVusLoad::Fixed {
            vus: NonZeroU32::MIN,
            stop: ClosedStop::IterationsPerVu(NonZeroU64::MIN),
        }),
        http: HttpSettings::default(),
        limits: limits.clone(),
        max_request_rate: None,
        state: StatePolicy::Persist,
        setup: hooks.scenario_setup,
        teardown: hooks.scenario_teardown,
        vu_setup: vec![],
        vu_teardown: vec![],
        steps: hooks.steps,
    };
    let draft = PlanDraft {
        name: "hooks".to_owned(),
        base_url: None,
        http: HttpSettings::default(),
        limits,
        max_request_rate: None,
        setup: hooks.setup,
        teardown: hooks.teardown,
        thresholds: vec![],
        scenarios: vec![scenario],
    };
    Arc::new(WorkloadPlan::new(draft).unwrap())
}

fn executors(plan: &WorkloadPlan) -> Executors {
    Executors::with_roots(plan, Path::new(NO_DIR), RootCertStore::empty()).unwrap()
}

fn header_of(request: &http::Request<hyper::body::Incoming>, name: &str) -> String {
    request
        .headers()
        .get(name)
        .map(|value| value.to_str().unwrap().to_owned())
        .unwrap_or_default()
}

/// One iteration of `runner` for a fresh user of `executor`.
async fn iterate(
    runner: &ScenarioRunner,
    executor: &vush_http::Executor,
    global: &Variables,
    scenario: &Variables,
) -> IterationEnd {
    let mut user = UserState::new(executor.new_session());
    let env = Variables::new();
    let iteration = Iteration {
        vu: Vu {
            id: NonZeroU32::MIN,
            iteration: 0,
        },
        user: &mut user,
        scopes: Scopes {
            env: &env,
            global,
            scenario,
        },
    };
    runner
        .run_iteration(executor, &RealClock, iteration, &mut |_: StepReport| {})
        .await
}

/// A token a file `setup` extracts reaches the scenario's hooks, its users
/// and the file `teardown` as a header, and a currency the scenario's `setup`
/// extracts reaches its users.
#[tokio::test(flavor = "multi_thread")]
async fn a_global_token_reaches_scenario_hooks_and_users_on_the_wire() {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let log = seen.clone();
    let addr = spawn_h1(move |request| {
        let path = request.uri().path().to_owned();
        log.lock().unwrap().push((
            path.clone(),
            header_of(&request, "authorization"),
            header_of(&request, "x-pay"),
        ));
        async move {
            match path.as_str() {
                "/login" => reply(200, &[], r#"{"token":"tok"}"#),
                "/config" => reply(200, &[], r#"{"currency":"EUR"}"#),
                _ => reply(200, &[], "ok"),
            }
        }
    })
    .await;
    let url = |path: &str| format!("http://{addr}{path}");
    let bearer = [("Authorization", "Bearer ${global.token}")];
    let plan = plan(
        None,
        Hooks {
            setup: vec![with("POST", url("/login"), &[], &[("token", "$.token")])],
            teardown: vec![with("POST", url("/logout"), &bearer, &[])],
            scenario_setup: vec![with(
                "GET",
                url("/config"),
                &bearer,
                &[("currency", "$.currency")],
            )],
            scenario_teardown: vec![with("POST", url("/flush"), &bearer, &[])],
            steps: vec![with(
                "GET",
                url("/buy"),
                &[
                    ("Authorization", "Bearer ${global.token}"),
                    ("X-Pay", "${scenario.currency}"),
                ],
                &[],
            )],
        },
    );
    let executors = executors(&plan);
    let file = FileRunner::new(plan.clone());
    let runner = ScenarioRunner::new(plan.clone(), 0).unwrap();
    let own = executors.scenario(0).unwrap();
    let env = Variables::new();
    let mut global = Variables::new();
    let mut scenario = Variables::new();

    let end = file
        .run_setup(
            executors.file(),
            &RealClock,
            &env,
            &mut global,
            &mut |_: StepReport| {},
        )
        .await;
    assert_eq!(end, HookEnd::Completed);
    let end = runner
        .run_setup(
            own,
            &RealClock,
            &env,
            &global,
            &mut scenario,
            &mut |_: StepReport| {},
        )
        .await;
    assert_eq!(end, HookEnd::Completed);
    let end = iterate(&runner, own, &global, &scenario).await;
    assert_eq!(end, IterationEnd::Completed);
    let end = runner
        .run_teardown(
            own,
            &RealClock,
            &env,
            &global,
            &mut scenario,
            &mut |_: StepReport| {},
        )
        .await;
    assert_eq!(end, HookEnd::Completed);
    let end = file
        .run_teardown(
            executors.file(),
            &RealClock,
            &env,
            &mut global,
            &mut |_: StepReport| {},
        )
        .await;
    assert_eq!(end, HookEnd::Completed);

    let seen = seen.lock().unwrap();
    let paths: Vec<&str> = seen.iter().map(|(path, _, _)| path.as_str()).collect();
    assert_eq!(paths, ["/login", "/config", "/buy", "/flush", "/logout"]);
    assert_eq!(seen[0].1, "");
    for (path, authorization, _) in &seen[1..] {
        assert_eq!(authorization, "Bearer tok", "{path}");
    }
    assert_eq!(seen[2].2, "EUR");
    assert_eq!(
        global.get("token"),
        Some(Stored::Scalar(&JsonValue::String("tok".to_owned())))
    );
}

/// A hook run has a cookie jar of its own: it keeps what its first request
/// sets for its second, and shares it with no other run or user.
#[tokio::test(flavor = "multi_thread")]
async fn each_hook_run_has_its_own_cookie_jar_on_the_wire() {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let log = seen.clone();
    let addr = spawn_h1(move |request| {
        let path = request.uri().path().to_owned();
        log.lock()
            .unwrap()
            .push((path.clone(), header_of(&request, "cookie")));
        async move {
            if path == "/login" {
                reply(200, &[("set-cookie", "sid=hook; Path=/")], "ok")
            } else {
                reply(200, &[], "ok")
            }
        }
    })
    .await;
    let url = |path: &str| format!("http://{addr}{path}");
    let plan = plan(
        None,
        Hooks {
            setup: vec![step("GET", url("/login")), step("GET", url("/again"))],
            teardown: vec![step("GET", url("/bye"))],
            scenario_setup: vec![step("GET", url("/config"))],
            scenario_teardown: vec![],
            steps: vec![step("GET", url("/buy"))],
        },
    );
    let executors = executors(&plan);
    let file = FileRunner::new(plan.clone());
    let runner = ScenarioRunner::new(plan.clone(), 0).unwrap();
    let own = executors.scenario(0).unwrap();
    let env = Variables::new();
    let mut global = Variables::new();
    let mut scenario = Variables::new();

    let end = file
        .run_setup(
            executors.file(),
            &RealClock,
            &env,
            &mut global,
            &mut |_: StepReport| {},
        )
        .await;
    assert_eq!(end, HookEnd::Completed);
    let end = runner
        .run_setup(
            own,
            &RealClock,
            &env,
            &global,
            &mut scenario,
            &mut |_: StepReport| {},
        )
        .await;
    assert_eq!(end, HookEnd::Completed);
    let end = iterate(&runner, own, &global, &scenario).await;
    assert_eq!(end, IterationEnd::Completed);
    let end = file
        .run_teardown(
            executors.file(),
            &RealClock,
            &env,
            &mut global,
            &mut |_: StepReport| {},
        )
        .await;
    assert_eq!(end, HookEnd::Completed);

    let seen = seen.lock().unwrap();
    let cookies: Vec<(&str, &str)> = seen
        .iter()
        .map(|(path, cookie)| (path.as_str(), cookie.as_str()))
        .collect();
    assert_eq!(
        cookies,
        [
            ("/login", ""),
            ("/again", "sid=hook"),
            ("/config", ""),
            ("/buy", ""),
            ("/bye", ""),
        ]
    );
}

/// A `setup` whose server never answers ends at the plan's `hook_timeout`,
/// and the `teardown` of the same executor still runs.
#[tokio::test(start_paused = true)]
async fn a_slow_server_ends_a_setup_at_hook_timeout_on_the_wire() {
    let _frozen = Frozen::new();
    let mut silent = spawn_silent_after_head().await;
    let seen = Arc::new(Mutex::new(Vec::new()));
    let log = seen.clone();
    let healthy = spawn_h1(move |request| {
        log.lock().unwrap().push(request.uri().path().to_owned());
        async move { reply(200, &[], "ok") }
    })
    .await;
    let hook_timeout = Duration::from_millis(300);
    let plan = plan(
        Some(hook_timeout),
        Hooks {
            setup: vec![step("GET", format!("http://{}/silent", silent.addr))],
            teardown: vec![step("GET", format!("http://{healthy}/bye"))],
            scenario_setup: vec![],
            scenario_teardown: vec![],
            steps: vec![step("GET", format!("http://{healthy}/buy"))],
        },
    );
    let executors = executors(&plan);
    let file = FileRunner::new(plan.clone());
    let env = Variables::new();
    let mut global = Variables::new();
    let mut reports = Vec::new();

    let end = {
        let mut sink = |report| reports.push(report);
        let mut running =
            pin!(file.run_setup(executors.file(), &RealClock, &env, &mut global, &mut sink));
        until(&mut running, silent.head_read()).await;
        expire(running, hook_timeout).await
    };
    let HookEnd::Failed { step, failure } = end else {
        panic!("expected Failed, got {end:?}");
    };
    assert_eq!(step.index(), 0);
    assert_eq!(failure, StepFailure::Deadline);
    assert_eq!(reports.len(), 1);
    assert_eq!(reports[0].failure, Some(StepFailure::Deadline));
    let attempts = reports[0].record.as_ref().unwrap().attempts();
    assert_eq!(
        attempts.last().unwrap().outcome(),
        Outcome::Failed {
            kind: FailureKind::Timeout,
            stage: FailureStage::Headers
        }
    );

    let end = file
        .run_teardown(
            executors.file(),
            &RealClock,
            &env,
            &mut global,
            &mut |_: StepReport| {},
        )
        .await;
    assert_eq!(end, HookEnd::Completed);
    assert_eq!(*seen.lock().unwrap(), ["/bye"]);
}
