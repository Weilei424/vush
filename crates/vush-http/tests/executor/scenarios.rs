//! The scenario runner over the real executor and servers inside the test
//! process.

use std::num::{NonZeroU32, NonZeroU64};
use std::path::Path;
use std::pin::pin;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rustls::RootCertStore;
use vush_core::plan::{
    Body, ClosedStop, ClosedVusLoad, Comparison, Condition, Expect, ExtractSource, Extraction,
    HttpSettings, HttpVersion, IfStep, JsonAssertion, JsonTemplate, LoadModel, PlanDraft,
    RepeatStep, RequestStep, RequestTarget, ResourceLimits, Scalar, Scenario, StatePolicy, Step,
    Template, VarRef, WorkloadPlan,
};
use vush_core::protocol::http::HttpExecutor;
use vush_core::protocol::{
    ConnectionId, FailureKind, FailureStage, JsonValue, MAX_JSON_DEPTH, Outcome,
};
use vush_core::runner::{
    Iteration, IterationEnd, ScenarioRunner, Scopes, StepFailure, StepReport, UserState, Variables,
    Vu,
};

use crate::common::{
    BULK, Frozen, MIB, NO_DIR, RealClock, executor, expire, gzip, limited, method, reply, settings,
    spawn_auto, spawn_h1, spawn_silent_after_head, until,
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
    runner_on(None, steps)
}

/// A runner of one scenario with `steps`, under the plan's `base_url`.
fn runner_on(base_url: Option<Template>, steps: Vec<Step>) -> ScenarioRunner {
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
        base_url,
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

// ---- The token flow ----

fn template(text: &str) -> Template {
    text.parse().unwrap()
}

/// A required request of `method` to `url`, with nothing else set.
fn request(method_name: &str, url: String) -> RequestStep {
    let Step::Request(mut request) = get_step(url) else {
        unreachable!("get_step builds a request");
    };
    request.method = method(method_name);
    *request
}

fn extract_json(var: &str, path: &str) -> Extraction {
    Extraction {
        var: var.to_owned(),
        source: ExtractSource::JsonPath(path.parse().unwrap()),
    }
}

fn extract_header(var: &str, name: &str) -> Extraction {
    Extraction {
        var: var.to_owned(),
        source: ExtractSource::Header(name.to_owned()),
    }
}

/// `POST /login` with the user and password filled in, extracting `token`.
fn login_step(addr: std::net::SocketAddr) -> Step {
    let mut login = request("POST", format!("http://{addr}/login"));
    login.body = Some(Body::Json(JsonTemplate::Object(vec![
        (
            "user".to_owned(),
            JsonTemplate::String(template("user-${vu.id}")),
        ),
        (
            "password".to_owned(),
            JsonTemplate::String(template("${env.PASSWORD}")),
        ),
    ])));
    login.extract = vec![extract_json("token", "$.auth.token")];
    Step::Request(Box::new(login))
}

/// `GET /me` with the token and the user's name in headers.
fn me_step(addr: std::net::SocketAddr) -> Step {
    let mut me = request("GET", format!("http://{addr}/me"));
    me.headers = vec![
        ("Authorization".to_owned(), template("Bearer ${token}")),
        ("X-User".to_owned(), template("user-${vu.id}")),
    ];
    Step::Request(Box::new(me))
}

fn env_of(pairs: &[(&str, &str)]) -> Variables {
    let mut env = Variables::new();
    for (name, value) in pairs {
        env.set(*name, JsonValue::String((*value).to_owned()));
    }
    env
}

/// The iteration numbered `iteration` of `runner` for user `id`, whose state
/// is `user`.
async fn run_as(
    runner: &ScenarioRunner,
    executor: &vush_http::Executor,
    user: &mut UserState<<vush_http::Executor as HttpExecutor>::Session>,
    id: u32,
    iteration: u64,
    env: &Variables,
    reports: &mut Vec<StepReport>,
) -> IterationEnd {
    let empty = Variables::new();
    let iteration = Iteration {
        vu: Vu {
            id: NonZeroU32::new(id).unwrap(),
            iteration,
        },
        user,
        scopes: Scopes {
            env,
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

fn connections(reports: &[StepReport]) -> Vec<Option<ConnectionId>> {
    reports
        .iter()
        .flat_map(|report| report.record.as_ref().unwrap().attempts())
        .flat_map(|attempt| attempt.hops())
        .map(|hop| hop.connection)
        .collect()
}

fn header_of(request: &http::Request<hyper::body::Incoming>, name: &str) -> String {
    request
        .headers()
        .get(name)
        .map(|value| value.to_str().unwrap().to_owned())
        .unwrap_or_default()
}

/// The login's answer: the token of whichever user the body names, or `401`
/// when the password is wrong. It matches the compact body text the JSON
/// writer produces, with no spaces after `:` or `,`.
async fn login_reply(request: http::Request<hyper::body::Incoming>) -> crate::common::Reply {
    use http_body_util::BodyExt;
    let body = request.into_body().collect().await.unwrap().to_bytes();
    let body = String::from_utf8_lossy(&body).into_owned();
    if !body.contains(r#""password":"pw""#) {
        return reply(401, &[], "no");
    }
    for user in ["user-1", "user-2"] {
        if body.contains(&format!(r#""user":"{user}""#)) {
            let json = format!(r#"{{"auth":{{"token":"tok-{user}"}}}}"#);
            return reply(200, &[("content-type", "application/json")], json);
        }
    }
    reply(400, &[], "who")
}

/// The token a login returns is sent on the next requests, and the unset
/// variable of the first step sends nothing.
#[tokio::test(flavor = "multi_thread")]
async fn a_login_token_is_sent_on_later_requests() {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let log = seen.clone();
    let addr = spawn_h1(move |request| {
        let log = log.clone();
        async move {
            if request.uri().path() == "/login" {
                return login_reply(request).await;
            }
            log.lock().unwrap().push((
                header_of(&request, "authorization"),
                header_of(&request, "x-user"),
            ));
            reply(200, &[], "ok")
        }
    })
    .await;
    let runner = runner(vec![
        optional(me_step(addr)),
        login_step(addr),
        me_step(addr),
    ]);
    let executor = executor(HttpVersion::Http1);
    let env = env_of(&[("PASSWORD", "pw")]);
    let mut user = UserState::new(executor.new_session());
    let mut first = Vec::new();
    let end = run_as(&runner, &executor, &mut user, 1, 0, &env, &mut first).await;
    assert_eq!(end, IterationEnd::Completed);
    assert_eq!(
        failures(&first),
        [Some(StepFailure::UnsetVariable), None, None]
    );
    assert!(first[0].record.is_none());
    let mut second = Vec::new();
    let end = run_as(&runner, &executor, &mut user, 1, 1, &env, &mut second).await;
    assert_eq!(end, IterationEnd::Completed);
    assert_eq!(failures(&second), [None, None, None]);

    let expected = ("Bearer tok-user-1".to_owned(), "user-1".to_owned());
    assert_eq!(
        *seen.lock().unwrap(),
        [expected.clone(), expected.clone(), expected]
    );
}

/// Two users log in at the same moment and then send twenty requests each
/// over one HTTP/2 connection. Each request carries its own user's token.
#[tokio::test(flavor = "multi_thread")]
async fn two_users_on_one_connection_keep_their_own_tokens() {
    let barrier = Arc::new(tokio::sync::Barrier::new(2));
    let seen = Arc::new(Mutex::new(Vec::new()));
    let (gate, log) = (barrier.clone(), seen.clone());
    let addr = spawn_auto(move |request| {
        let (gate, log) = (gate.clone(), log.clone());
        async move {
            if request.uri().path() == "/login" {
                gate.wait().await;
                return login_reply(request).await;
            }
            log.lock().unwrap().push((
                header_of(&request, "authorization"),
                header_of(&request, "x-user"),
            ));
            reply(200, &[], "ok")
        }
    })
    .await;
    let runner = runner(vec![
        login_step(addr),
        Step::Repeat(RepeatStep {
            count: NonZeroU32::new(20).unwrap(),
            deadline: Duration::from_secs(60),
            steps: vec![me_step(addr)],
        }),
    ]);
    let executor = executor(HttpVersion::Http2);
    let env = env_of(&[("PASSWORD", "pw")]);
    let mut one = UserState::new(executor.new_session());
    let mut two = UserState::new(executor.new_session());
    let (mut reports_one, mut reports_two) = (Vec::new(), Vec::new());
    // The server holds each login until both have arrived, so a login that
    // fails would leave the other waiting there for good.
    let both = tokio::time::timeout(BULK, async {
        tokio::join!(
            run_as(&runner, &executor, &mut one, 1, 0, &env, &mut reports_one),
            run_as(&runner, &executor, &mut two, 2, 0, &env, &mut reports_two),
        )
    })
    .await;
    let (end_one, end_two) = both.expect("the two users didn't finish");
    assert_eq!(end_one, IterationEnd::Completed);
    assert_eq!(end_two, IterationEnd::Completed);

    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 40);
    for (authorization, user) in seen.iter() {
        assert_eq!(*authorization, format!("Bearer tok-{user}"));
    }
    for user in ["user-1", "user-2"] {
        assert_eq!(seen.iter().filter(|(_, name)| name == user).count(), 20);
    }
    let all: Vec<_> = connections(&reports_one)
        .into_iter()
        .chain(connections(&reports_two))
        .collect();
    assert_eq!(all.len(), 42);
    assert!(all[0].is_some());
    assert!(all.iter().all(|c| *c == all[0]));
}

/// A body cut at the limit fails an extraction that needs it, and still
/// serves the header of the same response.
#[tokio::test(flavor = "multi_thread")]
async fn a_cut_body_fails_json_extraction_on_the_wire() {
    let body = format!(r#"{{"a":"{}"}}"#, "x".repeat(32));
    assert_eq!(body.len(), 40);
    let addr = spawn_h1(move |_| {
        let body = body.clone();
        async move { reply(200, &[("x-id", "7")], body) }
    })
    .await;
    let mut from_json = request("GET", format!("http://{addr}/"));
    from_json.required = false;
    from_json.extract = vec![extract_json("a", "$.a")];
    let mut from_header = request("GET", format!("http://{addr}/"));
    from_header.extract = vec![extract_header("id", "x-id")];
    let runner = runner(vec![
        Step::Request(Box::new(from_json)),
        Step::Request(Box::new(from_header)),
    ]);
    let executor = limited(HttpVersion::Http1, 16);
    let mut user = UserState::new(executor.new_session());
    let mut reports = Vec::new();
    let end = run_as(
        &runner,
        &executor,
        &mut user,
        1,
        0,
        &Variables::new(),
        &mut reports,
    )
    .await;
    assert_eq!(end, IterationEnd::Completed);
    assert_eq!(failures(&reports), [Some(StepFailure::Truncated), None]);
    assert!(user.variables.get("a").is_none());
    assert!(user.variables.get("id").is_some());
}

/// A value with a line break can't be a header: nothing is sent.
#[tokio::test(flavor = "multi_thread")]
async fn a_value_that_breaks_a_header_sends_nothing() {
    let hits = Arc::new(Mutex::new(0usize));
    let count = hits.clone();
    let addr = spawn_h1(move |_| {
        *count.lock().unwrap() += 1;
        async { reply(200, &[], "x") }
    })
    .await;
    let mut step = request("GET", format!("http://{addr}/"));
    step.headers = vec![("X-Test".to_owned(), template("${env.X}"))];
    let runner = runner(vec![Step::Request(Box::new(step))]);
    let executor = executor(HttpVersion::Http1);
    let mut user = UserState::new(executor.new_session());
    let mut reports = Vec::new();
    let env = env_of(&[("X", "a\nb")]);
    let end = run_as(&runner, &executor, &mut user, 1, 0, &env, &mut reports).await;

    let IterationEnd::Failed { failure, .. } = end else {
        panic!("expected Failed, got {end:?}");
    };
    assert_eq!(failure, StepFailure::NoResponse);
    let attempts = reports[0].record.as_ref().unwrap().attempts();
    assert_eq!(
        attempts.last().unwrap().outcome(),
        Outcome::Failed {
            kind: FailureKind::InvalidRequest,
            stage: FailureStage::Prepare
        }
    );
    assert_eq!(*hits.lock().unwrap(), 0);
}

/// Extraction reads the response that ended the redirects, not the one
/// that sent the client on.
#[tokio::test(flavor = "multi_thread")]
async fn extraction_reads_the_response_after_a_redirect() {
    let addr = spawn_h1(|request| {
        let answer = if request.uri().path() == "/start" {
            reply(302, &[("location", "/end"), ("x-first", "a")], "")
        } else {
            reply(200, &[("x-last", "b")], "done")
        };
        async move { answer }
    })
    .await;
    let mut last = request("GET", format!("http://{addr}/start"));
    last.extract = vec![extract_header("last", "x-last")];
    let mut first = request("GET", format!("http://{addr}/start"));
    first.required = false;
    first.extract = vec![extract_header("first", "x-first")];
    let runner = runner(vec![
        Step::Request(Box::new(last)),
        Step::Request(Box::new(first)),
    ]);
    let executor = executor(HttpVersion::Http1);
    let mut user = UserState::new(executor.new_session());
    let mut reports = Vec::new();
    let end = run_as(
        &runner,
        &executor,
        &mut user,
        1,
        0,
        &Variables::new(),
        &mut reports,
    )
    .await;
    assert_eq!(end, IterationEnd::Completed);
    assert_eq!(failures(&reports), [None, Some(StepFailure::Extract)]);
    assert!(user.variables.get("last").is_some());
    assert!(user.variables.get("first").is_none());
}

/// Codex's case. The URL parser reads `\` as `/` in an `http` URL, so a
/// value after one is in the path and is percent-encoded: the server sees
/// one segment, not two and a query.
#[tokio::test(flavor = "multi_thread")]
async fn a_value_after_a_backslash_is_encoded_on_the_wire() {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let log = seen.clone();
    let addr = spawn_h1(move |request| {
        log.lock().unwrap().push(request.uri().to_string());
        async { reply(200, &[], "x") }
    })
    .await;
    let step = request("GET", format!(r"http://{addr}\items\${{env.ID}}"));
    let runner = runner(vec![Step::Request(Box::new(step))]);
    let executor = executor(HttpVersion::Http1);
    let mut user = UserState::new(executor.new_session());
    let mut reports = Vec::new();
    let env = env_of(&[("ID", "a/b?c")]);
    let end = run_as(&runner, &executor, &mut user, 1, 0, &env, &mut reports).await;
    assert_eq!(end, IterationEnd::Completed);
    assert_eq!(*seen.lock().unwrap(), ["/items/a%2Fb%3Fc"]);
}

/// Codex's case. A `206` is never decoded, so its body is still in `gzip`
/// even though its bytes are valid JSON. The login's JSON extraction fails
/// as `extract`, so no token is set, and the next step, which sends it,
/// fails as `unset_variable` and sends nothing: the server never sees
/// `Bearer abc`.
#[tokio::test(flavor = "multi_thread")]
async fn an_encoded_body_gives_no_token_on_the_wire() {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let log = seen.clone();
    let addr = spawn_h1(move |request| {
        let path = request.uri().path().to_owned();
        let answer = if path == "/login" {
            reply(206, &[("content-encoding", "gzip")], r#"{"token":"abc"}"#)
        } else {
            reply(200, &[], "ok")
        };
        log.lock()
            .unwrap()
            .push((path, header_of(&request, "authorization")));
        async move { answer }
    })
    .await;
    let mut login = request("POST", format!("http://{addr}/login"));
    login.required = false;
    login.extract = vec![extract_json("token", "$.token")];
    let runner = runner(vec![Step::Request(Box::new(login)), me_step(addr)]);
    let settings = HttpSettings {
        decompress: true,
        ..settings(HttpVersion::Http1, MIB)
    };
    let executor = vush_http::Executor::with_roots(
        &settings,
        &ResourceLimits::default(),
        Path::new(NO_DIR),
        RootCertStore::empty(),
    )
    .unwrap();
    let mut user = UserState::new(executor.new_session());
    let mut reports = Vec::new();
    let end = run_as(
        &runner,
        &executor,
        &mut user,
        1,
        0,
        &Variables::new(),
        &mut reports,
    )
    .await;

    assert_eq!(
        *seen.lock().unwrap(),
        [("/login".to_owned(), String::new())]
    );
    assert_eq!(
        failures(&reports),
        [Some(StepFailure::Extract), Some(StepFailure::UnsetVariable)]
    );
    let IterationEnd::Failed { step, failure } = end else {
        panic!("expected Failed, got {end:?}");
    };
    assert_eq!(step, reports[1].step);
    assert_eq!(failure, StepFailure::UnsetVariable);
    assert!(user.variables.get("token").is_none());
}

/// An optional request step to `url` with the checks given.
fn checked(url: String, body_contains: Option<&str>, json: Vec<JsonAssertion>) -> Step {
    let mut step = request("GET", url);
    step.required = false;
    step.expect.body_contains = body_contains.map(template);
    step.expect.json = json;
    Step::Request(Box::new(step))
}

fn assertion(path: &str, op: Comparison) -> JsonAssertion {
    JsonAssertion {
        path: path.parse().unwrap(),
        op,
    }
}

/// Runs `steps` once as user 1 and returns each step's failure.
async fn failures_of(executor: &vush_http::Executor, steps: Vec<Step>) -> Vec<Option<StepFailure>> {
    let runner = runner(steps);
    let mut user = UserState::new(executor.new_session());
    let mut reports = Vec::new();
    let end = run_as(
        &runner,
        executor,
        &mut user,
        1,
        0,
        &Variables::new(),
        &mut reports,
    )
    .await;
    assert_eq!(end, IterationEnd::Completed);
    failures(&reports)
}

fn decoding(decompress: bool, limit: u64) -> vush_http::Executor {
    let settings = HttpSettings {
        decompress,
        ..settings(HttpVersion::Http1, limit)
    };
    vush_http::Executor::with_roots(
        &settings,
        &ResourceLimits::default(),
        Path::new(NO_DIR),
        RootCertStore::empty(),
    )
    .unwrap()
}

/// Checks judge the decoded body when `decompress` is on, and the raw gzip
/// bytes when it is off.
#[tokio::test(flavor = "multi_thread")]
async fn a_decoded_body_passes_its_checks_on_the_wire() {
    let addr = spawn_h1(|_| async {
        reply(
            200,
            &[("content-encoding", "gzip")],
            gzip(br#"{"ok":true,"msg":"hello"}"#),
        )
    })
    .await;
    let url = format!("http://{addr}/");
    let ok = || vec![assertion("$.ok", Comparison::Equals(Scalar::Bool(true)))];
    let steps = || {
        vec![
            checked(url.clone(), Some("hello"), ok()),
            checked(url.clone(), None, ok()),
        ]
    };
    assert_eq!(
        failures_of(&decoding(true, MIB), steps()).await,
        [None, None]
    );
    assert_eq!(
        failures_of(&decoding(false, MIB), steps()).await,
        [Some(StepFailure::BodyContains), Some(StepFailure::Json)]
    );
}

/// With a 16-byte limit the first 16 bytes are kept. `early` is in them,
/// `late` is not, and a JSON check can't be judged on a cut body.
#[tokio::test(flavor = "multi_thread")]
async fn a_cut_body_fails_late_checks_on_the_wire() {
    let body = format!(r#"{:<64}late"#, r#"{"a":"early"}"#);
    assert_eq!(body.len(), 68);
    let addr = spawn_h1(move |_| {
        let body = body.clone();
        async move { reply(200, &[], body) }
    })
    .await;
    let url = format!("http://{addr}/");
    let steps = vec![
        checked(url.clone(), Some("early"), vec![]),
        checked(url.clone(), Some("late"), vec![]),
        checked(url, None, vec![assertion("$.a", Comparison::Exists(true))]),
    ];
    assert_eq!(
        failures_of(&limited(HttpVersion::Http1, 16), steps).await,
        [
            None,
            Some(StepFailure::Truncated),
            Some(StepFailure::Truncated)
        ]
    );
}

/// A login checks its answer and extracts a token, and the next request
/// sends it and checks the echo of its own header.
#[tokio::test(flavor = "multi_thread")]
async fn a_login_flow_checks_its_responses_on_the_wire() {
    let addr = spawn_h1(|request| {
        let answer = if request.uri().path() == "/login" {
            reply(200, &[], r#"{"ok":true,"token":"t-1"}"#)
        } else {
            reply(200, &[], header_of(&request, "authorization"))
        };
        async move { answer }
    })
    .await;
    let mut login = request("POST", format!("http://{addr}/login"));
    login.expect.json = vec![assertion("$.ok", Comparison::Equals(Scalar::Bool(true)))];
    login.extract = vec![extract_json("token", "$.token")];
    let mut me = request("GET", format!("http://{addr}/me"));
    me.headers = vec![("Authorization".to_owned(), template("Bearer ${token}"))];
    me.expect.body_contains = Some(template("Bearer ${token}"));
    let steps = vec![Step::Request(Box::new(login)), Step::Request(Box::new(me))];
    assert_eq!(
        failures_of(&executor(HttpVersion::Http1), steps).await,
        [None, None]
    );
}

// ---- Values too deep where they are placed ----

/// The nesting `WorkloadPlan::new` documents as tested on a 2 MiB stack.
const TESTED_NESTING: usize = 1_000;

/// A whole `"${x}"` inside `levels` one-item lists, built with a loop.
fn reference_in(levels: usize) -> JsonTemplate {
    let mut body = JsonTemplate::String(template("${x}"));
    for _ in 0..levels {
        body = JsonTemplate::Array(vec![body]);
    }
    body
}

/// `"x"` inside `levels` lists, built with a loop.
fn deep(levels: usize) -> JsonValue {
    let mut value = JsonValue::String("x".to_owned());
    for _ in 0..levels {
        value = JsonValue::Array(vec![value]);
    }
    value
}

/// Codex's second review. A `json` body whose whole `"${x}"` sat 1,000
/// lists deep, the nesting `WorkloadPlan::new` is tested to, with the
/// user's `x` nested 128 levels, aborted the process on a 2 MiB stack. 122
/// lists, which a file can reach, around the same `x` made a body the
/// executor refused as `invalid_request`. Both fail as `unset_variable`
/// now, and the server sees no request. The test runs on a 2 MiB thread,
/// with a one-thread runtime of its own.
#[test]
fn a_value_too_deep_where_it_is_placed_sends_nothing() {
    std::thread::Builder::new()
        .stack_size(2 * 1024 * 1024)
        .spawn(|| {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(deep_values_send_nothing());
        })
        .expect("the thread starts")
        .join()
        .expect("the checks on the thread pass");
}

async fn deep_values_send_nothing() {
    let hits = Arc::new(Mutex::new(0usize));
    let count = hits.clone();
    let addr = spawn_h1(move |_| {
        *count.lock().unwrap() += 1;
        async { reply(200, &[], "x") }
    })
    .await;
    let executor = executor(HttpVersion::Http1);
    for levels in [TESTED_NESTING, 122] {
        let mut step = request("POST", format!("http://{addr}/"));
        step.body = Some(Body::Json(reference_in(levels)));
        // The step extracts `x` as well, as a token refresh does, so the
        // plan finds `x` set. The user's `x` is set by hand.
        step.extract = vec![extract_header("x", "x-next")];
        let runner = runner(vec![Step::Request(Box::new(step))]);
        let mut user = UserState::new(executor.new_session());
        user.variables.set("x", deep(MAX_JSON_DEPTH));
        let mut reports = Vec::new();
        let env = Variables::new();
        let end = tokio::time::timeout(
            BULK,
            run_as(&runner, &executor, &mut user, 1, 0, &env, &mut reports),
        )
        .await
        .expect("the iteration didn't end");

        let IterationEnd::Failed { step, failure } = end else {
            panic!("{levels} levels: expected Failed, got {end:?}");
        };
        assert_eq!(step, reports[0].step, "{levels} levels");
        assert_eq!(failure, StepFailure::UnsetVariable, "{levels} levels");
        assert_eq!(
            failures(&reports),
            [Some(StepFailure::UnsetVariable)],
            "{levels} levels"
        );
        assert!(reports[0].record.is_none(), "{levels} levels");
        assert!(user.variables.get("x").is_none(), "{levels} levels");
    }
    assert_eq!(*hits.lock().unwrap(), 0);
}

// ---- An empty host ----

/// Codex's third review of P3.2. With `env.HOST` empty or a tab, the URL
/// parser skipped the empty authority and read the next segment as the
/// host, so `http://${env.HOST}/127.0.0.1:<port>/profile` went to the
/// server that segment names, with its `Authorization`. The same happened
/// through a `base_url`. Each now fails as `no_response`, its attempt as
/// `invalid_request` in `prepare`, and the server sees no request.
#[tokio::test(flavor = "multi_thread")]
async fn an_empty_host_sends_nothing() {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let log = seen.clone();
    let addr = spawn_h1(move |request| {
        log.lock().unwrap().push((
            request.uri().path().to_owned(),
            header_of(&request, "authorization"),
        ));
        async { reply(200, &[], "x") }
    })
    .await;
    let step = |target: RequestTarget| {
        let mut step = request("GET", String::new());
        step.target = target;
        step.headers = vec![("Authorization".to_owned(), template("Bearer secret"))];
        vec![Step::Request(Box::new(step))]
    };
    let by_url = || {
        let url = format!("http://${{env.HOST}}/{addr}/profile");
        runner(step(RequestTarget::Url(template(&url))))
    };
    let by_base = || {
        let base = format!("http://${{env.HOST}}/{addr}");
        let path = RequestTarget::Path(template("/profile"));
        runner_on(Some(template(&base)), step(path))
    };
    let executor = executor(HttpVersion::Http1);
    for (row, runner, host) in [
        ("url, empty", by_url(), ""),
        ("url, tab", by_url(), "\t"),
        ("base_url, empty", by_base(), ""),
    ] {
        let mut user = UserState::new(executor.new_session());
        let mut reports = Vec::new();
        let env = env_of(&[("HOST", host)]);
        let end = tokio::time::timeout(
            BULK,
            run_as(&runner, &executor, &mut user, 1, 0, &env, &mut reports),
        )
        .await
        .expect("the iteration didn't end");

        assert_eq!(*seen.lock().unwrap(), Vec::new(), "{row}");
        let IterationEnd::Failed { failure, .. } = end else {
            panic!("{row}: expected Failed, got {end:?}");
        };
        assert_eq!(failure, StepFailure::NoResponse, "{row}");
        let attempts = reports[0].record.as_ref().unwrap().attempts();
        assert_eq!(
            attempts.last().unwrap().outcome(),
            Outcome::Failed {
                kind: FailureKind::InvalidRequest,
                stage: FailureStage::Prepare
            },
            "{row}"
        );
    }
}

fn var_equals(var: &str, text: &str) -> Condition {
    Condition::Compare {
        var: var.parse::<VarRef>().unwrap(),
        op: Comparison::Equals(Scalar::String(template(text))),
    }
}

fn var_exists(var: &str) -> Condition {
    Condition::Compare {
        var: var.parse::<VarRef>().unwrap(),
        op: Comparison::Exists(true),
    }
}

fn if_step(when: Condition, then: Vec<Step>, otherwise: Vec<Step>) -> Step {
    Step::If(IfStep {
        when,
        then,
        otherwise,
    })
}

/// A value a response extracted picks the branch the server sees.
#[tokio::test(flavor = "multi_thread")]
async fn an_extracted_value_picks_the_branch_on_the_wire() {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let log = seen.clone();
    let addr = spawn_h1(move |request| {
        let path = request.uri().path().to_owned();
        let role = match request.uri().query() {
            Some("as=admin") => "admin",
            _ => "guest",
        };
        log.lock().unwrap().push(path);
        async move { reply(200, &[], format!("{{\"role\":\"{role}\"}}")) }
    })
    .await;
    let executor = executor(HttpVersion::Http1);
    for (who, branch) in [("admin", "/admin"), ("guest", "/user")] {
        let mut login = request("GET", format!("http://{addr}/login?as={who}"));
        login.extract = vec![extract_json("role", "$.role")];
        let runner = runner(vec![
            Step::Request(Box::new(login)),
            if_step(
                var_equals("role", "admin"),
                vec![get_step(format!("http://{addr}/admin"))],
                vec![get_step(format!("http://{addr}/user"))],
            ),
        ]);
        seen.lock().unwrap().clear();
        let mut user = UserState::new(executor.new_session());
        let mut reports = Vec::new();
        let end = run_as(
            &runner,
            &executor,
            &mut user,
            1,
            0,
            &Variables::new(),
            &mut reports,
        )
        .await;
        assert_eq!(end, IterationEnd::Completed);
        assert_eq!(*seen.lock().unwrap(), ["/login", branch]);
    }
}

/// A failed login clears `token`: guarded by `exists`, the `if` takes its
/// else branch, and unguarded it ends the iteration as `unset_variable`.
#[tokio::test(flavor = "multi_thread")]
async fn a_cleared_token_is_guarded_on_the_wire() {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let log = seen.clone();
    let addr = spawn_h1(move |request| {
        let path = request.uri().path().to_owned();
        let status = if path == "/login" { 500 } else { 200 };
        log.lock().unwrap().push(path);
        async move { reply(status, &[], "no") }
    })
    .await;
    let executor = executor(HttpVersion::Http1);
    let guards = [
        Condition::All(vec![var_exists("token"), var_equals("token", "old")]),
        var_equals("token", "old"),
    ];
    for (i, when) in guards.into_iter().enumerate() {
        let mut login = request("GET", format!("http://{addr}/login"));
        login.required = false;
        login.extract = vec![extract_json("token", "$.token")];
        let runner = runner(vec![
            Step::Request(Box::new(login)),
            if_step(
                when,
                vec![get_step(format!("http://{addr}/with"))],
                vec![get_step(format!("http://{addr}/without"))],
            ),
        ]);
        seen.lock().unwrap().clear();
        let mut user = UserState::new(executor.new_session());
        user.variables
            .set("token", JsonValue::String("old".to_owned()));
        let mut reports = Vec::new();
        let end = run_as(
            &runner,
            &executor,
            &mut user,
            1,
            0,
            &Variables::new(),
            &mut reports,
        )
        .await;
        if i == 0 {
            assert_eq!(end, IterationEnd::Completed);
            assert_eq!(*seen.lock().unwrap(), ["/login", "/without"]);
        } else {
            let IterationEnd::Failed { step, failure } = end else {
                panic!("expected Failed, got {end:?}");
            };
            assert_eq!((step.index(), failure), (1, StepFailure::UnsetVariable));
            assert_eq!(*seen.lock().unwrap(), ["/login"]);
        }
    }
}

// ---- Numbers from a response ----

/// Numbers taken out of a response and sent in a `json` body arrive as the
/// same numbers: the server sends the body back, and each echoed number
/// equals the variable it came from.
#[tokio::test(flavor = "multi_thread")]
async fn an_extracted_number_is_sent_as_the_same_number() {
    use http_body_util::BodyExt;
    let numbers = concat!(
        r#"{"a":1.0,"b":1000000000000000128.0,"#,
        r#""c":1000000000000000128,"d":1e20}"#
    );
    let addr = spawn_h1(move |request| async move {
        if request.uri().path() == "/numbers" {
            return reply(200, &[], numbers);
        }
        let body = request.into_body().collect().await.unwrap().to_bytes();
        reply(200, &[], body)
    })
    .await;
    let names = ["a", "b", "c", "d"];
    let mut first = request("GET", format!("http://{addr}/numbers"));
    first.extract = names
        .map(|name| extract_json(name, &format!("$.{name}")))
        .into();
    let mut second = request("POST", format!("http://{addr}/echo"));
    second.body = Some(Body::Json(JsonTemplate::Object(
        names
            .map(|name| {
                let reference = template(&format!("${{{name}}}"));
                (name.to_owned(), JsonTemplate::String(reference))
            })
            .into(),
    )));
    second.expect.json = names
        .map(|name| {
            let reference = template(&format!("${{{name}}}"));
            assertion(
                &format!("$.{name}"),
                Comparison::Equals(Scalar::String(reference)),
            )
        })
        .into();
    let steps = vec![
        Step::Request(Box::new(first)),
        Step::Request(Box::new(second)),
    ];
    assert_eq!(
        failures_of(&executor(HttpVersion::Http1), steps).await,
        [None, None]
    );
}
