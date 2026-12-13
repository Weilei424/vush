//! The attempt loop, driven by a scripted executor.

use std::collections::VecDeque;
use std::pin::pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Waker};
use std::time::{Duration, Instant};

use vush_core::plan::{MAX_DURATION, RetryPolicy};
use vush_core::protocol::http::{
    HttpExecutor, HttpHop, HttpRequest, HttpResponse, RequestUrl, WireVersion,
};
use vush_core::protocol::{BodySizes, Failure, FailureKind, FailureStage, HopTiming, Outcome};
use vush_core::runner::{AttemptResult, StepPolicy, StepResult, Timer, run_attempt, run_step};

/// Polls a future once. The fake never waits, so one poll finishes it.
fn block_on<F: Future>(future: F) -> F::Output {
    let mut future = pin!(future);
    let mut context = Context::from_waker(Waker::noop());
    match future.as_mut().poll(&mut context) {
        Poll::Ready(output) => output,
        Poll::Pending => panic!("the fake executor never waits"),
    }
}

fn assert_send<T: Send>(_: &T) {}

/// A simulated clock: a fixed start, plus the time the fakes let pass.
#[derive(Clone)]
struct Clock {
    start: Instant,
    passed: Arc<Mutex<Duration>>,
}

impl Clock {
    fn new() -> Self {
        Self {
            start: Instant::now(),
            passed: Arc::default(),
        }
    }

    fn now(&self) -> Instant {
        self.start + *self.passed.lock().unwrap()
    }

    fn advance(&self, by: Duration) {
        *self.passed.lock().unwrap() += by;
    }
}

/// Gives each `send` its scripted hop, and each `follow` its scripted answer.
/// Its clock moves only when a fake moves it: by each hop's `timing.total`
/// as the hop is sent, by each scripted follow time as `follow` answers, by
/// each wait of a timer from [`ScriptedExecutor::timer`], by each read of
/// a timer from [`ScriptedExecutor::ticking_timer`], and as each `send` of
/// a fake from [`ScriptedExecutor::checking`] starts.
struct ScriptedExecutor {
    hops: Mutex<VecDeque<HttpHop>>,
    follows: Mutex<VecDeque<Result<Option<HttpRequest>, Failure>>>,
    /// How long each `follow` takes, in order, and no time once they run out.
    follow_times: Mutex<VecDeque<Duration>>,
    clock: Clock,
    /// The time left before each `send`'s deadline as it starts, on the
    /// fake's clock, or `Duration::MAX` with no deadline.
    timeouts: Mutex<Vec<Duration>>,
    /// The deadline each `send` got.
    deadlines: Mutex<Vec<Option<Instant>>>,
    /// When set, each `send` first lets this pass, as a thread paused before
    /// the executor reads its clock would see, and then checks its deadline
    /// there, as a real executor does: one at or past it fails as `timeout`
    /// in `prepare`, sends nothing and uses no scripted hop.
    entry: Option<Duration>,
    /// The clock's time as each request goes out, which is as its `send`
    /// starts. A `send` that sent nothing isn't here.
    sent_at: Mutex<Vec<Instant>>,
    urls: Mutex<Vec<RequestUrl>>,
    /// Where each sent request's URL text lives, so a copy shows.
    url_addresses: Mutex<Vec<usize>>,
    follow_calls: AtomicUsize,
}

impl ScriptedExecutor {
    fn new(hops: Vec<HttpHop>, follows: Vec<Result<Option<HttpRequest>, Failure>>) -> Self {
        Self {
            hops: Mutex::new(hops.into()),
            follows: Mutex::new(follows.into()),
            follow_times: Mutex::new(VecDeque::new()),
            clock: Clock::new(),
            timeouts: Mutex::new(Vec::new()),
            deadlines: Mutex::new(Vec::new()),
            entry: None,
            sent_at: Mutex::new(Vec::new()),
            urls: Mutex::new(Vec::new()),
            url_addresses: Mutex::new(Vec::new()),
            follow_calls: AtomicUsize::new(0),
        }
    }

    /// The same, where the `follow` calls take `times`, in order.
    fn with_follow_times(self, times: Vec<Duration>) -> Self {
        *self.follow_times.lock().unwrap() = times.into();
        self
    }

    /// The same, where each `send` checks its deadline at entry, `pause`
    /// after it is called (see [`ScriptedExecutor::entry`]).
    fn checking(self, pause: Duration) -> Self {
        Self {
            entry: Some(pause),
            ..self
        }
    }

    /// A timer on this executor's clock.
    fn timer(&self) -> RecordingTimer {
        RecordingTimer {
            clock: self.clock.clone(),
            sleeps: Mutex::new(Vec::new()),
            cost: Duration::ZERO,
            tick: Duration::ZERO,
            lag: Duration::ZERO,
        }
    }

    /// A timer on this executor's clock whose every wait takes `cost` more
    /// than it was asked for.
    fn costly_timer(&self, cost: Duration) -> RecordingTimer {
        RecordingTimer {
            cost,
            ..self.timer()
        }
    }

    /// A timer on this executor's clock whose every read first lets `tick`
    /// pass, as a thread paused just before each read would see.
    fn ticking_timer(&self, tick: Duration) -> RecordingTimer {
        RecordingTimer {
            tick,
            ..self.timer()
        }
    }

    /// A timer on this executor's clock whose every wait is armed `lag`
    /// after it is asked for, as a thread paused between deciding a wait and
    /// arming it would see.
    fn lagging_timer(&self, lag: Duration) -> RecordingTimer {
        RecordingTimer {
            lag,
            ..self.timer()
        }
    }

    fn timeouts(&self) -> Vec<Duration> {
        self.timeouts.lock().unwrap().clone()
    }

    fn deadlines(&self) -> Vec<Option<Instant>> {
        self.deadlines.lock().unwrap().clone()
    }

    fn sent_at(&self) -> Vec<Instant> {
        self.sent_at.lock().unwrap().clone()
    }

    fn urls(&self) -> Vec<RequestUrl> {
        self.urls.lock().unwrap().clone()
    }

    fn url_addresses(&self) -> Vec<usize> {
        self.url_addresses.lock().unwrap().clone()
    }

    fn follow_calls(&self) -> usize {
        self.follow_calls.load(Ordering::SeqCst)
    }
}

/// Where `request`'s URL text lives. A copy of the request has its own.
fn url_address(request: &HttpRequest) -> usize {
    match &request.url {
        RequestUrl::Absolute(url) => url.as_ptr() as usize,
        RequestUrl::Joined { base, .. } => base.as_ptr() as usize,
    }
}

impl HttpExecutor for ScriptedExecutor {
    type Session = ();

    fn new_session(&self) {}

    async fn send(
        &self,
        _session: &mut (),
        request: &HttpRequest,
        deadline: Option<Instant>,
    ) -> HttpHop {
        self.urls.lock().unwrap().push(request.url.clone());
        self.url_addresses
            .lock()
            .unwrap()
            .push(url_address(request));
        if let Some(pause) = self.entry {
            self.clock.advance(pause);
        }
        let entry = self.clock.now();
        self.deadlines.lock().unwrap().push(deadline);
        let left = deadline.map_or(Duration::MAX, |deadline| {
            deadline.saturating_duration_since(entry)
        });
        self.timeouts.lock().unwrap().push(left);
        if self.entry.is_some() && deadline.is_some_and(|deadline| entry >= deadline) {
            return failed(FailureKind::Timeout, FailureStage::Prepare, 0);
        }
        self.sent_at.lock().unwrap().push(entry);
        let hop = self
            .hops
            .lock()
            .unwrap()
            .pop_front()
            .expect("a hop is scripted for every send");
        self.clock.advance(hop.timing.total);
        hop
    }

    fn follow(
        &self,
        _request: &HttpRequest,
        _response: &HttpResponse,
    ) -> Result<Option<HttpRequest>, Failure> {
        self.follow_calls.fetch_add(1, Ordering::SeqCst);
        if let Some(time) = self.follow_times.lock().unwrap().pop_front() {
            self.clock.advance(time);
        }
        self.follows
            .lock()
            .unwrap()
            .pop_front()
            .expect("an answer is scripted for every follow")
    }
}

fn timing(total_secs: u64) -> HopTiming {
    HopTiming {
        to_headers: None,
        total: Duration::from_secs(total_secs),
        setup: None,
    }
}

fn answered(status: u16, total_secs: u64) -> HttpHop {
    HttpHop {
        timing: timing(total_secs),
        connection: None,
        sizes: BodySizes::default(),
        outcome: Ok(HttpResponse {
            status,
            version: WireVersion::Http11,
            headers: Vec::new(),
            body: Vec::new(),
            truncated: false,
        }),
    }
}

fn failure(kind: FailureKind, stage: FailureStage) -> Failure {
    Failure {
        kind,
        stage,
        message: "scripted",
    }
}

fn failed(kind: FailureKind, stage: FailureStage, total_secs: u64) -> HttpHop {
    HttpHop {
        timing: timing(total_secs),
        connection: None,
        sizes: BodySizes::default(),
        outcome: Err(failure(kind, stage)),
    }
}

fn request() -> HttpRequest {
    HttpRequest {
        method: "GET".parse().expect("GET is a method"),
        url: RequestUrl::Absolute("http://127.0.0.1/".to_string()),
        query: Vec::new(),
        headers: Vec::new(),
        body: None,
    }
}

const THIRTY: Duration = Duration::from_secs(30);

fn next() -> Result<Option<HttpRequest>, Failure> {
    Ok(Some(request()))
}

fn secs(n: u64) -> Duration {
    Duration::from_secs(n)
}

/// Runs one attempt of `request()` on `fake`, timed on its clock.
fn attempt(fake: &ScriptedExecutor, timeout: Duration, redirects: u32) -> AttemptResult {
    block_on(run_attempt(
        fake,
        &fake.timer(),
        &mut (),
        &request(),
        timeout,
        redirects,
    ))
}

#[test]
fn one_hop_without_a_redirect_returns_its_response() {
    let fake = ScriptedExecutor::new(vec![answered(200, 1)], vec![Ok(None)]);
    let timer = fake.timer();
    let mut session = ();
    let request = request();
    let future = run_attempt(&fake, &timer, &mut session, &request, THIRTY, 5);
    assert_send(&future);
    let result = block_on(future);
    assert_eq!(result.record.hops().len(), 1);
    assert_eq!(
        result.record.outcome(),
        Outcome::Response {
            status: 200,
            truncated: false
        }
    );
    assert_eq!(result.response.unwrap().status, 200);
}

#[test]
fn a_followed_chain_records_every_hop() {
    let fake = ScriptedExecutor::new(
        vec![answered(302, 1), answered(302, 1), answered(200, 1)],
        vec![next(), next(), Ok(None)],
    );
    let result = attempt(&fake, THIRTY, 5);
    assert_eq!(result.record.hops().len(), 3);
    assert_eq!(fake.follow_calls(), 3);
    assert_eq!(result.response.unwrap().status, 200);
}

#[test]
fn redirects_zero_returns_the_3xx_without_calling_follow() {
    let fake = ScriptedExecutor::new(vec![answered(302, 1)], vec![]);
    let result = attempt(&fake, THIRTY, 0);
    assert_eq!(result.record.hops().len(), 1);
    assert_eq!(result.response.unwrap().status, 302);
    assert_eq!(fake.follow_calls(), 0);
}

#[test]
fn an_exhausted_limit_ends_with_too_many_redirects() {
    let fake = ScriptedExecutor::new(
        vec![answered(302, 1), answered(302, 1), answered(302, 1)],
        vec![next(), next(), next()],
    );
    let result = attempt(&fake, THIRTY, 2);
    assert_eq!(result.record.hops().len(), 3);
    assert_eq!(
        result.record.outcome(),
        Outcome::Failed {
            kind: FailureKind::TooManyRedirects,
            stage: FailureStage::Prepare
        }
    );
    assert!(result.response.is_none());
}

#[test]
fn a_rejected_redirect_ends_the_attempt() {
    let fake = ScriptedExecutor::new(
        vec![answered(302, 1)],
        vec![Err(failure(
            FailureKind::InvalidRedirect,
            FailureStage::Prepare,
        ))],
    );
    let result = attempt(&fake, THIRTY, 5);
    assert_eq!(result.record.hops().len(), 1);
    assert_eq!(
        result.record.outcome(),
        Outcome::Failed {
            kind: FailureKind::InvalidRedirect,
            stage: FailureStage::Prepare
        }
    );
    assert!(result.response.is_none());
}

#[test]
fn a_failed_hop_ends_the_attempt_without_follow() {
    let fake = ScriptedExecutor::new(
        vec![failed(FailureKind::Connect, FailureStage::Connect, 1)],
        vec![],
    );
    let result = attempt(&fake, THIRTY, 5);
    assert_eq!(result.record.hops().len(), 1);
    assert_eq!(
        result.record.outcome(),
        Outcome::Failed {
            kind: FailureKind::Connect,
            stage: FailureStage::Connect
        }
    );
    assert_eq!(fake.follow_calls(), 0);
    assert!(result.response.is_none());
}

#[test]
fn each_hop_gets_the_time_left() {
    let fake = ScriptedExecutor::new(
        vec![answered(302, 3), answered(302, 4), answered(200, 1)],
        vec![next(), next(), Ok(None)],
    );
    attempt(&fake, secs(10), 5);
    assert_eq!(fake.timeouts(), [secs(10), secs(7), secs(3)]);
}

#[test]
fn no_time_left_ends_with_timeout_before_another_hop() {
    let fake = ScriptedExecutor::new(
        vec![answered(302, 3), answered(302, 4)],
        vec![next(), next()],
    );
    let result = attempt(&fake, secs(7), 5);
    assert_eq!(result.record.hops().len(), 2);
    assert_eq!(
        result.record.outcome(),
        Outcome::Failed {
            kind: FailureKind::Timeout,
            stage: FailureStage::Prepare
        }
    );
    assert_eq!(fake.timeouts(), [secs(7), secs(4)]);
    assert!(result.response.is_none());
}

/// The caller's clock times the whole attempt, so time that passes outside
/// every hop, here in `follow`, is charged too.
#[test]
fn time_between_hops_is_charged() {
    let fake = ScriptedExecutor::new(
        vec![answered(302, 3), answered(302, 2), answered(200, 1)],
        vec![next(), next(), Ok(None)],
    )
    .with_follow_times(vec![secs(1), secs(4)]);
    let result = attempt(&fake, secs(10), 5);
    // 3 s in the first hop and 1 s in its `follow` leave 6 s. The second
    // hop's 2 s and its `follow`'s 4 s use up the rest, so the third hop is
    // never sent.
    assert_eq!(fake.timeouts(), [secs(10), secs(6)]);
    assert_eq!(result.record.hops().len(), 2);
    assert_eq!(
        result.record.outcome(),
        Outcome::Failed {
            kind: FailureKind::Timeout,
            stage: FailureStage::Prepare
        }
    );
    assert!(result.response.is_none());
}

/// The attempt sends the caller's own request, not a copy, so no time passes
/// copying it, a large body and all, before the attempt's clock starts.
#[test]
fn an_attempt_sends_the_callers_request_as_it_is() {
    let fake = ScriptedExecutor::new(vec![answered(200, 1)], vec![Ok(None)]);
    let request = request();
    let result = block_on(run_attempt(
        &fake,
        &fake.timer(),
        &mut (),
        &request,
        THIRTY,
        5,
    ));
    assert_eq!(result.response.unwrap().status, 200);
    assert_eq!(fake.url_addresses(), [url_address(&request)]);
}

/// A response that ends the chain is checked against the deadline too: one
/// whose `follow` runs past it is a timeout, not a response. The hop's 3 s
/// and its `follow`'s 8 s are past 10 s.
#[test]
fn a_response_that_ends_the_chain_past_the_deadline_is_a_timeout() {
    let fake = ScriptedExecutor::new(vec![answered(302, 3)], vec![Ok(None)])
        .with_follow_times(vec![secs(8)]);
    let result = attempt(&fake, secs(10), 5);
    assert_eq!(result.record.hops().len(), 1);
    assert_eq!(
        result.record.outcome(),
        Outcome::Failed {
            kind: FailureKind::Timeout,
            stage: FailureStage::Prepare
        }
    );
    assert!(result.response.is_none());
}

/// With no redirects to follow, the one response is checked against the
/// deadline on the caller's clock as well. A response with time to spare is
/// the attempt's.
#[test]
fn a_response_with_no_redirects_past_the_deadline_is_a_timeout() {
    let fake = ScriptedExecutor::new(vec![answered(200, 12)], vec![]);
    let result = attempt(&fake, secs(10), 0);
    assert_eq!(
        result.record.outcome(),
        Outcome::Failed {
            kind: FailureKind::Timeout,
            stage: FailureStage::Prepare
        }
    );
    assert!(result.response.is_none());

    // At exactly the deadline no time is left, as the executor's own
    // deadline counts it.
    let fake = ScriptedExecutor::new(vec![answered(200, 10)], vec![]);
    let result = attempt(&fake, secs(10), 0);
    assert_eq!(
        result.record.outcome(),
        Outcome::Failed {
            kind: FailureKind::Timeout,
            stage: FailureStage::Prepare
        }
    );

    let fake = ScriptedExecutor::new(vec![answered(200, 9)], vec![]);
    let result = attempt(&fake, secs(10), 0);
    assert_eq!(result.response.unwrap().status, 200);
}

/// The plan's checks keep a timeout over 30 days out of a plan, but
/// `run_attempt` lowers one passed to it directly to the cap, so the attempt
/// still has a deadline: the second hop gets what the first left of it.
#[test]
fn a_hand_built_timeout_is_held_to_the_cap() {
    let fake = ScriptedExecutor::new(
        vec![answered(302, 3), answered(200, 1)],
        vec![next(), Ok(None)],
    );
    let result = attempt(&fake, Duration::MAX, 5);
    let three = Duration::from_secs(3);
    assert_eq!(fake.timeouts(), [MAX_DURATION, MAX_DURATION - three]);
    assert_eq!(result.response.unwrap().status, 200);
}

/// The plan's checks keep a limit over 20 out of a plan, but `run_attempt`
/// holds one passed to it directly to the cap too. One more hop is scripted
/// than the cap allows, so an attempt past it shows.
#[test]
fn a_hand_built_redirect_limit_is_held_to_the_cap() {
    let fake = ScriptedExecutor::new(
        vec![answered(302, 0); 22],
        (0..22).map(|_| next()).collect(),
    );
    let result = attempt(&fake, THIRTY, 21);
    assert_eq!(result.record.hops().len(), 21);
    assert_eq!(fake.follow_calls(), 21);
    assert_eq!(
        result.record.outcome(),
        Outcome::Failed {
            kind: FailureKind::TooManyRedirects,
            stage: FailureStage::Prepare
        }
    );
    assert!(result.response.is_none());
}

/// A timer on a fake's clock. It records each wait, and lets the wait's time,
/// plus `cost`, pass at once. Each read of the clock first lets `tick` pass,
/// and each wait is armed `lag` after it is asked for.
struct RecordingTimer {
    clock: Clock,
    sleeps: Mutex<Vec<Duration>>,
    cost: Duration,
    tick: Duration,
    lag: Duration,
}

impl RecordingTimer {
    fn sleeps(&self) -> Vec<Duration> {
        self.sleeps.lock().unwrap().clone()
    }
}

impl Timer for RecordingTimer {
    async fn sleep(&self, duration: Duration) {
        self.clock.advance(self.lag);
        self.sleeps.lock().unwrap().push(duration);
        self.clock.advance(duration + self.cost);
    }

    async fn sleep_until(&self, deadline: Instant) {
        self.clock.advance(self.lag);
        let wait = deadline.saturating_duration_since(self.clock.now());
        self.sleeps.lock().unwrap().push(wait);
        self.clock.advance(wait + self.cost);
    }

    fn now(&self) -> Instant {
        self.clock.advance(self.tick);
        self.clock.now()
    }
}

fn to(url: &str) -> HttpRequest {
    HttpRequest {
        url: RequestUrl::Absolute(url.to_string()),
        ..request()
    }
}

fn post() -> HttpRequest {
    HttpRequest {
        method: "POST".parse().expect("POST is a method"),
        ..request()
    }
}

fn retrying(attempts: u32, backoff_ms: u64, allow: bool) -> StepPolicy {
    StepPolicy {
        timeout: THIRTY,
        redirects: 5,
        retry: Some(RetryPolicy {
            attempts,
            backoff: Duration::from_millis(backoff_ms),
            allow_non_idempotent: allow,
        }),
        deadline: None,
    }
}

fn once() -> StepPolicy {
    StepPolicy {
        timeout: THIRTY,
        redirects: 5,
        retry: None,
        deadline: None,
    }
}

/// A deadline `by` after the timer's clock now.
fn within(timer: &RecordingTimer, by: Duration) -> Option<Instant> {
    Some(timer.now() + by)
}

fn outcomes(result: &StepResult) -> Vec<Outcome> {
    result
        .record
        .attempts()
        .iter()
        .map(|attempt| attempt.outcome())
        .collect()
}

fn status(code: u16) -> Outcome {
    Outcome::Response {
        status: code,
        truncated: false,
    }
}

fn step(
    fake: &ScriptedExecutor,
    timer: &RecordingTimer,
    request: HttpRequest,
    policy: &StepPolicy,
) -> StepResult {
    block_on(run_step(fake, timer, &mut (), request, policy))
}

#[test]
fn without_retry_a_5xx_is_the_response() {
    let fake = ScriptedExecutor::new(vec![answered(503, 1)], vec![Ok(None)]);
    let timer = fake.timer();
    let result = step(&fake, &timer, request(), &once());
    assert_eq!(outcomes(&result), [status(503)]);
    assert_eq!(result.response.unwrap().status, 503);
    assert!(timer.sleeps().is_empty());
}

#[test]
fn a_5xx_then_a_2xx_takes_two_attempts() {
    let fake = ScriptedExecutor::new(
        vec![answered(503, 1), answered(200, 1)],
        vec![Ok(None), Ok(None)],
    );
    let timer = fake.timer();
    let result = step(&fake, &timer, request(), &retrying(2, 250, false));
    assert_eq!(outcomes(&result), [status(503), status(200)]);
    assert_eq!(result.response.unwrap().status, 200);
    assert_eq!(timer.sleeps(), [Duration::from_millis(250)]);
}

#[test]
fn transport_failures_are_retried() {
    let not_retried = [
        FailureKind::InvalidRequest,
        FailureKind::InvalidRedirect,
        FailureKind::TooManyRedirects,
    ];
    for kind in FailureKind::ALL {
        if not_retried.contains(&kind) {
            continue;
        }
        let fake = ScriptedExecutor::new(
            vec![failed(kind, FailureStage::Connect, 0), answered(200, 0)],
            vec![Ok(None)],
        );
        let timer = fake.timer();
        let result = step(&fake, &timer, request(), &retrying(2, 0, false));
        assert_eq!(result.record.attempts().len(), 2, "{kind:?}");
        assert_eq!(result.response.unwrap().status, 200, "{kind:?}");
    }
}

#[test]
fn request_and_redirect_errors_are_not_retried() {
    let one = |kind| Outcome::Failed {
        kind,
        stage: FailureStage::Prepare,
    };

    let fake = ScriptedExecutor::new(
        vec![failed(
            FailureKind::InvalidRequest,
            FailureStage::Prepare,
            0,
        )],
        vec![],
    );
    let timer = fake.timer();
    let result = step(&fake, &timer, request(), &retrying(3, 0, false));
    assert_eq!(outcomes(&result), [one(FailureKind::InvalidRequest)]);
    assert!(timer.sleeps().is_empty());

    let fake = ScriptedExecutor::new(
        vec![answered(302, 0)],
        vec![Err(failure(
            FailureKind::InvalidRedirect,
            FailureStage::Prepare,
        ))],
    );
    let timer = fake.timer();
    let result = step(&fake, &timer, request(), &retrying(3, 0, false));
    assert_eq!(outcomes(&result), [one(FailureKind::InvalidRedirect)]);
    assert!(timer.sleeps().is_empty());

    let fake = ScriptedExecutor::new(
        vec![answered(302, 0), answered(302, 0)],
        vec![next(), next()],
    );
    let mut policy = retrying(3, 0, false);
    policy.redirects = 1;
    let timer = fake.timer();
    let result = step(&fake, &timer, request(), &policy);
    assert_eq!(outcomes(&result), [one(FailureKind::TooManyRedirects)]);
    assert!(timer.sleeps().is_empty());
}

#[test]
fn client_errors_and_redirect_responses_are_not_retried() {
    let fake = ScriptedExecutor::new(vec![answered(404, 0)], vec![Ok(None)]);
    let result = step(&fake, &fake.timer(), request(), &retrying(3, 0, false));
    assert_eq!(result.record.attempts().len(), 1);
    assert_eq!(result.response.unwrap().status, 404);

    let fake = ScriptedExecutor::new(vec![answered(302, 0)], vec![]);
    let mut policy = retrying(3, 0, false);
    policy.redirects = 0;
    let result = step(&fake, &fake.timer(), request(), &policy);
    assert_eq!(result.record.attempts().len(), 1);
    assert_eq!(result.response.unwrap().status, 302);

    let mut truncated = answered(200, 0);
    truncated.outcome.as_mut().unwrap().truncated = true;
    let fake = ScriptedExecutor::new(vec![truncated], vec![Ok(None)]);
    let result = step(&fake, &fake.timer(), request(), &retrying(3, 0, false));
    assert_eq!(result.record.attempts().len(), 1);
    assert!(result.response.unwrap().truncated);
}

#[test]
fn every_attempt_is_made_and_the_last_5xx_is_the_response() {
    let fake = ScriptedExecutor::new(
        vec![answered(503, 0), answered(503, 0), answered(503, 0)],
        vec![Ok(None), Ok(None), Ok(None)],
    );
    let timer = fake.timer();
    let result = step(&fake, &timer, request(), &retrying(3, 100, false));
    assert_eq!(result.record.attempts().len(), 3);
    assert_eq!(timer.sleeps(), [Duration::from_millis(100); 2]);
    assert_eq!(result.response.unwrap().status, 503);
}

#[test]
fn non_idempotent_methods_retry_only_with_the_opt_in() {
    let fake = ScriptedExecutor::new(vec![answered(503, 0)], vec![Ok(None)]);
    let result = step(&fake, &fake.timer(), post(), &retrying(2, 0, false));
    assert_eq!(result.record.attempts().len(), 1);

    let fake = ScriptedExecutor::new(
        vec![answered(503, 0), answered(200, 0)],
        vec![Ok(None), Ok(None)],
    );
    let result = step(&fake, &fake.timer(), post(), &retrying(2, 0, true));
    assert_eq!(outcomes(&result), [status(503), status(200)]);
}

#[test]
fn the_original_method_decides() {
    let fake = ScriptedExecutor::new(
        vec![answered(303, 0), answered(503, 0)],
        vec![Ok(Some(to("http://127.0.0.1/next"))), Ok(None)],
    );
    let timer = fake.timer();
    let result = step(&fake, &timer, post(), &retrying(2, 0, false));
    assert_eq!(result.record.attempts().len(), 1);
    assert_eq!(result.record.attempts()[0].hops().len(), 2);
    assert_eq!(result.response.unwrap().status, 503);
}

#[test]
fn each_attempt_restarts_with_the_full_timeout() {
    let fake = ScriptedExecutor::new(
        vec![answered(302, 3), answered(503, 4), answered(200, 1)],
        vec![Ok(Some(to("http://127.0.0.1/next"))), Ok(None), Ok(None)],
    );
    let timer = fake.timer();
    let mut policy = retrying(2, 0, false);
    policy.timeout = Duration::from_secs(10);
    let result = step(&fake, &timer, request(), &policy);
    assert_eq!(fake.timeouts(), [secs(10), secs(7), secs(10)]);
    let absolute = |url: &str| RequestUrl::Absolute(url.to_string());
    assert_eq!(
        fake.urls(),
        [
            absolute("http://127.0.0.1/"),
            absolute("http://127.0.0.1/next"),
            absolute("http://127.0.0.1/")
        ]
    );
    assert_eq!(result.response.unwrap().status, 200);
}

#[test]
fn fewer_than_two_attempts_make_one() {
    for attempts in [1, 0] {
        let fake = ScriptedExecutor::new(vec![answered(503, 0)], vec![Ok(None)]);
        let timer = fake.timer();
        let result = step(&fake, &timer, request(), &retrying(attempts, 0, false));
        assert_eq!(result.record.attempts().len(), 1);
        assert!(timer.sleeps().is_empty());
    }
}

#[test]
fn a_zero_backoff_still_sleeps() {
    let fake = ScriptedExecutor::new(
        vec![answered(503, 0), answered(200, 0)],
        vec![Ok(None), Ok(None)],
    );
    let timer = fake.timer();
    step(&fake, &timer, request(), &retrying(2, 0, false));
    assert_eq!(timer.sleeps(), [Duration::ZERO]);
}

#[test]
fn the_largest_step_records_210_hops() {
    let mut hops = Vec::new();
    let mut follows = Vec::new();
    for _ in 0..10 {
        for _ in 0..20 {
            hops.push(answered(302, 0));
            follows.push(next());
        }
        hops.push(answered(503, 0));
        follows.push(Ok(None));
    }
    let fake = ScriptedExecutor::new(hops, follows);
    let timer = fake.timer();
    let mut policy = retrying(10, 0, false);
    policy.redirects = 20;
    let result = step(&fake, &timer, request(), &policy);
    assert_eq!(result.record.attempts().len(), 10);
    assert!(
        result
            .record
            .attempts()
            .iter()
            .all(|a| a.hops().len() == 21)
    );
    let total: usize = result
        .record
        .attempts()
        .iter()
        .map(|a| a.hops().len())
        .sum();
    assert_eq!(total, 210);
    assert_eq!(timer.sleeps().len(), 9);
}

/// The plan's checks keep these out of a plan, but a policy built by hand is
/// held to the caps too.
#[test]
fn a_hand_built_policy_is_held_to_the_caps() {
    let fake = ScriptedExecutor::new(vec![answered(503, 0); 11], vec![Ok(None); 11]);
    let timer = fake.timer();
    let result = step(&fake, &timer, request(), &retrying(11, 0, false));
    assert_eq!(outcomes(&result), [status(503); 10]);
    assert_eq!(timer.sleeps().len(), 9);

    let fake = ScriptedExecutor::new(
        vec![answered(302, 0); 21],
        (0..21).map(|_| next()).collect(),
    );
    let mut policy = once();
    policy.redirects = 21;
    let result = step(&fake, &fake.timer(), request(), &policy);
    assert_eq!(
        outcomes(&result),
        [Outcome::Failed {
            kind: FailureKind::TooManyRedirects,
            stage: FailureStage::Prepare
        }]
    );
    assert_eq!(result.record.attempts()[0].hops().len(), 21);
    assert_eq!(fake.follow_calls(), 21);

    let fake = ScriptedExecutor::new(vec![answered(503, 0); 2], vec![Ok(None); 2]);
    let timer = fake.timer();
    let mut policy = retrying(2, 0, false);
    policy.timeout = Duration::MAX;
    if let Some(retry) = policy.retry.as_mut() {
        retry.backoff = Duration::MAX;
    }
    let result = step(&fake, &timer, request(), &policy);
    assert_eq!(outcomes(&result), [status(503); 2]);
    assert_eq!(timer.sleeps(), [MAX_DURATION]);
    assert_eq!(fake.timeouts()[0], MAX_DURATION);
}

/// An attempt that ends in failure, with `kind` in `stage`.
fn ended(kind: FailureKind, stage: FailureStage) -> Outcome {
    Outcome::Failed { kind, stage }
}

/// A hop that fails once the attempt's time has run out on the caller's
/// clock ends the attempt as a timeout, in the stage the hop failed in. The
/// hop's own record keeps its failure. A hop that fails with time left, even
/// a second left, is the attempt's failure as it is.
#[test]
fn a_hop_that_fails_past_the_deadline_is_a_timeout_in_its_stage() {
    let closed = (FailureKind::ConnectionClosed, FailureStage::Body);
    for total in [12, 10] {
        let fake = ScriptedExecutor::new(vec![failed(closed.0, closed.1, total)], vec![]);
        let result = attempt(&fake, secs(10), 5);
        assert_eq!(
            result.record.outcome(),
            ended(FailureKind::Timeout, FailureStage::Body),
            "a hop that ends at {total} s"
        );
        assert_eq!(result.record.hops()[0].outcome, ended(closed.0, closed.1));
        assert!(result.response.is_none());
    }

    let fake = ScriptedExecutor::new(vec![failed(closed.0, closed.1, 9)], vec![]);
    let result = attempt(&fake, secs(10), 5);
    assert_eq!(result.record.outcome(), ended(closed.0, closed.1));
}

/// The request's own errors win over the deadline: a hop that fails as
/// `invalid_request` past it stays `invalid_request`, and so does a hop that
/// timed out, in its own stage.
#[test]
fn a_hop_with_the_requests_own_error_past_the_deadline_keeps_it() {
    for (kind, stage) in [
        (FailureKind::InvalidRequest, FailureStage::Prepare),
        (FailureKind::Timeout, FailureStage::Headers),
    ] {
        let fake = ScriptedExecutor::new(vec![failed(kind, stage, 12)], vec![]);
        let result = attempt(&fake, secs(10), 5);
        assert_eq!(result.record.outcome(), ended(kind, stage));
    }
}

/// When the time runs out while a redirect is worked out, `invalid_redirect`
/// and `too_many_redirects` win over `timeout`, so a step with retries makes
/// one attempt and never waits. Each attempt has 10 s, and the `follow` that
/// fails ends at 11 s.
#[test]
fn redirect_errors_past_the_deadline_end_a_retrying_step() {
    let mut policy = retrying(3, 0, false);
    policy.timeout = secs(10);
    let fake = ScriptedExecutor::new(
        vec![answered(302, 3)],
        vec![Err(failure(
            FailureKind::InvalidRedirect,
            FailureStage::Prepare,
        ))],
    )
    .with_follow_times(vec![secs(8)]);
    let timer = fake.timer();
    let result = step(&fake, &timer, request(), &policy);
    assert_eq!(
        outcomes(&result),
        [ended(FailureKind::InvalidRedirect, FailureStage::Prepare)]
    );
    assert!(timer.sleeps().is_empty());

    let fake = ScriptedExecutor::new(
        vec![answered(302, 3), answered(302, 3)],
        vec![next(), next()],
    )
    .with_follow_times(vec![secs(0), secs(5)]);
    let timer = fake.timer();
    policy.redirects = 1;
    let result = step(&fake, &timer, request(), &policy);
    assert_eq!(
        outcomes(&result),
        [ended(FailureKind::TooManyRedirects, FailureStage::Prepare)]
    );
    assert!(timer.sleeps().is_empty());
}

/// Each attempt of a step sends the step's own request, not a copy, so
/// every attempt's clock starts before any time is spent on it.
#[test]
fn every_attempt_of_a_step_sends_the_request_as_it_is() {
    let fake = ScriptedExecutor::new(vec![answered(503, 0); 2], vec![Ok(None); 2]);
    let timer = fake.timer();
    let request = request();
    let address = url_address(&request);
    let result = step(&fake, &timer, request, &retrying(2, 0, false));
    assert_eq!(outcomes(&result), [status(503); 2]);
    assert_eq!(fake.url_addresses(), [address; 2]);
}

#[test]
fn a_step_future_is_send() {
    let fake = ScriptedExecutor::new(vec![], vec![]);
    let timer = fake.timer();
    assert_send(&run_step(&fake, &timer, &mut (), request(), &once()));
}

fn millis(ms: u64) -> Duration {
    Duration::from_millis(ms)
}

#[test]
fn a_deadline_caps_each_attempts_timeout() {
    let fake = ScriptedExecutor::new(
        vec![answered(503, 4), answered(503, 4), answered(200, 1)],
        vec![Ok(None); 3],
    );
    let timer = fake.timer();
    let mut policy = retrying(3, 0, false);
    policy.deadline = within(&timer, secs(10));
    let result = step(&fake, &timer, request(), &policy);
    assert_eq!(fake.timeouts(), [secs(10), secs(6), secs(2)]);
    assert_eq!(result.response.unwrap().status, 200);
    assert!(!result.cut_short);
}

#[test]
fn a_retry_delay_that_reaches_the_deadline_keeps_the_response() {
    let fake = ScriptedExecutor::new(vec![answered(503, 4)], vec![Ok(None)]);
    let timer = fake.timer();
    let mut policy = retrying(3, 5000, false);
    policy.deadline = within(&timer, secs(6));
    let result = step(&fake, &timer, request(), &policy);
    assert_eq!(outcomes(&result), [status(503)]);
    assert_eq!(timer.sleeps(), [secs(2)]);
    assert_eq!(result.response.as_ref().unwrap().status, 503);
    assert!(result.cut_short);
}

#[test]
fn a_retry_delay_shorter_than_the_time_left_retries() {
    let fake = ScriptedExecutor::new(vec![answered(503, 1), answered(200, 1)], vec![Ok(None); 2]);
    let timer = fake.timer();
    let mut policy = retrying(3, 2000, false);
    policy.deadline = within(&timer, secs(10));
    let result = step(&fake, &timer, request(), &policy);
    assert_eq!(fake.timeouts(), [secs(10), secs(7)]);
    assert_eq!(timer.sleeps(), [secs(2)]);
    assert_eq!(result.response.unwrap().status, 200);
    assert!(!result.cut_short);
}

#[test]
fn a_retry_delay_that_wakes_at_the_deadline_ends_without_a_response() {
    let fake = ScriptedExecutor::new(vec![answered(503, 4)], vec![Ok(None)]);
    let timer = fake.costly_timer(millis(1));
    let mut policy = retrying(3, 1999, false);
    policy.deadline = within(&timer, secs(6));
    let result = step(&fake, &timer, request(), &policy);
    assert_eq!(outcomes(&result), [status(503)]);
    assert_eq!(timer.sleeps(), [millis(1999)]);
    assert!(result.response.is_none());
    assert!(result.cut_short);
}

#[test]
fn an_attempt_cut_by_the_deadline_is_cut_short() {
    let timed_out = ended(FailureKind::Timeout, FailureStage::Body);
    for hop in [
        failed(FailureKind::Timeout, FailureStage::Body, 10),
        failed(FailureKind::ConnectionClosed, FailureStage::Body, 12),
    ] {
        let fake = ScriptedExecutor::new(vec![hop], vec![]);
        let timer = fake.timer();
        let mut policy = once();
        policy.deadline = within(&timer, secs(10));
        let result = step(&fake, &timer, request(), &policy);
        assert_eq!(outcomes(&result), [timed_out]);
        assert_eq!(fake.timeouts(), [secs(10)]);
        assert!(result.cut_short);
    }
}

#[test]
fn a_response_at_the_deadline_is_a_timeout_and_cut_short() {
    let fake = ScriptedExecutor::new(vec![answered(200, 10)], vec![Ok(None)]);
    let timer = fake.timer();
    let mut policy = once();
    policy.deadline = within(&timer, secs(10));
    let result = step(&fake, &timer, request(), &policy);
    assert_eq!(
        outcomes(&result),
        [ended(FailureKind::Timeout, FailureStage::Prepare)]
    );
    assert!(result.response.is_none());
    assert!(result.cut_short);
}

#[test]
fn a_step_with_no_time_left_makes_one_attempt_with_no_time() {
    let fake = ScriptedExecutor::new(
        vec![failed(FailureKind::Timeout, FailureStage::Connect, 0)],
        vec![],
    );
    let timer = fake.timer();
    let mut policy = retrying(3, 0, false);
    policy.deadline = within(&timer, Duration::ZERO);
    fake.clock.advance(secs(1));
    let result = step(&fake, &timer, request(), &policy);
    assert_eq!(fake.timeouts(), [Duration::ZERO]);
    assert_eq!(result.record.attempts().len(), 1);
    assert!(timer.sleeps().is_empty());
    assert!(result.cut_short);
}

#[test]
fn a_timeout_before_the_deadline_is_not_cut_short() {
    let fake = ScriptedExecutor::new(
        vec![failed(FailureKind::Timeout, FailureStage::Headers, 5)],
        vec![],
    );
    let timer = fake.timer();
    let mut policy = once();
    policy.timeout = secs(5);
    policy.deadline = within(&timer, secs(10));
    let result = step(&fake, &timer, request(), &policy);
    assert!(!result.cut_short);
}

#[test]
fn a_requests_own_error_past_the_deadline_is_not_cut_short() {
    let fake = ScriptedExecutor::new(
        vec![failed(
            FailureKind::InvalidRequest,
            FailureStage::Prepare,
            12,
        )],
        vec![],
    );
    let timer = fake.timer();
    let mut policy = retrying(3, 0, false);
    policy.deadline = within(&timer, secs(10));
    let result = step(&fake, &timer, request(), &policy);
    assert_eq!(
        outcomes(&result),
        [ended(FailureKind::InvalidRequest, FailureStage::Prepare)]
    );
    assert!(!result.cut_short);
}

#[test]
fn without_a_deadline_a_timeout_is_not_cut_short() {
    let fake = ScriptedExecutor::new(
        vec![failed(FailureKind::Timeout, FailureStage::Headers, 30)],
        vec![],
    );
    let result = step(&fake, &fake.timer(), request(), &once());
    assert!(!result.cut_short);
}

/// A step's deadline holds even when the clock moves between two reads with
/// no wait between them, as it does for a thread paused just before each
/// read. Here each read lets 2 s pass first, and the deadline is at 10 s.
/// The step reads 2 s, which sets its attempt's deadline to the step's, and
/// the attempt sends at 2 s. Its hop's response comes back at 9 s, which the
/// attempt reads at 11 s. The send gets no time past the deadline, and the
/// response, read past it, is a timeout that cut the step short.
#[test]
fn an_attempt_keeps_to_the_step_deadline_on_a_moving_clock() {
    let fake = ScriptedExecutor::new(vec![answered(200, 7)], vec![Ok(None)]);
    let timer = fake.ticking_timer(secs(2));
    let deadline = fake.clock.now() + secs(10);
    let mut policy = once();
    policy.deadline = Some(deadline);
    let result = step(&fake, &timer, request(), &policy);
    let reaches: Vec<Instant> = fake
        .sent_at()
        .into_iter()
        .zip(fake.timeouts())
        .map(|(at, timeout)| at + timeout)
        .collect();
    assert_eq!(reaches, [deadline]);
    assert_eq!(
        outcomes(&result),
        [ended(FailureKind::Timeout, FailureStage::Prepare)]
    );
    assert!(result.response.is_none());
    assert!(result.cut_short);
}

/// `send` gets the step's deadline itself, not a budget the executor adds to
/// its own later read of the clock. Here every read of the clock lets 2 s
/// pass first, the executor's own as a send starts included, and the
/// executor checks the deadline there, as a real one does. With the
/// deadline at 8 s, the step reads 2 s and the executor 4 s, so the request
/// goes out before the deadline. With the deadline at 4 s, the executor
/// reads the deadline itself and sends nothing, and the step still records
/// that one attempt.
#[test]
fn a_send_gets_the_step_deadline_itself_on_a_moving_clock() {
    for (ahead, sent) in [(8, 1), (4, 0)] {
        let fake = ScriptedExecutor::new(vec![answered(200, 3)], vec![Ok(None)]).checking(secs(2));
        let timer = fake.ticking_timer(secs(2));
        let deadline = fake.clock.now() + secs(ahead);
        let mut policy = once();
        policy.deadline = Some(deadline);
        let result = step(&fake, &timer, request(), &policy);
        assert_eq!(fake.deadlines(), [Some(deadline)], "{ahead} s");
        let sent_at = fake.sent_at();
        assert_eq!(sent_at.len(), sent, "{ahead} s");
        assert!(sent_at.iter().all(|at| *at < deadline), "{ahead} s");
        assert_eq!(result.record.attempts().len(), 1, "{ahead} s");
        assert!(result.cut_short, "{ahead} s");
    }
}

/// The gap the step accepts. A retry is made only when time is left at the
/// reading before it, but the time can run out before the executor checks
/// the deadline as `send` starts. The retry is then recorded as `timeout` in
/// `prepare`, and it is the step's last attempt. Every timer read lets 1 s
/// pass, and the executor reads the clock 3 s after a send is called. The
/// deadline is at 12 s. The first attempt's `503` comes back at 5 s, and the
/// retry has no backoff. The step reads 9 s before the retry, so the retry's
/// deadline is the step's, but its `send` reads 12 s and sends nothing. The
/// step ends with the retry as its last attempt, no response, and cut short.
#[test]
fn a_retry_refused_as_its_send_starts_is_a_timeout_in_prepare() {
    let fake = ScriptedExecutor::new(vec![answered(503, 1), answered(200, 0)], vec![Ok(None); 2])
        .checking(secs(3));
    let timer = fake.ticking_timer(secs(1));
    let mut policy = retrying(3, 0, false);
    policy.deadline = Some(fake.clock.now() + secs(12));
    let result = step(&fake, &timer, request(), &policy);
    let timeout = ended(FailureKind::Timeout, FailureStage::Prepare);
    assert_eq!(outcomes(&result), [status(503), timeout]);
    assert_eq!(fake.sent_at().len(), 1);
    assert!(result.response.is_none());
    assert!(result.cut_short);
}

/// Codex's third case. A retry that starts with time left is kept, even
/// when it spends all of that time preparing its request. The deadline is at
/// 3 s. The first attempt's `503` comes back at 1 s, and the retry has no
/// backoff, so it starts with 2 s left. Its hop fails as `timeout` in
/// `prepare` at 3 s.
#[test]
fn a_retry_that_spends_its_time_preparing_is_kept() {
    let fake = ScriptedExecutor::new(
        vec![
            answered(503, 1),
            failed(FailureKind::Timeout, FailureStage::Prepare, 2),
        ],
        vec![Ok(None)],
    );
    let timer = fake.timer();
    let mut policy = retrying(3, 0, false);
    policy.deadline = within(&timer, secs(3));
    let result = step(&fake, &timer, request(), &policy);
    let timeout = ended(FailureKind::Timeout, FailureStage::Prepare);
    assert_eq!(outcomes(&result), [status(503), timeout]);
    assert_eq!(fake.timeouts(), [secs(3), secs(2)]);
    assert!(result.response.is_none());
    assert!(result.cut_short);
}

/// A retry that took a response is kept, even when its time ran out before
/// the response could be taken. Its attempt ends as `timeout` in `prepare`,
/// but its hop's own outcome is the response, so it sent something. The
/// deadline is at 5 s. The first attempt's `503` comes back at 1 s, and the
/// retry has no backoff. The retry's `200` comes back at 4 s, but the
/// `follow` after it takes 2 s, so the response is checked at 6 s.
#[test]
fn a_retry_that_took_a_response_past_the_deadline_is_kept() {
    let fake = ScriptedExecutor::new(vec![answered(503, 1), answered(200, 3)], vec![Ok(None); 2])
        .with_follow_times(vec![Duration::ZERO, secs(2)]);
    let timer = fake.timer();
    let mut policy = retrying(3, 0, false);
    policy.deadline = within(&timer, secs(5));
    let result = step(&fake, &timer, request(), &policy);
    let timeout = ended(FailureKind::Timeout, FailureStage::Prepare);
    assert_eq!(outcomes(&result), [status(503), timeout]);
    let last = &result.record.attempts()[1];
    assert_eq!(last.hops()[0].outcome, status(200));
    assert!(result.response.is_none());
    assert!(result.cut_short);
}

/// A delay that reaches the deadline wakes at the deadline, even when it is
/// armed late. Each wait here is armed 1 s after it is asked for. The `503`
/// comes back at 4 s, with 2 s left and a 5 s backoff, so the step waits
/// until the deadline at 6 s, and not 2 s from when the wait was armed.
#[test]
fn a_retry_delay_armed_late_wakes_at_the_deadline() {
    let fake = ScriptedExecutor::new(vec![answered(503, 4)], vec![Ok(None)]);
    let timer = fake.lagging_timer(secs(1));
    let deadline = fake.clock.now() + secs(6);
    let mut policy = retrying(3, 5000, false);
    policy.deadline = Some(deadline);
    let result = step(&fake, &timer, request(), &policy);
    assert_eq!(fake.clock.now(), deadline);
    assert_eq!(result.response.as_ref().unwrap().status, 503);
    assert!(result.cut_short);
}
