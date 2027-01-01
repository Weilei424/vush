//! An `iteration_rate` scenario's arrivals on the real executor and tokio's
//! clock, against servers inside the test process.
//!
//! Each run has a limit of real time, so one that never returns fails its
//! test instead of hanging it.

use std::collections::HashSet;
use std::num::NonZeroU32;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use http::Request;
use hyper::body::Incoming;
use rustls::RootCertStore;
use tokio::sync::Barrier;
use vush_config::Format;
use vush_core::plan::WorkloadPlan;
use vush_core::runner::{
    Arrival, ArrivalEnd, ArrivalLoad, Coordinator, IterationEnd, IterationSink, LoadEnd, RunEnd,
    ScenarioRunner, StepReport, Team, UserSinks, Variables, Vu,
};
use vush_http::{Executors, Tokio};

use crate::common::{Ignored, NO_DIR, Reply, after_arrivals, echo, reply, spawn_h1};

/// The plan in `yaml`, and its executors.
fn prepared(yaml: &str) -> (Arc<WorkloadPlan>, Executors) {
    let plan = Arc::new(vush_config::parse(yaml, Format::Yaml).expect("the plan is valid"));
    let executors = Executors::with_roots(&plan, NO_DIR.as_ref(), RootCertStore::empty()).unwrap();
    (plan, executors)
}

/// Runs the one scenario of the plan in `yaml` through the coordinator.
async fn coordinate(yaml: &str) -> RunEnd {
    let (plan, executors) = prepared(yaml);
    let scenarios = vec![executors.shared_scenario(0).unwrap()];
    let coordinator = Coordinator::new(
        plan,
        executors.shared_file(),
        scenarios,
        Arc::new(Tokio),
        Arc::new(Variables::new()),
    )
    .unwrap();

    tokio::time::timeout(Duration::from_secs(30), coordinator.run(&Tokio, &Ignored))
        .await
        .expect("the run ends")
}

/// How the arrivals of the one scenario of `end` were counted.
fn arrivals_of(end: &RunEnd) -> ArrivalEnd {
    match end.scenarios[..] {
        [ref scenario] => match scenario.users {
            Some(LoadEnd::Arrivals(arrivals)) => arrivals,
            ref other => panic!("no arrivals ran: {other:?}"),
        },
        ref other => panic!("not one scenario: {other:?}"),
    }
}

/// The server holds all eight requests until the eighth arrives, so only
/// users that run at once pass: an arrival that waited for an earlier
/// iteration would never be sent before its hop's `timeout`.
///
/// The arrivals are 125 ms apart, so each is well clear of the end. At
/// `80/s` over `100ms`, the last would fall 12.5 ms before it: a late wake
/// could make that one after the end, when no user starts, so it would wait
/// for a held user and expire.
#[tokio::test(flavor = "multi_thread")]
async fn arrivals_dont_wait_for_iterations() {
    let addr = spawn_h1(after_arrivals(8)).await;
    let yaml = format!(
        r#"
schema_version: 1
name: open
http: {{ timeout: 5s }}
scenarios:
  - name: together
    load: {{ model: iteration_rate, rate: 8/s, duration: 1s, max_vus: 8 }}
    steps:
      - request:
          method: GET
          url: "http://{addr}/"
          expect:
            status: 200
"#
    );

    let end = coordinate(&yaml).await;

    assert!(!end.failed());
    assert_eq!(
        arrivals_of(&end),
        ArrivalEnd {
            started: 8,
            queue_full: 0,
            expired_before_start: 0,
            no_users: 0,
            users: 8,
            unfinished: 0,
            failed_setups: 0,
            failed_teardowns: 0,
        }
    );
}

/// One `/probe`: the user it named, and the `Cookie` it carried. It has no
/// `Debug`, so no assertion can print the cookie.
struct Probe {
    vu: String,
    cookie: String,
}

/// Answers `/login?vu=<id>` by setting the cookie `user=<id>`, and records
/// each `/probe?vu=<id>`. It holds the first three `/probe`s until all three
/// have arrived, and answers every later one at once.
async fn login_shop(
    request: Request<Incoming>,
    held: Arc<Barrier>,
    probes: Arc<Mutex<Vec<Probe>>>,
) -> Reply {
    let vu = request
        .uri()
        .query()
        .and_then(|query| query.strip_prefix("vu="))
        .expect("every request names its user")
        .to_owned();
    if request.uri().path() == "/login" {
        let cookie = format!("user={vu}");
        return reply(200, &[("set-cookie", &cookie)], "");
    }
    let cookie = request
        .headers()
        .get("cookie")
        .map(|value| value.to_str().unwrap().to_owned())
        .unwrap_or_default();
    let before = {
        let mut probes = probes.lock().unwrap();
        probes.push(Probe { vu, cookie });
        probes.len() - 1
    };
    // Only three wait: a later one would wait for two more that may never
    // come.
    if before < 3 {
        held.wait().await;
    }
    reply(200, &[], "")
}

/// Ten iterations run on three users, which share a pool. Each user logs in
/// once, and its later requests carry its own cookie and no other. The first
/// three probes are held until all three have arrived, so three users are
/// live at once: otherwise one user could take every arrival, and no cookie
/// could cross. The queue waits long enough that a slow machine expires no
/// arrival.
#[tokio::test(flavor = "multi_thread")]
async fn reused_users_keep_their_own_cookies() {
    let held = Arc::new(Barrier::new(3));
    let probes = Arc::new(Mutex::new(Vec::new()));
    let seen = probes.clone();
    let addr = spawn_h1(move |request| login_shop(request, held.clone(), seen.clone())).await;
    let yaml = format!(
        r#"
schema_version: 1
name: reused
http: {{ timeout: 5s, pool: shared }}
scenarios:
  - name: logins
    load:
      model: iteration_rate
      rate: 20/s
      duration: 500ms
      max_vus: 3
      queue: {{ max_wait: 10s }}
    vu_setup:
      - request:
          method: GET
          url: "http://{addr}/login?vu=${{vu.id}}"
          expect:
            status: 200
    steps:
      - request:
          method: GET
          url: "http://{addr}/probe?vu=${{vu.id}}"
          expect:
            status: 200
"#
    );

    let end = coordinate(&yaml).await;

    assert!(!end.failed());
    assert_eq!(
        arrivals_of(&end),
        ArrivalEnd {
            started: 10,
            queue_full: 0,
            expired_before_start: 0,
            no_users: 0,
            users: 3,
            unfinished: 0,
            failed_setups: 0,
            failed_teardowns: 0,
        }
    );
    let probes = probes.lock().unwrap();
    assert_eq!(probes.len(), 10);
    let users: HashSet<&str> = probes.iter().map(|probe| probe.vu.as_str()).collect();
    assert_eq!(users.len(), 3, "{users:?}");
    for probe in probes.iter() {
        let own = probe.cookie == format!("user={}", probe.vu);
        assert!(own, "user {} carried a cookie not its own", probe.vu);
    }
}

/// Sinks that record the times of every iteration's arrival.
#[derive(Clone, Default)]
struct Arrivals(Arc<Mutex<Vec<Arrival>>>);

impl IterationSink for Arrivals {
    /// An `iteration_rate` load calls `arrived` instead.
    fn ended(&mut self, _: Vu, _: IterationEnd) {}

    fn arrived(&mut self, _: Vu, arrival: Arrival, _: IterationEnd) {
        self.0.lock().unwrap().push(arrival);
    }
}

impl UserSinks for Arrivals {
    type Steps = fn(StepReport);
    type Ends = Arrivals;

    fn sinks(&self, _: NonZeroU32) -> (Self::Steps, Self::Ends) {
        (|_| {}, self.clone())
    }
}

/// Arrivals 1 ms apart, on a timer that wakes on ticks of about that, so
/// one wake can find several due. Each keeps its own scheduled time, and
/// they are made in order.
#[tokio::test(flavor = "multi_thread")]
async fn arrivals_keep_their_order_on_a_coarse_timer() {
    let addr = spawn_h1(echo).await;
    let yaml = format!(
        r#"
schema_version: 1
name: coarse
http: {{ timeout: 5s }}
scenarios:
  - name: ticks
    load: {{ model: iteration_rate, rate: 1000/s, duration: 100ms, max_vus: 50 }}
    steps:
      - request: {{ method: GET, url: "http://{addr}/" }}
"#
    );
    let (plan, executors) = prepared(&yaml);
    let team = Team {
        runner: Arc::new(ScenarioRunner::new(plan, 0).unwrap()),
        executor: executors.shared_scenario(0).unwrap(),
        timer: Arc::new(Tokio),
        env: Arc::new(Variables::new()),
        global: Arc::new(Variables::new()),
        scenario: Arc::new(Variables::new()),
    };
    let load = ArrivalLoad::new(team).unwrap();
    let sinks = Arrivals::default();

    let run = load.run(&Tokio, Arc::new(sinks.clone()));
    let end = tokio::time::timeout(Duration::from_secs(30), run)
        .await
        .expect("the run ends");

    assert_eq!(
        end.started + end.expired_before_start + end.queue_full,
        100,
        "{end:?}"
    );
    assert_eq!(end.no_users, 0, "{end:?}");
    assert!(end.users <= 50, "{end:?}");
    let mut arrivals = sinks.0.lock().unwrap().clone();
    assert_eq!(u64::try_from(arrivals.len()).unwrap(), end.started);
    // Sinks record as iterations end, in any order.
    arrivals.sort_by_key(|arrival| arrival.scheduled);
    let earliest = arrivals.first().expect("iterations ran").scheduled;
    for arrival in &arrivals {
        let after = arrival.scheduled - earliest;
        assert_eq!(after.subsec_nanos() % 1_000_000, 0, "{arrival:?}");
        assert!(after < Duration::from_millis(100), "{arrival:?}");
        assert!(arrival.scheduled <= arrival.made, "{arrival:?}");
        assert!(arrival.made <= arrival.started, "{arrival:?}");
    }
    for pair in arrivals.windows(2) {
        assert!(pair[0].scheduled < pair[1].scheduled, "{pair:?}");
        assert!(pair[0].made <= pair[1].made, "{pair:?}");
    }
}
