//! Many users of a `closed_vus` scenario at once on the real executor, run as
//! in `closed`, against one server inside the test process: each user keeps
//! its own cookie, token and list, runs one iteration at a time, and a ramp
//! hands a number to a new user only after the old one has ended.
//!
//! Each user logs in at `/login` in `vu_setup`, which sets its cookie and
//! gives its token and list. Each iteration sends the token in the path of
//! `/probe`, and the list back in the `json` body of `/echo`. `vu_teardown`
//! sends the token to `/bye`.
//!
//! In the tests with a fixed load, the server holds each `/login` until a
//! set number of users are in theirs at once, so they also show that the
//! users run at the same time: users run one after another never get there.
//!
//! The HTTP/1.1 tests keep to about 100 sockets at once, client and server
//! together, since a macOS runner may allow only 256 open files.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use http::Request;
use http_body_util::BodyExt;
use hyper::body::Incoming;
use hyper_util::rt::TokioIo;
use tokio::sync::Mutex as AsyncMutex;
use tokio::sync::watch;
use vush_core::runner::IterationEnd;

use crate::common::{Reply, all_completed, bind, boxed, reply, run, serve_auto};

/// Each HTTP/1.1 test holds this for its whole run, so only one of them has
/// its sockets open at a time: each has about 100, and two or three at once,
/// beside the other tests, could pass the 256 open files a macOS runner may
/// allow. The HTTP/2 tests hold few sockets and don't take it.
static HTTP1_SOCKETS: AsyncMutex<()> = AsyncMutex::const_new(());

/// One request, as the server's log keeps it: no token, cookie or body.
#[derive(Clone, Copy, Debug)]
struct Arrival {
    route: &'static str,
    /// The user number its `vu=` named.
    vu: u32,
    /// The connection's client address.
    peer: SocketAddr,
}

/// What the server holds of one user number, apart from the arrivals.
#[derive(Clone, Default)]
struct Held {
    /// Each `/login`'s `Cookie`, empty when it carried none.
    logins: Vec<String>,
    /// Each `/probe/<token>`'s token and `Cookie`.
    probes: Vec<(String, String)>,
    /// Each `/echo`'s body and `Cookie`.
    echoes: Vec<(Vec<u8>, String)>,
    /// Each `/bye/<token>`'s token and `Cookie`.
    byes: Vec<(String, String)>,
    in_flight: u32,
    most_in_flight: u32,
}

/// Shows counts only, so a failed assertion that prints the log shows no
/// cookie, token or body.
impl fmt::Debug for Held {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Held")
            .field("logins", &self.logins.len())
            .field("probes", &self.probes.len())
            .field("echoes", &self.echoes.len())
            .field("byes", &self.byes.len())
            .field("most_in_flight", &self.most_in_flight)
            .finish()
    }
}

/// Everything the server got.
#[derive(Clone, Debug, Default)]
struct Log {
    /// In arrival order.
    arrivals: Vec<Arrival>,
    users: BTreeMap<u32, Held>,
}

/// How long the `/login` gate waits for its users. A guard, not a timing:
/// users that all start at once are in within milliseconds.
const GATE_WAIT: Duration = Duration::from_secs(5);

/// How the `/login` gate stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Opening {
    /// It holds every `/login` that comes.
    Shut,
    /// Its users were all in `/login` at once.
    Opened,
    /// It waited [`GATE_WAIT`] for them in vain, and let every `/login` go.
    GaveUp,
}

/// The `/login` gate: how many `/login`s came to it, and how it stands.
#[derive(Clone, Copy, Debug)]
struct Gate {
    came: u32,
    opening: Opening,
}

/// The server's log, and the gate every `/login` passes.
struct State {
    log: Mutex<Log>,
    /// How many users must be in `/login` at once to open the gate, or 0 for
    /// no gate.
    together: u32,
    gate: watch::Sender<Gate>,
}

impl State {
    /// Holds a `/login` until `together` of them are in at once. It gives up
    /// after [`GATE_WAIT`] and lets every `/login` go, so a run whose users
    /// never were all in at once ends soon, and fails on the gate.
    async fn hold_login(&self) {
        if self.together == 0 {
            return;
        }
        let mut gate = self.gate.subscribe();
        self.gate.send_modify(|gate| {
            gate.came += 1;
            if gate.opening == Opening::Shut && gate.came == self.together {
                gate.opening = Opening::Opened;
            }
        });
        let open = gate.wait_for(|gate| gate.opening != Opening::Shut);
        if tokio::time::timeout(GATE_WAIT, open).await.is_err() {
            self.gate.send_if_modified(|gate| {
                let shut = gate.opening == Opening::Shut;
                if shut {
                    gate.opening = Opening::GaveUp;
                }
                shut
            });
        }
    }
}

/// Answers `/login?vu=N` with the cookie `user=N` and the body of
/// [`login_body`], and every other request with an empty `200`. Each request
/// is in flight from when this starts until it returns, a `/login` also
/// while the gate holds it.
async fn answer(request: Request<Incoming>, peer: SocketAddr, state: Arc<State>) -> Reply {
    let (parts, body) = request.into_parts();
    let vu: u32 = parts
        .uri
        .query()
        .and_then(|query| query.strip_prefix("vu="))
        .and_then(|vu| vu.parse().ok())
        .expect("every request names its user");
    let path = parts.uri.path();
    let (route, token) = match path.rsplit_once('/') {
        Some(("/probe", token)) => ("/probe", token),
        Some(("/bye", token)) => ("/bye", token),
        _ if path == "/login" => ("/login", ""),
        _ if path == "/echo" => ("/echo", ""),
        _ => panic!("no such route"),
    };
    // Every `cookie` field, so a second one can't go unseen.
    let cookie = parts
        .headers
        .get_all("cookie")
        .iter()
        .map(|value| value.to_str().unwrap())
        .collect::<Vec<_>>()
        .join("; ");
    {
        let mut log = state.log.lock().unwrap();
        log.arrivals.push(Arrival { route, vu, peer });
        let held = log.users.entry(vu).or_default();
        held.in_flight += 1;
        held.most_in_flight = held.most_in_flight.max(held.in_flight);
        match route {
            "/login" => held.logins.push(cookie.clone()),
            "/probe" => held.probes.push((token.to_owned(), cookie.clone())),
            "/bye" => held.byes.push((token.to_owned(), cookie.clone())),
            _ => {}
        }
    }
    if route == "/login" {
        state.hold_login().await;
    }
    // Lets a second request of this user, were one on its way, be counted
    // while this one is still in flight.
    tokio::task::yield_now().await;
    let body = body.collect().await.unwrap().to_bytes();

    let mut log = state.log.lock().unwrap();
    let held = log.users.get_mut(&vu).expect("counted above");
    held.in_flight -= 1;
    if route == "/echo" {
        held.echoes.push((body.to_vec(), cookie));
    }
    if route == "/login" {
        let cookie = format!("user={vu}");
        return reply(200, &[("set-cookie", &cookie)], login_body(vu));
    }
    reply(200, &[], "")
}

/// User `vu`'s token and list. The list has spaces, a repeated key and
/// spellings that a re-encoding would change.
fn login_body(vu: u32) -> String {
    format!(
        r#"{{"token":"t-{vu}","items":[ {vu} , 1.0E+2 , "\u00e9" , {{"k" : {vu} , "k" : "last"}} ]}}"#
    )
}

/// The body each `/echo` of user `vu` must have: its list as the server sent
/// it, without the whitespace and the first `k`.
fn echo_body(vu: u32) -> String {
    format!(r#"{{"items":[{vu},1.0E+2,"\u00e9",{{"k":"last"}}]}}"#)
}

/// The server, over HTTP/1.1 and HTTP/2, and its state.
struct Server {
    addr: SocketAddr,
    state: Arc<State>,
}

impl Server {
    /// A server whose `/login` gate opens once `together` users are in
    /// `/login` at once, or with no gate when `together` is 0.
    async fn spawn(together: u32) -> Self {
        let state = Arc::new(State {
            log: Mutex::new(Log::default()),
            together,
            gate: watch::Sender::new(Gate {
                came: 0,
                opening: Opening::Shut,
            }),
        });
        let shared = state.clone();
        let listener = bind().await;
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((tcp, peer)) = listener.accept().await {
                let state = shared.clone();
                let handler = boxed(move |request| answer(request, peer, state.clone()));
                tokio::spawn(serve_auto(TokioIo::new(tcp), handler));
            }
        });
        Self { addr, state }
    }

    fn log(&self) -> Log {
        self.state.log.lock().unwrap().clone()
    }

    fn gate(&self) -> Gate {
        *self.state.gate.borrow()
    }
}

/// A scenario whose users each log in, then each iteration probe and echo
/// (and do `more`), then say goodbye.
fn scenario(name: &str, addr: SocketAddr, state: &str, load: &str, more: &str) -> String {
    format!(
        r#"
  - name: {name}
    state: {state}
    load: {load}
    vu_setup:
      - request:
          method: GET
          url: "http://{addr}/login?vu=${{vu.id}}"
          expect:
            status: 200
          extract:
            token: {{ json_path: "$.token" }}
            items: {{ json_path: "$.items" }}
    steps:
      - request:
          method: GET
          url: "http://{addr}/probe/${{token}}?vu=${{vu.id}}"
          expect:
            status: 200
      - request:
          method: POST
          url: "http://{addr}/echo?vu=${{vu.id}}"
          json: {{ items: "${{items}}" }}
          expect:
            status: 200{more}
    vu_teardown:
      - request:
          method: GET
          url: "http://{addr}/bye/${{token}}?vu=${{vu.id}}"
          expect:
            status: 200
"#
    )
}

/// A plan of `scenarios` whose `http` has this `version` and `pool`. The
/// `timeout` is a guard against a hang, not a timing.
fn plan(version: &str, pool: &str, scenarios: &[String]) -> String {
    let scenarios = scenarios.concat();
    format!(
        r#"
schema_version: 1
name: scale
http:
  timeout: 20s
  version: {version}
  pool: {pool}
scenarios:{scenarios}"#
    )
}

/// The load of `users` users of 3 iterations each.
fn fixed(users: u32) -> String {
    format!("{{ model: closed_vus, vus: {users}, iterations: 3 }}")
}

/// No `/login` of user `vu` carried a cookie, every later request carried its
/// own cookie and no other, each `/probe` and `/bye` its own token and each
/// `/echo` its own list, and no two of its requests were in flight at once.
fn assert_own_values(log: &Log, vu: u32) {
    let held = &log.users[&vu];
    let own = (format!("t-{vu}"), format!("user={vu}"));
    // `assert!`, not `assert_eq!`, so a failure prints no cookie, token or
    // body.
    assert!(
        held.logins.iter().all(String::is_empty),
        "user {vu}: {held:?}"
    );
    assert!(
        held.probes.iter().all(|sent| *sent == own),
        "user {vu}: {held:?}"
    );
    assert!(
        held.byes.iter().all(|sent| *sent == own),
        "user {vu}: {held:?}"
    );
    let body = echo_body(vu);
    assert!(
        held.echoes.iter().all(|(sent, _)| sent == body.as_bytes()),
        "user {vu}: {held:?}"
    );
    assert!(
        held.echoes.iter().all(|(_, cookie)| *cookie == own.1),
        "user {vu}: {held:?}"
    );
    assert_eq!(held.most_in_flight, 1, "user {vu}: {held:?}");
}

/// Runs the plan in `yaml`, whose users 1 to `users` each run 3 iterations,
/// and checks that the server's gate opened and what each user sent. Gives
/// the connections each one used.
async fn three_iterations_each(
    server: &Server,
    yaml: &str,
    users: u32,
) -> BTreeMap<u32, BTreeSet<SocketAddr>> {
    assert_eq!(run(yaml).await, all_completed(users, 3));

    let gate = server.gate();
    assert_eq!(gate.opening, Opening::Opened, "{gate:?}");
    let log = server.log();
    let numbers: Vec<u32> = log.users.keys().copied().collect();
    assert_eq!(numbers, (1..=users).collect::<Vec<_>>(), "{log:?}");
    let mut routes = BTreeMap::<_, u32>::new();
    let mut peers = BTreeMap::<_, BTreeSet<_>>::new();
    for arrival in &log.arrivals {
        *routes.entry((arrival.vu, arrival.route)).or_default() += 1;
        peers.entry(arrival.vu).or_default().insert(arrival.peer);
    }
    assert_eq!(log.arrivals.len(), 8 * users as usize, "{log:?}");
    for vu in 1..=users {
        let count = |route| routes.get(&(vu, route)).copied().unwrap_or(0);
        let counts = ["/login", "/probe", "/echo", "/bye"].map(count);
        assert_eq!(counts, [1, 3, 3, 1], "user {vu}: {log:?}");
        assert_own_values(&log, vu);
    }
    peers
}

/// Every connection any user used.
fn connections(peers: &BTreeMap<u32, BTreeSet<SocketAddr>>) -> BTreeSet<SocketAddr> {
    peers.values().flatten().copied().collect()
}

const STATES: [&str; 2] = ["persist", "reset_each_iteration"];

/// The gate opens at 100 users in `/login` at once, half the 200 streams the
/// server's HTTP/2 lets one connection carry at once.
#[tokio::test(flavor = "multi_thread")]
async fn many_users_share_one_http2_connection() {
    for state in STATES {
        let server = Server::spawn(100).await;
        let users = scenario("many", server.addr, state, &fixed(1_000), "");
        let yaml = plan("http2", "shared", &[users]);

        let peers = three_iterations_each(&server, &yaml, 1_000).await;

        assert_eq!(connections(&peers).len(), 1, "{state}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn http1_users_each_have_a_connection() {
    let _alone = HTTP1_SOCKETS.lock().await;
    for state in STATES {
        let server = Server::spawn(50).await;
        let users = scenario("own", server.addr, state, &fixed(50), "");
        let yaml = plan("http1", "vu", &[users]);

        let peers = three_iterations_each(&server, &yaml, 50).await;

        assert!(peers.values().all(|of_user| of_user.len() == 1), "{state}");
        assert_eq!(connections(&peers).len(), 50, "{state}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn http1_users_share_a_pool() {
    let _alone = HTTP1_SOCKETS.lock().await;
    for state in STATES {
        let server = Server::spawn(50).await;
        let users = scenario("shared", server.addr, state, &fixed(50), "");
        let yaml = plan("http1", "shared", &[users]);

        three_iterations_each(&server, &yaml, 50).await;
    }
}

/// The first scenario's users are 1 to 25, and the second's 26 to 50. The
/// gate opens at all 50 in `/login` at once, so both scenarios run together.
#[tokio::test(flavor = "multi_thread")]
async fn two_scenarios_keep_their_own_pools() {
    let _alone = HTTP1_SOCKETS.lock().await;
    let server = Server::spawn(50).await;
    let scenarios =
        ["first", "second"].map(|name| scenario(name, server.addr, "persist", &fixed(25), ""));
    let yaml = plan("http1", "scenario", &scenarios);

    let mut first = three_iterations_each(&server, &yaml, 50).await;

    let second = first.split_off(&26);
    let (first, second) = (connections(&first), connections(&second));
    assert!(first.is_disjoint(&second), "{first:?} {second:?}");
}

/// The level goes up to 50, down to 10, up to 50 and down to 0, so numbers
/// past 10 are most often handed out twice. Every number's users follow one
/// another, each logging in with no cookie and sending only its own values.
/// A stall past the hold at 10 skips the fall and the rise, as a late wake
/// catches up in one step, so this test needs no number handed out again;
/// `a_user_that_takes_a_left_number_starts_afresh`, in core's closed tests,
/// pins that on the simulated clock (from Codex's review of Phase 4).
#[tokio::test(flavor = "multi_thread")]
async fn ramp_users_never_overlap_on_a_number() {
    // No gate: the ramp starts its users one at a time.
    let server = Server::spawn(0).await;
    let load = "{ model: closed_vus, stages: [{ to: 50, over: 100ms }, \
                { to: 50, over: 200ms }, \
                { to: 10, over: 100ms }, { to: 10, over: 200ms }, \
                { to: 50, over: 100ms }, { to: 50, over: 200ms }, \
                { to: 0, over: 100ms }] }";
    // A short wait, to keep the log small.
    let wait = "\n      - wait: 5ms";
    let users = scenario("ramp", server.addr, "persist", load, wait);
    let yaml = plan("http2", "shared", &[users]);

    let endings = run(&yaml).await;

    assert!(
        endings
            .iter()
            .all(|(_, _, end)| *end == IterationEnd::Completed),
        "{endings:?}"
    );
    let log = server.log();
    let mut routes = BTreeMap::<_, Vec<_>>::new();
    for arrival in &log.arrivals {
        routes.entry(arrival.vu).or_default().push(arrival.route);
    }
    assert!(routes.keys().all(|vu| (1..=50).contains(vu)), "{log:?}");
    let mut iterations = 0;
    for (&vu, sent) in &routes {
        // One user's life after another: a `/login`, then its iterations,
        // then a `/bye`, and only then the next user's `/login`.
        let mut rest = sent.as_slice();
        while !rest.is_empty() {
            assert_eq!(rest[0], "/login", "user {vu}: {sent:?}");
            rest = &rest[1..];
            while let ["/probe", "/echo", after @ ..] = rest {
                rest = after;
                iterations += 1;
            }
            assert_eq!(rest.first(), Some(&"/bye"), "user {vu}: {sent:?}");
            rest = &rest[1..];
        }
        assert_own_values(&log, vu);
    }
    // Else the checks of the endings and of each iteration pass on nothing.
    assert!(iterations > 0, "{log:?}");
    assert_eq!(endings.len(), iterations, "{log:?}");
}

/// The log's assertion messages print it whole, so its `Debug` must show no
/// cookie, token or body.
#[test]
fn the_scale_log_shows_no_secret() {
    let secret = || ("canary-token".to_owned(), "user=canary-cookie".to_owned());
    let held = Held {
        logins: vec![secret().1],
        probes: vec![secret()],
        echoes: vec![(b"canary-body".to_vec(), secret().1)],
        byes: vec![secret()],
        ..Held::default()
    };
    let log = Log {
        arrivals: Vec::new(),
        users: BTreeMap::from([(1, held)]),
    };
    let shown = format!("{log:?}");
    assert!(!shown.contains("canary"), "{shown}");
    // A body would show as its bytes.
    assert!(!shown.contains("99, 97, 110"), "{shown}");
    assert!(shown.contains("logins: 1"), "{shown}");
    assert!(shown.contains("probes: 1"), "{shown}");
}
