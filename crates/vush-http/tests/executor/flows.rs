//! `examples/shop.yaml` on the real executor, against a server inside the test
//! process: the file, scenario and per-user hooks, a cart, and what each kind
//! of failure stops.

use std::path::Path;
use std::pin::pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use http_body_util::BodyExt;
use rustls::RootCertStore;
use vush_core::plan::{ClosedStop, ClosedVusLoad, LoadModel};
use vush_core::protocol::JsonValue;
use vush_core::protocol::http::HttpExecutor;
use vush_core::runner::{
    FileRunner, HookEnd, IterationEnd, LoopEnd, ScenarioRunner, Scopes, Shared, StepFailure,
    StepReport, Timer, User, UserNumbers, Variables, Vu,
};
use vush_http::Executors;

use crate::common::{Frozen, NO_DIR, RealClock, Reply, expire, reply, spawn_h1, until};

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
#[derive(Debug, Clone, PartialEq, Eq)]
struct Seen {
    method: String,
    path: String,
    authorization: String,
    cookie: String,
    body: String,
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

/// [`RealClock`], keeping a note of each wait the runner asks of it.
#[derive(Default)]
struct Recorder {
    sleeps: Mutex<Vec<Sleep>>,
}

impl Timer for Recorder {
    async fn sleep(&self, duration: Duration) {
        self.sleeps.lock().unwrap().push(Sleep::For(duration));
        RealClock.sleep(duration).await;
    }

    async fn sleep_until(&self, deadline: Instant) {
        self.sleeps.lock().unwrap().push(Sleep::Until(deadline));
        RealClock.sleep_until(deadline).await;
    }

    fn now(&self) -> Instant {
        RealClock.now()
    }
}

/// An iteration's user and number, and its failed step and reason, if any.
type Ending = (u32, u64, Option<(usize, StepFailure)>);

/// What one run of the shop did.
struct Run {
    /// Every hook run's end, in the order the hooks ran.
    hooks: Vec<HookEnd>,
    /// Each iteration's end, with its user and iteration numbers.
    iterations: Vec<(u32, u64, IterationEnd)>,
    log: Vec<Seen>,
    /// Every wait the runner asked for, in order.
    sleeps: Vec<Sleep>,
}

impl Run {
    /// How each iteration ended.
    fn endings(&self) -> Vec<Ending> {
        self.iterations
            .iter()
            .map(|(user, iteration, end)| {
                let failed = match end {
                    IterationEnd::Completed => None,
                    IterationEnd::Failed { step, failure } => Some((step.index(), *failure)),
                };
                (*user, *iteration, failed)
            })
            .collect()
    }

    fn requests(&self) -> Vec<(&str, &str)> {
        self.log
            .iter()
            .map(|seen| (seen.method.as_str(), seen.path.as_str()))
            .collect()
    }
}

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

/// Runs `examples/shop.yaml` once against a server of `case`: the file
/// `setup`; if it completed, the scenario `setup`, then, if that completed,
/// user 1 and then user 2, each with its `vu_setup`, two iterations if that
/// completed, and its `vu_teardown`, and the scenario `teardown` either way;
/// and last the file `teardown`.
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

    let clock = Recorder::default();
    let run = drive(plan.clone(), &executors, &env, &clock);
    let (hooks, iterations) = if case == Case::SlowCatalog {
        let mut running = pin!(run);
        until(&mut running, server.stalled.notified()).await;
        let started = RealClock.now();
        let done = expire(running, plan.limits().hook_timeout).await;
        assert_eq!(RealClock.now() - started, Duration::from_secs(10));
        done
    } else {
        run.await
    };

    let log = server.log.lock().unwrap().clone();
    let sleeps = clock.sleeps.lock().unwrap().clone();
    Run {
        hooks,
        iterations,
        log,
        sleeps,
    }
}

/// The hooks and users of the shop, in P3.5's order and failure policy, and
/// P4.4's per user. The hooks' ends are in the order the hooks ran: each
/// user's `vu_setup` and `vu_teardown` come between the scenario's hooks.
async fn drive(
    plan: Arc<vush_core::plan::WorkloadPlan>,
    executors: &Executors,
    env: &Variables,
    clock: &Recorder,
) -> (Vec<HookEnd>, Vec<(u32, u64, IterationEnd)>) {
    let LoadModel::ClosedVus(ClosedVusLoad::Fixed {
        vus,
        stop: ClosedStop::IterationsPerVu(limit),
    }) = plan.scenarios()[0].load
    else {
        panic!("the shop example runs 2 iterations per user");
    };
    let mut numbers = UserNumbers::new(&plan, 0).unwrap();
    let file = FileRunner::new(plan.clone());
    let runner = ScenarioRunner::new(plan, 0).unwrap();
    let own = executors.scenario(0).unwrap();
    let mut global = Variables::new();
    let mut scenario = Variables::new();
    let mut hooks = Vec::new();
    let mut iterations = Vec::new();
    let mut sink = |_: StepReport| {};

    let setup = file
        .run_setup(executors.file(), clock, env, &mut global, &mut sink)
        .await;
    let file_ready = setup == HookEnd::Completed;
    hooks.push(setup);

    if file_ready {
        let setup = runner
            .run_setup(own, clock, env, &global, &mut scenario, &mut sink)
            .await;
        let ready = setup == HookEnd::Completed;
        hooks.push(setup);
        if ready {
            let shared = Shared {
                runner: &runner,
                executor: own,
                timer: clock,
                scopes: Scopes {
                    env,
                    global: &global,
                    scenario: &scenario,
                },
            };
            let stop = AtomicBool::new(false);
            let mut ends = |vu: Vu, end: IterationEnd| {
                iterations.push((vu.id.get(), vu.iteration, end));
            };
            for _ in 0..vus.get() {
                let id = numbers.take().expect("the block holds every user");
                let mut user = User::new(id, own.new_session());
                let setup = user.run_vu_setup(&shared, &mut sink).await;
                let ready = setup == HookEnd::Completed;
                hooks.push(setup);
                if ready {
                    let ended = user
                        .run_closed(&shared, Some(limit), &stop, &mut sink, &mut ends)
                        .await;
                    assert_eq!(ended, LoopEnd::Limit);
                }
                hooks.push(user.run_vu_teardown(&shared, &mut sink).await);
            }
        }
        hooks.push(
            runner
                .run_teardown(own, clock, env, &global, &mut scenario, &mut sink)
                .await,
        );
    }

    hooks.push(
        file.run_teardown(executors.file(), clock, env, &mut global, &mut sink)
            .await,
    );
    (hooks, iterations)
}

/// Each user logs in once, reads their profile and adds to their cart twice,
/// and logs out once, with their own token and cookie, between the hooks that
/// make the catalog item and the coupon and clean them up.
#[tokio::test(flavor = "multi_thread")]
async fn the_shop_flow_runs_for_two_users() {
    let run = run_shop(Case::Normal).await;
    assert_eq!(run.hooks, vec![HookEnd::Completed; 8]);
    assert_eq!(run.endings(), ALL_COMPLETED);

    let cart = r#"{"item":"sku-1","coupon":"C-1"}"#;
    let mut expected = vec![
        seen("GET", "/catalog", "", "", ""),
        seen("POST", "/coupons", "", "", ""),
    ];
    for user in [1, 2] {
        let login = format!(r#"{{"user":"shopper-{user}","password":"pw"}}"#);
        let token = format!("Bearer t-{user}");
        let sid = format!("sid=s-{user}");
        // The login has no cookie yet, and every later request sends the one
        // it set.
        expected.push(seen("POST", "/login", "", "", &login));
        for _ in 0..2 {
            expected.push(seen("GET", "/profile", &token, &sid, ""));
            expected.push(seen("POST", "/cart", &token, &sid, cart));
        }
        expected.push(seen("POST", "/logout", &token, &sid, ""));
    }
    expected.push(seen("DELETE", "/coupons/C-1", "", "", ""));
    expected.push(seen("POST", "/reset", "", "", ""));
    assert_eq!(run.log, expected);
    assert_eq!(run.sleeps, []);
}

/// A refused login fails that user's `vu_setup`, so it runs no iteration and
/// its `vu_teardown`, with no token, sends no logout. The other user and both
/// teardowns still run.
#[tokio::test(flavor = "multi_thread")]
async fn a_bad_login_retires_only_that_user() {
    let run = run_shop(Case::BadLogin).await;
    assert_eq!(run.hooks.len(), 8, "{:?}", run.hooks);
    let [
        file_setup,
        scenario_setup,
        user_1_setup,
        user_1_teardown,
        user_2_setup,
        user_2_teardown,
        scenario_teardown,
        file_teardown,
    ] = run.hooks.as_slice()
    else {
        unreachable!("the length is checked above");
    };
    for end in [
        file_setup,
        scenario_setup,
        user_1_setup,
        user_1_teardown,
        user_2_teardown,
        scenario_teardown,
        file_teardown,
    ] {
        assert_eq!(*end, HookEnd::Completed, "{:?}", run.hooks);
    }
    let HookEnd::Failed { step, failure } = user_2_setup else {
        panic!("expected user 2's vu_setup to fail, got {:?}", run.hooks);
    };
    assert_eq!((step.index(), *failure), (6, StepFailure::Status));
    assert_eq!(run.endings(), [(1, 0, None), (1, 1, None)]);
    assert_eq!(
        run.requests(),
        [
            CATALOG,
            COUPON,
            LOGIN,
            PROFILE,
            CART,
            PROFILE,
            CART,
            LOGOUT,
            LOGIN,
            DROP_COUPON,
            RESET,
        ]
    );
}

/// A server error ends only the iteration that met it, before its cart, and
/// the same user's next iteration completes without logging in again.
#[tokio::test(flavor = "multi_thread")]
async fn a_server_error_stops_only_that_iteration() {
    let run = run_shop(Case::ProfileError).await;
    assert_eq!(run.hooks, vec![HookEnd::Completed; 8]);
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
        run.requests(),
        [
            CATALOG,
            COUPON,
            LOGIN,
            PROFILE,
            PROFILE,
            CART,
            LOGOUT,
            LOGIN,
            PROFILE,
            CART,
            PROFILE,
            CART,
            LOGOUT,
            DROP_COUPON,
            RESET,
        ]
    );
}

/// A catalog that never answers ends the file `setup` at `hook_timeout`, so no
/// scenario hook or user runs, and the file `teardown` still does.
#[tokio::test(start_paused = true)]
async fn a_slow_catalog_ends_the_file_setup_at_hook_timeout() {
    let _frozen = Frozen::new();
    let run = run_shop(Case::SlowCatalog).await;
    let [HookEnd::Failed { step, failure }, teardown] = run.hooks.as_slice() else {
        panic!(
            "expected a failed setup and a teardown, got {:?}",
            run.hooks
        );
    };
    assert_eq!(step.index(), 0);
    assert_eq!(*failure, StepFailure::Deadline);
    assert_eq!(*teardown, HookEnd::Completed);
    assert!(run.iterations.is_empty());
    assert_eq!(run.requests(), [CATALOG, RESET]);
}

/// A profile that says the cart is closed takes the `else` branch, which waits
/// and sends nothing. Only the waits show the branch ran: two users' two
/// iterations each wait 100 ms, one after another.
#[tokio::test(flavor = "multi_thread")]
async fn a_closed_cart_takes_the_else_branch() {
    let run = run_shop(Case::ClosedCart).await;
    assert_eq!(run.sleeps, [Sleep::For(Duration::from_millis(100)); 4]);
    assert_eq!(run.hooks, vec![HookEnd::Completed; 8]);
    assert_eq!(run.endings(), ALL_COMPLETED);
    assert_eq!(
        run.requests(),
        [
            CATALOG,
            COUPON,
            LOGIN,
            PROFILE,
            PROFILE,
            LOGOUT,
            LOGIN,
            PROFILE,
            PROFILE,
            LOGOUT,
            DROP_COUPON,
            RESET,
        ]
    );
}
