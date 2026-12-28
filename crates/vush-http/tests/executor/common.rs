//! Fixture servers inside the test process, on 127.0.0.1 only, and helpers
//! to build executors, plans and requests.
//!
//! Servers stay up until the test's runtime ends. A server that stalls awaits
//! `std::future::pending()`. A server that delays a reply sleeps on tokio's
//! clock, and signals once each wait has started, so its test freezes the
//! clock (see [`Frozen`]) and advances it past the wait: no assertion races
//! a sleep.

use std::collections::{HashMap, VecDeque};
use std::convert::Infallible;
use std::error::Error as StdError;
use std::fmt;
use std::future::{Future, pending};
use std::io::{self, Write as _};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::num::{NonZeroU32, NonZeroU64};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use bytes::Bytes;
use http::{HeaderName, HeaderValue, Request, Response, StatusCode};
use http_body_util::combinators::BoxBody;
use http_body_util::{BodyExt, Full};
use hyper::body::{Frame, Incoming};
use hyper::service::service_fn;
use hyper_util::rt::{TokioExecutor, TokioIo};
use rcgen::{
    BasicConstraints, CertificateParams, CertifiedIssuer, DnType, IsCa, KeyPair, KeyUsagePurpose,
    SanType,
};
use rustls::RootCertStore;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, TcpSocket, TcpStream};
use tokio::sync::{Barrier, mpsc, oneshot, watch};
use tokio::task::JoinSet;
use tokio_rustls::TlsAcceptor;
use vush_config::Format;
use vush_core::plan::{
    ByteSize, ClosedStop, ClosedVusLoad, Expect, HttpMethod, HttpSettings, HttpVersion, JsonNumber,
    LoadModel, PlanDraft, RequestStep, RequestTarget, ResourceLimits, Scenario, StatePolicy, Step,
    WorkloadPlan,
};
use vush_core::protocol::http::{
    HttpBody, HttpExecutor, HttpHop, HttpRequest, HttpResponse, RequestUrl,
};
use vush_core::protocol::{FailureKind, FailureStage};
use vush_core::protocol::{JsonText, JsonValue};
use vush_core::runner::{
    ClosedLoad, IterationEnd, IterationSink, ScenarioRunner, StepReport, Team, Timer, UserSinks,
    Variables, Vu,
};
use vush_http::{Executor, Executors, Tokio};

pub const LOCALHOST: IpAddr = IpAddr::V4(Ipv4Addr::LOCALHOST);
pub const MIB: u64 = 1_048_576;

// ---- Gated reuse ----
//
// Since P2.7, the pool puts an HTTP/1.1 connection back before `send`
// returns, once the body was read to the end and no write is pending, so a
// hop right after another finds it.
//
// A test that asserts two hops share a connection still bounds its server:
// it answers only as many TLS handshakes as connections the test expects,
// so an extra connect waits in its handshake and never finishes, and only
// the pooled connection can serve the hop. Count the connections the test
// opens, and open them all before its first reuse hop.
//
// HTTP/2 shares one connection per origin, so it needs no such bound.

/// The hop timeout of every test that doesn't state its own.
pub const TIMEOUT: Duration = Duration::from_secs(5);
/// The timeout of tests whose hops read bodies of 1 or 2 MiB: a guard
/// against a hang, not a timing. Such a hop takes about a tenth of a second
/// locally, but on CI, on a macOS x86_64 runner, an HTTP/1.1 hop and an
/// HTTP/2 hop once both ran past [`TIMEOUT`] at about the same time.
pub const BULK: Duration = Duration::from_secs(30);
/// The test directory of executors that set no `tls.ca_file`.
pub const NO_DIR: &str = ".";

pub type BoxError = Box<dyn StdError + Send + Sync>;
pub type ReplyBody = BoxBody<Bytes, BoxError>;
pub type Reply = Response<ReplyBody>;
pub type ReplyFuture = Pin<Box<dyn Future<Output = Reply> + Send>>;
/// What a raw server does with one accepted connection.
pub type BoxFuture = Pin<Box<dyn Future<Output = ()> + Send>>;

pub type Handler = Arc<dyn Fn(Request<Incoming>) -> ReplyFuture + Send + Sync>;

// ---- Executors, plans, requests and hops ----

pub fn settings(version: HttpVersion, limit: u64) -> HttpSettings {
    HttpSettings {
        version,
        max_response_size: ByteSize(limit),
        ..HttpSettings::default()
    }
}

/// An executor that trusts no certificate, for plaintext servers.
pub fn executor(version: HttpVersion) -> Executor {
    limited(version, MIB)
}

/// Like [`executor`], with the body limit `limit`.
pub fn limited(version: HttpVersion, limit: u64) -> Executor {
    let settings = settings(version, limit);
    Executor::with_roots(
        &settings,
        &ResourceLimits::default(),
        Path::new(NO_DIR),
        RootCertStore::empty(),
    )
    .unwrap()
}

/// An executor that trusts only `ca`.
pub fn trusting(ca: &TestCa, version: HttpVersion) -> Executor {
    Executor::with_roots(
        &settings(version, MIB),
        &ResourceLimits::default(),
        Path::new(NO_DIR),
        ca.roots(),
    )
    .unwrap()
}

/// A plan whose file level has the settings `file` and no hooks. Scenario
/// `i` is named `s<i>`, has `scenarios[i]` as its merged settings, and runs
/// one user once through one `GET` to `http://127.0.0.1/` with its
/// `http.timeout`.
pub fn plan(file: HttpSettings, scenarios: Vec<HttpSettings>) -> WorkloadPlan {
    let scenarios = scenarios
        .into_iter()
        .enumerate()
        .map(|(index, http)| {
            let request = RequestStep {
                name: None,
                method: method("GET"),
                target: RequestTarget::Url("http://127.0.0.1/".parse().unwrap()),
                query: vec![],
                headers: vec![],
                body: None,
                timeout: http.timeout,
                required: true,
                retry: None,
                expect: Expect::default(),
                extract: vec![],
            };
            Scenario {
                name: format!("s{index}"),
                load: LoadModel::ClosedVus(ClosedVusLoad::Fixed {
                    vus: NonZeroU32::MIN,
                    stop: ClosedStop::IterationsPerVu(NonZeroU64::MIN),
                }),
                http,
                limits: ResourceLimits::default(),
                max_request_rate: None,
                state: StatePolicy::Persist,
                setup: vec![],
                teardown: vec![],
                vu_setup: vec![],
                vu_teardown: vec![],
                steps: vec![Step::Request(Box::new(request))],
            }
        })
        .collect();
    let draft = PlanDraft {
        name: "pools".to_owned(),
        base_url: None,
        http: file,
        limits: ResourceLimits::default(),
        max_request_rate: None,
        setup: vec![],
        teardown: vec![],
        thresholds: vec![],
        scenarios,
    };
    WorkloadPlan::new(draft).unwrap()
}

pub fn method(name: &str) -> HttpMethod {
    name.parse().unwrap()
}

pub fn pairs(items: &[(&str, &str)]) -> Vec<(String, String)> {
    items
        .iter()
        .map(|(a, b)| ((*a).to_owned(), (*b).to_owned()))
        .collect()
}

pub fn get(url: String) -> HttpRequest {
    HttpRequest {
        method: method("GET"),
        url: RequestUrl::Absolute(url),
        query: vec![],
        headers: vec![],
        body: None,
    }
}

/// `{"a":1}` as a JSON body.
pub fn json_a_1() -> HttpBody {
    let value = JsonValue::Object(vec![(
        "a".to_owned(),
        JsonValue::Number(JsonNumber::Int(1)),
    )]);
    HttpBody::Json(JsonText::from_value(&value).unwrap())
}

/// tokio's clock for core's runner: its now, as a std `Instant`, for the
/// attempt's deadline, and its sleeps for a step's backoff and `wait`s, so a
/// test that pauses the clock moves them all. It is the clock the executor
/// reads, so a deadline set on it is one the executor keeps to.
pub struct RealClock;

impl Timer for RealClock {
    async fn sleep(&self, duration: Duration) {
        tokio::time::sleep(duration).await;
    }

    async fn sleep_until(&self, deadline: Instant) {
        tokio::time::sleep_until(deadline.into()).await;
    }

    fn now(&self) -> Instant {
        tokio::time::Instant::now().into_std()
    }
}

/// A deadline `timeout` from now on tokio's clock, the clock the executor
/// reads, for a `send`.
pub fn within(timeout: Duration) -> Instant {
    RealClock.now() + timeout
}

/// Sends `request` on a fresh session, within [`TIMEOUT`].
pub async fn send(executor: &Executor, request: &HttpRequest) -> HttpHop {
    send_within(executor, request, TIMEOUT).await
}

/// Polls `future` once and gives what that poll returned. The future keeps
/// its progress, so a test can poll it again or drop it.
pub async fn poll_once<F: Future + Unpin>(future: &mut F) -> Poll<F::Output> {
    std::future::poll_fn(|cx| Poll::Ready(Pin::new(&mut *future).poll(cx))).await
}

/// Sends `request` on a fresh session, with a deadline `timeout` from when
/// it is first polled (see [`within`]).
pub async fn send_within(executor: &Executor, request: &HttpRequest, timeout: Duration) -> HttpHop {
    let mut session = executor.new_session();
    executor.send(&mut session, request, within(timeout)).await
}

// ---- A frozen clock ----

/// How long a test may hold the clock frozen, in real time, before its
/// watchdog aborts the test process.
const WATCHDOG: Duration = Duration::from_secs(60);

/// Holds a paused clock still for a test on a `current_thread` runtime
/// started paused (`#[tokio::test(start_paused = true)]`), from
/// [`Frozen::new`] until it drops.
///
/// A paused clock moves on by itself: whenever the runtime has no task
/// ready, tokio advances it to the next timer, even while loopback I/O is
/// still on its way, so a deadline could still beat the I/O. A blocking
/// task stops that (tokio's "Preventing auto-advance"), and a `Frozen` keeps
/// one running, so the clock moves only with `tokio::time::advance`. The
/// test advances only once it has seen what must come first.
///
/// Timers then fire only on an advance, so a `tokio::time::timeout` guard
/// can't end a hang. The blocking task is the watchdog instead: if the
/// `Frozen` is still alive after [`WATCHDOG`] of real time, it names the
/// test's thread on stderr and aborts the process, so a hang fails the run
/// rather than stalls it.
pub struct Frozen {
    _release: std::sync::mpsc::Sender<()>,
}

impl Frozen {
    /// Starts the blocking task. Call it first in the test.
    pub fn new() -> Self {
        assert_eq!(
            tokio::runtime::Handle::current().runtime_flavor(),
            tokio::runtime::RuntimeFlavor::CurrentThread,
            "only a current_thread runtime's clock can be frozen"
        );
        let test = std::thread::current()
            .name()
            .unwrap_or("an unnamed thread")
            .to_owned();
        let (release, released) = std::sync::mpsc::channel::<()>();
        tokio::task::spawn_blocking(move || {
            // The sender drops with the `Frozen`, which ends the wait.
            if released.recv_timeout(WATCHDOG) == Err(std::sync::mpsc::RecvTimeoutError::Timeout) {
                // Straight to stderr: the test harness keeps what `eprintln!`
                // prints, and the abort would lose it.
                let _ = writeln!(
                    std::io::stderr(),
                    "{test}: the clock was still frozen after {WATCHDOG:?} of real time, \
                     so the test hangs; aborting"
                );
                std::process::abort();
            }
        });
        Self { _release: release }
    }
}

/// Polls `future` until `ready` ends, and gives what `ready` gave. Each
/// time, it polls `future` first, so `future` takes what reached it before
/// `ready` ended. It panics if `future` ends first: what the test waits for
/// must come while `future` still runs.
pub async fn until<F: Future + Unpin, R>(future: &mut F, ready: impl Future<Output = R>) -> R {
    tokio::select! {
        biased;
        _ = future => panic!("it ended before what the test waited for"),
        got = ready => got,
    }
}

/// Advances a frozen clock by `by`, the time left on `future`'s deadline or
/// limit, and gives what `future` ends with. It advances 1 ms less first,
/// and checks that `future` still waits then: after [`TURNS`] turns of the
/// runtime, so that what the advance set off on other tasks, such as a
/// connect's limit, has reached `future`.
pub async fn expire<F: Future + Unpin>(mut future: F, by: Duration) -> F::Output {
    let tick = Duration::from_millis(1);
    tokio::time::advance(by - tick).await;
    for _ in 0..TURNS {
        tokio::task::yield_now().await;
    }
    assert!(
        poll_once(&mut future).await.is_pending(),
        "it ended 1 ms before {by:?}"
    );
    tokio::time::advance(tick).await;
    future.await
}

/// How many times [`expire`] yields before it checks that its future still
/// waits. Each yield lets every task that is ready run once, and a cause
/// takes a task or two to reach the hop, so 10 leaves room.
const TURNS: usize = 10;

/// Polls `future` once, which must wait, and then waits until something
/// wakes it, without polling it again. So a test learns that what `future`
/// waits for has reached it, such as a response a connection's task has
/// read off the wire, and can move the clock on before `future` sees it.
/// Waiting for the wake parks the runtime, so loopback I/O lands, which a
/// few yields can't promise.
pub async fn until_woken<F: Future + Unpin>(future: &mut F) {
    struct Signal(tokio::sync::Notify);

    impl std::task::Wake for Signal {
        fn wake(self: Arc<Self>) {
            self.0.notify_one();
        }
    }

    let signal = Arc::new(Signal(tokio::sync::Notify::new()));
    let waker = std::task::Waker::from(signal.clone());
    let polled = Pin::new(&mut *future).poll(&mut Context::from_waker(&waker));
    assert!(polled.is_pending(), "it ended before it was woken");
    signal.0.notified().await;
}

pub fn response(hop: &HttpHop) -> &HttpResponse {
    match &hop.outcome {
        Ok(response) => response,
        Err(failure) => panic!("the hop should succeed, but failed with {failure}"),
    }
}

pub fn failure(hop: &HttpHop) -> (FailureKind, FailureStage) {
    match &hop.outcome {
        Ok(response) => panic!("the hop should fail, but got {response:?}"),
        Err(failure) => (failure.kind, failure.stage),
    }
}

/// Every value of the response header `name`, in order.
pub fn header_values<'a>(response: &'a HttpResponse, name: &str) -> Vec<&'a [u8]> {
    response
        .headers
        .iter()
        .filter(|(n, _)| n == name)
        .map(|(_, value)| value.as_slice())
        .collect()
}

/// What the echo handler saw.
pub struct Echo {
    pub method: String,
    /// The path with its query.
    pub target: String,
    /// Every header in arrival order, names in lowercase.
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Echo {
    pub fn of(hop: &HttpHop) -> Self {
        Self::of_response(response(hop))
    }

    pub fn of_response(response: &HttpResponse) -> Self {
        let bytes = &response.body;
        let blank = bytes
            .windows(2)
            .position(|pair| pair == b"\n\n")
            .expect("an echo has a blank line after its head");
        let head = std::str::from_utf8(&bytes[..blank]).expect("the echoed head is UTF-8");
        let mut lines = head.split('\n');
        let method = lines.next().unwrap().to_owned();
        let target = lines.next().unwrap().to_owned();
        let headers = lines
            .map(|line| {
                let (name, value) = line.split_once(": ").expect("a header line");
                (name.to_owned(), value.to_owned())
            })
            .collect();
        Self {
            method,
            target,
            headers,
            body: bytes[blank + 2..].to_vec(),
        }
    }

    /// Every value of the header `name`, in arrival order.
    pub fn values(&self, name: &str) -> Vec<&str> {
        self.headers
            .iter()
            .filter(|(n, _)| n == name)
            .map(|(_, value)| value.as_str())
            .collect()
    }
}

// ---- Certificates ----

/// A certificate authority made for one test.
pub struct TestCa(CertifiedIssuer<'static, KeyPair>);

/// A leaf certificate and its key.
pub struct Leaf {
    cert: CertificateDer<'static>,
    key: PrivateKeyDer<'static>,
}

impl TestCa {
    pub fn generate() -> Self {
        let mut params = CertificateParams::default();
        params
            .distinguished_name
            .push(DnType::CommonName, "vush test ca");
        params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        params.key_usages = vec![
            KeyUsagePurpose::KeyCertSign,
            KeyUsagePurpose::DigitalSignature,
        ];
        Self(CertifiedIssuer::self_signed(params, KeyPair::generate().unwrap()).unwrap())
    }

    /// A root store that holds only this CA.
    pub fn roots(&self) -> RootCertStore {
        let mut roots = RootCertStore::empty();
        roots.add(self.0.der().clone()).unwrap();
        roots
    }

    /// This CA's certificate in PEM.
    pub fn pem(&self) -> String {
        self.0.pem()
    }

    /// A leaf for the IP address `ip`, so no name is ever resolved.
    pub fn leaf_for_ip(&self, ip: IpAddr) -> Leaf {
        self.leaf(SanType::IpAddress(ip))
    }

    /// A leaf for the DNS name `name` only.
    pub fn leaf_for_name(&self, name: &str) -> Leaf {
        self.leaf(SanType::DnsName(name.try_into().unwrap()))
    }

    fn leaf(&self, san: SanType) -> Leaf {
        let mut params = CertificateParams::default();
        params
            .distinguished_name
            .push(DnType::CommonName, "vush test leaf");
        params.subject_alt_names = vec![san];
        let key = KeyPair::generate().unwrap();
        let cert = params.signed_by(&key, &self.0).unwrap();
        Leaf {
            cert: cert.der().clone(),
            key: PrivatePkcs8KeyDer::from(key.serialize_der()).into(),
        }
    }
}

// ---- Files ----

/// A directory of its own under the system's temp dir, named from the
/// process ID and a counter, and removed on drop.
pub struct TempDir(PathBuf);

impl TempDir {
    pub fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let name = format!("vush-http-test-{}-{n}", std::process::id());
        let path = std::env::temp_dir().join(name);
        // A directory left by a process that had the same ID.
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir(&path).unwrap();
        Self(path)
    }

    pub fn path(&self) -> &Path {
        &self.0
    }

    /// Writes `contents` to the file `name` in this directory, and gives its
    /// path.
    pub fn write(&self, name: &str, contents: &[u8]) -> PathBuf {
        let path = self.0.join(name);
        std::fs::write(&path, contents).unwrap();
        path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

// ---- Closed loads ----

/// An iteration's user and number, and how it ended.
pub type Ending = (u32, u64, IterationEnd);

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
pub async fn run(yaml: &str) -> Vec<Ending> {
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
pub fn all_completed(users: u32, iterations: u64) -> Vec<Ending> {
    (1..=users)
        .flat_map(|user| {
            (0..iterations).map(move |iteration| (user, iteration, IterationEnd::Completed))
        })
        .collect()
}

// ---- HTTP servers ----

pub async fn bind() -> TcpListener {
    TcpListener::bind((LOCALHOST, 0)).await.unwrap()
}

pub fn boxed<H, F>(handler: H) -> Handler
where
    H: Fn(Request<Incoming>) -> F + Send + Sync + 'static,
    F: Future<Output = Reply> + Send + 'static,
{
    Arc::new(move |request| Box::pin(handler(request)) as ReplyFuture)
}

/// Serves HTTP/1.1 only, in plaintext.
pub async fn spawn_h1<H, F>(handler: H) -> SocketAddr
where
    H: Fn(Request<Incoming>) -> F + Send + Sync + 'static,
    F: Future<Output = Reply> + Send + 'static,
{
    let handler = boxed(handler);
    let listener = bind().await;
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((tcp, _)) = listener.accept().await {
            let handler = handler.clone();
            tokio::spawn(async move {
                let service = service_fn(move |request| {
                    let reply = handler(request);
                    async move { Ok::<_, Infallible>(reply.await) }
                });
                let _ = hyper::server::conn::http1::Builder::new()
                    .serve_connection(TokioIo::new(tcp), service)
                    .await;
            });
        }
    });
    addr
}

/// Serves HTTP/1.1, or HTTP/2 when the client opens with its preface.
pub async fn serve_auto<I>(io: I, handler: Handler)
where
    I: hyper::rt::Read + hyper::rt::Write + Unpin + Send + 'static,
{
    let service = service_fn(move |request| {
        let reply = handler(request);
        async move { Ok::<_, Infallible>(reply.await) }
    });
    let _ = hyper_util::server::conn::auto::Builder::new(TokioExecutor::new())
        .serve_connection(io, service)
        .await;
}

/// Serves plaintext HTTP/1.1 and HTTP/2 with prior knowledge (h2c).
pub async fn spawn_auto<H, F>(handler: H) -> SocketAddr
where
    H: Fn(Request<Incoming>) -> F + Send + Sync + 'static,
    F: Future<Output = Reply> + Send + 'static,
{
    let handler = boxed(handler);
    let listener = bind().await;
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((tcp, _)) = listener.accept().await {
            tokio::spawn(serve_auto(TokioIo::new(tcp), handler.clone()));
        }
    });
    addr
}

/// One request that [`spawn_peer_log`]'s server got.
#[derive(Clone)]
pub struct Seen {
    pub path: String,
    /// The `vu=` query value.
    pub vu: String,
    /// The connection's client address.
    pub peer: SocketAddr,
    /// The `Cookie` header, or empty.
    pub cookie: String,
}

/// Shows how many cookies the request sent, never their names or values,
/// so a failed assertion that prints the log shows no cookie.
impl fmt::Debug for Seen {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Seen")
            .field("path", &self.path)
            .field("vu", &self.vu)
            .field("peer", &self.peer)
            .field("cookies", &self.cookie.split_terminator("; ").count())
            .finish()
    }
}

/// A server that logs each request's connection. See [`spawn_peer_log`].
pub struct PeerLog {
    pub addr: SocketAddr,
    seen: Arc<Mutex<Vec<Seen>>>,
}

impl PeerLog {
    /// The requests so far, in arrival order.
    pub fn seen(&self) -> Vec<Seen> {
        self.seen.lock().unwrap().clone()
    }
}

/// Serves like [`spawn_auto`], and logs each request with its connection.
/// `/set` answers with the cookie `seen=1` and the body `{"token":"t"}`,
/// `/login?vu=N` with the user's own cookie `user=N` and body
/// `{"token":"t-N"}`, `/fill` with the ten cookies `c0=1` to `c9=1`, and any
/// other path with an empty `200`.
pub async fn spawn_peer_log() -> PeerLog {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let log = seen.clone();
    let listener = bind().await;
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((tcp, peer)) = listener.accept().await {
            let log = log.clone();
            let handler = boxed(move |request| {
                let seen = Seen::of(&request, peer);
                let reply = logged_reply(&seen.path, &seen.vu);
                log.lock().unwrap().push(seen);
                async move { reply }
            });
            tokio::spawn(serve_auto(TokioIo::new(tcp), handler));
        }
    });
    PeerLog { addr, seen }
}

impl Seen {
    fn of(request: &Request<Incoming>, peer: SocketAddr) -> Self {
        let vu = request
            .uri()
            .query()
            .and_then(|query| query.strip_prefix("vu="))
            .unwrap_or_default();
        let cookie = request
            .headers()
            .get("cookie")
            .map(|value| value.to_str().unwrap())
            .unwrap_or_default();
        Self {
            path: request.uri().path().to_owned(),
            vu: vu.to_owned(),
            peer,
            cookie: cookie.to_owned(),
        }
    }
}

/// What [`spawn_peer_log`]'s server answers for `path`, asked by user `vu`.
fn logged_reply(path: &str, vu: &str) -> Reply {
    match path {
        "/set" => reply(200, &[("set-cookie", "seen=1")], r#"{"token":"t"}"#),
        "/login" => {
            let cookie = format!("user={vu}");
            let body = format!(r#"{{"token":"t-{vu}"}}"#);
            reply(200, &[("set-cookie", cookie.as_str())], body)
        }
        "/fill" => {
            let cookies: Vec<String> = (0..10).map(|n| format!("c{n}=1")).collect();
            let headers: Vec<_> = cookies.iter().map(|c| ("set-cookie", c.as_str())).collect();
            reply(200, &headers, "")
        }
        _ => reply(200, &[], ""),
    }
}

/// Serves over TLS with `leaf`, choosing from `alpn` the way rustls does.
///
/// With `max_handshakes: Some(n)`, only the first `n` connections get a
/// handshake. Later ones are held open and never answered, so a client that
/// opens one can only get a response on a connection it already has.
pub async fn spawn_tls<H, F>(
    handler: H,
    alpn: &[&[u8]],
    max_handshakes: Option<usize>,
    leaf: Leaf,
) -> SocketAddr
where
    H: Fn(Request<Incoming>) -> F + Send + Sync + 'static,
    F: Future<Output = Reply> + Send + 'static,
{
    spawn_counted_tls(handler, alpn, max_handshakes, leaf, Arc::default()).await
}

/// An acceptor serving `leaf`, choosing from `alpn` the way rustls does.
fn tls_acceptor(leaf: Leaf, alpn: &[&[u8]]) -> TlsAcceptor {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut config = rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(vec![leaf.cert], leaf.key)
        .unwrap();
    config.alpn_protocols = alpn.iter().map(|name| name.to_vec()).collect();
    TlsAcceptor::from(Arc::new(config))
}

/// Like [`spawn_tls`], and adds each accepted connection to `accepted`.
pub async fn spawn_counted_tls<H, F>(
    handler: H,
    alpn: &[&[u8]],
    max_handshakes: Option<usize>,
    leaf: Leaf,
    accepted: Arc<AtomicUsize>,
) -> SocketAddr
where
    H: Fn(Request<Incoming>) -> F + Send + Sync + 'static,
    F: Future<Output = Reply> + Send + 'static,
{
    let handler = boxed(handler);
    let acceptor = tls_acceptor(leaf, alpn);
    let listener = bind().await;
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((tcp, _)) = listener.accept().await {
            let accepted = accepted.fetch_add(1, Ordering::SeqCst) + 1;
            if max_handshakes.is_some_and(|max| accepted > max) {
                tokio::spawn(hold(tcp));
                continue;
            }
            let acceptor = acceptor.clone();
            let handler = handler.clone();
            tokio::spawn(async move {
                if let Ok(tls) = acceptor.accept(tcp).await {
                    serve_auto(TokioIo::new(tls), handler).await;
                }
            });
        }
    });
    addr
}

/// Serves HTTP/1.1 over TLS and answers only `handshakes` handshakes, so a
/// test can count on its connections being the only ones.
pub async fn spawn_gated_h1<H, F>(handler: H, ca: &TestCa, handshakes: usize) -> SocketAddr
where
    H: Fn(Request<Incoming>) -> F + Send + Sync + 'static,
    F: Future<Output = Reply> + Send + 'static,
{
    spawn_tls(
        handler,
        &[b"http/1.1"],
        Some(handshakes),
        ca.leaf_for_ip(LOCALHOST),
    )
    .await
}

/// A plaintext HTTP/1.1 server that counts the requests that reach its
/// handler, by path. `/moved` answers `302` with `location: /target`,
/// `/busy` answers `503`, and any other path answers `200`.
pub struct CountingServer {
    pub addr: SocketAddr,
    hits: Arc<Mutex<HashMap<String, usize>>>,
}

impl CountingServer {
    pub async fn spawn() -> Self {
        let hits = Arc::new(Mutex::new(HashMap::new()));
        let seen = hits.clone();
        let addr = spawn_h1(move |request: Request<Incoming>| {
            let path = request.uri().path().to_owned();
            *seen.lock().unwrap().entry(path.clone()).or_default() += 1;
            async move {
                match path.as_str() {
                    "/moved" => reply(302, &[("location", "/target")], ""),
                    "/busy" => reply(503, &[], ""),
                    _ => reply(200, &[], ""),
                }
            }
        })
        .await;
        Self { addr, hits }
    }

    /// How many requests for `path` reached the handler.
    pub fn hits(&self, path: &str) -> usize {
        self.hits.lock().unwrap().get(path).copied().unwrap_or(0)
    }
}

// ---- Handlers ----

pub fn full(body: impl Into<Bytes>) -> ReplyBody {
    Full::new(body.into())
        .map_err(|never| match never {})
        .boxed()
}

/// `data` as one gzip member.
pub fn gzip(data: &[u8]) -> Vec<u8> {
    let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    encoder.write_all(data).unwrap();
    encoder.finish().unwrap()
}

pub fn reply(status: u16, headers: &[(&str, &str)], body: impl Into<Bytes>) -> Reply {
    let mut response = Response::new(full(body));
    *response.status_mut() = StatusCode::from_u16(status).unwrap();
    for (name, value) in headers {
        response.headers_mut().append(
            HeaderName::from_bytes(name.as_bytes()).unwrap(),
            HeaderValue::from_str(value).unwrap(),
        );
    }
    response
}

/// Answers `200` with what arrived, one item per line: the method, the path
/// with its query, each header as `name: value` in arrival order, then a
/// blank line and the body. [`Echo::of`] reads it back.
pub fn echo(request: Request<Incoming>) -> ReplyFuture {
    Box::pin(async move {
        let (parts, body) = request.into_parts();
        let body = body.collect().await.unwrap().to_bytes();
        let mut out = Vec::new();
        out.extend_from_slice(parts.method.as_str().as_bytes());
        out.push(b'\n');
        let target = parts
            .uri
            .path_and_query()
            .map_or("/", |target| target.as_str());
        out.extend_from_slice(target.as_bytes());
        out.push(b'\n');
        for (name, value) in &parts.headers {
            out.extend_from_slice(name.as_str().as_bytes());
            out.extend_from_slice(b": ");
            out.extend_from_slice(value.as_bytes());
            out.push(b'\n');
        }
        out.push(b'\n');
        out.extend_from_slice(&body);
        reply(200, &[], out)
    })
}

/// Answers `200` with what arrived, one item per line: the version as
/// `{:?}` prints it, the method, the URI as the server sees it, each header
/// as `name: value` in arrival order, then a blank line and the body.
/// [`Wire::of`] reads it back.
pub fn wire(request: Request<Incoming>) -> ReplyFuture {
    Box::pin(async move {
        let (parts, body) = request.into_parts();
        let body = body.collect().await.unwrap().to_bytes();
        let mut out = Vec::new();
        out.extend_from_slice(format!("{:?}\n", parts.version).as_bytes());
        out.extend_from_slice(parts.method.as_str().as_bytes());
        out.push(b'\n');
        out.extend_from_slice(parts.uri.to_string().as_bytes());
        out.push(b'\n');
        for (name, value) in &parts.headers {
            out.extend_from_slice(name.as_str().as_bytes());
            out.extend_from_slice(b": ");
            out.extend_from_slice(value.as_bytes());
            out.push(b'\n');
        }
        out.push(b'\n');
        out.extend_from_slice(&body);
        reply(200, &[], out)
    })
}

/// What the wire handler saw, with every `127.0.0.1:{port}` in the URI and
/// the headers written as `127.0.0.1:PORT`.
#[derive(Debug, PartialEq, Eq)]
pub struct Wire {
    pub version: String,
    pub method: String,
    pub uri: String,
    /// Each header as `name: value`, in arrival order.
    pub headers: Vec<String>,
    pub body: Vec<u8>,
}

impl Wire {
    pub fn of(hop: &HttpHop) -> Self {
        let bytes = &response(hop).body;
        let blank = bytes
            .windows(2)
            .position(|pair| pair == b"\n\n")
            .expect("a wire report has a blank line after its head");
        let head = std::str::from_utf8(&bytes[..blank]).expect("the reported head is UTF-8");
        let mut lines = head.split('\n');
        let version = lines.next().unwrap().to_owned();
        let method = lines.next().unwrap().to_owned();
        let uri = mask_port(lines.next().unwrap());
        let headers = lines.map(mask_port).collect();
        Self {
            version,
            method,
            uri,
            headers,
            body: bytes[blank + 2..].to_vec(),
        }
    }
}

/// Writes each `127.0.0.1:{digits}` in `text` as `127.0.0.1:PORT`.
fn mask_port(text: &str) -> String {
    const HOST: &str = "127.0.0.1:";
    let mut out = String::new();
    let mut rest = text;
    while let Some(at) = rest.find(HOST) {
        let after = &rest[at + HOST.len()..];
        let digits = after.bytes().take_while(u8::is_ascii_digit).count();
        out.push_str(&rest[..at + HOST.len()]);
        out.push_str("PORT");
        rest = &after[digits..];
    }
    out.push_str(rest);
    out
}

/// Answers each path in `routes` with its status and `Location`, after
/// reading the request body, and echoes every other path.
pub fn redirecting(
    routes: &[(&str, u16, &str)],
) -> impl Fn(Request<Incoming>) -> ReplyFuture + Send + Sync + 'static {
    let routes: Vec<(String, u16, String)> = routes
        .iter()
        .map(|(path, status, location)| ((*path).to_owned(), *status, (*location).to_owned()))
        .collect();
    move |request| {
        let route = routes
            .iter()
            .find(|(path, _, _)| path == request.uri().path())
            .cloned();
        match route {
            None => echo(request),
            Some((_, status, location)) => Box::pin(async move {
                let _ = request.into_body().collect().await;
                reply(status, &[("location", &location)], "")
            }),
        }
    }
}

/// Holds each request until two have arrived, then echoes it. Two hops
/// can both be answered only if the client has them in flight together.
pub fn after_two_arrivals() -> impl Fn(Request<Incoming>) -> ReplyFuture + Send + Sync + 'static {
    after_arrivals(2)
}

/// Holds each request until `n` have arrived, then echoes it. `n` hops can
/// all be answered only if the client has them in flight together.
pub fn after_arrivals(
    n: usize,
) -> impl Fn(Request<Incoming>) -> ReplyFuture + Send + Sync + 'static {
    let barrier = Arc::new(Barrier::new(n));
    move |request| {
        let barrier = barrier.clone();
        Box::pin(async move {
            barrier.wait().await;
            echo(request).await
        }) as ReplyFuture
    }
}

/// A body of `left` bytes sent in chunks, with no length known up front.
struct Chunks {
    left: usize,
}

impl hyper::body::Body for Chunks {
    type Data = Bytes;
    type Error = BoxError;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        _: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, BoxError>>> {
        if self.left == 0 {
            return Poll::Ready(None);
        }
        let size = self.left.min(64 * 1024);
        self.left -= size;
        Poll::Ready(Some(Ok(Frame::data(Bytes::from(vec![b'x'; size])))))
    }

    fn is_end_stream(&self) -> bool {
        self.left == 0
    }
}

/// Answers `/fixed/{n}` with `n` bytes and a `content-length`, and
/// `/chunked/{n}` with `n` bytes in chunks. Both carry `x-size: {n}`.
pub fn sized(request: Request<Incoming>) -> ReplyFuture {
    let path = request.uri().path().to_owned();
    Box::pin(async move {
        let (kind, size) = path
            .trim_start_matches('/')
            .split_once('/')
            .expect("/fixed/{n} or /chunked/{n}");
        let size: usize = size.parse().unwrap();
        let body = match kind {
            "fixed" => full(vec![b'x'; size]),
            _ => Chunks { left: size }.boxed(),
        };
        let mut response = Response::new(body);
        response.headers_mut().insert("x-size", size.into());
        response
    })
}

// ---- Raw TCP servers ----

/// Runs `behavior` on every connection it accepts.
pub async fn spawn_raw(behavior: fn(TcpStream) -> BoxFuture) -> SocketAddr {
    let listener = bind().await;
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((tcp, _)) = listener.accept().await {
            tokio::spawn(behavior(tcp));
        }
    });
    addr
}

/// A port on 127.0.0.1 that refuses every connection. It is the port a
/// listener bound, and the guard keeps a connected pair on it open while it
/// lives. The listener is dropped, so nothing listens and a connect gets a
/// reset. The pair also keeps other tests from binding the port. A socket
/// that is only bound won't do: Linux refuses a connect to it, but macOS
/// drops it unanswered. The port is one `bind` made, so on Linux no connect
/// can take it as its source port and reach itself.
pub struct RefusedPort {
    _client: std::net::TcpStream,
    _server: std::net::TcpStream,
    pub addr: SocketAddr,
}

pub fn refused_port() -> RefusedPort {
    let listener = std::net::TcpListener::bind((LOCALHOST, 0)).unwrap();
    let client = std::net::TcpStream::connect(listener.local_addr().unwrap()).unwrap();
    let (server, _) = listener.accept().unwrap();
    let addr = server.local_addr().unwrap();
    RefusedPort {
        _client: client,
        _server: server,
        addr,
    }
}

/// A listener that never answers. A test can take each connection as it
/// arrives, or count the connections that reached it.
pub struct CountingListener {
    listener: TcpListener,
    pub addr: SocketAddr,
}

impl CountingListener {
    pub async fn bind() -> Self {
        let listener = bind().await;
        let addr = listener.local_addr().unwrap();
        Self { listener, addr }
    }

    /// Waits for the next connection and hands it over, so the test knows it
    /// arrived and can hold it open. On a running clock it panics after
    /// [`TIMEOUT`], so a connection that never comes fails the test instead
    /// of hanging it. On a frozen one, the watchdog does (see [`Frozen`]).
    pub async fn arrival(&self) -> TcpStream {
        tokio::time::timeout(TIMEOUT, self.listener.accept())
            .await
            .expect("a connection arrived")
            .unwrap()
            .0
    }

    /// How many connections arrived before this call. It connects a probe,
    /// then accepts until the probe arrives. The kernel queues connections in
    /// the order they were made, so none is missed.
    pub async fn accepted(&self) -> usize {
        let probe = TcpStream::connect(self.addr).await.unwrap();
        let probe = probe.local_addr().unwrap();
        let mut before = 0;
        loop {
            let (_, peer) = self.listener.accept().await.unwrap();
            if peer == probe {
                return before;
            }
            before += 1;
        }
    }
}

/// Answers its first connection `503` with `Connection: close`. It stops
/// listening as soon as that connection is accepted, so every later connect
/// to its address is refused.
pub async fn one_503_then_gone() -> SocketAddr {
    let listener = bind().await;
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let Ok((stream, _)) = listener.accept().await else {
            return;
        };
        drop(listener);
        read_head(&stream).await;
        write_all(
            &stream,
            b"HTTP/1.1 503 Service Unavailable\r\nconnection: close\r\ncontent-length: 0\r\n\r\n",
        )
        .await;
    });
    addr
}

/// Reads into `buf`. 0 means the stream ended or failed.
async fn read_some(stream: &TcpStream, buf: &mut [u8]) -> usize {
    loop {
        if stream.readable().await.is_err() {
            return 0;
        }
        match stream.try_read(buf) {
            Ok(read) => return read,
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
            Err(_) => return 0,
        }
    }
}

/// Reads exactly `len` bytes, or fewer if the stream ends.
async fn read_exact(stream: &TcpStream, len: usize) -> Vec<u8> {
    let mut buf = vec![0; len];
    let mut filled = 0;
    while filled < len {
        let read = read_some(stream, &mut buf[filled..]).await;
        if read == 0 {
            break;
        }
        filled += read;
    }
    buf.truncate(filled);
    buf
}

/// Reads until the end of a request head, or until the stream ends.
async fn read_head(stream: &TcpStream) {
    let mut seen = Vec::new();
    let mut buf = [0; 4096];
    while !seen.windows(4).any(|w| w == b"\r\n\r\n") {
        let read = read_some(stream, &mut buf).await;
        if read == 0 {
            return;
        }
        seen.extend_from_slice(&buf[..read]);
    }
}

/// Writes every byte of `bytes`, or stops quietly if the peer is gone.
pub async fn write_all(stream: &TcpStream, mut bytes: &[u8]) {
    while !bytes.is_empty() {
        if stream.writable().await.is_err() {
            return;
        }
        match stream.try_write(bytes) {
            Ok(written) => bytes = &bytes[written..],
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
            Err(_) => return,
        }
    }
}

/// Reads the request head, writes `response`, then holds the connection
/// open without another byte.
fn answer(stream: TcpStream, response: &'static [u8]) -> BoxFuture {
    Box::pin(async move {
        read_head(&stream).await;
        write_all(&stream, response).await;
        pending::<()>().await;
    })
}

/// A server that reads each request head and then stays silent. See
/// [`spawn_silent_after_head`].
pub struct SilentAfterHead {
    pub addr: SocketAddr,
    heads: mpsc::UnboundedReceiver<()>,
}

impl SilentAfterHead {
    /// Waits until the server has read the next request head whole.
    pub async fn head_read(&mut self) {
        self.heads.recv().await.expect("the server ended");
    }
}

/// Serves each connection it accepts: it reads the request head, tells the
/// test if it read the head whole, and then stays silent.
pub async fn spawn_silent_after_head() -> SilentAfterHead {
    let listener = bind().await;
    let addr = listener.local_addr().unwrap();
    let (heads_tx, heads) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let heads = heads_tx.clone();
            tokio::spawn(async move {
                let (head, _) = read_head_and_start(&stream).await;
                if head.ends_with(b"\r\n\r\n") {
                    let _ = heads.send(());
                }
                pending::<()>().await;
            });
        }
    });
    SilentAfterHead { addr, heads }
}

/// A server that answers only when the test lets it. See
/// [`spawn_answer_on_cue`].
pub struct AnswerOnCue {
    pub addr: SocketAddr,
    head_read: oneshot::Receiver<()>,
    cue: Option<oneshot::Sender<()>>,
}

impl AnswerOnCue {
    /// Waits until the server has read the request head whole.
    pub async fn head_read(&mut self) {
        (&mut self.head_read).await.expect("the server ended");
    }

    /// Lets the server answer, the next time its task runs.
    pub fn answer(&mut self) {
        let cue = self.cue.take().expect("the server answers once");
        let _ = cue.send(());
    }
}

/// Serves one connection: it reads the request head and tells the test,
/// waits for the test's cue, writes a complete `200` with the body `ok`,
/// and holds the connection.
pub async fn spawn_answer_on_cue() -> AnswerOnCue {
    let listener = bind().await;
    let addr = listener.local_addr().unwrap();
    let (head_tx, head_read) = oneshot::channel();
    let (cue, cued) = oneshot::channel();
    tokio::spawn(async move {
        let Ok((stream, _)) = listener.accept().await else {
            return;
        };
        read_head(&stream).await;
        let _ = head_tx.send(());
        if cued.await.is_err() {
            return;
        }
        write_all(&stream, b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\nok").await;
        pending::<()>().await;
    });
    AnswerOnCue {
        addr,
        head_read,
        cue: Some(cue),
    }
}

/// Accepts, then never reads or writes.
pub fn hold(stream: TcpStream) -> BoxFuture {
    Box::pin(async move {
        let _held = stream;
        pending::<()>().await;
    })
}

/// Reads the request head, then closes the connection.
pub fn close_after_head(stream: TcpStream) -> BoxFuture {
    Box::pin(async move {
        read_head(&stream).await;
    })
}

/// Promises 10 body bytes, sends 3, then stays silent.
pub fn stalled_body(stream: TcpStream) -> BoxFuture {
    answer(stream, b"HTTP/1.1 200 OK\r\nContent-Length: 10\r\n\r\nabc")
}

/// Reads the request head, answers `103 Early Hints` and then `200` with
/// the body `ok`, and holds the connection.
pub fn early_hints_then_ok(stream: TcpStream) -> BoxFuture {
    Box::pin(async move {
        read_head(&stream).await;
        write_all(
            &stream,
            b"HTTP/1.1 103 Early Hints\r\nlink: </s.css>\r\n\r\n\
              HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\nok",
        )
        .await;
        pending::<()>().await;
    })
}

/// Answers each request on a connection in turn: a `GET /switch` with
/// `101 Switching Protocols` to `websocket`, which sets the cookie
/// `switched=1`, and any other with `200` and the body `ok`. After a `101`
/// it holds the connection without another byte, as a server now speaking
/// another protocol would.
pub fn switching_protocols(stream: TcpStream) -> BoxFuture {
    Box::pin(switch_or_ok(
        stream,
        b"HTTP/1.1 101 Switching Protocols\r\nconnection: upgrade\r\nupgrade: websocket\r\n\
          set-cookie: switched=1\r\n\r\n",
    ))
}

/// [`switching_protocols`], with a `101` that names no protocol: it has
/// neither `Connection: upgrade` nor `Upgrade`.
pub fn switching_protocols_bare(stream: TcpStream) -> BoxFuture {
    Box::pin(switch_or_ok(
        stream,
        b"HTTP/1.1 101 Switching Protocols\r\nset-cookie: switched=1\r\n\r\n",
    ))
}

/// [`switching_protocols`], answering `GET /switch` with `switch`.
async fn switch_or_ok(stream: TcpStream, switch: &'static [u8]) {
    loop {
        let (head, _) = read_head_and_start(&stream).await;
        if !head.ends_with(b"\r\n\r\n") {
            return;
        }
        if head.starts_with(b"GET /switch ") {
            write_all(&stream, switch).await;
            pending::<()>().await;
        }
        write_all(&stream, b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\nok").await;
    }
}

/// How long [`spawn_slow_reply`]'s server waits before its head.
pub const HEAD_DELAY: Duration = Duration::from_millis(150);
/// How long [`spawn_slow_reply`]'s server waits between the two halves of
/// its body.
pub const BODY_DELAY: Duration = Duration::from_millis(150);

/// A server that answers in parts, with a wait before each. See
/// [`spawn_slow_reply`].
pub struct SlowReply {
    pub addr: SocketAddr,
    waiting: mpsc::UnboundedReceiver<()>,
}

impl SlowReply {
    /// Waits until the server has started its next wait: [`HEAD_DELAY`] once
    /// it has read the request, then [`BODY_DELAY`] once the client has read
    /// the head and `hello`.
    pub async fn waiting(&mut self) {
        self.waiting.recv().await.expect("the server ended");
    }
}

/// Serves one connection over HTTP/2 with prior knowledge, on h2's own
/// server. It reads the request, waits [`HEAD_DELAY`], sends a head
/// promising 10 bytes and `hello`, and pings the client twice, waiting for
/// each answer. h2 writes a pending `PING` before pending stream frames, so
/// the first can go out ahead of the head, but the second goes out after
/// it, and a client answers a `PING` only once it has read every frame
/// before it: the second answer shows the client has the head. Then it
/// waits [`BODY_DELAY`], sends `world`, and holds the connection. Each wait
/// is on tokio's clock, and starts before the server signals it, so on a
/// frozen clock an advance made once the signal came ends it.
pub async fn spawn_slow_reply() -> SlowReply {
    let listener = bind().await;
    let addr = listener.local_addr().unwrap();
    let (waiting_tx, waiting) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        let Ok((tcp, _)) = listener.accept().await else {
            return;
        };
        let Ok(mut connection) = h2::server::handshake(tcp).await else {
            return;
        };
        let mut pings = connection.ping_pong().expect("the connection's pings");
        let Some(Ok((_, mut respond))) = connection.accept().await else {
            return;
        };
        // Drives the connection from here on, which sends the frames below
        // and reads the client's answers.
        tokio::spawn(async move { while connection.accept().await.is_some() {} });
        let head_delay = tokio::time::sleep(HEAD_DELAY);
        let _ = waiting_tx.send(());
        head_delay.await;
        let mut head = Response::new(());
        head.headers_mut()
            .insert("content-length", http::HeaderValue::from_static("10"));
        let Ok(mut body) = respond.send_response(head, false) else {
            return;
        };
        if body.send_data(Bytes::from_static(b"hello"), false).is_err() {
            return;
        }
        for _ in 0..2 {
            if pings.ping(h2::Ping::opaque()).await.is_err() {
                return;
            }
        }
        let body_delay = tokio::time::sleep(BODY_DELAY);
        let _ = waiting_tx.send(());
        body_delay.await;
        let _ = body.send_data(Bytes::from_static(b"world"), true);
        pending::<()>().await;
    });
    SlowReply { addr, waiting }
}

/// How many body bytes a [`BodyStall`] server sends before it stalls: 32
/// MiB, of 64 MiB promised.
pub const STALL_SENT: u64 = 32 << 20;

/// A server whose answers stall halfway through their bodies. See
/// [`spawn_body_stall`].
pub struct BodyStall {
    pub addr: SocketAddr,
    sent: mpsc::UnboundedReceiver<()>,
}

impl BodyStall {
    /// Waits until the server has sent its next answer's [`STALL_SENT`]
    /// bytes. The client has read part of that body by then, and so its
    /// head.
    pub async fn sent(&mut self) {
        self.sent.recv().await.expect("the server ended");
    }
}

/// Serves each connection it accepts: it reads the request head, sends a
/// head promising 64 MiB and then [`STALL_SENT`] bytes of the body, tells
/// the test, and holds the connection. Loopback socket buffers hold far less
/// than 32 MiB, so the server can only have sent it all once the client has
/// read part of the body.
pub async fn spawn_body_stall() -> BodyStall {
    let listener = bind().await;
    let addr = listener.local_addr().unwrap();
    let (sent_tx, sent) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let sent = sent_tx.clone();
            tokio::spawn(async move {
                read_head(&stream).await;
                write_all(
                    &stream,
                    b"HTTP/1.1 200 OK\r\ncontent-length: 67108864\r\n\r\n",
                )
                .await;
                write_all(&stream, &vec![b'x'; STALL_SENT as usize]).await;
                let _ = sent.send(());
                pending::<()>().await;
            });
        }
    });
    BodyStall { addr, sent }
}

/// An `HTTP/1.0` answer with no length and 262144 bytes (256 KiB) in 64
/// writes of 4096, then a close.
pub fn http10_to_close(stream: TcpStream) -> BoxFuture {
    Box::pin(async move {
        read_head(&stream).await;
        write_all(&stream, b"HTTP/1.0 200 OK\r\n\r\n").await;
        for _ in 0..64 {
            write_all(&stream, &[b'x'; 4096]).await;
        }
    })
}

pub fn garbage_status(stream: TcpStream) -> BoxFuture {
    answer(stream, b"HELLO\r\n\r\n")
}

/// Two `Content-Length` headers that disagree, and two body bytes.
pub fn two_content_lengths(stream: TcpStream) -> BoxFuture {
    answer(
        stream,
        b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\ncontent-length: 3\r\n\r\nok",
    )
}

/// A `Content-Length` that isn't a number.
pub fn bad_content_length(stream: TcpStream) -> BoxFuture {
    answer(stream, b"HTTP/1.1 200 OK\r\ncontent-length: ten\r\n\r\n")
}

/// Promises 10 body bytes, sends 3, then closes.
pub fn short_body_then_close(stream: TcpStream) -> BoxFuture {
    Box::pin(async move {
        read_head(&stream).await;
        write_all(&stream, b"HTTP/1.1 200 OK\r\ncontent-length: 10\r\n\r\nabc").await;
    })
}

/// Both `Transfer-Encoding: chunked` and a `Content-Length`. The body is
/// `ok` in one chunk.
pub fn both_framings(stream: TcpStream) -> BoxFuture {
    answer(
        stream,
        b"HTTP/1.1 200 OK\r\ntransfer-encoding: chunked\r\ncontent-length: 5\r\n\r\n2\r\nok\r\n0\r\n\r\n",
    )
}

/// Answers whatever arrives, which is a TLS hello and no request head, with
/// a plain HTTP `400`, then closes.
pub fn http_reply_to_tls(stream: TcpStream) -> BoxFuture {
    Box::pin(async move {
        let mut buf = [0; 4096];
        read_some(&stream, &mut buf).await;
        write_all(
            &stream,
            b"HTTP/1.1 400 Bad Request\r\ncontent-length: 0\r\n\r\n",
        )
        .await;
    })
}

/// A chunked body whose second chunk has a size line that isn't hex.
pub fn malformed_chunk(stream: TcpStream) -> BoxFuture {
    answer(
        stream,
        b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nabc\r\nzz\r\n",
    )
}

/// Two `set-cookie` headers and a value that isn't UTF-8.
pub fn raw_headers(stream: TcpStream) -> BoxFuture {
    answer(
        stream,
        b"HTTP/1.1 200 OK\r\nset-cookie: a=1\r\nset-cookie: b=2\r\nx-raw: \xff\xfe\r\ncontent-length: 0\r\n\r\n",
    )
}

/// A `200` whose head has exactly `count` header lines, `content-length: 0`
/// among them, then holds the connection open.
fn head_with_headers(stream: TcpStream, count: usize) -> BoxFuture {
    Box::pin(async move {
        read_head(&stream).await;
        let mut head = String::from("HTTP/1.1 200 OK\r\n");
        for n in 0..count - 1 {
            head.push_str(&format!("x-{n}: v\r\n"));
        }
        head.push_str("content-length: 0\r\n\r\n");
        write_all(&stream, head.as_bytes()).await;
        pending::<()>().await;
    })
}

/// The HTTP/1.1 head buffer `vush-http` gives hyper: 417,792 bytes, which
/// is 408 KiB.
pub const HEAD_BUFFER_BYTES: usize = 417_792;

/// A `200` head of exactly `len` bytes, counting its status line, its
/// headers and the empty line that ends it. Its `x-big` header is padded to
/// make up the length, and `content-length: 0` follows it.
pub fn head_of_len(len: usize) -> Vec<u8> {
    let start = b"HTTP/1.1 200 OK\r\nx-big: ";
    let end = b"\r\ncontent-length: 0\r\n\r\n";
    let mut head = start.to_vec();
    head.resize(len - end.len(), b'a');
    head.extend_from_slice(end);
    head
}

/// Writes a head of exactly `len` bytes, then holds the connection open.
fn head_of(stream: TcpStream, len: usize) -> BoxFuture {
    Box::pin(async move {
        read_head(&stream).await;
        write_all(&stream, &head_of_len(len)).await;
        pending::<()>().await;
    })
}

/// A head that fills the head buffer exactly.
pub fn head_of_the_buffer(stream: TcpStream) -> BoxFuture {
    head_of(stream, HEAD_BUFFER_BYTES)
}

/// A head of 1 MB, far over the head buffer.
pub fn head_of_1_mb(stream: TcpStream) -> BoxFuture {
    head_of(stream, 1_000_000)
}

/// A `200` with exactly 100 header lines, hyper's default limit.
pub fn hundred_headers(stream: TcpStream) -> BoxFuture {
    head_with_headers(stream, 100)
}

/// A `200` with 101 header lines, one past hyper's default limit.
pub fn hundred_and_one_headers(stream: TcpStream) -> BoxFuture {
    head_with_headers(stream, 101)
}

/// Sets a cookie, promises 10 body bytes, sends 3, then closes.
pub fn cookie_then_cut_body(stream: TcpStream) -> BoxFuture {
    Box::pin(async move {
        read_head(&stream).await;
        write_all(
            &stream,
            b"HTTP/1.1 200 OK\r\nset-cookie: late=1\r\ncontent-length: 10\r\n\r\nabc",
        )
        .await;
    })
}

/// A `set-cookie` value that isn't UTF-8.
pub fn raw_cookie(stream: TcpStream) -> BoxFuture {
    answer(
        stream,
        b"HTTP/1.1 200 OK\r\nset-cookie: raw=\xff\xfe\r\ncontent-length: 0\r\n\r\n",
    )
}

/// A head with `content-length: 100` and no body, as a `HEAD` gets.
pub fn head_with_length(stream: TcpStream) -> BoxFuture {
    answer(stream, b"HTTP/1.1 200 OK\r\ncontent-length: 100\r\n\r\n")
}

pub fn no_content(stream: TcpStream) -> BoxFuture {
    answer(stream, b"HTTP/1.1 204 No Content\r\n\r\n")
}

/// The `RST_STREAM` error code `NO_ERROR`.
const NO_ERROR: u8 = 0x0;
/// The `RST_STREAM` error code `INTERNAL_ERROR`.
const INTERNAL_ERROR: u8 = 0x2;

/// Speaks just enough HTTP/2 (prior knowledge) to answer stream 1 with a
/// head and one `DATA` frame, then reset the stream with `INTERNAL_ERROR`.
///
/// The frames are written in order on the socket. A hyper server can't
/// promise that: h2 drops a stream's queued frames when the stream is reset,
/// so its head could be lost and the reset land before it.
pub fn h2_reset_after_one_frame(stream: TcpStream) -> BoxFuture {
    Box::pin(reset_after_one_frame(stream, INTERNAL_ERROR))
}

/// Like [`h2_reset_after_one_frame`], but the reset says `NO_ERROR`. The
/// body never ended, so the reset cuts it short all the same.
pub fn h2_no_error_reset_after_one_frame(stream: TcpStream) -> BoxFuture {
    Box::pin(reset_after_one_frame(stream, NO_ERROR))
}

/// [`h2_reset_after_one_frame`], resetting with the error code `reason`.
async fn reset_after_one_frame(stream: TcpStream, reason: u8) {
    if !settings_to_request_headers(&stream).await {
        return;
    }
    #[rustfmt::skip]
    let frames: &[u8] = &[
        // SETTINGS with ACK, for the client's
        0, 0, 0, 0x4, 0x1, 0, 0, 0, 0,
        // HEADERS on stream 1 with END_HEADERS: `:status: 200` (HPACK index 8)
        0, 0, 1, 0x1, 0x4, 0, 0, 0, 1, 0x88,
        // DATA on stream 1: "first"
        0, 0, 5, 0x0, 0x0, 0, 0, 0, 1, b'f', b'i', b'r', b's', b't',
        // RST_STREAM on stream 1: `reason`
        0, 0, 4, 0x3, 0x0, 0, 0, 0, 1, 0, 0, 0, reason,
    ];
    write_all(&stream, frames).await;
    pending::<()>().await;
}

/// Speaks just enough HTTP/2 (prior knowledge) to answer stream 1 before
/// reading the request body, as RFC 9113 §8.1 allows: once the request's
/// `HEADERS` arrive, it sends a head, a `DATA` frame `hello` that ends the
/// stream, and then a reset with `NO_ERROR`. Its `SETTINGS` are empty and it
/// sends no `WINDOW_UPDATE`, so a body larger than the initial window,
/// 65,535 bytes, is still uploading, blocked on flow control. It then reads
/// whatever the client sends until the client closes, so no write of the
/// client's waits on it.
///
/// The frames are written in order on the socket, as
/// [`h2_reset_after_one_frame`] says.
pub fn h2_answer_then_no_error_reset(stream: TcpStream) -> BoxFuture {
    Box::pin(async move {
        if !settings_to_request_headers(&stream).await {
            return;
        }
        #[rustfmt::skip]
        let frames: &[u8] = &[
            // SETTINGS with ACK, for the client's
            0, 0, 0, 0x4, 0x1, 0, 0, 0, 0,
            // HEADERS on stream 1 with END_HEADERS: `:status: 200` (HPACK index 8)
            0, 0, 1, 0x1, 0x4, 0, 0, 0, 1, 0x88,
            // DATA on stream 1 with END_STREAM: "hello"
            0, 0, 5, 0x0, 0x1, 0, 0, 0, 1, b'h', b'e', b'l', b'l', b'o',
            // RST_STREAM on stream 1: NO_ERROR
            0, 0, 4, 0x3, 0x0, 0, 0, 0, 1, 0, 0, 0, NO_ERROR,
        ];
        write_all(&stream, frames).await;
        let mut buf = vec![0; 64 * 1024];
        while read_some(&stream, &mut buf).await > 0 {}
    })
}

/// Reads the client's preface, sends the server's first `SETTINGS`, empty,
/// and then reads the client's frames up to the request's `HEADERS`, which
/// the client sends only once those `SETTINGS` have arrived. Gives `false`
/// if the client ended first.
async fn settings_to_request_headers(stream: &TcpStream) -> bool {
    read_exact(stream, 24).await;
    // SETTINGS, empty
    write_all(stream, &[0, 0, 0, 0x4, 0x0, 0, 0, 0, 0]).await;
    loop {
        let header = read_exact(stream, 9).await;
        if header.len() < 9 {
            return false;
        }
        let len = u32::from_be_bytes([0, header[0], header[1], header[2]]);
        read_exact(stream, len as usize).await;
        if header[3] == 0x1 {
            return true;
        }
    }
}

/// Sends `SETTINGS` and reads like [`h2_reset_after_one_frame`] up to the
/// request's `HEADERS`, then answers with a `SETTINGS` ACK and a `GOAWAY`
/// for last stream 0 with `NO_ERROR`. The request is never answered.
pub fn h2_goaway_before_response(stream: TcpStream) -> BoxFuture {
    Box::pin(async move {
        if !settings_to_request_headers(&stream).await {
            return;
        }
        #[rustfmt::skip]
        let frames: &[u8] = &[
            // SETTINGS with ACK, for the client's
            0, 0, 0, 0x4, 0x1, 0, 0, 0, 0,
            // GOAWAY: last stream 0, NO_ERROR
            0, 0, 8, 0x7, 0x0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
        ];
        write_all(&stream, frames).await;
        pending::<()>().await;
    })
}

/// Sends `SETTINGS` and reads like [`h2_reset_after_one_frame`] up to the
/// request's `HEADERS`, then sends a `SETTINGS` ACK and a `DATA` frame on
/// stream 0, which HTTP/2 forbids.
pub fn h2_data_on_stream_zero(stream: TcpStream) -> BoxFuture {
    Box::pin(async move {
        if !settings_to_request_headers(&stream).await {
            return;
        }
        #[rustfmt::skip]
        let frames: &[u8] = &[
            // SETTINGS with ACK, for the client's
            0, 0, 0, 0x4, 0x1, 0, 0, 0, 0,
            // DATA on stream 0: "x"
            0, 0, 1, 0x0, 0x0, 0, 0, 0, 0, b'x',
        ];
        write_all(&stream, frames).await;
        pending::<()>().await;
    })
}

/// Sends `SETTINGS` and reads like [`h2_reset_after_one_frame`] up to the
/// request's `HEADERS`, then writes `frames`, in order on the socket, and
/// holds the connection.
async fn answer_h2(stream: TcpStream, frames: impl AsRef<[u8]>) {
    if !settings_to_request_headers(&stream).await {
        return;
    }
    write_all(&stream, frames.as_ref()).await;
    pending::<()>().await;
}

/// A server that records how long each request's header block is. See
/// [`spawn_h2_header_blocks`].
pub struct HeaderBlocks {
    pub addr: SocketAddr,
    lengths: mpsc::UnboundedReceiver<usize>,
}

impl HeaderBlocks {
    /// The payload length of the next request `HEADERS` frame, in arrival
    /// order over every connection.
    pub async fn next(&mut self) -> usize {
        self.lengths.recv().await.expect("the server ended")
    }
}

/// Speaks just enough HTTP/2 (prior knowledge) to record the payload length
/// of each request's `HEADERS` frame, on every connection it accepts, and
/// to answer each stream `:status 200`, which ends it. It sends empty
/// `SETTINGS` first and acknowledges the client's. h2 sends a request's
/// header block whole in one `HEADERS` frame, with no padding or priority,
/// while the block fits a frame, so the length is the block's.
pub async fn spawn_h2_header_blocks() -> HeaderBlocks {
    let listener = bind().await;
    let addr = listener.local_addr().unwrap();
    let (tx, lengths) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        while let Ok((tcp, _)) = listener.accept().await {
            tokio::spawn(record_header_blocks(tcp, tx.clone()));
        }
    });
    HeaderBlocks { addr, lengths }
}

/// One connection of [`spawn_h2_header_blocks`]'s.
async fn record_header_blocks(stream: TcpStream, lengths: mpsc::UnboundedSender<usize>) {
    if read_exact(&stream, 24).await.len() < 24 {
        return;
    }
    // SETTINGS, empty
    write_all(&stream, &[0, 0, 0, SETTINGS, 0, 0, 0, 0, 0]).await;
    loop {
        let header = read_exact(&stream, 9).await;
        if header.len() < 9 {
            return;
        }
        let len = u32::from_be_bytes([0, header[0], header[1], header[2]]) as usize;
        if read_exact(&stream, len).await.len() < len {
            return;
        }
        let id = u32::from_be_bytes([header[5], header[6], header[7], header[8]]) & !(1 << 31);
        match header[3] {
            SETTINGS if header[4] & ACK == 0 => write_all(&stream, &SETTINGS_ACK).await,
            HEADERS => {
                let _ = lengths.send(len);
                // HEADERS with END_STREAM and END_HEADERS: `:status: 200`
                // (HPACK index 8).
                let [a, b, c, d] = id.to_be_bytes();
                write_all(&stream, &[0, 0, 1, HEADERS, 0x5, a, b, c, d, 0x88]).await;
            }
            _ => {}
        }
    }
}

/// Answers over HTTP/2 (prior knowledge) `204` with no `content-length`,
/// then a `DATA` frame `hello` that ends the stream.
pub fn h2_204_with_data(stream: TcpStream) -> BoxFuture {
    #[rustfmt::skip]
    const FRAMES: &[u8] = &[
        // SETTINGS with ACK, for the client's
        0, 0, 0, 0x4, 0x1, 0, 0, 0, 0,
        // HEADERS on stream 1 with END_HEADERS: `:status: 204` (HPACK index 9)
        0, 0, 1, 0x1, 0x4, 0, 0, 0, 1, 0x89,
        // DATA on stream 1 with END_STREAM: "hello"
        0, 0, 5, 0x0, 0x1, 0, 0, 0, 1, b'h', b'e', b'l', b'l', b'o',
    ];
    Box::pin(answer_h2(stream, FRAMES))
}

/// Answers over HTTP/2 (prior knowledge) `204` with no `content-length`,
/// then two `DATA` frames, written together: `hello`, then `world`, which
/// ends the stream.
pub fn h2_204_with_two_data_frames(stream: TcpStream) -> BoxFuture {
    #[rustfmt::skip]
    const FRAMES: &[u8] = &[
        // SETTINGS with ACK, for the client's
        0, 0, 0, 0x4, 0x1, 0, 0, 0, 0,
        // HEADERS on stream 1 with END_HEADERS: `:status: 204` (HPACK index 9)
        0, 0, 1, 0x1, 0x4, 0, 0, 0, 1, 0x89,
        // DATA on stream 1, without END_STREAM: "hello"
        0, 0, 5, 0x0, 0x0, 0, 0, 0, 1, b'h', b'e', b'l', b'l', b'o',
        // DATA on stream 1 with END_STREAM: "world"
        0, 0, 5, 0x0, 0x1, 0, 0, 0, 1, b'w', b'o', b'r', b'l', b'd',
    ];
    Box::pin(answer_h2(stream, FRAMES))
}

/// A server that reports the error code of the client's first `RST_STREAM`
/// on stream 1.
pub struct ResetCode {
    pub addr: SocketAddr,
    code: oneshot::Receiver<Option<u32>>,
}

impl ResetCode {
    /// The error code of the client's first `RST_STREAM` on stream 1, or
    /// `None` if the client closed the connection without one.
    pub async fn code(self) -> Option<u32> {
        self.code.await.expect("the server reports once")
    }
}

/// Sends `SETTINGS` and reads like [`h2_reset_after_one_frame`] up to the
/// request's `HEADERS` on its first connection, then writes `frames`, in
/// order on the socket, and reads the client's frames for its first
/// `RST_STREAM` on stream 1. It never raises a window, so the client can
/// send at most 65,535 bytes of a request body.
async fn spawn_reset_code(frames: &'static [u8]) -> ResetCode {
    let listener = bind().await;
    let addr = listener.local_addr().unwrap();
    let (code_tx, code) = oneshot::channel();
    tokio::spawn(async move {
        let Ok((stream, _)) = listener.accept().await else {
            return;
        };
        if !settings_to_request_headers(&stream).await {
            let _ = code_tx.send(None);
            return;
        }
        write_all(&stream, frames).await;
        let _ = code_tx.send(first_reset_on_stream_1(&stream).await);
        pending::<()>().await;
    });
    ResetCode { addr, code }
}

/// Answers its first connection over HTTP/2 (prior knowledge) with a `200`
/// head that leaves the stream open and carries `te: trailers`, which only a
/// request may carry, and then reads the client's frames.
pub async fn spawn_h2_head_with_te() -> ResetCode {
    #[rustfmt::skip]
    const FRAMES: &[u8] = &[
        // SETTINGS with ACK, for the client's
        0, 0, 0, 0x4, 0x1, 0, 0, 0, 0,
        // HEADERS on stream 1 with END_HEADERS, without END_STREAM:
        // `:status: 200` (HPACK index 8), then `te: trailers`, a literal
        // without indexing, with a new name
        0, 0, 14, 0x1, 0x4, 0, 0, 0, 1, 0x88,
        0x00, 2, b't', b'e', 8, b't', b'r', b'a', b'i', b'l', b'e', b'r', b's',
    ];
    spawn_reset_code(FRAMES).await
}

/// Answers its first connection over HTTP/2 (prior knowledge) `204` with no
/// `content-length`, then a `DATA` frame `hello` that leaves the stream
/// open, and then reads the client's frames.
pub async fn spawn_h2_204_with_open_data() -> ResetCode {
    #[rustfmt::skip]
    const FRAMES: &[u8] = &[
        // SETTINGS with ACK, for the client's
        0, 0, 0, 0x4, 0x1, 0, 0, 0, 0,
        // HEADERS on stream 1 with END_HEADERS: `:status: 204` (HPACK index 9)
        0, 0, 1, 0x1, 0x4, 0, 0, 0, 1, 0x89,
        // DATA on stream 1, without END_STREAM: "hello"
        0, 0, 5, 0x0, 0x0, 0, 0, 0, 1, b'h', b'e', b'l', b'l', b'o',
    ];
    spawn_reset_code(FRAMES).await
}

/// Reads the client's frames until a `RST_STREAM` on stream 1, and gives its
/// error code, or `None` if the connection ends first.
async fn first_reset_on_stream_1(stream: &TcpStream) -> Option<u32> {
    loop {
        let header = read_exact(stream, 9).await;
        if header.len() < 9 {
            return None;
        }
        let len = u32::from_be_bytes([0, header[0], header[1], header[2]]) as usize;
        let payload = read_exact(stream, len).await;
        if payload.len() < len {
            return None;
        }
        let id = u32::from_be_bytes([header[5], header[6], header[7], header[8]]) & 0x7fff_ffff;
        // RST_STREAM (0x3), whose payload is its 4-byte error code
        if header[3] == 0x3 && id == 1 && len == 4 {
            return Some(u32::from_be_bytes([
                payload[0], payload[1], payload[2], payload[3],
            ]));
        }
    }
}

/// [`h2_204_with_data`], with `304`.
pub fn h2_304_with_data(stream: TcpStream) -> BoxFuture {
    #[rustfmt::skip]
    const FRAMES: &[u8] = &[
        // SETTINGS with ACK, for the client's
        0, 0, 0, 0x4, 0x1, 0, 0, 0, 0,
        // HEADERS on stream 1 with END_HEADERS: `:status: 304` (HPACK index 11)
        0, 0, 1, 0x1, 0x4, 0, 0, 0, 1, 0x8b,
        // DATA on stream 1 with END_STREAM: "hello"
        0, 0, 5, 0x0, 0x1, 0, 0, 0, 1, b'h', b'e', b'l', b'l', b'o',
    ];
    Box::pin(answer_h2(stream, FRAMES))
}

/// The 16 bytes [`h2_204_gzip_of_16_bytes`] and [`h2_304_gzip_of_16_bytes`]
/// send, which aren't gzip.
pub const NOT_GZIP: &[u8; 16] = b"not a gzip body!";

/// Answers over HTTP/2 (prior knowledge) with the status at HPACK index
/// `status`, `content-encoding: gzip` and no `content-length`, then a `DATA`
/// frame of [`NOT_GZIP`] that ends the stream, written in order on the
/// socket, and holds the connection.
async fn gzip_label_then_16_bytes(stream: TcpStream, status: u8) {
    if !settings_to_request_headers(&stream).await {
        return;
    }
    #[rustfmt::skip]
    let head: &[u8] = &[
        // SETTINGS with ACK, for the client's
        0, 0, 0, 0x4, 0x1, 0, 0, 0, 0,
        // HEADERS on stream 1 with END_HEADERS: `:status` (HPACK index
        // `status`), then `content-encoding: gzip`, a literal without
        // indexing on HPACK name index 26
        0, 0, 8, 0x1, 0x4, 0, 0, 0, 1, status, 0x0f, 0x0b, 4, b'g', b'z', b'i', b'p',
        // DATA on stream 1 with END_STREAM: `NOT_GZIP`, 16 bytes
        0, 0, 16, 0x0, 0x1, 0, 0, 0, 1,
    ];
    let mut frames = head.to_vec();
    frames.extend_from_slice(NOT_GZIP);
    write_all(&stream, &frames).await;
    pending::<()>().await;
}

/// Answers over HTTP/2 (prior knowledge) `204` labelled `gzip`, then a
/// `DATA` frame of the 16 bytes [`NOT_GZIP`] that ends the stream.
pub fn h2_204_gzip_of_16_bytes(stream: TcpStream) -> BoxFuture {
    // `:status: 204` is HPACK index 9.
    Box::pin(gzip_label_then_16_bytes(stream, 0x89))
}

/// [`h2_204_gzip_of_16_bytes`], with `304`.
pub fn h2_304_gzip_of_16_bytes(stream: TcpStream) -> BoxFuture {
    // `:status: 304` is HPACK index 11.
    Box::pin(gzip_label_then_16_bytes(stream, 0x8b))
}

/// The frames of [`h2_204_then_trailers`].
#[rustfmt::skip]
const H2_204_THEN_TRAILERS: &[u8] = &[
    // SETTINGS with ACK, for the client's
    0, 0, 0, 0x4, 0x1, 0, 0, 0, 0,
    // HEADERS on stream 1 with END_HEADERS: `:status: 204` (HPACK index 9)
    0, 0, 1, 0x1, 0x4, 0, 0, 0, 1, 0x89,
    // HEADERS on stream 1 with END_HEADERS and END_STREAM, the trailers:
    // `x-t: 1`, a literal without indexing with a new name
    0, 0, 7, 0x1, 0x5, 0, 0, 0, 1, 0x00, 3, b'x', b'-', b't', 1, b'1',
];

/// Answers over HTTP/2 (prior knowledge) `204` with no `content-length`,
/// then trailers `x-t: 1` that end the stream, with no `DATA` frame.
pub fn h2_204_then_trailers(stream: TcpStream) -> BoxFuture {
    Box::pin(answer_h2(stream, H2_204_THEN_TRAILERS))
}

/// [`h2_204_then_trailers`], with `304`.
pub fn h2_304_then_trailers(stream: TcpStream) -> BoxFuture {
    #[rustfmt::skip]
    const FRAMES: &[u8] = &[
        // SETTINGS with ACK, for the client's
        0, 0, 0, 0x4, 0x1, 0, 0, 0, 0,
        // HEADERS on stream 1 with END_HEADERS: `:status: 304` (HPACK index 11)
        0, 0, 1, 0x1, 0x4, 0, 0, 0, 1, 0x8b,
        // HEADERS on stream 1 with END_HEADERS and END_STREAM, the trailers:
        // `x-t: 1`, a literal without indexing with a new name
        0, 0, 7, 0x1, 0x5, 0, 0, 0, 1, 0x00, 3, b'x', b'-', b't', 1, b'1',
    ];
    Box::pin(answer_h2(stream, FRAMES))
}

/// Answers its first connection like [`h2_204_then_trailers`], and then
/// reads the client's frames. It never raises a window, so a request body
/// over 65,535 bytes is still going out when the trailers end the stream.
pub async fn spawn_h2_204_then_trailers() -> ResetCode {
    spawn_reset_code(H2_204_THEN_TRAILERS).await
}

/// Answers over HTTP/2 (prior knowledge) `204` with `content-length: 0`,
/// then a `DATA` frame `hello` that ends the stream.
pub fn h2_204_of_length_0_with_data(stream: TcpStream) -> BoxFuture {
    #[rustfmt::skip]
    const FRAMES: &[u8] = &[
        // SETTINGS with ACK, for the client's
        0, 0, 0, 0x4, 0x1, 0, 0, 0, 0,
        // HEADERS on stream 1 with END_HEADERS: `:status: 204` (HPACK index
        // 9), then `content-length: 0`, a literal without indexing on
        // HPACK name index 28
        0, 0, 5, 0x1, 0x4, 0, 0, 0, 1, 0x89, 0x0f, 0x0d, 1, b'0',
        // DATA on stream 1 with END_STREAM: "hello"
        0, 0, 5, 0x0, 0x1, 0, 0, 0, 1, b'h', b'e', b'l', b'l', b'o',
    ];
    Box::pin(answer_h2(stream, FRAMES))
}

/// Answers over HTTP/2 (prior knowledge) `304` with `content-length: 80`,
/// the length a `200` would have had, then an empty `DATA` frame that ends
/// the stream.
pub fn h2_304_of_length_80_then_empty_data(stream: TcpStream) -> BoxFuture {
    #[rustfmt::skip]
    const FRAMES: &[u8] = &[
        // SETTINGS with ACK, for the client's
        0, 0, 0, 0x4, 0x1, 0, 0, 0, 0,
        // HEADERS on stream 1 with END_HEADERS: `:status: 304` (HPACK index
        // 11), then `content-length: 80`, a literal without indexing on
        // HPACK name index 28
        0, 0, 6, 0x1, 0x4, 0, 0, 0, 1, 0x8b, 0x0f, 0x0d, 2, b'8', b'0',
        // DATA on stream 1 with END_STREAM, empty
        0, 0, 0, 0x0, 0x1, 0, 0, 0, 1,
    ];
    Box::pin(answer_h2(stream, FRAMES))
}

/// Answers over HTTP/2 (prior knowledge) `304` with `content-length: 80`,
/// then a `DATA` frame `hello` that ends the stream.
pub fn h2_304_of_length_80_then_data(stream: TcpStream) -> BoxFuture {
    #[rustfmt::skip]
    const FRAMES: &[u8] = &[
        // SETTINGS with ACK, for the client's
        0, 0, 0, 0x4, 0x1, 0, 0, 0, 0,
        // HEADERS on stream 1 with END_HEADERS: `:status: 304` (HPACK index
        // 11), then `content-length: 80`, a literal without indexing on
        // HPACK name index 28
        0, 0, 6, 0x1, 0x4, 0, 0, 0, 1, 0x8b, 0x0f, 0x0d, 2, b'8', b'0',
        // DATA on stream 1 with END_STREAM: "hello"
        0, 0, 5, 0x0, 0x1, 0, 0, 0, 1, b'h', b'e', b'l', b'l', b'o',
    ];
    Box::pin(answer_h2(stream, FRAMES))
}

/// Answers over HTTP/2 (prior knowledge) `304` with `content-length: 80`,
/// with `END_STREAM` on its `HEADERS` frame.
pub fn h2_304_of_length_80_ended_by_its_head(stream: TcpStream) -> BoxFuture {
    #[rustfmt::skip]
    const FRAMES: &[u8] = &[
        // SETTINGS with ACK, for the client's
        0, 0, 0, 0x4, 0x1, 0, 0, 0, 0,
        // HEADERS on stream 1 with END_HEADERS and END_STREAM: `:status: 304`
        // (HPACK index 11), then `content-length: 80`, a literal without
        // indexing on HPACK name index 28
        0, 0, 6, 0x1, 0x5, 0, 0, 0, 1, 0x8b, 0x0f, 0x0d, 2, b'8', b'0',
    ];
    Box::pin(answer_h2(stream, FRAMES))
}

/// Answers over HTTP/2 (prior knowledge) `304` with `content-length: 80`,
/// then resets the stream itself with `PROTOCOL_ERROR`.
pub fn h2_304_of_length_80_then_protocol_reset(stream: TcpStream) -> BoxFuture {
    #[rustfmt::skip]
    const FRAMES: &[u8] = &[
        // SETTINGS with ACK, for the client's
        0, 0, 0, 0x4, 0x1, 0, 0, 0, 0,
        // HEADERS on stream 1 with END_HEADERS: `:status: 304` (HPACK index
        // 11), then `content-length: 80`, a literal without indexing on
        // HPACK name index 28
        0, 0, 6, 0x1, 0x4, 0, 0, 0, 1, 0x8b, 0x0f, 0x0d, 2, b'8', b'0',
        // RST_STREAM on stream 1: PROTOCOL_ERROR
        0, 0, 4, 0x3, 0x0, 0, 0, 0, 1, 0, 0, 0, 0x1,
    ];
    Box::pin(answer_h2(stream, FRAMES))
}

/// Answers over HTTP/2 (prior knowledge) `200` with a body of `ok`, then
/// trailers that hold only a `:status` pseudo-header field, which a trailer
/// section must not carry (RFC 9113 §8.3).
pub fn h2_200_then_trailers_with_a_pseudo_header(stream: TcpStream) -> BoxFuture {
    #[rustfmt::skip]
    const FRAMES: &[u8] = &[
        // SETTINGS with ACK, for the client's
        0, 0, 0, 0x4, 0x1, 0, 0, 0, 0,
        // HEADERS on stream 1 with END_HEADERS: `:status: 200` (HPACK index
        // 8)
        0, 0, 1, 0x1, 0x4, 0, 0, 0, 1, 0x88,
        // DATA on stream 1: `ok`
        0, 0, 2, 0x0, 0x0, 0, 0, 0, 1, b'o', b'k',
        // HEADERS on stream 1 with END_HEADERS and END_STREAM, the trailers:
        // `:status: 200` (HPACK index 8)
        0, 0, 1, 0x1, 0x5, 0, 0, 0, 1, 0x88,
    ];
    Box::pin(answer_h2(stream, FRAMES))
}

/// Answers over HTTP/2 (prior knowledge) `200` with no body, with a
/// `:path` pseudo-header field, which only a request may carry (RFC 9113
/// §8.3), and `set-cookie: a=1`.
pub fn h2_200_with_a_path_and_a_cookie(stream: TcpStream) -> BoxFuture {
    #[rustfmt::skip]
    const FRAMES: &[u8] = &[
        // SETTINGS with ACK, for the client's
        0, 0, 0, 0x4, 0x1, 0, 0, 0, 0,
        // HEADERS on stream 1 with END_HEADERS and END_STREAM: `:status: 200`
        // (HPACK index 8), `:path: /` (HPACK index 4), then `set-cookie: a=1`,
        // a literal without indexing on HPACK name index 55
        0, 0, 8, 0x1, 0x5, 0, 0, 0, 1, 0x88, 0x84, 0x0f, 0x28, 3, b'a', b'=', b'1',
    ];
    Box::pin(answer_h2(stream, FRAMES))
}

/// Answers over HTTP/2 (prior knowledge) `200` with no body, in one
/// `HEADERS` frame whose head holds `te: gzip`, which only a request may
/// carry (RFC 9113 §8.2.2), then `x-v: v`.
pub fn h2_head_with_te_gzip(stream: TcpStream) -> BoxFuture {
    #[rustfmt::skip]
    const FRAMES: &[u8] = &[
        // SETTINGS with ACK, for the client's
        0, 0, 0, 0x4, 0x1, 0, 0, 0, 0,
        // HEADERS on stream 1 with END_HEADERS and END_STREAM: `:status: 200`
        // (HPACK index 8), then `te: gzip` and `x-v: v`, each a literal
        // without indexing with a new name
        0, 0, 17, 0x1, 0x5, 0, 0, 0, 1, 0x88,
        0x00, 2, b't', b'e', 4, b'g', b'z', b'i', b'p',
        0x00, 3, b'x', b'-', b'v', 1, b'v',
    ];
    Box::pin(answer_h2(stream, FRAMES))
}

/// [`h2_head_with_te_gzip`]'s head, split into a `HEADERS` frame that ends
/// two bytes into `x-v: v`, and a `CONTINUATION` with the rest.
pub fn h2_head_with_te_gzip_split_inside_the_next_field(stream: TcpStream) -> BoxFuture {
    #[rustfmt::skip]
    const FRAMES: &[u8] = &[
        // SETTINGS with ACK, for the client's
        0, 0, 0, 0x4, 0x1, 0, 0, 0, 0,
        // HEADERS on stream 1 with END_STREAM: `:status: 200`, `te: gzip`,
        // and the first two bytes of `x-v: v`
        0, 0, 12, 0x1, 0x1, 0, 0, 0, 1, 0x88,
        0x00, 2, b't', b'e', 4, b'g', b'z', b'i', b'p',
        0x00, 3,
        // CONTINUATION on stream 1 with END_HEADERS: the rest of `x-v: v`
        0, 0, 5, 0x9, 0x4, 0, 0, 0, 1, b'x', b'-', b'v', 1, b'v',
    ];
    Box::pin(answer_h2(stream, FRAMES))
}

/// Answers over HTTP/2 (prior knowledge) `200` with no body, in a head
/// split after `:protocol` that h2 0.4.20 counts as 16,384 bytes when it
/// leaves `:protocol` out: see [`h2_head_with_a_pseudo_header`], with
/// `x-big` of 16,305 bytes.
pub fn h2_head_with_a_protocol_then_16_kib(stream: TcpStream) -> BoxFuture {
    let frames = h2_head_with_a_pseudo_header(":protocol", 16_305, true);
    Box::pin(answer_h2(stream, frames))
}

/// [`h2_head_with_a_protocol_then_16_kib`]'s head with `:path` in place of
/// `:protocol`.
pub fn h2_head_with_a_path_then_16_kib(stream: TcpStream) -> BoxFuture {
    let frames = h2_head_with_a_pseudo_header(":path", 16_305, true);
    Box::pin(answer_h2(stream, frames))
}

/// Answers over HTTP/2 (prior knowledge) `200` with no body, in one
/// `HEADERS` frame that holds `:protocol`: see
/// [`h2_head_with_a_pseudo_header`], with `x-big` of 8,114 bytes, so the
/// head counts 16,385 bytes with `:protocol` and 8,193 without.
pub fn h2_head_over_16_kib_with_a_protocol_in_one_frame(stream: TcpStream) -> BoxFuture {
    let frames = h2_head_with_a_pseudo_header(":protocol", 8_114, false);
    Box::pin(answer_h2(stream, frames))
}

/// The `SETTINGS` acknowledgement, then a `200` head on stream 1 that ends
/// the stream: `:status: 200` (HPACK index 8), counted as 42 bytes (RFC 9113
/// §6.5.2), `pseudo`, whose value of `a`s makes it count 8,192, then
/// `x-big`, whose value of `x_big` `a`s makes it count 37 + `x_big`. Both
/// fields after `:status` are literals without indexing with a new name.
/// When `split`, a `HEADERS` frame holds `:status` and `pseudo`, and a
/// `CONTINUATION` holds `x-big`. Otherwise one `HEADERS` frame holds all
/// three.
fn h2_head_with_a_pseudo_header(pseudo: &str, x_big: usize, split: bool) -> Vec<u8> {
    let mut first = vec![0x88, 0x00];
    hpack_string(&mut first, pseudo.as_bytes());
    hpack_string(&mut first, &b"a".repeat(8_192 - 32 - pseudo.len()));
    let mut rest = vec![0x00];
    hpack_string(&mut rest, b"x-big");
    hpack_string(&mut rest, &b"a".repeat(x_big));
    // On stream 1: HEADERS with END_STREAM, then CONTINUATION with
    // END_HEADERS, or one HEADERS with both
    let parts = if split {
        vec![(0x1, 0x1, first), (0x9, 0x4, rest)]
    } else {
        first.extend_from_slice(&rest);
        vec![(0x1, 0x5, first)]
    };

    // SETTINGS with ACK, for the client's
    let mut frames = vec![0, 0, 0, 0x4, 0x1, 0, 0, 0, 0];
    for (kind, flags, payload) in parts {
        let length = u32::try_from(payload.len()).unwrap().to_be_bytes();
        frames.extend_from_slice(&length[1..]);
        frames.extend_from_slice(&[kind, flags, 0, 0, 0, 1]);
        frames.extend_from_slice(&payload);
    }
    frames
}

/// Appends `bytes` as an HPACK string literal, without Huffman coding: its
/// length as an integer with a 7-bit prefix (RFC 7541 §5.1, §5.2), then the
/// bytes.
fn hpack_string(out: &mut Vec<u8>, bytes: &[u8]) {
    let mut length = bytes.len();
    if length < 127 {
        out.push(u8::try_from(length).unwrap());
    } else {
        out.push(127);
        length -= 127;
        while length >= 128 {
            out.push(u8::try_from(length % 128).unwrap() | 0x80);
            length /= 128;
        }
        out.push(u8::try_from(length).unwrap());
    }
    out.extend_from_slice(bytes);
}

/// Answers over HTTP/2 (prior knowledge) `101`, then `200` with no body.
pub fn h2_101_then_200(stream: TcpStream) -> BoxFuture {
    #[rustfmt::skip]
    const FRAMES: &[u8] = &[
        // SETTINGS with ACK, for the client's
        0, 0, 0, 0x4, 0x1, 0, 0, 0, 0,
        // HEADERS on stream 1 with END_HEADERS: `:status: 101`, a literal
        // without indexing on HPACK name index 8
        0, 0, 5, 0x1, 0x4, 0, 0, 0, 1, 0x08, 3, b'1', b'0', b'1',
        // HEADERS on stream 1 with END_HEADERS and END_STREAM: `:status: 200`
        // (HPACK index 8)
        0, 0, 1, 0x1, 0x5, 0, 0, 0, 1, 0x88,
    ];
    Box::pin(answer_h2(stream, FRAMES))
}

/// Answers its first connection over HTTP/2 (prior knowledge) `101`, with
/// no `END_STREAM`, so the stream stays open, and then reads the client's
/// frames.
pub async fn spawn_h2_101_on_an_open_stream() -> ResetCode {
    #[rustfmt::skip]
    const FRAMES: &[u8] = &[
        // SETTINGS with ACK, for the client's
        0, 0, 0, 0x4, 0x1, 0, 0, 0, 0,
        // HEADERS on stream 1 with END_HEADERS: `:status: 101`, a literal
        // without indexing on HPACK name index 8
        0, 0, 5, 0x1, 0x4, 0, 0, 0, 1, 0x08, 3, b'1', b'0', b'1',
    ];
    spawn_reset_code(FRAMES).await
}

/// Answers over HTTP/2 (prior knowledge) `103`, then `200` with the body
/// `ok`.
pub fn h2_103_then_200(stream: TcpStream) -> BoxFuture {
    #[rustfmt::skip]
    const FRAMES: &[u8] = &[
        // SETTINGS with ACK, for the client's
        0, 0, 0, 0x4, 0x1, 0, 0, 0, 0,
        // HEADERS on stream 1 with END_HEADERS: `:status: 103`, a literal
        // without indexing on HPACK name index 8
        0, 0, 5, 0x1, 0x4, 0, 0, 0, 1, 0x08, 3, b'1', b'0', b'3',
        // HEADERS on stream 1 with END_HEADERS: `:status: 200` (HPACK index 8)
        0, 0, 1, 0x1, 0x4, 0, 0, 0, 1, 0x88,
        // DATA on stream 1 with END_STREAM: "ok"
        0, 0, 2, 0x0, 0x1, 0, 0, 0, 1, b'o', b'k',
    ];
    Box::pin(answer_h2(stream, FRAMES))
}

/// A `103` response on stream 1: `HEADERS` with END_HEADERS, `:status:
/// 103` as a literal without indexing on HPACK name index 8.
#[rustfmt::skip]
const H2_103_ON_STREAM_1: &[u8] = &[0, 0, 5, 0x1, 0x4, 0, 0, 0, 1, 0x08, 3, b'1', b'0', b'3'];

/// `200` with the body `ok` on stream `id`: `HEADERS` with END_HEADERS,
/// `:status: 200` (HPACK index 8), then `DATA` `ok` with END_STREAM.
fn ok_on(id: u32) -> Vec<u8> {
    let id = id.to_be_bytes();
    let mut frames = vec![0, 0, 1, 0x1, 0x4];
    frames.extend_from_slice(&id);
    frames.push(0x88);
    frames.extend_from_slice(&[0, 0, 2, 0x0, 0x1]);
    frames.extend_from_slice(&id);
    frames.extend_from_slice(b"ok");
    frames
}

/// A `SETTINGS` ACK, for the client's, then `count` `103` responses on
/// stream 1.
fn ack_then_103s(count: usize) -> Vec<u8> {
    let mut frames = SETTINGS_ACK.to_vec();
    for _ in 0..count {
        frames.extend_from_slice(H2_103_ON_STREAM_1);
    }
    frames
}

/// Sends `SETTINGS` and reads like [`h2_reset_after_one_frame`] up to the
/// request's `HEADERS`, then answers with `count` `103` responses and then
/// `200` with the body `ok`, written at once, in order on the socket, and
/// holds the connection.
async fn h2_103s_then_200(stream: TcpStream, count: usize) {
    if !settings_to_request_headers(&stream).await {
        return;
    }
    let mut frames = ack_then_103s(count);
    frames.extend_from_slice(&ok_on(1));
    write_all(&stream, &frames).await;
    pending::<()>().await;
}

/// Answers over HTTP/2 (prior knowledge) 16 `103` responses, the most a hop
/// skips, then `200` with the body `ok`.
pub fn h2_16_103s_then_200(stream: TcpStream) -> BoxFuture {
    Box::pin(h2_103s_then_200(stream, 16))
}

/// Answers over HTTP/2 (prior knowledge) 1,000 `103` responses, then `200`
/// with the body `ok`.
pub fn h2_1000_103s_then_200(stream: TcpStream) -> BoxFuture {
    Box::pin(h2_103s_then_200(stream, 1_000))
}

/// Answers over HTTP/2 (prior knowledge) a request whose body is longer
/// than the initial window, 65,535 bytes, in two parts. First 10 `103`
/// responses and a `WINDOW_UPDATE` of 1,000 bytes on stream 1 and on the
/// connection, written at once, in order on the socket. Then, once body
/// bytes past the window arrive, 7 more `103` responses and `200` with the
/// body `ok`. The hop sends those bytes only in a poll after the update, so
/// after it has looked at the first 10, and the next 7 reach it in a later
/// poll.
pub fn h2_103s_split_by_the_upload(stream: TcpStream) -> BoxFuture {
    #[rustfmt::skip]
    const WINDOW_UPDATES: &[u8] = &[
        // WINDOW_UPDATE on stream 1: 1,000 bytes
        0, 0, 4, 0x8, 0x0, 0, 0, 0, 1, 0, 0, 0x03, 0xe8,
        // WINDOW_UPDATE on the connection: 1,000 bytes
        0, 0, 4, 0x8, 0x0, 0, 0, 0, 0, 0, 0, 0x03, 0xe8,
    ];
    Box::pin(async move {
        if !settings_to_request_headers(&stream).await {
            return;
        }
        let mut frames = ack_then_103s(10);
        frames.extend_from_slice(WINDOW_UPDATES);
        write_all(&stream, &frames).await;
        let mut uploaded = 0;
        while uploaded <= 65_535 {
            let header = read_exact(&stream, 9).await;
            if header.len() < 9 {
                return;
            }
            let len = u32::from_be_bytes([0, header[0], header[1], header[2]]) as usize;
            if read_exact(&stream, len).await.len() < len {
                return;
            }
            // DATA (0x0)
            if header[3] == 0x0 {
                uploaded += len;
            }
        }
        let mut frames = Vec::new();
        for _ in 0..7 {
            frames.extend_from_slice(H2_103_ON_STREAM_1);
        }
        frames.extend_from_slice(&ok_on(1));
        write_all(&stream, &frames).await;
        pending::<()>().await;
    })
}

/// A server for HTTP/2 (prior knowledge) that answers the request on
/// stream 1 of its first connection with `count` `103` responses and no
/// final response, written at once, in order on the socket. It then reads
/// the client's frames: it answers each later request on the connection
/// `200` with the body `ok`, and reports the error code of the client's
/// first `RST_STREAM` on stream 1, or `None` if the connection ends first.
pub async fn spawn_h2_103s_alone(count: usize) -> ResetCode {
    let listener = bind().await;
    let addr = listener.local_addr().unwrap();
    let (code_tx, code) = oneshot::channel();
    tokio::spawn(async move {
        let Ok((stream, _)) = listener.accept().await else {
            return;
        };
        let mut code_tx = Some(code_tx);
        if settings_to_request_headers(&stream).await {
            write_all(&stream, &ack_then_103s(count)).await;
            loop {
                let header = read_exact(&stream, 9).await;
                if header.len() < 9 {
                    break;
                }
                let len = u32::from_be_bytes([0, header[0], header[1], header[2]]) as usize;
                let payload = read_exact(&stream, len).await;
                if payload.len() < len {
                    break;
                }
                let id =
                    u32::from_be_bytes([header[5], header[6], header[7], header[8]]) & 0x7fff_ffff;
                match header[3] {
                    // RST_STREAM (0x3), whose payload is its 4-byte error code
                    0x3 if id == 1 && len == 4 => {
                        if let Some(code_tx) = code_tx.take() {
                            let code = [payload[0], payload[1], payload[2], payload[3]];
                            let _ = code_tx.send(Some(u32::from_be_bytes(code)));
                        }
                    }
                    // HEADERS (0x1) of a later request
                    0x1 if id != 1 => write_all(&stream, &ok_on(id)).await,
                    _ => {}
                }
            }
        }
        if let Some(code_tx) = code_tx {
            let _ = code_tx.send(None);
        }
    });
    ResetCode { addr, code }
}

/// A server for HTTP/2 (prior knowledge) that never answers stream 3. See
/// [`spawn_h2_silent_on_stream_3`].
pub struct SilentOnStream3 {
    pub addr: SocketAddr,
    opened: oneshot::Receiver<()>,
}

impl SilentOnStream3 {
    /// Waits until the request on stream 3 arrived.
    pub async fn opened(&mut self) {
        (&mut self.opened).await.expect("the server ended");
    }
}

/// A server for HTTP/2 (prior knowledge). It answers the request on stream
/// 1 of its first connection `200` with the body `ok`, written at once with
/// the `SETTINGS` ACK, in order on the socket, and then reads the client's
/// frames: it reads the request on stream 3, signals that it did, and
/// never answers it, and it answers each later request `200` with the body
/// `ok`. It holds the connection until the client closes it.
pub async fn spawn_h2_silent_on_stream_3() -> SilentOnStream3 {
    let listener = bind().await;
    let addr = listener.local_addr().unwrap();
    let (opened_tx, opened) = oneshot::channel();
    tokio::spawn(async move {
        let Ok((stream, _)) = listener.accept().await else {
            return;
        };
        if !settings_to_request_headers(&stream).await {
            return;
        }
        let mut frames = SETTINGS_ACK.to_vec();
        frames.extend_from_slice(&ok_on(1));
        write_all(&stream, &frames).await;
        let mut opened_tx = Some(opened_tx);
        loop {
            let header = read_exact(&stream, 9).await;
            if header.len() < 9 {
                return;
            }
            let len = u32::from_be_bytes([0, header[0], header[1], header[2]]) as usize;
            if read_exact(&stream, len).await.len() < len {
                return;
            }
            let id = u32::from_be_bytes([header[5], header[6], header[7], header[8]]) & 0x7fff_ffff;
            match header[3] {
                // HEADERS (0x1) on stream 3
                0x1 if id == 3 => {
                    if let Some(opened_tx) = opened_tx.take() {
                        let _ = opened_tx.send(());
                    }
                }
                // HEADERS (0x1) of a later request
                0x1 if id != 1 => write_all(&stream, &ok_on(id)).await,
                _ => {}
            }
        }
    });
    SilentOnStream3 { addr, opened }
}

/// A server for HTTP/2 (prior knowledge) that ends a stream right behind 17
/// `103` responses, and reports the client's resets of it once the
/// connection has ended. See [`spawn_h2_17_103s_then_an_ended_200`].
pub struct EndedPastTheCap {
    pub addr: SocketAddr,
    opened: oneshot::Receiver<()>,
    answer: Option<oneshot::Sender<()>>,
    pinged: oneshot::Receiver<()>,
    resets: oneshot::Receiver<Vec<u32>>,
}

impl EndedPastTheCap {
    /// Waits until the request on stream 1 arrived.
    pub async fn opened(&mut self) {
        (&mut self.opened).await.expect("the server ended");
    }

    /// Lets the server answer stream 1.
    pub fn answer(&mut self) {
        if let Some(answer) = self.answer.take() {
            let _ = answer.send(());
        }
    }

    /// Waits until the client acknowledged the server's `PING`.
    pub async fn pinged(&mut self) {
        (&mut self.pinged).await.expect("the server ended");
    }

    /// Waits until the connection has ended, and gives the error codes of
    /// the client's `RST_STREAM`s on stream 1, in order, over the whole
    /// connection: before the next request's `HEADERS` and after them alike.
    pub async fn resets(self) -> Vec<u32> {
        self.resets.await.expect("the server answered stream 1")
    }
}

/// Answers stream 1 with `200` and `END_STREAM` on its `HEADERS` frame, then
/// sends a `PING`.
#[rustfmt::skip]
const ENDED_200_THEN_PING: &[u8] = &[
    // HEADERS on stream 1 with END_HEADERS and END_STREAM: `:status: 200`
    // (HPACK index 8)
    0, 0, 1, 0x1, 0x5, 0, 0, 0, 1, 0x88,
    // PING, with 8 bytes of opaque data
    0, 0, 8, 0x6, 0x0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
];

/// A server for HTTP/2 (prior knowledge). It reads the request on stream 1
/// of its first connection, and answers only once told to, with 17 `103`
/// responses, one past a hop's cap, then `200` with `END_STREAM` on its
/// `HEADERS` frame, then a `PING`, written at once, in order on the socket.
/// h2 reads one connection's frames in order, so once it acknowledges the
/// `PING`, it has read the `200` too, and the stream has ended both ways.
/// The server then reads the client's frames until the connection ends: it
/// records the error code of each `RST_STREAM` on stream 1, and answers
/// each later request `200` with the body `ok`. Only once the connection
/// has ended, so that no later reset can come, does it report the codes.
pub async fn spawn_h2_17_103s_then_an_ended_200() -> EndedPastTheCap {
    let listener = bind().await;
    let addr = listener.local_addr().unwrap();
    let (opened_tx, opened) = oneshot::channel();
    let (answer, answered) = oneshot::channel();
    let (pinged_tx, pinged) = oneshot::channel();
    let (resets_tx, resets) = oneshot::channel();
    tokio::spawn(async move {
        let Ok((stream, _)) = listener.accept().await else {
            return;
        };
        if !settings_to_request_headers(&stream).await {
            return;
        }
        let _ = opened_tx.send(());
        if answered.await.is_err() {
            return;
        }
        let mut frames = ack_then_103s(17);
        frames.extend_from_slice(ENDED_200_THEN_PING);
        write_all(&stream, &frames).await;
        let mut pinged_tx = Some(pinged_tx);
        let mut codes = Vec::new();
        loop {
            let header = read_exact(&stream, 9).await;
            if header.len() < 9 {
                break;
            }
            let len = u32::from_be_bytes([0, header[0], header[1], header[2]]) as usize;
            let payload = read_exact(&stream, len).await;
            if payload.len() < len {
                break;
            }
            let id = u32::from_be_bytes([header[5], header[6], header[7], header[8]]) & 0x7fff_ffff;
            match header[3] {
                // PING (0x6) with ACK (0x1)
                0x6 if header[4] & 0x1 != 0 => {
                    if let Some(pinged_tx) = pinged_tx.take() {
                        let _ = pinged_tx.send(());
                    }
                }
                // RST_STREAM (0x3), whose payload is its 4-byte error code
                0x3 if id == 1 && len == 4 => {
                    let code = [payload[0], payload[1], payload[2], payload[3]];
                    codes.push(u32::from_be_bytes(code));
                }
                // HEADERS (0x1) of a later request
                0x1 if id != 1 => write_all(&stream, &ok_on(id)).await,
                _ => {}
            }
        }
        let _ = resets_tx.send(codes);
    });
    EndedPastTheCap {
        addr,
        opened,
        answer: Some(answer),
        pinged,
        resets,
    }
}

/// Answers over HTTP/2 (prior knowledge) `101` alone, with `END_STREAM` on
/// its `HEADERS` frame.
pub fn h2_101_alone(stream: TcpStream) -> BoxFuture {
    #[rustfmt::skip]
    const FRAMES: &[u8] = &[
        // SETTINGS with ACK, for the client's
        0, 0, 0, 0x4, 0x1, 0, 0, 0, 0,
        // HEADERS on stream 1 with END_HEADERS and END_STREAM: `:status:
        // 101`, a literal without indexing on HPACK name index 8
        0, 0, 5, 0x1, 0x5, 0, 0, 0, 1, 0x08, 3, b'1', b'0', b'1',
    ];
    Box::pin(answer_h2(stream, FRAMES))
}

// ---- Droppers ----
//
// A hop is cancelled by dropping its future. A dropper tells a test when the
// first hop is at the point it will drop, so the drop never races the hop.

/// How many body bytes a dropper sends before it signals `reached` in the
/// body. The sockets and windows between server and hop hold far less, and
/// the executor reads a body to the end, so the hop is reading the body by
/// then.
const SENT_BEFORE_REACHED: usize = 32 << 20;
const FRAME: usize = 64 * 1024;

/// Where the first hop is when a [`Dropper`] signals `reached`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DropAt {
    /// The server has the request and has sent nothing.
    BeforeHead,
    /// The server has sent a head and 32 MiB of a larger body.
    InBody,
}

/// A server that holds its first request open, so a test can drop the hop
/// that sent it.
pub struct Dropper {
    pub addr: SocketAddr,
    accepted: Arc<AtomicUsize>,
    reached: oneshot::Receiver<()>,
    closed: Option<oneshot::Receiver<()>>,
    reset: Option<oneshot::Receiver<()>>,
}

impl Dropper {
    /// Waits until the first hop is at its [`DropAt`] point.
    pub async fn reached(&mut self) {
        (&mut self.reached).await.expect("the server ended");
    }

    /// Waits until the client closed the first connection. Only the HTTP/1.1
    /// dropper has one.
    pub async fn closed(&mut self) {
        let closed = self.closed.as_mut().expect("this dropper has no closed");
        closed.await.expect("the server ended");
    }

    /// Waits until the server dropped the first request's stream, which it
    /// does when the stream is reset or the connection goes. Only the HTTP/2
    /// dropper has one.
    pub async fn reset(&mut self) {
        let reset = self.reset.as_mut().expect("this dropper has no reset");
        reset.await.expect("the server ended");
    }

    /// The TCP connections the server has accepted so far.
    pub fn accepted(&self) -> usize {
        self.accepted.load(Ordering::SeqCst)
    }
}

/// The head [`spawn_h1_dropper`] sends before its body.
const HELD_HEAD: &[u8] = b"HTTP/1.1 200 OK\r\ncontent-length: 67108864\r\n\r\n";

/// Serves HTTP/1.1 in plaintext. Its first connection reads the request and
/// then stays at `at` until the client closes it. Every later connection
/// answers `200` with an empty body.
pub async fn spawn_h1_dropper(at: DropAt) -> Dropper {
    spawn_h1_holding(at, HELD_HEAD).await
}

/// Serves like [`spawn_h1_dropper`] at [`DropAt::InBody`], and the head it
/// holds the first hop in also sets the cookie `held=1`.
pub async fn spawn_h1_cookie_dropper() -> Dropper {
    const HEAD: &[u8] =
        b"HTTP/1.1 200 OK\r\nset-cookie: held=1\r\ncontent-length: 67108864\r\n\r\n";
    spawn_h1_holding(DropAt::InBody, HEAD).await
}

/// Serves like [`spawn_h1_dropper`], with `head` as the held head.
async fn spawn_h1_holding(at: DropAt, head: &'static [u8]) -> Dropper {
    let listener = bind().await;
    let addr = listener.local_addr().unwrap();
    let accepted = Arc::new(AtomicUsize::new(0));
    let (reached_tx, reached) = oneshot::channel();
    let (closed_tx, closed) = oneshot::channel();
    let count = accepted.clone();
    tokio::spawn(async move {
        let mut first = Some((reached_tx, closed_tx));
        while let Ok((tcp, _)) = listener.accept().await {
            count.fetch_add(1, Ordering::SeqCst);
            match first.take() {
                Some((reached, closed)) => {
                    tokio::spawn(hold_first(tcp, at, head, reached, closed));
                }
                None => {
                    tokio::spawn(answer(tcp, b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\n\r\n"));
                }
            }
        }
    });
    Dropper {
        addr,
        accepted,
        reached,
        closed: Some(closed),
        reset: None,
    }
}

/// The first connection of [`spawn_h1_dropper`]. A read error counts as the
/// client closing: closing with unread data can arrive as a reset.
async fn hold_first(
    stream: TcpStream,
    at: DropAt,
    head: &[u8],
    reached: oneshot::Sender<()>,
    closed: oneshot::Sender<()>,
) {
    read_head(&stream).await;
    if at == DropAt::InBody {
        write_all(&stream, head).await;
        let chunk = [b'x'; FRAME];
        for _ in 0..SENT_BEFORE_REACHED / FRAME {
            write_all(&stream, &chunk).await;
        }
    }
    let _ = reached.send(());
    let mut buf = [0; 4096];
    while read_some(&stream, &mut buf).await > 0 {}
    let _ = closed.send(());
}

/// Sends on its channel when dropped.
struct SignalOnDrop(Option<oneshot::Sender<()>>);

impl Drop for SignalOnDrop {
    fn drop(&mut self) {
        if let Some(signal) = self.0.take() {
            let _ = signal.send(());
        }
    }
}

/// A body that sends 32 MiB in 64 KiB frames, signals `reached`, and then
/// never ends. A server polls a body only as the client's window allows, so
/// the signal means the hop has read most of what was sent.
struct SentThenStalled {
    left: usize,
    reached: Option<oneshot::Sender<()>>,
    _reset: SignalOnDrop,
}

impl hyper::body::Body for SentThenStalled {
    type Data = Bytes;
    type Error = BoxError;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        _: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, BoxError>>> {
        if self.left == 0 {
            if let Some(reached) = self.reached.take() {
                let _ = reached.send(());
            }
            return Poll::Pending;
        }
        self.left -= FRAME;
        Poll::Ready(Some(Ok(Frame::data(Bytes::from(vec![b'x'; FRAME])))))
    }
}

/// Serves HTTP/2 over TLS, offering only `h2`, and answers one handshake. Its
/// first request stays at `at`: it is never answered, or it gets a head and a
/// body that never ends. Every later request gets `200` with an empty body.
/// The first request's stream signals `reset` when the server drops it.
pub async fn spawn_h2_dropper(at: DropAt, ca: &TestCa) -> Dropper {
    let (reached_tx, reached) = oneshot::channel();
    let (reset_tx, reset) = oneshot::channel();
    let accepted = Arc::new(AtomicUsize::new(0));
    let first = Mutex::new(Some((reached_tx, reset_tx)));
    let addr = spawn_counted_tls(
        move |_request| {
            let first = first.lock().unwrap().take();
            async move {
                match (first, at) {
                    (None, _) => reply(200, &[], ""),
                    (Some((reached, reset)), DropAt::BeforeHead) => {
                        let _reset = SignalOnDrop(Some(reset));
                        let _ = reached.send(());
                        pending::<Reply>().await
                    }
                    (Some((reached, reset)), DropAt::InBody) => Response::new(
                        SentThenStalled {
                            left: SENT_BEFORE_REACHED,
                            reached: Some(reached),
                            _reset: SignalOnDrop(Some(reset)),
                        }
                        .boxed(),
                    ),
                }
            }
        },
        &[b"h2"],
        Some(1),
        ca.leaf_for_ip(LOCALHOST),
        accepted.clone(),
    )
    .await;
    Dropper {
        addr,
        accepted,
        reached,
        closed: None,
        reset: Some(reset),
    }
}

/// How a mover server ends its first connection.
#[derive(Debug)]
enum End {
    Cut,
    GoAway,
}

/// A server for a hop that the pool moves to a new connection. See
/// [`spawn_h2_mover`].
pub struct Mover {
    pub addr: SocketAddr,
    accepted: Arc<AtomicUsize>,
    held: mpsc::UnboundedReceiver<()>,
    reconnected: mpsc::UnboundedReceiver<()>,
    held_closed: mpsc::UnboundedReceiver<()>,
    close: watch::Sender<bool>,
    end: Option<oneshot::Sender<End>>,
    // Kept alive, so the plaintext mover's `reconnected()` and
    // `held_closed()` wait.
    _reconnected: mpsc::UnboundedSender<()>,
    _held_closed: mpsc::UnboundedSender<()>,
}

impl Mover {
    /// Waits until the server holds its next held request.
    pub async fn held(&mut self) {
        self.held.recv().await.expect("the server ended");
    }

    /// Waits until the server holds its next later connection without a
    /// handshake. Only the TLS mover holds any.
    pub async fn reconnected(&mut self) {
        self.reconnected.recv().await.expect("the server ended");
    }

    /// Closes the first connection at once.
    pub fn cut(&mut self) {
        let end = self.end.take().expect("the connection was ended already");
        end.send(End::Cut).expect("the server ended");
    }

    /// Sends GOAWAY on the first connection and keeps serving it, so its open
    /// streams can finish. The held stream never does, so the connection
    /// stays open.
    pub fn goaway(&mut self) {
        let end = self.end.take().expect("the connection was ended already");
        end.send(End::GoAway).expect("the server ended");
    }

    /// Ends the server's side of every connection it holds without a
    /// handshake, now and later: it shuts down its writes, so the client's
    /// handshake reads the end of the stream.
    pub fn close_held(&self) {
        self.close.send_replace(true);
    }

    /// Waits until the client has closed its side of the next connection
    /// whose server side [`Mover::close_held`] ended. Only the TLS mover holds
    /// any.
    pub async fn held_closed(&mut self) {
        self.held_closed.recv().await.expect("the server ended");
    }

    /// The TCP connections the server has accepted so far.
    pub fn accepted(&self) -> usize {
        self.accepted.load(Ordering::SeqCst)
    }
}

/// Serves HTTP/2 with prior knowledge, one stream at a time per connection.
/// Requests are numbered across connections. The 1st gets `200`. The 2nd and
/// 3rd are held unanswered, and each signals `held` when it arrives. Every
/// later one gets `200`. `cut` closes the first connection, and `goaway`
/// sends GOAWAY on it.
pub async fn spawn_h2_mover() -> Mover {
    let listener = bind().await;
    let addr = listener.local_addr().unwrap();
    let accepted = Arc::new(AtomicUsize::new(0));
    let (held_tx, held) = mpsc::unbounded_channel();
    let (reconnected_tx, reconnected) = mpsc::unbounded_channel();
    let (held_closed_tx, held_closed) = mpsc::unbounded_channel();
    let (close, _) = watch::channel(false);
    let (end_tx, end_rx) = oneshot::channel::<End>();
    let count = accepted.clone();
    tokio::spawn(async move {
        let numbered = Arc::new(AtomicUsize::new(0));
        let mut end_rx = Some(end_rx);
        while let Ok((tcp, _)) = listener.accept().await {
            count.fetch_add(1, Ordering::SeqCst);
            tokio::spawn(serve_mover(
                TokioIo::new(tcp),
                numbered.clone(),
                held_tx.clone(),
                end_rx.take(),
            ));
        }
    });
    Mover {
        addr,
        accepted,
        held,
        reconnected,
        held_closed,
        close,
        end: Some(end_tx),
        _reconnected: reconnected_tx,
        _held_closed: held_closed_tx,
    }
}

/// Like [`spawn_h2_mover`], over TLS offering only `h2`. Only its first
/// connection gets a handshake. Later ones are counted and held open without
/// one, never answered, so a hop sent on one stays connecting. Each signals
/// `reconnected` when it starts being held. Once `close_held` is called, it
/// shuts down its writes, reads until the client closes its side, and then
/// signals `held_closed`.
pub async fn spawn_h2_mover_tls(ca: &TestCa) -> Mover {
    let acceptor = tls_acceptor(ca.leaf_for_ip(LOCALHOST), &[b"h2"]);
    let listener = bind().await;
    let addr = listener.local_addr().unwrap();
    let accepted = Arc::new(AtomicUsize::new(0));
    let (held_tx, held) = mpsc::unbounded_channel();
    let (reconnected_tx, reconnected) = mpsc::unbounded_channel();
    let (held_closed_tx, held_closed) = mpsc::unbounded_channel();
    let (close, close_rx) = watch::channel(false);
    let (end_tx, end_rx) = oneshot::channel::<End>();
    let count = accepted.clone();
    let signal = reconnected_tx.clone();
    let closed = held_closed_tx.clone();
    tokio::spawn(async move {
        let numbered = Arc::new(AtomicUsize::new(0));
        let mut end_rx = Some(end_rx);
        while let Ok((mut tcp, _)) = listener.accept().await {
            if count.fetch_add(1, Ordering::SeqCst) > 0 {
                let signal = signal.clone();
                let closed = closed.clone();
                let mut close = close_rx.clone();
                tokio::spawn(async move {
                    let _ = signal.send(());
                    if close.wait_for(|closed| *closed).await.is_err() {
                        return;
                    }
                    let _ = tcp.shutdown().await;
                    let mut buf = [0; 4096];
                    while matches!(tcp.read(&mut buf).await, Ok(read) if read > 0) {}
                    let _ = closed.send(());
                });
                continue;
            }
            let acceptor = acceptor.clone();
            let numbered = numbered.clone();
            let held = held_tx.clone();
            let end = end_rx.take();
            tokio::spawn(async move {
                if let Ok(tls) = acceptor.accept(tcp).await {
                    serve_mover(TokioIo::new(tls), numbered, held, end).await;
                }
            });
        }
    });
    Mover {
        addr,
        accepted,
        held,
        reconnected,
        held_closed,
        close,
        end: Some(end_tx),
        _reconnected: reconnected_tx,
        _held_closed: held_closed_tx,
    }
}

/// Serves one connection of a mover server: HTTP/2, one stream at a time,
/// with the shared request numbering, ending as [`serve_h2_ending`] does.
async fn serve_mover<I>(
    io: I,
    numbered: Arc<AtomicUsize>,
    held: mpsc::UnboundedSender<()>,
    end: Option<oneshot::Receiver<End>>,
) where
    I: hyper::rt::Read + hyper::rt::Write + Unpin + Send + 'static,
{
    let handler = boxed(move |_request: Request<Incoming>| {
        let number = numbered.fetch_add(1, Ordering::SeqCst) + 1;
        let held = held.clone();
        async move {
            if number == 2 || number == 3 {
                let _ = held.send(());
                pending::<()>().await;
            }
            reply(200, &[], "")
        }
    });
    serve_h2_ending(io, handler, Some(1), end).await;
}

/// Serves HTTP/2 with prior knowledge on `io`, advertising at most `limit`
/// streams, or no limit. The connection ends early on `End::Cut`, and shuts
/// down gracefully on `End::GoAway`, which lets its open streams finish. If
/// the sender is dropped, it keeps serving.
async fn serve_h2_ending<I>(
    io: I,
    handler: Handler,
    limit: Option<u32>,
    end: Option<oneshot::Receiver<End>>,
) where
    I: hyper::rt::Read + hyper::rt::Write + Unpin + Send + 'static,
{
    let service = service_fn(move |request| {
        let reply = handler(request);
        async move { Ok::<_, Infallible>(reply.await) }
    });
    let mut serving = std::pin::pin!(
        hyper::server::conn::http2::Builder::new(TokioExecutor::new())
            .max_concurrent_streams(limit)
            .serve_connection(io, service)
    );
    let Some(end) = end else {
        let _ = serving.await;
        return;
    };
    tokio::select! {
        _ = serving.as_mut() => return,
        end = end => match end {
            Ok(End::Cut) => return,
            Ok(End::GoAway) => serving.as_mut().graceful_shutdown(),
            Err(_) => {}
        },
    }
    let _ = serving.await;
}

// ---- Stream servers ----
//
// A stream server tells a test which requests reached its handler, in what
// order and how many at once, so a test can show that a hop's request never
// went out.

/// How many requests are in a handler at once, and the most so far.
#[derive(Default)]
struct OpenCount {
    now: AtomicUsize,
    most: AtomicUsize,
}

/// Counts one request as open while it lives.
struct Open(Arc<OpenCount>);

impl Open {
    fn enter(count: &Arc<OpenCount>) -> Self {
        let now = count.now.fetch_add(1, Ordering::SeqCst) + 1;
        count.most.fetch_max(now, Ordering::SeqCst);
        Self(count.clone())
    }
}

impl Drop for Open {
    fn drop(&mut self) {
        self.0.now.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Sends on its channel when dropped.
struct SendOnDrop(mpsc::UnboundedSender<()>);

impl Drop for SendOnDrop {
    fn drop(&mut self) {
        let _ = self.0.send(());
    }
}

/// What a stream server's handler shares with its test.
struct Streams {
    arrivals: mpsc::UnboundedSender<String>,
    received: Mutex<Vec<String>>,
    released: watch::Receiver<Vec<String>>,
    open: Arc<OpenCount>,
    upload_stopped: mpsc::UnboundedSender<()>,
    upload_reset: mpsc::UnboundedSender<()>,
}

/// An HTTP/2 server that holds requests until a test releases them. See
/// [`spawn_h2_streams`].
pub struct StreamServer {
    pub addr: SocketAddr,
    streams: Arc<Streams>,
    arrivals: mpsc::UnboundedReceiver<String>,
    released: watch::Sender<Vec<String>>,
    accepted: Arc<AtomicUsize>,
    end: Option<oneshot::Sender<End>>,
    upload_stopped: mpsc::UnboundedReceiver<()>,
    upload_reset: mpsc::UnboundedReceiver<()>,
}

impl StreamServer {
    /// Waits for the next request to reach the handler, and gives its path.
    /// On a running clock it panics after [`TIMEOUT`], so a request that
    /// never comes fails the test instead of hanging it. On a frozen one, the
    /// watchdog does (see [`Frozen`]).
    pub async fn arrival(&mut self) -> String {
        tokio::time::timeout(TIMEOUT, self.arrivals.recv())
            .await
            .expect("a request arrived")
            .expect("the server ended")
    }

    /// Answers the held request for `path`, now or once it arrives.
    pub fn release(&self, path: &str) {
        self.released
            .send_modify(|released| released.push(path.to_owned()));
    }

    /// The path of every request that reached the handler, in arrival order.
    pub fn received(&self) -> Vec<String> {
        self.streams.received.lock().unwrap().clone()
    }

    /// The most requests the handler held at once.
    pub fn most_open(&self) -> usize {
        self.streams.open.most.load(Ordering::SeqCst)
    }

    /// The TCP connections the server has accepted so far.
    pub fn accepted(&self) -> usize {
        self.accepted.load(Ordering::SeqCst)
    }

    /// Closes the first connection at once.
    pub fn cut(&mut self) {
        let end = self.end.take().expect("the connection was ended already");
        end.send(End::Cut).expect("the server ended");
    }

    /// Sends GOAWAY on the first connection, which goes on serving its open
    /// streams.
    pub fn goaway(&mut self) {
        let end = self.end.take().expect("the connection was ended already");
        end.send(End::GoAway).expect("the server ended");
    }

    /// Waits until a `/hold-upload` handler has read 1 MiB of its body and
    /// stopped reading.
    pub async fn upload_stopped(&mut self) {
        self.upload_stopped.recv().await.expect("the server ended");
    }

    /// Waits until a `/hold-upload` handler was dropped, which hyper's server
    /// does when the client resets its stream.
    pub async fn upload_reset(&mut self) {
        self.upload_reset.recv().await.expect("the server ended");
    }
}

/// Serves HTTP/2, over TLS offering only `h2` with a leaf from `ca`, or with
/// prior knowledge in plaintext when there is no `ca`. Each connection
/// advertises at most `limit` streams, or no limit with `None`. `cut` and
/// `goaway` end the first connection. The handler records each request's
/// path as it arrives, then:
/// - `/hold-upload` reads 1 MiB of the request body, signals
///   `upload_stopped`, reads no more, and is never answered;
/// - `/early` answers `200` with the body `early`, without reading the
///   request body;
/// - any other path that starts with `/hold` is held until `release`;
/// - every other path gets `200` with an empty body.
pub async fn spawn_h2_streams(limit: Option<u32>, ca: Option<&TestCa>) -> StreamServer {
    let acceptor = ca.map(|ca| tls_acceptor(ca.leaf_for_ip(LOCALHOST), &[b"h2"]));
    let listener = bind().await;
    let addr = listener.local_addr().unwrap();
    let (arrivals_tx, arrivals) = mpsc::unbounded_channel();
    let (released, released_rx) = watch::channel(Vec::new());
    let (stopped_tx, upload_stopped) = mpsc::unbounded_channel();
    let (reset_tx, upload_reset) = mpsc::unbounded_channel();
    let (end_tx, end_rx) = oneshot::channel::<End>();
    let streams = Arc::new(Streams {
        arrivals: arrivals_tx,
        received: Mutex::new(Vec::new()),
        released: released_rx,
        open: Arc::default(),
        upload_stopped: stopped_tx,
        upload_reset: reset_tx,
    });
    let accepted = Arc::new(AtomicUsize::new(0));
    let handler = streams_handler(streams.clone());
    let count = accepted.clone();
    tokio::spawn(async move {
        let mut end_rx = Some(end_rx);
        while let Ok((tcp, _)) = listener.accept().await {
            count.fetch_add(1, Ordering::SeqCst);
            let (acceptor, handler, end) = (acceptor.clone(), handler.clone(), end_rx.take());
            tokio::spawn(async move {
                match acceptor {
                    None => serve_h2_ending(TokioIo::new(tcp), handler, limit, end).await,
                    Some(acceptor) => {
                        if let Ok(tls) = acceptor.accept(tcp).await {
                            serve_h2_ending(TokioIo::new(tls), handler, limit, end).await;
                        }
                    }
                }
            });
        }
    });
    StreamServer {
        addr,
        streams,
        arrivals,
        released,
        accepted,
        end: Some(end_tx),
        upload_stopped,
        upload_reset,
    }
}

/// The handler of [`spawn_h2_streams`].
fn streams_handler(streams: Arc<Streams>) -> Handler {
    boxed(move |request: Request<Incoming>| {
        // Counted before it is announced, so a test that saw it arrive sees
        // it open.
        let open = Open::enter(&streams.open);
        let path = request.uri().path().to_owned();
        streams.received.lock().unwrap().push(path.clone());
        let _ = streams.arrivals.send(path.clone());
        let streams = streams.clone();
        async move {
            let _open = open;
            match path.as_str() {
                "/hold-upload" => hold_upload(request, &streams).await,
                "/early" => reply(200, &[], "early"),
                held if held.starts_with("/hold") => {
                    let mut released = streams.released.clone();
                    let _ = released
                        .wait_for(|released| released.iter().any(|path| path == held))
                        .await;
                    reply(200, &[], "")
                }
                _ => reply(200, &[], ""),
            }
        }
    })
}

/// Reads 1 MiB of `request`'s body, signals `upload_stopped`, and then
/// reads no more and never answers. It signals `upload_reset` when dropped.
async fn hold_upload(request: Request<Incoming>, streams: &Streams) -> Reply {
    let _reset = SendOnDrop(streams.upload_reset.clone());
    let mut body = request.into_body();
    let mut read = 0;
    while read < MIB {
        match body.frame().await {
            Some(Ok(frame)) => read += frame.data_ref().map_or(0, |data| data.len() as u64),
            _ => break,
        }
    }
    let _ = streams.upload_stopped.send(());
    pending().await
}

// ---- Stream IDs ----

/// An HTTP/2 server that records the path of the request on each stream.
/// See [`spawn_h2_ids`].
pub struct StreamIds {
    pub addr: SocketAddr,
    paths: Arc<Mutex<HashMap<u32, String>>>,
    open: watch::Sender<bool>,
}

impl StreamIds {
    /// The path of the request that came on stream `id`, if one did.
    pub fn path_on(&self, id: u32) -> Option<String> {
        self.paths.lock().unwrap().get(&id).cloned()
    }

    /// Lets the server start its handshakes.
    pub fn open(&self) {
        self.open.send_replace(true);
    }
}

/// Serves HTTP/2 with prior knowledge on h2's own server, since hyper's
/// doesn't show stream IDs. It starts no handshake, and so sends no
/// `SETTINGS`, until [`StreamIds::open`]: a client's connect ends without
/// them, but its connection takes no stream before they arrive. Its
/// `SETTINGS` set no stream limit. It records each request's path by its
/// stream ID, and answers `200` at once, with no body.
pub async fn spawn_h2_ids() -> StreamIds {
    let listener = bind().await;
    let addr = listener.local_addr().unwrap();
    let paths = Arc::new(Mutex::new(HashMap::new()));
    let recorded = paths.clone();
    let (open, opened) = watch::channel(false);
    tokio::spawn(async move {
        while let Ok((tcp, _)) = listener.accept().await {
            let (recorded, mut opened) = (recorded.clone(), opened.clone());
            tokio::spawn(async move {
                // `StreamIds` holds the sender.
                if opened.wait_for(|open| *open).await.is_err() {
                    return;
                }
                let Ok(mut connection) = h2::server::handshake(tcp).await else {
                    return;
                };
                while let Some(Ok((request, mut respond))) = connection.accept().await {
                    let path = request.uri().path().to_owned();
                    recorded
                        .lock()
                        .unwrap()
                        .insert(respond.stream_id().into(), path);
                    let _ = respond.send_response(Response::new(()), true);
                }
            });
        }
    });
    StreamIds { addr, paths, open }
}

// ---- Exact HTTP/2 fields ----

/// A response for [`spawn_h2_answers`]: `200` with these fields. h2's own
/// server sends each field as it is given, adds none of its own, keeps a
/// value's outer spaces and tabs, and lets a response carry `te: trailers`.
#[derive(Default)]
pub struct H2Answer {
    /// The fields of a `103` sent before the final head, if any.
    pub interim: Option<Vec<(&'static str, String)>>,
    /// The final head's fields.
    pub head: Vec<(&'static str, String)>,
    /// Trailers sent after a body of `ok`, if any. With none, the final head
    /// ends the stream.
    pub trailers: Option<Vec<(&'static str, String)>>,
}

/// Serves HTTP/2 with prior knowledge on h2's own server. Each request gets
/// what `answer` gives for its head.
pub async fn spawn_h2_answers<F>(answer: F) -> SocketAddr
where
    F: Fn(&http::request::Parts) -> H2Answer + Send + Sync + 'static,
{
    let listener = bind().await;
    let addr = listener.local_addr().unwrap();
    let answer = Arc::new(answer);
    tokio::spawn(async move {
        while let Ok((tcp, _)) = listener.accept().await {
            let answer = answer.clone();
            tokio::spawn(async move {
                let Ok(mut connection) = h2::server::handshake(tcp).await else {
                    return;
                };
                while let Some(Ok((request, mut respond))) = connection.accept().await {
                    let (parts, _) = request.into_parts();
                    let _ = send_h2_answer(&mut respond, answer(&parts));
                }
            });
        }
    });
    addr
}

/// Sends `answer` on `respond`'s stream.
fn send_h2_answer(
    respond: &mut h2::server::SendResponse<Bytes>,
    answer: H2Answer,
) -> Result<(), h2::Error> {
    if let Some(fields) = answer.interim {
        let mut interim = Response::new(());
        *interim.status_mut() = StatusCode::EARLY_HINTS;
        *interim.headers_mut() = field_map(fields);
        respond.send_informational(interim)?;
    }
    let mut head = Response::new(());
    *head.headers_mut() = field_map(answer.head);
    let Some(trailers) = answer.trailers else {
        respond.send_response(head, true)?;
        return Ok(());
    };
    let mut stream = respond.send_response(head, false)?;
    stream.send_data(Bytes::from_static(b"ok"), false)?;
    stream.send_trailers(field_map(trailers))
}

/// `fields` as a header map, each value as it is given.
fn field_map(fields: Vec<(&'static str, String)>) -> http::HeaderMap {
    fields
        .into_iter()
        .map(|(name, value)| {
            (
                HeaderName::from_static(name),
                HeaderValue::from_str(&value).unwrap(),
            )
        })
        .collect()
}

// ---- Raw HTTP/2 servers ----

/// What a raw HTTP/2 server does with each connection. See
/// [`spawn_raw_h2`]. Each script but `GoAwayAtOnce` reads the client's
/// preface, and sends its first `SETTINGS` in reply to the client's, which
/// h2 writes in the first poll of its connection's task, so they can't
/// arrive before then. `LateSettings` holds them until `raise` instead. It
/// acknowledges the client's `SETTINGS` once its own are out, and reports
/// each request's stream ID as its `HEADERS` arrive. It records the client
/// `SETTINGS` it reads, the stream limit of each `SETTINGS` it sends, and
/// which of those the client has acknowledged.
#[derive(Clone, Copy, Debug)]
pub enum RawScript {
    /// Sends `SETTINGS` for one stream. It holds each request, and answers
    /// both `:status 200` once it has two. [`RawH2::raise`] sends `SETTINGS`
    /// for two streams.
    RaiseToTwo,
    /// Sends `SETTINGS` for zero streams, which RFC 9113 §6.5.2 allows.
    /// [`RawH2::raise`] sends `SETTINGS` for one stream. It holds each
    /// request until then, and answers each `:status 200` from then on.
    ZeroThenOne,
    /// Sends no `SETTINGS` until [`RawH2::raise`], which sends its first, for
    /// one stream. It holds each request until then, and answers each
    /// `:status 200` from then on.
    LateSettings,
    /// On its first connection, sends `SETTINGS` for zero streams, and never
    /// raises them. On every later one, sends `SETTINGS` for one stream and
    /// answers each request `:status 200` at once.
    ZeroOnFirst,
    /// Sends `SETTINGS` and a `GOAWAY` for last stream 0 at once, before
    /// reading anything, and then holds the connection.
    GoAwayAtOnce,
}

/// How a scripted connection sets its stream limit and answers.
#[derive(Clone, Copy)]
struct Plan {
    /// The limit its first `SETTINGS`, sent in reply to the client's,
    /// advertise, or `None` to send them only on `raise`.
    first: Option<u8>,
    /// The limit `raise` sends, or `None` if `raise` does nothing.
    raised: Option<u8>,
    /// When it answers the requests it holds.
    answer: Answer,
}

/// When a scripted connection answers the requests it holds.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Answer {
    /// All of them, once it holds two.
    AtTwo,
    /// Each one, once `raise` has sent its `SETTINGS`.
    Raised,
    /// Each one, as it arrives.
    AtOnce,
}

/// A server that speaks HTTP/2 frame by frame, in plaintext with prior
/// knowledge, so a test chooses exactly when its `SETTINGS` arrive.
pub struct RawH2 {
    pub addr: SocketAddr,
    opened: mpsc::UnboundedReceiver<u32>,
    raise: watch::Sender<bool>,
    accepted: Arc<AtomicUsize>,
    seen: Arc<watch::Sender<SeenSettings>>,
}

/// What a raw HTTP/2 server has seen and sent of `SETTINGS`, over all its
/// connections.
#[derive(Default)]
struct SeenSettings {
    /// The client `SETTINGS` it has read, not counting ACKs.
    client: usize,
    /// The stream limit of each `SETTINGS` it has sent, in the order sent.
    advertised: Vec<u8>,
    /// The stream limit of each of its `SETTINGS` the client has
    /// acknowledged, in the order the ACKs arrived.
    acked: Vec<u8>,
}

impl RawH2 {
    /// Waits for the next request `HEADERS`, and gives its stream ID. Panics
    /// after [`TIMEOUT`], so a stream that never opens fails the test
    /// instead of hanging it.
    pub async fn stream_opened(&mut self) -> u32 {
        tokio::time::timeout(TIMEOUT, self.opened.recv())
            .await
            .expect("a stream opened")
            .expect("the server ended")
    }

    /// The stream ID of every request `HEADERS` that has arrived and that
    /// [`RawH2::stream_opened`] hasn't given yet, in arrival order, without
    /// waiting.
    pub fn opened_now(&mut self) -> Vec<u32> {
        std::iter::from_fn(|| self.opened.try_recv().ok()).collect()
    }

    /// Sends the `SETTINGS` its script sends on `raise`, on each connection.
    pub fn raise(&self) {
        self.raise.send_replace(true);
    }

    /// The TCP connections the server has accepted so far.
    pub fn accepted(&self) -> usize {
        self.accepted.load(Ordering::SeqCst)
    }

    /// Waits until the server has read the client's `SETTINGS`, which h2
    /// writes in the first poll of the connection's task.
    pub async fn client_settings(&self) {
        self.wait_until(|seen| seen.client > 0).await;
    }

    /// Waits until the client has acknowledged `SETTINGS` of the server's
    /// that allowed zero streams. h2 applies `SETTINGS` in the step that
    /// queues their ACK, so h2's limit is zero by then.
    pub async fn zero_acked(&self) {
        self.wait_until(|seen| seen.acked.contains(&0)).await;
    }

    /// The stream limit of each `SETTINGS` the server has sent so far, on
    /// every connection, in the order sent.
    pub fn advertised(&self) -> Vec<u8> {
        self.seen.borrow().advertised.clone()
    }

    /// Waits until what the server has seen makes `done` true.
    async fn wait_until(&self, done: impl FnMut(&SeenSettings) -> bool) {
        // `self` holds the sender, so the wait can't fail.
        let _ = self.seen.subscribe().wait_for(done).await;
    }
}

/// Runs `script` on every connection it accepts.
pub async fn spawn_raw_h2(script: RawScript) -> RawH2 {
    let listener = bind().await;
    let addr = listener.local_addr().unwrap();
    let (opened_tx, opened) = mpsc::unbounded_channel();
    let (raise, raise_rx) = watch::channel(false);
    let accepted = Arc::new(AtomicUsize::new(0));
    let count = accepted.clone();
    let seen = Arc::new(watch::Sender::new(SeenSettings::default()));
    let record = seen.clone();
    tokio::spawn(async move {
        while let Ok((tcp, _)) = listener.accept().await {
            let first = count.fetch_add(1, Ordering::SeqCst) == 0;
            let plan = match script {
                RawScript::RaiseToTwo => Plan {
                    first: Some(1),
                    raised: Some(2),
                    answer: Answer::AtTwo,
                },
                RawScript::ZeroThenOne => Plan {
                    first: Some(0),
                    raised: Some(1),
                    answer: Answer::Raised,
                },
                RawScript::LateSettings => Plan {
                    first: None,
                    raised: Some(1),
                    answer: Answer::Raised,
                },
                RawScript::ZeroOnFirst => Plan {
                    first: Some(if first { 0 } else { 1 }),
                    raised: None,
                    answer: Answer::AtOnce,
                },
                RawScript::GoAwayAtOnce => {
                    tokio::spawn(goaway_at_once(tcp));
                    continue;
                }
            };
            let (opened, raise) = (opened_tx.clone(), raise_rx.clone());
            tokio::spawn(scripted(tcp, plan, opened, raise, record.clone()));
        }
    });
    RawH2 {
        addr,
        opened,
        raise,
        accepted,
        seen,
    }
}

const SETTINGS: u8 = 0x4;
const HEADERS: u8 = 0x1;
const ACK: u8 = 0x1;

/// `SETTINGS` with `MAX_CONCURRENT_STREAMS` (0x3) set to `streams`.
fn max_streams(streams: u8) -> [u8; 15] {
    [0, 0, 6, SETTINGS, 0, 0, 0, 0, 0, 0, 0x3, 0, 0, 0, streams]
}

/// A `SETTINGS` ACK.
const SETTINGS_ACK: [u8; 9] = [0, 0, 0, SETTINGS, ACK, 0, 0, 0, 0];

/// Sends `SETTINGS` for `limit` streams, and records them as sent, and as
/// owed an ACK in `unacked`.
async fn advertise(
    stream: &TcpStream,
    limit: u8,
    unacked: &mut VecDeque<u8>,
    seen: &watch::Sender<SeenSettings>,
) {
    write_all(stream, &max_streams(limit)).await;
    unacked.push_back(limit);
    seen.send_modify(|seen| seen.advertised.push(limit));
}

/// Answers each stream in `held` with `:status 200`, which ends it, and
/// empties `held`.
async fn answer_held(stream: &TcpStream, held: &mut Vec<u32>) {
    for id in held.drain(..) {
        // HEADERS with END_STREAM and END_HEADERS: `:status: 200` (HPACK
        // index 8).
        let [a, b, c, d] = id.to_be_bytes();
        write_all(stream, &[0, 0, 1, HEADERS, 0x5, a, b, c, d, 0x88]).await;
    }
}

/// A script's `plan` on one connection. It records what it sees and sends
/// of `SETTINGS` in `seen`.
async fn scripted(
    stream: TcpStream,
    plan: Plan,
    opened: mpsc::UnboundedSender<u32>,
    mut raise: watch::Receiver<bool>,
    seen: Arc<watch::Sender<SeenSettings>>,
) {
    let stream = Arc::new(stream);
    if read_exact(&stream, 24).await.len() < 24 {
        return;
    }
    // Frames are read on a task of their own, so waiting for `raise` never
    // cuts a frame in half.
    let (frames_tx, mut frames) = mpsc::unbounded_channel();
    let reader = stream.clone();
    tokio::spawn(async move {
        loop {
            let header = read_exact(&reader, 9).await;
            if header.len() < 9 {
                return;
            }
            let len = u32::from_be_bytes([0, header[0], header[1], header[2]]);
            read_exact(&reader, len as usize).await;
            let id = u32::from_be_bytes([header[5], header[6], header[7], header[8]]) & !(1 << 31);
            if frames_tx.send((header[3], header[4], id)).is_err() {
                return;
            }
        }
    });
    // The server's own `SETTINGS` go first, so the client's ACK waits for
    // them.
    let mut settings_out = false;
    let mut acks_owed = 0;
    // The limits of the server's `SETTINGS` the client hasn't acknowledged
    // yet. It acknowledges them in the order they were sent.
    let mut unacked = VecDeque::new();
    let mut held = Vec::new();
    let mut raised = false;
    let mut listening = plan.raised.is_some();
    loop {
        tokio::select! {
            frame = frames.recv() => match frame {
                None => return,
                Some((SETTINGS, flags, _)) if flags & ACK == 0 => {
                    seen.send_modify(|seen| seen.client += 1);
                    if !settings_out && let Some(limit) = plan.first {
                        advertise(&stream, limit, &mut unacked, &seen).await;
                        settings_out = true;
                    }
                    if settings_out {
                        write_all(&stream, &SETTINGS_ACK).await;
                    } else {
                        acks_owed += 1;
                    }
                }
                Some((SETTINGS, _, _)) => {
                    if let Some(limit) = unacked.pop_front() {
                        seen.send_modify(|seen| seen.acked.push(limit));
                    }
                }
                Some((HEADERS, _, id)) => {
                    held.push(id);
                    let _ = opened.send(id);
                    let due = match plan.answer {
                        Answer::AtTwo => held.len() == 2,
                        Answer::Raised => raised,
                        Answer::AtOnce => true,
                    };
                    if due {
                        answer_held(&stream, &mut held).await;
                    }
                }
                Some(_) => {}
            },
            up = async { raise.wait_for(|up| *up).await.is_ok() }, if listening => {
                listening = false;
                if up && let Some(limit) = plan.raised {
                    raised = true;
                    advertise(&stream, limit, &mut unacked, &seen).await;
                    if !settings_out {
                        settings_out = true;
                        for _ in 0..std::mem::take(&mut acks_owed) {
                            write_all(&stream, &SETTINGS_ACK).await;
                        }
                    }
                    if plan.answer == Answer::Raised {
                        answer_held(&stream, &mut held).await;
                    }
                }
            }
        }
    }
}

/// The `GoAwayAtOnce` script on one connection.
fn goaway_at_once(stream: TcpStream) -> BoxFuture {
    Box::pin(async move {
        #[rustfmt::skip]
        let frames: &[u8] = &[
            // SETTINGS, empty
            0, 0, 0, SETTINGS, 0, 0, 0, 0, 0,
            // GOAWAY: last stream 0, NO_ERROR
            0, 0, 8, 0x7, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
        ];
        write_all(&stream, frames).await;
        let _held = stream;
        pending::<()>().await;
    })
}

/// `SETTINGS` that allow no stream.
#[rustfmt::skip]
const NO_STREAMS: &[u8] = &[0, 0, 6, SETTINGS, 0, 0, 0, 0, 0, 0, 3, 0, 0, 0, 0];

/// A `GOAWAY` for last stream 0, with `NO_ERROR`.
#[rustfmt::skip]
const GOAWAY_ZERO: &[u8] = &[0, 0, 8, 0x7, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];

/// A server that refuses every HTTP/2 connection. See [`spawn_refusing_h2`].
pub struct Refusing {
    pub addr: SocketAddr,
    accepted: watch::Receiver<usize>,
    open: watch::Sender<bool>,
}

impl Refusing {
    /// The TCP connections the server has accepted so far.
    pub fn accepted(&self) -> usize {
        *self.accepted.borrow()
    }

    /// Waits until the server has accepted `count` TCP connections.
    pub async fn arrived(&self, count: usize) {
        // The listener's task holds the sender.
        let _ = self
            .accepted
            .clone()
            .wait_for(|accepted| *accepted >= count)
            .await;
    }

    /// Lets the server start TLS handshakes.
    pub fn open(&self) {
        self.open.send_replace(true);
    }
}

/// Refuses every HTTP/2 connection, so no request ever reaches it. Over TLS
/// offering only `h2` with a leaf from `ca`, it sends `SETTINGS` that allow
/// no stream, waits for the client to acknowledge them, which h2 does once
/// the connection's task runs, and then sends a `GOAWAY` for last stream 0
/// and holds the connection. It starts no TLS handshake until
/// [`Refusing::open`], so no connect ends before then. After that, each
/// connection but the first is held, before its TLS handshake, until the
/// next one arrives.
pub async fn spawn_refusing_h2(ca: &TestCa) -> Refusing {
    let acceptor = tls_acceptor(ca.leaf_for_ip(LOCALHOST), &[b"h2"]);
    let listener = bind().await;
    let addr = listener.local_addr().unwrap();
    let (count, accepted) = watch::channel(0_usize);
    let (open, opened) = watch::channel(false);
    tokio::spawn(async move {
        while let Ok((tcp, _)) = listener.accept().await {
            let mut nth = 0;
            count.send_modify(|count| {
                nth = *count;
                *count += 1;
            });
            let (acceptor, mut later, mut opened) =
                (acceptor.clone(), count.subscribe(), opened.clone());
            tokio::spawn(async move {
                // `Refusing` holds the sender.
                if opened.wait_for(|open| *open).await.is_err() {
                    return;
                }
                if nth > 0 {
                    // The sender lives as long as the listener's task.
                    let _ = later.wait_for(|count| *count > nth + 1).await;
                }
                if let Ok(tls) = acceptor.accept(tcp).await {
                    refuse(tls).await;
                }
            });
        }
    });
    Refusing {
        addr,
        accepted,
        open,
    }
}

/// One connection of [`spawn_refusing_h2`]'s.
async fn refuse<S: AsyncRead + AsyncWrite + Unpin>(mut stream: S) {
    if stream.write_all(NO_STREAMS).await.is_err() || stream.flush().await.is_err() {
        return;
    }
    if !settings_acked(&mut stream).await {
        return;
    }
    if stream.write_all(GOAWAY_ZERO).await.is_ok() {
        let _ = stream.flush().await;
    }
    let _held = stream;
    pending::<()>().await;
}

/// Reads the client's preface and its frames until the `ACK` of the
/// server's `SETTINGS`. Gives false if the client is gone first.
async fn settings_acked<S: AsyncRead + Unpin>(stream: &mut S) -> bool {
    let mut preface = [0; 24];
    if stream.read_exact(&mut preface).await.is_err() {
        return false;
    }
    loop {
        let mut head = [0; 9];
        if stream.read_exact(&mut head).await.is_err() {
            return false;
        }
        let len = usize::from(head[0]) << 16 | usize::from(head[1]) << 8 | usize::from(head[2]);
        let mut payload = vec![0; len];
        if stream.read_exact(&mut payload).await.is_err() {
            return false;
        }
        if head[3] == SETTINGS && head[4] & ACK != 0 {
            return true;
        }
    }
}

// ---- Part uploads ----

/// How much of a request body an [`UploadStaller`] had read when it stopped.
pub struct UploadRead {
    /// The request's `content-length`.
    pub declared: u64,
    /// The body bytes read when the server stopped reading.
    pub read: u64,
}

/// A server that reads 1 MiB of a request body and then stops reading, until
/// told to read again. See [`spawn_upload_staller`].
pub struct UploadStaller {
    pub addr: SocketAddr,
    stopped: oneshot::Receiver<UploadRead>,
    resume: Option<oneshot::Sender<()>>,
    total: oneshot::Receiver<u64>,
}

impl UploadStaller {
    /// Waits until the server has stopped reading, and gives what it had
    /// read by then.
    pub async fn stopped(&mut self) -> UploadRead {
        (&mut self.stopped)
            .await
            .expect("the server stopped reading")
    }

    /// Lets the server read again, to the end of the stream or of the
    /// declared body, and gives how many body bytes arrived in all.
    pub async fn rest(&mut self) -> u64 {
        if let Some(resume) = self.resume.take() {
            let _ = resume.send(());
        }
        (&mut self.total)
            .await
            .expect("the server reports its total")
    }
}

/// Serves one plaintext HTTP/1.1 connection. It reads the request head and
/// its `content-length`, then at least 1 MiB of the body, and stops reading
/// without a word. It reads again only when [`UploadStaller::rest`] is
/// called, and then reads to the end of the stream or of the declared body.
///
/// Its receive buffer is small and fixed, so once it stops reading, its
/// kernel soon stops taking the client's bytes. With the default buffer,
/// Linux goes on taking a little about every 100 ms, for a second or more,
/// and each bit lets one of the client's writes finish.
pub async fn spawn_upload_staller() -> UploadStaller {
    let socket = TcpSocket::new_v4().unwrap();
    socket.set_recv_buffer_size(64 * 1024).unwrap();
    socket.bind((LOCALHOST, 0).into()).unwrap();
    let listener = socket.listen(16).unwrap();
    let addr = listener.local_addr().unwrap();
    let (stopped_tx, stopped) = oneshot::channel();
    let (resume, resumed) = oneshot::channel();
    let (total_tx, total) = oneshot::channel();
    tokio::spawn(async move {
        let Ok((stream, _)) = listener.accept().await else {
            return;
        };
        let (head, mut read) = read_head_and_start(&stream).await;
        let declared = content_length(&head);
        let mut buf = vec![0; 64 * 1024];
        while read < MIB && read < declared {
            let got = read_some(&stream, &mut buf).await;
            if got == 0 {
                break;
            }
            read += got as u64;
        }
        let _ = stopped_tx.send(UploadRead { declared, read });
        if resumed.await.is_err() {
            return;
        }
        while read < declared {
            let got = read_some(&stream, &mut buf).await;
            if got == 0 {
                break;
            }
            read += got as u64;
        }
        let _ = total_tx.send(read);
        pending::<()>().await;
    });
    UploadStaller {
        addr,
        stopped,
        resume: Some(resume),
        total,
    }
}

/// Reads until the end of a request head, or until the stream ends. It gives
/// the head and how many bytes after it, which are body, it also read.
async fn read_head_and_start(stream: &TcpStream) -> (Vec<u8>, u64) {
    let mut seen = Vec::new();
    let mut buf = [0; 4096];
    loop {
        if let Some(end) = seen.windows(4).position(|w| w == b"\r\n\r\n") {
            let body = (seen.len() - (end + 4)) as u64;
            seen.truncate(end + 4);
            return (seen, body);
        }
        let read = read_some(stream, &mut buf).await;
        if read == 0 {
            return (seen, 0);
        }
        seen.extend_from_slice(&buf[..read]);
    }
}

/// The head's `content-length`, or 0 if it has none.
fn content_length(head: &[u8]) -> u64 {
    String::from_utf8_lossy(head)
        .lines()
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.eq_ignore_ascii_case("content-length")
                .then(|| value.trim().parse().ok())
                .flatten()
        })
        .unwrap_or(0)
}
