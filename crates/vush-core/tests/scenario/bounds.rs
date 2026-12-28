//! The cap on what a request step or an `if` fills in, at its real size,
//! `MAX_FILLED_SIZE`. Each test holds [`SERIAL`] first, so their values of
//! about 64 MiB are alive one test at a time.

use std::sync::{MutexGuard, PoisonError};

use vush_core::plan::MAX_FILLED_SIZE;

use super::*;

/// Held by each test here while it runs, so they run one at a time.
static SERIAL: Mutex<()> = Mutex::new(());

/// The cap, in bytes.
const CAP: usize = MAX_FILLED_SIZE.0 as usize;

/// The URL most steps here send to, 9 bytes.
const URL: &str = "http://h/";

/// Takes [`SERIAL`], even from a test that failed holding it.
fn one_at_a_time() -> MutexGuard<'static, ()> {
    SERIAL.lock().unwrap_or_else(PoisonError::into_inner)
}

/// A user whose `name` holds the string `value`, moved in, not copied.
fn holding(name: &str, value: String) -> UserState<()> {
    let mut variables = Variables::new();
    variables.set(name, JsonValue::String(value)).unwrap();
    UserState {
        session: (),
        variables,
    }
}

/// A store whose `name` holds the string `value`, moved in, not copied.
fn store(name: &str, value: String) -> Variables {
    holding(name, value).variables
}

/// A runner of `steps` whose plan lets them read the user's `big`: the
/// scenario's `vu_setup` extracts it, though no test here runs that.
fn reading_big(steps: Vec<Step>) -> ScenarioRunner {
    let source = ExtractSource::Header("X".to_owned());
    let mut found = scenario(steps);
    found.vu_setup = vec![extracting(get("/setup"), "big", source)];
    ScenarioRunner::new(plan(None, vec![found]), 0).unwrap()
}

/// A `POST` of `url` with the text body `body`.
fn post(url: &str, body: &str) -> Step {
    let mut step = request(url);
    step.method = "POST".parse().unwrap();
    step.body = Some(Body::Text(tpl(body)));
    Step::Request(Box::new(step))
}

/// `step`, made optional.
fn optional(step: Step) -> Step {
    with(step, |r| r.required = false)
}

/// An `if` whose `when` is that `big` contains `text`, with `then` as its
/// `then` steps.
fn if_contains(text: &str, then: Vec<Step>) -> Step {
    Step::If(IfStep {
        when: Condition::Compare {
            var: VarRef::Vu("big".to_owned()),
            op: Comparison::Contains(tpl(text)),
        },
        then,
        otherwise: vec![],
    })
}

/// The URL and the body length of each request `fake` was sent. It reads
/// the fake's list in place, since a copy would copy each large body again.
fn sent(fake: &Fake) -> Vec<(String, usize)> {
    let requests = fake.requests.lock().unwrap();
    requests
        .iter()
        .map(|request| {
            let url = match &request.url {
                RequestUrl::Absolute(url) => url.clone(),
                RequestUrl::Joined { path, .. } => path.clone(),
            };
            let body = match &request.body {
                Some(HttpBody::Text(text)) => text.len(),
                Some(_) => panic!("the tests send text bodies"),
                None => 0,
            };
            (url, body)
        })
        .collect()
}

/// Runs one iteration of `runner` on `fake` as `user`, in user 1's first
/// iteration, with nothing in the scopes but `env`.
fn run_in(
    runner: &ScenarioRunner,
    fake: &Fake,
    user: &mut UserState<()>,
    env: &Variables,
) -> (IterationEnd, Vec<StepReport>) {
    let empty = Variables::new();
    let scopes = Scopes {
        env,
        global: &empty,
        scenario: &empty,
    };
    run_as(runner, fake, &fake.timer(), user, FIRST, scopes)
}

/// Proof 1, at the real size. A step that fills exactly the cap, its URL and
/// its body, is sent and passes. One byte more, from a longer URL, fails as
/// `unset_variable`: it sends nothing, has no record, and clears the name it
/// would extract.
#[test]
fn the_cap_is_64_mib() {
    let _serial = one_at_a_time();
    assert_eq!(MAX_FILLED_SIZE.0, 64 << 20);
    let mut user = holding("big", "a".repeat(CAP - URL.len()));
    let empty = Variables::new();

    let step = takes(post(URL, "${big}"), "token", "X-Token");
    let runner = reading_big(vec![step]);
    let fake = Fake::new(vec![answer(200, &[("X-Token", "new")], "")]);
    let (end, reports) = run_in(&runner, &fake, &mut user, &empty);
    assert_eq!(sent(&fake), [(URL.to_owned(), CAP - URL.len())]);
    assert_eq!(failures(&reports), [None]);
    assert!(reports[0].record.is_some());
    assert_eq!(end, IterationEnd::Completed);
    assert_eq!(user.variables.get("token"), Some(Stored::Scalar(&s("new"))));
    drop(fake);

    let longer = format!("{URL}x");
    let step = takes(post(&longer, "${big}"), "token", "X-Token");
    let runner = reading_big(vec![step]);
    let fake = Fake::new(vec![]);
    let (end, reports) = run_in(&runner, &fake, &mut user, &empty);
    assert_eq!(sent(&fake), []);
    assert_eq!(reports.len(), 1);
    assert_eq!(reports[0].record, None);
    assert_eq!(reports[0].failure, Some(StepFailure::UnsetVariable));
    assert_eq!(ending(end), Some((0, StepFailure::UnsetVariable)));
    assert_eq!(user.variables.get("token"), None);
}

/// Proof 1. An optional step over the cap fails, and the step after it
/// runs.
#[test]
fn an_optional_step_past_the_cap_lets_the_iteration_go_on() {
    let _serial = one_at_a_time();
    let mut user = holding("big", "a".repeat(CAP));
    let empty = Variables::new();
    let steps = vec![optional(post(URL, "${big}")), get("/b")];
    let fake = Fake::new(vec![ok(200, Duration::ZERO)]);
    let (end, reports) = run_in(&reading_big(steps), &fake, &mut user, &empty);
    assert_eq!(sent(&fake), [("http://127.0.0.1/b".to_owned(), 0)]);
    assert_eq!(failures(&reports), [Some(StepFailure::UnsetVariable), None]);
    assert_eq!(reports[0].record, None);
    assert_eq!(end, IterationEnd::Completed);
}

/// Proof 3. A `when` whose text goes over its cap ends the run as
/// `unset_variable`, naming the `if`, and runs no branch step. Its budget is
/// its own: a step before it that used all of its own budget changes
/// neither that, nor an `if` whose `when` fits.
#[test]
fn an_if_past_its_cap_ends_the_run_naming_it() {
    let _serial = one_at_a_time();
    let mut user = holding("big", "a".repeat(CAP - URL.len()));
    let empty = Variables::new();
    let over = || if_contains("${big}${big}", vec![get("/then")]);
    let fits = || if_contains("${big}", vec![get("/then")]);
    let full = || post(URL, "${big}");
    let then = ("http://127.0.0.1/then".to_owned(), 0);
    let posted = (URL.to_owned(), CAP - URL.len());

    let fake = Fake::new(vec![]);
    let runner = reading_big(vec![over()]);
    let (end, reports) = run_in(&runner, &fake, &mut user, &empty);
    assert_eq!(ending(end), Some((0, StepFailure::UnsetVariable)));
    assert_eq!(sent(&fake), []);
    assert!(reports.is_empty());

    let fake = Fake::new(vec![ok(200, Duration::ZERO)]);
    let runner = reading_big(vec![full(), over()]);
    let (end, reports) = run_in(&runner, &fake, &mut user, &empty);
    assert_eq!(ending(end), Some((1, StepFailure::UnsetVariable)));
    assert_eq!(sent(&fake), std::slice::from_ref(&posted));
    assert_eq!(failures(&reports), [None]);
    drop(fake);

    let fake = Fake::new(vec![ok(200, Duration::ZERO), ok(200, Duration::ZERO)]);
    let runner = reading_big(vec![full(), fits()]);
    let (end, reports) = run_in(&runner, &fake, &mut user, &empty);
    assert_eq!(end, IterationEnd::Completed);
    assert_eq!(sent(&fake), [posted, then]);
    assert_eq!(failures(&reports), [None, None]);
}

/// Proof 4. A file `setup` step over the cap fails as `unset_variable`, and
/// sends nothing.
#[test]
fn a_hook_step_past_the_cap_fails_as_unset_variable() {
    let _serial = one_at_a_time();
    let env = store("BIG", "a".repeat(CAP));
    let mut draft = draft(None, vec![scenario(vec![get("/a")])]);
    draft.setup = vec![post(URL, "${env.BIG}")];
    let file = FileRunner::new(Arc::new(WorkloadPlan::new(draft).unwrap()));
    let fake = Fake::new(vec![]);
    let mut global = Variables::new();
    let mut reports = Vec::new();
    let mut sink = |report: StepReport| reports.push(report);
    let end = block_on(file.run_setup(&fake, &fake.timer(), &env, &mut global, &mut sink));
    let HookEnd::Failed { step, failure } = end else {
        panic!("the setup fails");
    };
    assert_eq!((step.index(), failure), (0, StepFailure::UnsetVariable));
    assert_eq!(sent(&fake), []);
    assert_eq!(failures(&reports), [Some(StepFailure::UnsetVariable)]);
    assert_eq!(reports[0].record, None);
}

/// Review focus 3. A step builds once, however many attempts it makes, so
/// a body that fills the cap is sent on each of three attempts.
#[test]
fn a_retried_step_counts_its_fill_once() {
    let _serial = one_at_a_time();
    let mut user = holding("big", "a".repeat(CAP - URL.len()));
    let empty = Variables::new();
    let step = with(post(URL, "${big}"), |r| {
        r.method = "PUT".parse().unwrap();
    });
    let runner = reading_big(vec![retrying(step, Duration::from_secs(1))]);
    let zero = Duration::ZERO;
    let fake = Fake::new(vec![ok(503, zero), ok(503, zero), ok(200, zero)]);
    let (end, reports) = run_in(&runner, &fake, &mut user, &empty);
    let attempt = (URL.to_owned(), CAP - URL.len());
    assert_eq!(sent(&fake), [attempt.clone(), attempt.clone(), attempt]);
    assert_eq!(failures(&reports), [None]);
    assert_eq!(outcomes(&reports[0]).len(), 3);
    assert_eq!(end, IterationEnd::Completed);
}

/// Review focus 4. A `path` step fills the `base_url` anew, so a base over
/// the cap fails each one, while a `url` step, which doesn't read it, is
/// sent.
#[test]
fn a_huge_base_url_value_fails_each_path_step() {
    let _serial = one_at_a_time();
    let mut base = "a".repeat(CAP);
    base.insert_str(0, URL);
    let env = store("B", base);
    let steps = vec![
        optional(get_path("/p")),
        optional(Step::Request(Box::new(request("http://h/u")))),
    ];
    let runner = ScenarioRunner::new(plan(Some("${env.B}"), vec![scenario(steps)]), 0).unwrap();
    let fake = Fake::new(vec![ok(200, Duration::ZERO)]);
    let mut user = UserState::new(());
    let (end, reports) = run_in(&runner, &fake, &mut user, &env);
    assert_eq!(sent(&fake), [("http://h/u".to_owned(), 0)]);
    assert_eq!(failures(&reports), [Some(StepFailure::UnsetVariable), None]);
    assert_eq!(reports[0].record, None);
    assert_eq!(end, IterationEnd::Completed);
}
