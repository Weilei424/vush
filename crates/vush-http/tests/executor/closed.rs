//! A `closed_vus` scenario's users on the real executor, each on a tokio task
//! of its own, against servers inside the test process.
//!
//! The fixtures of the tests that show users running at once, and keeping
//! their own cookies, hold requests until all eight users' have arrived. Users
//! that didn't run at once would leave them held until the hop's `timeout`,
//! and their iterations would fail. The tests of pool scopes and of `state`
//! read a log of each request's connection and `Cookie` instead. A hop's
//! `timeout` ends a user's hop, not the scheduler, so each run also has a
//! limit of its own: a run that never returns, as after a lost wakeup, fails
//! its test instead of hanging it.

use std::collections::{BTreeMap, BTreeSet};
use std::net::SocketAddr;
use std::num::NonZeroU32;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use http::Request;
use hyper::body::Incoming;
use tokio::sync::Barrier;
use tokio::task::JoinSet;
use vush_config::Format;
use vush_core::runner::{
    ClosedLoad, IterationEnd, IterationSink, ScenarioRunner, StepFailure, StepReport, Team,
    UserSinks, Variables, Vu,
};
use vush_http::{Executors, Tokio};

use crate::common::{NO_DIR, Reply, Seen, after_arrivals, reply, spawn_h1, spawn_peer_log};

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

/// Runs every scenario of the plan in `yaml` at once, to their ends, and
/// gives every iteration's ending, by user and then iteration.
async fn run(yaml: &str) -> Vec<Ending> {
    let plan = Arc::new(vush_config::parse(yaml, Format::Yaml).expect("the plan is valid"));
    let executors = Executors::new(&plan, NO_DIR.as_ref()).unwrap();
    let endings = Endings::default();
    let mut loads = JoinSet::new();

    let scenarios = (0..).map_while(|index| executors.shared_scenario(index));
    for (index, executor) in scenarios.enumerate() {
        let team = Team {
            runner: Arc::new(ScenarioRunner::new(plan.clone(), index).unwrap()),
            executor,
            timer: Arc::new(Tokio),
            env: Arc::new(Variables::new()),
            global: Arc::new(Variables::new()),
            scenario: Arc::new(Variables::new()),
        };
        let load = ClosedLoad::new(team).unwrap();
        let sinks = Arc::new(endings.clone());
        loads.spawn(async move { load.run(&Tokio, sinks).await });
    }
    let ends = tokio::time::timeout(Duration::from_secs(30), loads.join_all())
        .await
        .expect("the schedulers return within 30s of real time");

    for end in &ends {
        let failed = (end.unfinished, end.failed_setups, end.failed_teardowns);
        assert_eq!(failed, (0, 0, 0));
    }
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

/// Eight users share one executor, whose `pool` is as given, for two
/// iterations each. Every check carries its own user's cookie and no other.
async fn own_cookies(pool: &str) {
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
  pool: {pool}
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

#[tokio::test(flavor = "multi_thread")]
async fn closed_users_keep_their_own_cookies() {
    own_cookies("shared").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn closed_users_keep_their_own_cookies_under_pool_scenario() {
    own_cookies("scenario").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn closed_users_keep_their_own_cookies_under_pool_vu() {
    own_cookies("vu").await;
}

/// The connections that each user's requests came on, by the `vu` they named.
fn peers_by_user(seen: &[Seen]) -> BTreeMap<String, Vec<SocketAddr>> {
    let mut peers = BTreeMap::<_, Vec<_>>::new();
    for request in seen {
        peers
            .entry(request.vu.clone())
            .or_default()
            .push(request.peer);
    }
    peers
}

/// Checks that each of `users` users sent its `requests` requests on one
/// connection of its own.
fn assert_a_connection_each(seen: &[Seen], users: usize, requests: usize) {
    let peers = peers_by_user(seen);
    assert_eq!(peers.len(), users, "{seen:?}");
    for of_user in peers.values() {
        assert_eq!(of_user, &vec![of_user[0]; requests], "{seen:?}");
    }
    let distinct: BTreeSet<_> = peers.values().map(|of_user| of_user[0]).collect();
    assert_eq!(distinct.len(), users, "{seen:?}");
}

/// A scenario of `users` users, each sending one request per iteration, for
/// `iterations` iterations.
fn pinging(name: &str, addr: SocketAddr, users: u32, iterations: u64) -> String {
    format!(
        r#"
  - name: {name}
    load:
      model: closed_vus
      vus: {users}
      iterations: {iterations}
    steps:
      - request:
          method: GET
          url: "http://{addr}/p?vu=${{vu.id}}"
          expect:
            status: 200
"#
    )
}

/// A plan of `scenarios` whose `http` has this `pool` and `version`.
fn pooled(pool: &str, version: &str, scenarios: &[String]) -> String {
    let scenarios = scenarios.concat();
    format!(
        r#"
schema_version: 1
name: pools
http:
  timeout: 5s
  pool: {pool}
  version: {version}
scenarios:{scenarios}"#
    )
}

#[tokio::test(flavor = "multi_thread")]
async fn vu_pools_give_each_user_one_connection() {
    let server = spawn_peer_log().await;
    let yaml = pooled("vu", "http1", &[pinging("own", server.addr, 4, 3)]);

    assert_eq!(run(&yaml).await, all_completed(4, 3));

    assert_a_connection_each(&server.seen(), 4, 3);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_shared_pool_gives_users_one_http2_connection() {
    let server = spawn_peer_log().await;
    let yaml = pooled("shared", "http2", &[pinging("one", server.addr, 4, 2)]);

    assert_eq!(run(&yaml).await, all_completed(4, 2));

    let seen = server.seen();
    let peers: BTreeSet<_> = seen.iter().map(|request| request.peer).collect();
    assert_eq!((seen.len(), peers.len()), (8, 1), "{seen:?}");
}

/// The first scenario's users are 1 and 2, and the second's 3 and 4.
#[tokio::test(flavor = "multi_thread")]
async fn scenario_pools_keep_scenarios_apart() {
    let server = spawn_peer_log().await;
    let scenarios = [
        pinging("first", server.addr, 2, 2),
        pinging("second", server.addr, 2, 2),
    ];
    let yaml = pooled("scenario", "http2", &scenarios);

    assert_eq!(run(&yaml).await, all_completed(4, 2));

    let seen = server.seen();
    let peers = peers_by_user(&seen);
    let of = |users: [&str; 2]| -> BTreeSet<SocketAddr> {
        let of_users: Vec<_> = users.iter().flat_map(|&user| &peers[user]).collect();
        assert_eq!(of_users.len(), 4, "{seen:?}");
        of_users.into_iter().copied().collect()
    };
    let (first, second) = (of(["1", "2"]), of(["3", "4"]));
    assert_eq!((first.len(), second.len()), (1, 1), "{seen:?}");
    assert_ne!(first, second, "{seen:?}");
}

/// A plan of 4 users' 3 iterations, each a `/probe`, then a `/had` only when
/// `token` is set, then a `/set` that sets a cookie and extracts `token`.
fn probing(addr: SocketAddr, http: &str, state: &str) -> String {
    format!(
        r#"
schema_version: 1
name: probing
http: {{timeout: 5s, {http}}}
scenarios:
  - name: probes
    state: {state}
    load:
      model: closed_vus
      vus: 4
      iterations: 3
    steps:
      - request:
          method: GET
          url: "http://{addr}/probe?vu=${{vu.id}}"
          expect:
            status: 200
      - if:
          when: {{ var: token, exists: true }}
          then:
            - request:
                method: GET
                url: "http://{addr}/had?vu=${{vu.id}}"
                expect:
                  status: 200
      - request:
          method: GET
          url: "http://{addr}/set?vu=${{vu.id}}"
          expect:
            status: 200
          extract:
            token: {{ json_path: "$.token" }}
"#
    )
}

/// A plan of 4 users' 3 iterations, each a `/probe`, then a `/had/${token}`
/// only when `token` is set, between a `vu_setup` that logs in at `/login`,
/// which sets the user's own cookie and gives its own `token`, and a
/// `vu_teardown` that sends `/bye/${token}`.
fn logging_in(addr: SocketAddr, state: &str) -> String {
    format!(
        r#"
schema_version: 1
name: logging-in
http: {{timeout: 5s, pool: vu, version: http1}}
scenarios:
  - name: logins
    state: {state}
    load:
      model: closed_vus
      vus: 4
      iterations: 3
    vu_setup:
      - request:
          method: GET
          url: "http://{addr}/login?vu=${{vu.id}}"
          expect:
            status: 200
          extract:
            token: {{ json_path: "$.token" }}
    steps:
      - request:
          method: GET
          url: "http://{addr}/probe?vu=${{vu.id}}"
          expect:
            status: 200
      - if:
          when: {{ var: token, exists: true }}
          then:
            - request:
                method: GET
                url: "http://{addr}/had/${{token}}?vu=${{vu.id}}"
                expect:
                  status: 200
    vu_teardown:
      - request:
          method: GET
          url: "http://{addr}/bye/${{token}}?vu=${{vu.id}}"
          expect:
            status: 200
"#
    )
}

/// The requests for `path`, in arrival order.
fn to_path<'a>(seen: &'a [Seen], path: &str) -> Vec<&'a Seen> {
    seen.iter().filter(|request| request.path == path).collect()
}

/// The `Cookie` of each user's requests for `path`, in arrival order.
fn cookies_by_user<'a>(seen: &'a [Seen], path: &str) -> BTreeMap<&'a str, Vec<&'a str>> {
    let mut cookies = BTreeMap::<_, Vec<_>>::new();
    for request in to_path(seen, path) {
        cookies
            .entry(request.vu.as_str())
            .or_default()
            .push(request.cookie.as_str());
    }
    cookies
}

/// The log's assertion messages print it whole, so its `Debug` must show no
/// cookie's name or value.
#[test]
fn the_peer_log_shows_no_cookie() {
    let seen = Seen {
        path: "/probe".to_owned(),
        vu: "1".to_owned(),
        peer: "127.0.0.1:9".parse().unwrap(),
        cookie: "secret=canary-77; seen=1".to_owned(),
    };
    let shown = format!("{seen:?}");
    assert!(
        !shown.contains("secret") && !shown.contains("canary"),
        "{shown}"
    );
    assert!(!shown.contains("seen=1"), "{shown}");
    assert!(shown.contains("cookies: 2"), "{shown}");
}

#[tokio::test(flavor = "multi_thread")]
async fn reset_each_iteration_starts_every_iteration_afresh() {
    let server = spawn_peer_log().await;
    let http = "pool: vu, version: http1";
    let yaml = probing(server.addr, http, "reset_each_iteration");

    assert_eq!(run(&yaml).await, all_completed(4, 3));

    let seen = server.seen();
    let probes = cookies_by_user(&seen, "/probe");
    assert_eq!(probes.len(), 4, "{seen:?}");
    assert!(probes.values().all(|sent| sent == &[""; 3]), "{seen:?}");
    assert_eq!(to_path(&seen, "/had").len(), 0, "{seen:?}");
    // Two requests in each of 3 iterations, and no `/had`.
    assert_a_connection_each(&seen, 4, 6);
}

#[tokio::test(flavor = "multi_thread")]
async fn persist_keeps_cookies_and_variables_across_iterations() {
    let server = spawn_peer_log().await;
    let http = "pool: vu, version: http1";
    let yaml = probing(server.addr, http, "persist");

    assert_eq!(run(&yaml).await, all_completed(4, 3));

    let seen = server.seen();
    let probes = cookies_by_user(&seen, "/probe");
    assert_eq!(probes.len(), 4, "{seen:?}");
    assert!(
        probes
            .values()
            .all(|sent| sent == &["", "seen=1", "seen=1"]),
        "{seen:?}"
    );
    let had = cookies_by_user(&seen, "/had");
    assert_eq!(had.len(), 4, "{seen:?}");
    assert!(had.values().all(|sent| sent.len() == 2), "{seen:?}");
    // The two `/had` make 8 requests.
    assert_a_connection_each(&seen, 4, 8);
}

/// Each user logs in once, in `vu_setup`, and its own cookie and token, never
/// another user's, reach every iteration and its `vu_teardown`, on the one
/// connection of its pool. A user's requests carry its number in `vu=`, its
/// token in the path, and the server's cookie for it.
async fn one_login_each(state: &str) {
    let server = spawn_peer_log().await;
    let yaml = logging_in(server.addr, state);

    assert_eq!(run(&yaml).await, all_completed(4, 3));

    let seen = server.seen();
    let mut sent = BTreeMap::<_, Vec<_>>::new();
    for request in &seen {
        sent.entry(request.vu.as_str())
            .or_default()
            .push((request.path.as_str(), request.cookie.as_str()));
    }
    assert_eq!(
        sent.keys().copied().collect::<Vec<_>>(),
        ["1", "2", "3", "4"],
        "{seen:?}"
    );
    for (vu, sent) in &sent {
        let (had, bye, cookie) = (
            format!("/had/t-{vu}"),
            format!("/bye/t-{vu}"),
            format!("user={vu}"),
        );
        let mut expected = vec![("/login", "")];
        for _ in 0..3 {
            expected.extend([("/probe", cookie.as_str()), (had.as_str(), cookie.as_str())]);
        }
        expected.push((bye.as_str(), cookie.as_str()));
        // `assert!`, not `assert_eq!`, so a failure prints no cookie: the
        // log's `Debug` shows only how many each request sent.
        assert!(*sent == expected, "user {vu}: {seen:?}");
    }
    assert_a_connection_each(&seen, 4, 8);
}

#[tokio::test(flavor = "multi_thread")]
async fn vu_setup_logs_each_user_in_once_for_every_iteration() {
    one_login_each("persist").await;
    one_login_each("reset_each_iteration").await;
}

/// `/fill` sets ten cookies, two more than the jar holds.
#[tokio::test(flavor = "multi_thread")]
async fn a_full_jar_is_emptied_by_the_reset() {
    let server = spawn_peer_log().await;
    let addr = server.addr;
    let yaml = format!(
        r#"
schema_version: 1
name: full-jar
http:
  timeout: 5s
limits:
  max_cookies: 8
scenarios:
  - name: filling
    state: reset_each_iteration
    load:
      model: closed_vus
      vus: 2
      iterations: 2
    steps:
      - request:
          method: GET
          url: "http://{addr}/probe?vu=${{vu.id}}"
          expect:
            status: 200
      - request:
          method: GET
          url: "http://{addr}/fill?vu=${{vu.id}}"
          expect:
            status: 200
      - request:
          method: GET
          url: "http://{addr}/probe?vu=${{vu.id}}"
          expect:
            status: 200
"#
    );

    assert_eq!(run(&yaml).await, all_completed(2, 2));

    let seen = server.seen();
    let probes = cookies_by_user(&seen, "/probe");
    assert_eq!(probes.len(), 2, "{seen:?}");
    for sent in probes.values() {
        // Each iteration's first and second `/probe`, as counts of cookies.
        let counts: Vec<usize> = sent
            .iter()
            .map(|cookie| cookie.split_terminator("; ").count())
            .collect();
        assert_eq!(counts, [0, 8, 0, 8], "{seen:?}");
    }
}

/// With no jar in the session, the reset still clears the variables.
#[tokio::test(flavor = "multi_thread")]
async fn reset_without_cookies_still_resets_variables() {
    let server = spawn_peer_log().await;
    let yaml = probing(server.addr, "cookies: false", "reset_each_iteration");

    assert_eq!(run(&yaml).await, all_completed(4, 3));

    let seen = server.seen();
    assert_eq!(to_path(&seen, "/probe").len(), 12, "{seen:?}");
    assert_eq!(to_path(&seen, "/had").len(), 0, "{seen:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn reset_leaves_a_shared_http2_connection_alone() {
    let server = spawn_peer_log().await;
    let http = "pool: shared, version: http2";
    let yaml = probing(server.addr, http, "reset_each_iteration");

    assert_eq!(run(&yaml).await, all_completed(4, 3));

    let seen = server.seen();
    let peers: BTreeSet<_> = seen.iter().map(|request| request.peer).collect();
    assert_eq!((seen.len(), peers.len()), (24, 1), "{seen:?}");
    assert_eq!(to_path(&seen, "/had").len(), 0, "{seen:?}");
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
