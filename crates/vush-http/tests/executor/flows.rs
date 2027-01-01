//! `examples/shop.yaml` on the real executor, against a server inside the test
//! process: the file, scenario and per-user hooks, a cart, and what each kind
//! of failure stops.

use std::fmt;
use std::num::NonZeroU32;
use std::path::Path;
use std::pin::pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use http_body_util::BodyExt;
use rustls::RootCertStore;
use vush_core::protocol::JsonValue;
use vush_core::runner::{
    ClosedEnd, Coordinator, HookEnd, HookRun, IterationEnd, IterationSink, LoadEnd, RunEnd,
    RunSinks, ScenarioEnd, StepFailure, StepReport, StepSink, Timer, UserSinks, Variables, Vu,
};
use vush_http::{Executors, Tokio};

use crate::common::{Frozen, NO_DIR, Reply, expire, reply, spawn_h1, until};

/// What the shop's server does differently from its usual answers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Case {
    Normal,
    /// User 2's login is refused.
    BadLogin,
    /// User 1's first profile read fails.
    ProfileError,
    /// The catalog never answers.
    SlowCatalog,
    /// Every profile says the cart is closed.
    ClosedCart,
}

/// One request as the server read it. An absent header is empty.
#[derive(Clone, PartialEq, Eq)]
struct Seen {
    method: String,
    path: String,
    authorization: String,
    cookie: String,
    body: String,
}

/// Shows the method and path, and only the length of the `Authorization`
/// header, the cookie and the body, so a failed assertion that prints the
/// log shows no credential, cookie or body. Equality still compares them in
/// full.
impl fmt::Debug for Seen {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Seen")
            .field("method", &self.method)
            .field("path", &self.path)
            .field("authorization_len", &self.authorization.len())
            .field("cookie_len", &self.cookie.len())
            .field("body_len", &self.body.len())
            .finish()
    }
}

fn seen(method: &str, path: &str, authorization: &str, cookie: &str, body: &str) -> Seen {
    Seen {
        method: method.to_owned(),
        path: path.to_owned(),
        authorization: authorization.to_owned(),
        cookie: cookie.to_owned(),
        body: body.to_owned(),
    }
}

#[test]
fn a_seen_request_prints_no_credential_cookie_or_body() {
    let login = seen(
        "POST",
        "/login",
        "Bearer t-canary",
        "sid=s-canary",
        r#"{"password":"pw-canary"}"#,
    );
    let printed = format!("{login:?}");
    assert!(!printed.contains("canary"), "{printed}");
    assert!(printed.contains("/login"));
    assert_ne!(
        login,
        seen("POST", "/login", "Bearer t-other", "sid=s-canary", "")
    );
}

struct Server {
    case: Case,
    log: Mutex<Vec<Seen>>,
    profile_failed: AtomicBool,
    /// Signalled once the server has read a request it never answers.
    stalled: tokio::sync::Notify,
}

impl Server {
    async fn answer(&self, request: http::Request<hyper::body::Incoming>) -> Reply {
        let (parts, body) = request.into_parts();
        let header = |name: &str| {
            parts
                .headers
                .get(name)
                .map(|value| value.to_str().unwrap().to_owned())
                .unwrap_or_default()
        };
        let body = body.collect().await.unwrap().to_bytes();
        let entry = Seen {
            method: parts.method.as_str().to_owned(),
            path: parts.uri.path().to_owned(),
            authorization: header("authorization"),
            cookie: header("cookie"),
            body: String::from_utf8_lossy(&body).into_owned(),
        };
        self.log.lock().unwrap().push(entry.clone());

        match (entry.method.as_str(), entry.path.as_str()) {
            ("GET", "/catalog") => {
                if self.case == Case::SlowCatalog {
                    self.stalled.notify_one();
                    std::future::pending::<()>().await;
                }
                reply(200, &[], r#"{"featured":{"id":"sku-1"}}"#)
            }
            ("POST", "/coupons") => reply(200, &[], r#"{"code":"C-1"}"#),
            ("POST", "/login") => {
                let user = if entry.body.contains(r#""shopper-1""#) {
                    1
                } else if entry.body.contains(r#""shopper-2""#) {
                    2
                } else {
                    return reply(400, &[], "who");
                };
                if self.case == Case::BadLogin && user == 2 {
                    return reply(401, &[], "no");
                }
                let cookie = format!("sid=s-{user}; Path=/");
                let json = format!(r#"{{"token":"t-{user}"}}"#);
                reply(200, &[("set-cookie", &cookie)], json)
            }
            ("GET", "/profile") => {
                let Some(user) = entry.authorization.strip_prefix("Bearer t-") else {
                    return reply(401, &[], "no");
                };
                if self.case == Case::ProfileError
                    && user == "1"
                    && !self.profile_failed.swap(true, Ordering::SeqCst)
                {
                    return reply(500, &[], "oops");
                }
                let open = self.case != Case::ClosedCart;
                let json = format!(r#"{{"name":"shopper-{user}","cart_open":{open}}}"#);
                reply(200, &[], json)
            }
            ("POST", "/cart") => reply(201, &[], ""),
            ("POST", "/logout") => match entry.authorization.as_str() {
                "Bearer t-1" | "Bearer t-2" => reply(204, &[], ""),
                _ => reply(401, &[], "no"),
            },
            ("DELETE", "/coupons/C-1") | ("POST", "/reset") => reply(204, &[], ""),
            _ => reply(404, &[], "what"),
        }
    }
}

/// One wait the runner asked its clock for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Sleep {
    For(Duration),
    Until(Instant),
}

/// [`Tokio`], keeping a note of each wait the runner asks of it.
#[derive(Default)]
struct Recorder {
    sleeps: Mutex<Vec<Sleep>>,
}

impl Timer for Recorder {
    async fn sleep(&self, duration: Duration) {
        self.sleeps.lock().unwrap().push(Sleep::For(duration));
        Tokio.sleep(duration).await;
    }

    async fn sleep_until(&self, deadline: Instant) {
        self.sleeps.lock().unwrap().push(Sleep::Until(deadline));
        Tokio.sleep_until(deadline).await;
    }

    fn now(&self) -> Instant {
        Tokio.now()
    }
}

/// An iteration's user and number, and its failed step and reason, if any.
type Ending = (u32, u64, Option<(usize, StepFailure)>);

/// A request step a user ran: the user's number, the step's, and why it
/// failed, if it did.
type UserStep = (u32, usize, Option<StepFailure>);

/// What the users' sinks record. Hooks' step reports are dropped: the run's
/// end gives how each hook ended.
#[derive(Default)]
struct Recorded {
    iterations: Arc<Mutex<Vec<(u32, u64, IterationEnd)>>>,
    steps: Arc<Mutex<Vec<UserStep>>>,
}

/// One user's step sink.
struct Steps {
    user: u32,
    steps: Arc<Mutex<Vec<UserStep>>>,
}

impl StepSink for Steps {
    fn report(&mut self, report: StepReport) {
        let step = (self.user, report.step.index(), report.failure);
        self.steps.lock().unwrap().push(step);
    }
}

/// Every user's iteration sink.
struct Ends(Arc<Mutex<Vec<(u32, u64, IterationEnd)>>>);

impl IterationSink for Ends {
    fn ended(&mut self, vu: Vu, end: IterationEnd) {
        self.0
            .lock()
            .unwrap()
            .push((vu.id.get(), vu.iteration, end));
    }
}

impl UserSinks for Recorded {
    type Steps = Steps;
    type Ends = Ends;

    fn sinks(&self, id: NonZeroU32) -> (Self::Steps, Self::Ends) {
        let steps = Steps {
            user: id.get(),
            steps: self.steps.clone(),
        };
        (steps, Ends(self.iterations.clone()))
    }
}

/// The run's sinks: every scenario's users record into one [`Recorded`].
struct Sinks(Arc<Recorded>);

impl RunSinks for Sinks {
    type Hooks = fn(StepReport);
    type Users = Recorded;

    fn hook(&self, _: HookRun) -> Self::Hooks {
        |_| {}
    }

    fn users(&self, _: usize) -> Arc<Self::Users> {
        self.0.clone()
    }
}

/// What one run of the shop did.
struct Run {
    /// How every hook and the scenario's users ended.
    end: RunEnd,
    /// Each iteration's end, with its user and iteration numbers.
    iterations: Vec<(u32, u64, IterationEnd)>,
    /// Each request step the users ran, their `vu_setup` and `vu_teardown`
    /// included.
    user_steps: Vec<UserStep>,
    log: Vec<Seen>,
    /// Every wait the runner asked for, in order.
    sleeps: Vec<Sleep>,
}

impl Run {
    /// How each iteration ended, by user and then iteration.
    fn endings(&self) -> Vec<Ending> {
        let mut endings: Vec<Ending> = self
            .iterations
            .iter()
            .map(|(user, iteration, end)| {
                let failed = match end {
                    IterationEnd::Completed => None,
                    IterationEnd::Failed { step, failure } => Some((step.index(), *failure)),
                };
                (*user, *iteration, failed)
            })
            .collect();
        endings.sort_by_key(|&(user, iteration, _)| (user, iteration));
        endings
    }
}

/// The method and path of each request of `log`.
fn requests(log: &[Seen]) -> Vec<(&str, &str)> {
    log.iter()
        .map(|seen| (seen.method.as_str(), seen.path.as_str()))
        .collect()
}

/// The requests of `log` that user `n` sent, in order: those whose body names
/// it or that carry its token.
fn of_user(log: &[Seen], n: u32) -> Vec<Seen> {
    let name = format!(r#""shopper-{n}""#);
    let token = format!("Bearer t-{n}");
    log.iter()
        .filter(|seen| seen.body.contains(&name) || seen.authorization == token)
        .cloned()
        .collect()
}

/// A run whose hooks all completed, the scenario's users ending as `users`.
fn hooks_completed(users: ClosedEnd) -> RunEnd {
    RunEnd {
        file_setup: HookEnd::Completed,
        scenarios: vec![ScenarioEnd {
            setup: Some(HookEnd::Completed),
            users: Some(LoadEnd::Closed(users)),
            teardown: Some(HookEnd::Completed),
        }],
        file_teardown: HookEnd::Completed,
    }
}

/// Every user ending cleanly, with its `vu_setup` and `vu_teardown`.
const CLEAN: ClosedEnd = ClosedEnd {
    unfinished: 0,
    failed_setups: 0,
    failed_teardowns: 0,
};

/// Every iteration of both users completing.
const ALL_COMPLETED: [Ending; 4] = [(1, 0, None), (1, 1, None), (2, 0, None), (2, 1, None)];

const CATALOG: (&str, &str) = ("GET", "/catalog");
const COUPON: (&str, &str) = ("POST", "/coupons");
const LOGIN: (&str, &str) = ("POST", "/login");
const PROFILE: (&str, &str) = ("GET", "/profile");
const CART: (&str, &str) = ("POST", "/cart");
const LOGOUT: (&str, &str) = ("POST", "/logout");
const DROP_COUPON: (&str, &str) = ("DELETE", "/coupons/C-1");
const RESET: (&str, &str) = ("POST", "/reset");

/// Runs `examples/shop.yaml` once, through the coordinator, against a server
/// of `case`: the file `setup`; if it completed, the scenario `setup`, then,
/// if that completed, users 1 and 2 at once, each with its `vu_setup`, two
/// iterations if that completed, and its `vu_teardown`, and the scenario
/// `teardown` either way; and last the file `teardown`.
///
/// With [`Case::SlowCatalog`] the clock must be frozen: it moves the clock to
/// the plan's `hook_timeout` once the server has read the catalog request.
async fn run_shop(case: Case) -> Run {
    let server = Arc::new(Server {
        case,
        log: Mutex::new(Vec::new()),
        profile_failed: AtomicBool::new(false),
        stalled: tokio::sync::Notify::new(),
    });
    let handler = server.clone();
    let addr = spawn_h1(move |request| {
        let server = handler.clone();
        async move { server.answer(request).await }
    })
    .await;

    let file = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples/shop.yaml");
    let plan = Arc::new(vush_config::load(&file).expect("the shop example loads"));
    let mut env = Variables::new();
    env.set("SHOP_URL", JsonValue::String(format!("http://{addr}")))
        .unwrap();
    env.set("SHOP_PASSWORD", JsonValue::String("pw".to_owned()))
        .unwrap();
    let executors =
        Executors::with_roots(&plan, Path::new(NO_DIR), RootCertStore::empty()).unwrap();

    let clock = Arc::new(Recorder::default());
    let recorded = Arc::new(Recorded::default());
    let sinks = Sinks(recorded.clone());
    let coordinator = Coordinator::new(
        plan.clone(),
        executors.shared_file(),
        vec![executors.shared_scenario(0).unwrap()],
        clock.clone(),
        Arc::new(env),
    )
    .unwrap();
    let run = coordinator.run(&Tokio, &sinks);
    let end = if case == Case::SlowCatalog {
        let mut running = pin!(run);
        until(&mut running, server.stalled.notified()).await;
        let started = Tokio.now();
        let end = expire(running, plan.limits().hook_timeout).await;
        assert_eq!(Tokio.now() - started, Duration::from_secs(10));
        end
    } else {
        // A lost wake fails the test here instead of hanging it.
        tokio::time::timeout(Duration::from_secs(30), run)
            .await
            .expect("the shop run ends within 30 s")
    };

    let iterations = recorded.iterations.lock().unwrap().clone();
    let user_steps = recorded.steps.lock().unwrap().clone();
    let log = server.log.lock().unwrap().clone();
    let sleeps = clock.sleeps.lock().unwrap().clone();
    Run {
        end,
        iterations,
        user_steps,
        log,
        sleeps,
    }
}

/// Each user logs in once, reads their profile and adds to their cart twice,
/// and logs out once, with their own token and cookie, between the hooks that
/// make the catalog item and the coupon and clean them up.
#[tokio::test(flavor = "multi_thread")]
async fn the_shop_flow_runs_for_two_users() {
    let run = run_shop(Case::Normal).await;
    assert!(!run.end.failed());
    assert_eq!(run.end, hooks_completed(CLEAN));
    assert_eq!(run.endings(), ALL_COMPLETED);

    let cart = r#"{"item":"sku-1","coupon":"C-1"}"#;
    for user in [1, 2] {
        let login = format!(r#"{{"user":"shopper-{user}","password":"pw"}}"#);
        let token = format!("Bearer t-{user}");
        let sid = format!("sid=s-{user}");
        // The login has no cookie yet, and every later request sends the one
        // it set.
        let mut expected = vec![seen("POST", "/login", "", "", &login)];
        for _ in 0..2 {
            expected.push(seen("GET", "/profile", &token, &sid, ""));
            expected.push(seen("POST", "/cart", &token, &sid, cart));
        }
        expected.push(seen("POST", "/logout", &token, &sid, ""));
        assert_eq!(of_user(&run.log, user), expected);
    }
    // The two users interleave, so only the order across scopes is fixed.
    assert_eq!(run.log.len(), 16, "{:?}", run.log);
    assert_eq!(
        run.log[..2],
        [
            seen("GET", "/catalog", "", "", ""),
            seen("POST", "/coupons", "", "", ""),
        ]
    );
    assert_eq!(
        run.log[14..],
        [
            seen("DELETE", "/coupons/C-1", "", "", ""),
            seen("POST", "/reset", "", "", ""),
        ]
    );
    assert_eq!(run.sleeps, []);
}

/// A refused login fails that user's `vu_setup`, so it runs no iteration and
/// its `vu_teardown`, with no token, sends no logout. The other user and both
/// teardowns still run.
#[tokio::test(flavor = "multi_thread")]
async fn a_bad_login_retires_only_that_user() {
    let run = run_shop(Case::BadLogin).await;
    assert!(run.end.failed());
    assert_eq!(
        run.end,
        hooks_completed(ClosedEnd {
            failed_setups: 1,
            ..CLEAN
        })
    );
    assert!(
        run.user_steps.contains(&(2, 6, Some(StepFailure::Status))),
        "{:?}",
        run.user_steps
    );
    assert_eq!(run.endings(), [(1, 0, None), (1, 1, None)]);
    assert_eq!(
        requests(&of_user(&run.log, 1)),
        [LOGIN, PROFILE, CART, PROFILE, CART, LOGOUT]
    );
    assert_eq!(requests(&of_user(&run.log, 2)), [LOGIN]);
    assert_eq!(run.log.len(), 11, "{:?}", run.log);
    assert_eq!(requests(&run.log[..2]), [CATALOG, COUPON]);
    assert_eq!(requests(&run.log[9..]), [DROP_COUPON, RESET]);
}

/// A server error ends only the iteration that met it, before its cart, and
/// the same user's next iteration completes without logging in again.
#[tokio::test(flavor = "multi_thread")]
async fn a_server_error_stops_only_that_iteration() {
    let run = run_shop(Case::ProfileError).await;
    assert!(!run.end.failed());
    assert_eq!(run.end, hooks_completed(CLEAN));
    assert_eq!(
        run.endings(),
        [
            (1, 0, Some((0, StepFailure::Status))),
            (1, 1, None),
            (2, 0, None),
            (2, 1, None),
        ]
    );
    assert_eq!(
        requests(&of_user(&run.log, 1)),
        [LOGIN, PROFILE, PROFILE, CART, LOGOUT]
    );
    assert_eq!(
        requests(&of_user(&run.log, 2)),
        [LOGIN, PROFILE, CART, PROFILE, CART, LOGOUT]
    );
    assert_eq!(run.log.len(), 15, "{:?}", run.log);
    assert_eq!(requests(&run.log[..2]), [CATALOG, COUPON]);
    assert_eq!(requests(&run.log[13..]), [DROP_COUPON, RESET]);
}

/// A catalog that never answers ends the file `setup` at `hook_timeout`, so no
/// scenario hook or user runs, and the file `teardown` still does.
#[tokio::test(start_paused = true)]
async fn a_slow_catalog_ends_the_file_setup_at_hook_timeout() {
    let _frozen = Frozen::new();
    let run = run_shop(Case::SlowCatalog).await;
    let HookEnd::Failed { step, failure } = &run.end.file_setup else {
        panic!("expected a failed file setup, got {:?}", run.end);
    };
    assert_eq!(step.index(), 0);
    assert_eq!(*failure, StepFailure::Deadline);
    assert_eq!(run.end.file_teardown, HookEnd::Completed);
    assert_eq!(
        run.end.scenarios,
        [ScenarioEnd {
            setup: None,
            users: None,
            teardown: None,
        }]
    );
    assert!(run.iterations.is_empty());
    assert_eq!(requests(&run.log), [CATALOG, RESET]);
}

/// A profile that says the cart is closed takes the `else` branch, which waits
/// and sends nothing. Only the waits show the branch ran: two users' two
/// iterations each wait 100 ms.
#[tokio::test(flavor = "multi_thread")]
async fn a_closed_cart_takes_the_else_branch() {
    let run = run_shop(Case::ClosedCart).await;
    assert_eq!(run.sleeps, [Sleep::For(Duration::from_millis(100)); 4]);
    assert_eq!(run.end, hooks_completed(CLEAN));
    assert_eq!(run.endings(), ALL_COMPLETED);
    for user in [1, 2] {
        assert_eq!(
            requests(&of_user(&run.log, user)),
            [LOGIN, PROFILE, PROFILE, LOGOUT]
        );
    }
    assert_eq!(run.log.len(), 12, "{:?}", run.log);
    assert_eq!(requests(&run.log[..2]), [CATALOG, COUPON]);
    assert_eq!(requests(&run.log[10..]), [DROP_COUPON, RESET]);
}
