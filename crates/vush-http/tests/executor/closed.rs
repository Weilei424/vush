//! A `closed_vus` scenario's users on the real executor, each on a tokio task
//! of its own, against servers inside the test process.
//!
//! Both fixtures hold requests until all eight users' have arrived. Users
//! that didn't run at once would leave them held until the hop's `timeout`,
//! and their iterations would fail. That timeout ends a user's hop, not the
//! scheduler, so each run also has a limit of its own: a run that never
//! returns, as after a lost wakeup, fails its test instead of hanging it.

use std::num::NonZeroU32;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use http::Request;
use hyper::body::Incoming;
use tokio::sync::Barrier;
use vush_config::Format;
use vush_core::runner::{
    ClosedLoad, IterationEnd, IterationSink, ScenarioRunner, StepFailure, StepReport, Team,
    UserSinks, Variables, Vu,
};
use vush_http::{Executors, Tokio};

use crate::common::{NO_DIR, Reply, after_arrivals, reply, spawn_h1};

/// An iteration's user and number, and how it ended.
type Ending = (u32, u64, IterationEnd);

/// Where every user's iteration endings go.
#[derive(Clone, Default)]
struct Endings(Arc<Mutex<Vec<Ending>>>);

impl IterationSink for Endings {
    fn ended(&mut self, vu: Vu, end: IterationEnd) {
        self.0
            .lock()
            .unwrap()
            .push((vu.id.get(), vu.iteration, end));
    }
}

impl UserSinks for Endings {
    type Steps = fn(StepReport);
    type Ends = Endings;

    fn sinks(&self, _: NonZeroU32) -> (Self::Steps, Self::Ends) {
        (|_| {}, self.clone())
    }
}

/// Runs the only scenario of the plan in `yaml` to its end, and gives every
/// iteration's ending, by user and then iteration.
async fn run(yaml: &str) -> Vec<Ending> {
    let plan = Arc::new(vush_config::parse(yaml, Format::Yaml).expect("the plan is valid"));
    let executors = Executors::new(&plan, NO_DIR.as_ref()).unwrap();
    let team = Team {
        runner: Arc::new(ScenarioRunner::new(plan, 0).unwrap()),
        executor: executors.shared_scenario(0).unwrap(),
        timer: Arc::new(Tokio),
        env: Arc::new(Variables::new()),
        global: Arc::new(Variables::new()),
        scenario: Arc::new(Variables::new()),
    };
    let endings = Endings::default();

    let load = ClosedLoad::new(team).unwrap();
    let run = load.run(&Tokio, Arc::new(endings.clone()));
    let end = tokio::time::timeout(Duration::from_secs(30), run)
        .await
        .expect("the scheduler returns within 30s of real time");

    assert_eq!(end.unfinished, 0);
    let mut endings = endings.0.lock().unwrap().clone();
    endings.sort_by_key(|&(user, iteration, _)| (user, iteration));
    endings
}

/// Each of `users` users completing each of `iterations` iterations.
fn all_completed(users: u32, iterations: u64) -> Vec<Ending> {
    (1..=users)
        .flat_map(|user| {
            (0..iterations).map(move |iteration| (user, iteration, IterationEnd::Completed))
        })
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn closed_users_run_at_once() {
    let addr = spawn_h1(after_arrivals(8)).await;
    let yaml = format!(
        r#"
schema_version: 1
name: at-once
http:
  timeout: 5s
scenarios:
  - name: together
    load:
      model: closed_vus
      vus: 8
      iterations: 1
    steps:
      - request:
          method: GET
          url: "http://{addr}/"
          expect:
            status: 200
"#
    );

    assert_eq!(run(&yaml).await, all_completed(8, 1));
}

/// One `/check`: the user it named, and the `Cookie` it carried.
type Check = (String, String);

/// Answers `/set?vu=<id>` by setting the cookie `vu=<id>`. It holds each
/// `/gate` until eight have arrived, and records each `/check?vu=<id>`,
/// answering `200` when its `Cookie` is exactly `vu=<id>`, else `409`.
///
/// A request's `Cookie` is chosen before it is sent, so holding `/check`
/// itself would be too late. The gate comes first: every user's cookie of a
/// round is stored before any user of that round chooses its `/check`
/// cookie, so users that shared a jar would carry each other's.
async fn cookie_shop(
    request: Request<Incoming>,
    gate: Arc<Barrier>,
    checks: Arc<Mutex<Vec<Check>>>,
) -> Reply {
    let user = request
        .uri()
        .query()
        .and_then(|query| query.strip_prefix("vu="))
        .expect("every request names its user")
        .to_owned();
    let own = format!("vu={user}");
    match request.uri().path() {
        "/set" => return reply(200, &[("set-cookie", &own)], ""),
        "/gate" => {
            gate.wait().await;
            return reply(200, &[], "");
        }
        _ => {}
    }
    let cookie = request
        .headers()
        .get("cookie")
        .map(|value| value.to_str().unwrap().to_owned())
        .unwrap_or_default();
    let status = if cookie == own { 200 } else { 409 };
    checks.lock().unwrap().push((user, cookie));
    reply(status, &[], "")
}

/// Eight users share one executor, and so one pool, for two iterations each.
/// Every check carries its own user's cookie and no other.
#[tokio::test(flavor = "multi_thread")]
async fn closed_users_keep_their_own_cookies() {
    let gate = Arc::new(Barrier::new(8));
    let checks = Arc::new(Mutex::new(Vec::new()));
    let seen = checks.clone();
    let addr = spawn_h1(move |request| cookie_shop(request, gate.clone(), seen.clone())).await;
    let yaml = format!(
        r#"
schema_version: 1
name: own-cookies
http:
  timeout: 5s
scenarios:
  - name: jars
    load:
      model: closed_vus
      vus: 8
      iterations: 2
    steps:
      - request:
          method: GET
          url: "http://{addr}/set?vu=${{vu.id}}"
          expect:
            status: 200
      - request:
          method: GET
          url: "http://{addr}/gate?vu=${{vu.id}}"
          expect:
            status: 200
      - request:
          method: GET
          url: "http://{addr}/check?vu=${{vu.id}}"
          expect:
            status: 200
"#
    );

    assert_eq!(run(&yaml).await, all_completed(8, 2));

    let mut checks = checks.lock().unwrap().clone();
    checks.sort();
    let expected: Vec<Check> = (1..=8)
        .flat_map(|user| vec![(user.to_string(), format!("vu={user}")); 2])
        .collect();
    assert_eq!(checks, expected);
}

/// A plan of one user's one iteration: a `repeat` of `steps` with a `2ms`
/// `deadline`.
fn waits(steps: &str) -> String {
    format!(
        r#"
schema_version: 1
name: waits
scenarios:
  - name: waiting
    load:
      model: closed_vus
      vus: 1
      iterations: 1
    steps:
      - repeat:
          count: 1
          deadline: 2ms
          steps: {steps}
"#
    )
}

/// On a paused clock a wait that costs any time moves it, so waits of no time
/// that each cost a timer tick would run into the `repeat`'s deadline. The
/// clock starts between two ticks, where a deadline rounded up to the next one
/// is still ahead.
#[tokio::test(start_paused = true)]
async fn zero_waits_keep_within_a_repeat_deadline() {
    tokio::time::advance(Duration::from_micros(500)).await;
    let yaml = waits("[{wait: 0s}, {wait: 0s}, {wait: 0s}, {wait: 0s}]");

    assert_eq!(run(&yaml).await, all_completed(1, 1));
}

/// The same path, with a wait that does run into the deadline.
#[tokio::test(start_paused = true)]
async fn a_wait_past_a_repeat_deadline_ends_the_iteration() {
    let endings = run(&waits("[{wait: 5ms}]")).await;

    assert!(
        matches!(
            endings[..],
            [(
                1,
                0,
                IterationEnd::Failed {
                    failure: StepFailure::Deadline,
                    ..
                }
            )]
        ),
        "{endings:?}"
    );
}
