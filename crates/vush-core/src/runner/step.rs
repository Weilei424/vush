//! One logical request step: up to N physical attempts.

use std::time::{Duration, Instant};

use crate::plan::{MAX_DURATION, MAX_RETRY_ATTEMPTS, RetryPolicy};
use crate::protocol::http::{HttpExecutor, HttpRequest, HttpResponse};
use crate::protocol::{AttemptRecord, FailureKind, Outcome, StepRecord};

use super::attempt::{deadline_after, run_attempt_until};

/// The caller's clock: core reads the time and waits only through it, so a
/// test can give core a simulated clock.
///
/// [`run_attempt`] sets each attempt's deadline by [`Timer::now`]. A step
/// waits its backoff, and a `wait` step its duration, with [`Timer::sleep`],
/// or with [`Timer::sleep_until`] when a deadline bounds the wait. Every
/// deadline core gives an executor's `send` is an instant on this clock, so
/// the executor must read the same clock (see [`HttpExecutor`], contract
/// point 2). All three methods are required: a fake clock never reads the
/// real one by accident, and a `sleep_until` built on `sleep` would end a
/// wait armed late past its deadline.
///
/// [`run_attempt`]: super::run_attempt
pub trait Timer: Send + Sync {
    /// Completes after `duration`. A zero `duration` may complete at once.
    fn sleep(&self, duration: Duration) -> impl Future<Output = ()> + Send;

    /// Completes once this clock reaches `deadline`, at once if it already
    /// has. So time that passes before the wait is armed doesn't move its
    /// end.
    fn sleep_until(&self, deadline: Instant) -> impl Future<Output = ()> + Send;

    /// The time now on this clock. It never goes back.
    fn now(&self) -> Instant;
}

/// How [`run_step`] runs a step.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StepPolicy {
    /// The time limit of each attempt.
    pub timeout: Duration,
    /// The redirect limit of each attempt.
    pub redirects: u32,
    /// Retries, off when `None`.
    pub retry: Option<RetryPolicy>,
    /// The time by which the whole step must end, on the caller's clock, or
    /// no limit when `None`.
    pub deadline: Option<Instant>,
}

/// What [`run_step`] leaves behind.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StepResult {
    /// Every attempt, in order.
    pub record: StepRecord,
    /// The last attempt's response, present only when it ended in one. One
    /// case has none though the last attempt ended in a response: the step
    /// dropped it for a retry, then found no time left, once the drop was
    /// done or as its delay woke.
    pub response: Option<HttpResponse>,
    /// Whether the deadline cut the step short: no time is left as the step
    /// ends, and either the last attempt failed as `timeout`, or its outcome
    /// is one that is retried and the step had attempts to spare. Always
    /// `false` without a deadline.
    pub cut_short: bool,
}

/// Runs one request step as one or more attempts, each one a
/// [`run_attempt`] redirect loop.
///
/// - The step makes `retry.attempts` attempts when `retry` is set, `attempts`
///   is at least 2, and the original request's method is idempotent or
///   `allow_non_idempotent` is set. Otherwise it makes one. A redirect that
///   changes the method doesn't change this.
/// - After an attempt that isn't the last, the step retries when the attempt
///   ended with a `5xx` response or a status from 600 to 999, which RFC 9110
///   §15 treats as a server error, or failed with any kind except
///   `invalid_request`, `invalid_redirect` and `too_many_redirects`. The
///   response keeps the status it arrived with.
/// - Each attempt starts again from the original request, sent as it is and
///   never copied, with the full `timeout`, timed on `timer`'s clock, and
///   uses the same session. Between attempts the step waits `backoff`
///   through `timer`, even when it is zero, and never after the last
///   attempt. The response of an attempt that is retried is dropped before
///   the wait, so the step never holds two responses at once.
/// - The caps hold for every policy, even one built by hand: the step makes
///   at most [`MAX_RETRY_ATTEMPTS`] attempts, each following at most
///   [`MAX_REDIRECTS`] redirects, which [`run_attempt`] enforces, so it
///   records at most 210 hops. A `timeout` or `backoff` over
///   [`MAX_DURATION`] is lowered to it. It takes at most
///   `attempts × timeout + (attempts − 1) × backoff`, with each so capped,
///   on the caller's clock.
/// - The step reads the clock once before each attempt, and the attempt's
///   deadline is `timeout` after that reading. Should that overflow the
///   clock's [`Instant`], it is the step's deadline, which is earlier, or
///   with none, the latest instant found by halving `timeout` until the
///   addition fits, as in [`run_attempt`]. So every attempt has a finite
///   deadline, and never less time than the step's deadline allows. Every
///   hop of the attempt gets that deadline as it is.
///
/// With a `deadline`, "left" is the time from `timer.now()` to it, zero once
/// it has passed:
///
/// - An attempt's deadline is the earlier of its own and the step's, so its
///   hops get no time past the step's deadline, and a response it takes at
///   or past that is a `timeout`. So a step that starts with no time left
///   makes its first attempt with none, and its `send` fails as `timeout`
///   in `prepare`.
/// - An attempt that would be retried but ends with no time left ends the
///   step at once, with its response and no wait.
/// - When `backoff` is at least the time left, the step keeps the response,
///   waits until the deadline, and ends. Otherwise it drops the response and
///   reads the clock again, since the drop takes time too. With no time
///   left, it ends at once, with no response and no wait. Otherwise it waits
///   until the earlier of `backoff` after that reading and the deadline.
///   Both waits are armed at an instant, with [`Timer::sleep_until`], so
///   one armed late still ends by the deadline.
/// - A retry is made only when time is left at the reading before it.
///   Otherwise the step ends with no response.
/// - Every attempt the step makes is recorded, and none is dropped. One gap
///   is accepted: the time can run out between the reading before a retry
///   and the executor's own check of the deadline as `send` starts. The
///   retry is then recorded as `timeout` in `prepare`, and it is the step's
///   last attempt, even when the step's checks would have passed the
///   attempt before it.
/// - [`StepResult::cut_short`] says whether no time was left as the step
///   ended, with a last attempt that timed out or would have been retried.
///
/// The future is `Send` whenever the executor's and the timer's futures are.
///
/// [`MAX_REDIRECTS`]: crate::plan::MAX_REDIRECTS
/// [`run_attempt`]: super::run_attempt
pub async fn run_step<E: HttpExecutor, T: Timer>(
    executor: &E,
    timer: &T,
    session: &mut E::Session,
    request: HttpRequest,
    policy: &StepPolicy,
) -> StepResult {
    let (attempts, backoff) = match &policy.retry {
        Some(retry)
            if retry.attempts >= 2
                && (request.method.is_idempotent() || retry.allow_non_idempotent) =>
        {
            (
                retry.attempts.min(MAX_RETRY_ATTEMPTS),
                retry.backoff.min(MAX_DURATION),
            )
        }
        _ => (1, Duration::ZERO),
    };
    let mut driver = Driver {
        executor,
        timer,
        session,
        request,
        redirects: policy.redirects,
    };
    let (record, response, cut_short) = repeat(
        attempts,
        backoff,
        policy.timeout.min(MAX_DURATION),
        policy.deadline,
        timer,
        &mut driver,
    )
    .await;
    StepResult {
        record,
        response,
        cut_short,
    }
}

/// Where a step's attempts come from: [`Driver`] for [`run_step`], and a fake
/// whose responses can be watched as they drop for a test.
trait Attempt {
    /// The response an attempt can end with.
    type Response;

    /// Makes the next attempt, which ends by `deadline`, an instant on the
    /// step's clock, and gives its record and its response.
    fn attempt(
        &mut self,
        deadline: Instant,
    ) -> impl Future<Output = (AttemptRecord, Option<Self::Response>)>;
}

/// The attempts [`run_step`] makes: each one a [`run_attempt`] of the
/// original request, timed on `timer`'s clock, that keeps to the deadline
/// the step set for it.
///
/// [`run_attempt`]: super::run_attempt
struct Driver<'a, E: HttpExecutor, T: Timer> {
    executor: &'a E,
    timer: &'a T,
    session: &'a mut E::Session,
    request: HttpRequest,
    redirects: u32,
}

impl<E: HttpExecutor, T: Timer> Attempt for Driver<'_, E, T> {
    type Response = HttpResponse;

    async fn attempt(&mut self, deadline: Instant) -> (AttemptRecord, Option<HttpResponse>) {
        let result = run_attempt_until(
            self.executor,
            self.timer,
            self.session,
            &self.request,
            deadline,
            self.redirects,
        )
        .await;
        (result.record, result.response)
    }
}

/// The attempt loop of [`run_step`]: makes up to `attempts` attempts through
/// `attempt`, each with the deadline `timeout` after the clock's reading
/// before it, or `deadline` if that is earlier, and waits `backoff` through
/// `timer` before each retry, until `deadline` at the latest. It also says
/// whether the deadline cut the step short.
///
/// The response of an attempt that is retried is dropped before the wait
/// starts, so a retrying step never holds two responses, each up to the
/// response-size limit, at once. The one exception is a wait judged, before
/// the drop, to reach the deadline, which ends the step with that response.
/// A wait cut to the time left after the drop ends it with none. It is
/// generic over the attempts so a test can see when a response drops.
async fn repeat<A: Attempt, T: Timer>(
    attempts: u32,
    backoff: Duration,
    timeout: Duration,
    deadline: Option<Instant>,
    timer: &T,
    attempt: &mut A,
) -> (StepRecord, Option<A::Response>, bool) {
    // An attempt's deadline, set at the reading `now` before it: `timeout`
    // after `now`, or the step's deadline if that is earlier. When `now`
    // plus `timeout` overflows, it would be later than any instant, so the
    // step's deadline is earlier. Only with no step deadline is `timeout`
    // halved to fit.
    let until = |now: Instant| match (now.checked_add(timeout), deadline) {
        (Some(own), Some(deadline)) => own.min(deadline),
        (Some(own), None) => own,
        (None, Some(deadline)) => deadline,
        (None, None) => deadline_after(now, timeout),
    };
    let (first, mut response) = attempt.attempt(until(timer.now())).await;
    let mut record = StepRecord::new(first);
    let mut made = 1;
    loop {
        let outcome = record.attempts().last().map(|a| a.outcome());
        let retry = made < attempts && is_retryable(outcome);
        let remaining = time_left(deadline, timer);
        let none_left = remaining == Some(Duration::ZERO);
        if !retry {
            let timed_out = matches!(
                outcome,
                Some(Outcome::Failed {
                    kind: FailureKind::Timeout,
                    ..
                })
            );
            return (record, response, none_left && timed_out);
        }
        if let (Some(deadline), Some(left)) = (deadline, remaining) {
            if left.is_zero() {
                return (record, response, true);
            }
            if backoff >= left {
                timer.sleep_until(deadline).await;
                return (record, response, true);
            }
        }
        // The clock is read again once the response is gone, so the time
        // dropping it takes counts too.
        drop(response.take());
        match deadline {
            Some(deadline) => {
                let now = timer.now();
                if now >= deadline {
                    return (record, None, true);
                }
                let wake = now
                    .checked_add(backoff)
                    .map_or(deadline, |wake| wake.min(deadline));
                timer.sleep_until(wake).await;
            }
            None => timer.sleep(backoff).await,
        }
        // One reading decides whether the retry is made and sets its
        // deadline.
        let now = timer.now();
        if deadline.is_some_and(|deadline| now >= deadline) {
            return (record, None, true);
        }
        let (next, next_response) = attempt.attempt(until(now)).await;
        record.push(next);
        response = next_response;
        made += 1;
    }
}

/// The time left until `limit` on `timer`'s clock, zero once it has passed,
/// or `None` for no limit.
fn time_left<T: Timer>(limit: Option<Instant>, timer: &T) -> Option<Duration> {
    limit.map(|limit| limit.saturating_duration_since(timer.now()))
}

fn is_retryable(outcome: Option<Outcome>) -> bool {
    match outcome {
        Some(Outcome::Response { status, .. }) => is_server_error(status),
        Some(Outcome::Failed { kind, .. }) => !is_requests_own(kind),
        None => false,
    }
}

/// Whether a response's `status` is a server error, which a step retries: a
/// `5xx`, or a status from 600 to 999, which the HTTP libraries hand over and
/// which RFC 9110 §15 says a client should treat as a `5xx`. The response
/// keeps the status it arrived with.
fn is_server_error(status: u16) -> bool {
    status >= 500
}

/// Whether a failure of `kind` is the request's own error, which no retry
/// could fix. A step never retries one, and [`run_attempt`] lets one win
/// over the attempt's timeout, so the two rules can't drift apart.
///
/// [`run_attempt`]: super::run_attempt
pub(super) fn is_requests_own(kind: FailureKind) -> bool {
    matches!(
        kind,
        FailureKind::InvalidRequest | FailureKind::InvalidRedirect | FailureKind::TooManyRedirects
    )
}

#[cfg(test)]
mod tests {
    use std::pin::pin;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use std::task::{Context, Poll, Waker};

    use super::*;
    use crate::protocol::{BodySizes, HopRecord, HopTiming};

    /// Polls a future once. The fakes never wait, so one poll finishes it.
    fn block_on<F: Future>(future: F) -> F::Output {
        let mut future = pin!(future);
        let mut context = Context::from_waker(Waker::noop());
        match future.as_mut().poll(&mut context) {
            Poll::Ready(output) => output,
            Poll::Pending => panic!("the fakes never wait"),
        }
    }

    /// An attempt of one hop that ended with a `status` response.
    fn answered(status: u16) -> AttemptRecord {
        AttemptRecord::new(HopRecord {
            timing: HopTiming {
                to_headers: None,
                total: Duration::ZERO,
                setup: None,
            },
            connection: None,
            sizes: BodySizes::default(),
            outcome: Outcome::Response {
                status,
                truncated: false,
            },
        })
    }

    /// A response that counts itself in `live` until it drops.
    struct Counted {
        live: Arc<AtomicUsize>,
        attempt: usize,
    }

    impl Drop for Counted {
        fn drop(&mut self) {
            self.live.fetch_sub(1, Ordering::SeqCst);
        }
    }

    /// Every attempt ends with a `503` response, which is retried.
    struct Busy {
        live: Arc<AtomicUsize>,
        made: usize,
    }

    impl Attempt for Busy {
        type Response = Counted;

        async fn attempt(&mut self, _deadline: Instant) -> (AttemptRecord, Option<Counted>) {
            self.made += 1;
            self.live.fetch_add(1, Ordering::SeqCst);
            let response = Counted {
                live: self.live.clone(),
                attempt: self.made,
            };
            (answered(503), Some(response))
        }
    }

    /// Records how many responses are alive as each wait starts. Its clock
    /// stands still at `start`, because the fake attempts never read it.
    struct Watching {
        live: Arc<AtomicUsize>,
        seen: Mutex<Vec<usize>>,
        start: Instant,
    }

    impl Timer for Watching {
        async fn sleep(&self, _duration: Duration) {
            let live = self.live.load(Ordering::SeqCst);
            self.seen.lock().unwrap().push(live);
        }

        async fn sleep_until(&self, _deadline: Instant) {
            let live = self.live.load(Ordering::SeqCst);
            self.seen.lock().unwrap().push(live);
        }

        fn now(&self) -> Instant {
            self.start
        }
    }

    #[test]
    fn a_retried_response_drops_before_the_backoff() {
        let live = Arc::new(AtomicUsize::new(0));
        let timer = Watching {
            live: live.clone(),
            seen: Mutex::new(Vec::new()),
            start: Instant::now(),
        };
        let mut busy = Busy {
            live: live.clone(),
            made: 0,
        };
        let backoff = Duration::from_millis(100);
        let (record, response, _) = block_on(repeat(
            3,
            backoff,
            Duration::from_secs(30),
            None,
            &timer,
            &mut busy,
        ));
        assert_eq!(record.attempts().len(), 3);
        assert_eq!(*timer.seen.lock().unwrap(), [0, 0]);
        let response = response.expect("the last attempt's response");
        assert_eq!(response.attempt, 3);
        assert_eq!(live.load(Ordering::SeqCst), 1);
        drop(response);
        assert_eq!(live.load(Ordering::SeqCst), 0);
    }

    /// Answers each attempt with the next of `statuses`, and the status as
    /// its response.
    struct Statuses {
        statuses: Vec<u16>,
        made: usize,
    }

    impl Statuses {
        fn new(statuses: &[u16]) -> Self {
            Self {
                statuses: statuses.to_vec(),
                made: 0,
            }
        }
    }

    impl Attempt for Statuses {
        type Response = u16;

        async fn attempt(&mut self, _deadline: Instant) -> (AttemptRecord, Option<u16>) {
            let status = self.statuses[self.made];
            self.made += 1;
            (answered(status), Some(status))
        }
    }

    /// A clock that stands still and never waits.
    struct Still(Instant);

    impl Timer for Still {
        async fn sleep(&self, _duration: Duration) {}

        async fn sleep_until(&self, _deadline: Instant) {}

        fn now(&self) -> Instant {
            self.0
        }
    }

    /// Runs up to two attempts answered by `statuses`, and gives each
    /// attempt's status and the step's response.
    fn two_attempts(statuses: &[u16]) -> (Vec<u16>, Option<u16>) {
        let mut answers = Statuses::new(statuses);
        let timer = Still(Instant::now());
        let (record, response, _) = block_on(repeat(
            2,
            Duration::ZERO,
            Duration::from_secs(30),
            None,
            &timer,
            &mut answers,
        ));
        let seen = record
            .attempts()
            .iter()
            .map(|attempt| match attempt.outcome() {
                Outcome::Response { status, .. } => status,
                other => panic!("expected a response, got {other:?}"),
            })
            .collect();
        (seen, response)
    }

    /// An attempt that records the deadline it got and ends with a `200`.
    struct Deadlines(Vec<Instant>);

    impl Attempt for Deadlines {
        type Response = u16;

        async fn attempt(&mut self, deadline: Instant) -> (AttemptRecord, Option<u16>) {
            self.0.push(deadline);
            (answered(200), Some(200))
        }
    }

    /// The deadline the step's one attempt gets with `timeout` on `timer`,
    /// under the step's `deadline`.
    fn deadline_of(timer: &Still, timeout: Duration, deadline: Option<Instant>) -> Instant {
        let mut attempts = Deadlines(Vec::new());
        block_on(repeat(
            1,
            Duration::ZERO,
            timeout,
            deadline,
            timer,
            &mut attempts,
        ));
        let [given] = attempts.0[..] else {
            panic!("the step made {} attempts", attempts.0.len());
        };
        given
    }

    /// On a clock 10 s before the latest instant it can hold, a 30 s
    /// `timeout` can't be added. The attempt's deadline is then finite and
    /// at least half the way to the latest instant, or the step's deadline
    /// when that is earlier.
    #[test]
    fn an_attempt_near_the_clocks_end_has_a_finite_deadline() {
        let mut latest = Instant::now();
        while deadline_after(latest, Duration::MAX) != latest {
            latest = deadline_after(latest, Duration::MAX);
        }
        let now = latest - Duration::from_secs(10);
        let timer = Still(now);
        let thirty = Duration::from_secs(30);
        let deadline = deadline_of(&timer, thirty, None);
        assert!(deadline >= now + Duration::from_secs(5), "{deadline:?}");
        assert!(deadline <= latest);
        let step = now + Duration::from_secs(1);
        assert_eq!(deadline_of(&timer, thirty, Some(step)), step);
    }

    /// Near the clock's end, an attempt still gets all the time its step's
    /// deadline allows. On a clock 10 s before the latest instant, `timeout`
    /// after the reading would be later than any instant, so later than the
    /// step's deadline 9 s on, and the attempt's deadline is the step's. A
    /// halved timeout would land 7.5 s on, before it.
    #[test]
    fn an_attempt_near_the_clocks_end_keeps_the_steps_whole_deadline() {
        let mut latest = Instant::now();
        while deadline_after(latest, Duration::MAX) != latest {
            latest = deadline_after(latest, Duration::MAX);
        }
        let now = latest - Duration::from_secs(10);
        let step = now + Duration::from_secs(9);
        let deadline = deadline_of(&Still(now), Duration::from_secs(30), Some(step));
        assert_eq!(deadline, step);
    }

    /// A status from 600 to 999 is retried like a `5xx`, as RFC 9110 §15
    /// asks, and keeps the status it arrived with.
    #[test]
    fn a_600_then_a_200_takes_two_attempts() {
        assert_eq!(two_attempts(&[600, 200]), (vec![600, 200], Some(200)));
    }

    #[test]
    fn a_999_is_retried() {
        assert_eq!(two_attempts(&[999, 200]), (vec![999, 200], Some(200)));
    }

    #[test]
    fn a_599_is_retried() {
        assert_eq!(two_attempts(&[599, 200]), (vec![599, 200], Some(200)));
    }

    #[test]
    fn a_499_is_not_retried() {
        assert_eq!(two_attempts(&[499, 200]), (vec![499], Some(499)));
    }

    #[test]
    fn a_600_on_every_attempt_is_the_response() {
        assert_eq!(two_attempts(&[600, 600]), (vec![600, 600], Some(600)));
    }

    /// A clock that moves only when a fake moves it, and records each wait.
    /// Each wait is armed `lag` after it is asked for.
    struct Moved {
        start: Instant,
        passed: Arc<Mutex<Duration>>,
        sleeps: Mutex<Vec<Duration>>,
        lag: Duration,
    }

    impl Timer for Moved {
        async fn sleep(&self, duration: Duration) {
            *self.passed.lock().unwrap() += self.lag;
            self.sleeps.lock().unwrap().push(duration);
            *self.passed.lock().unwrap() += duration;
        }

        async fn sleep_until(&self, deadline: Instant) {
            *self.passed.lock().unwrap() += self.lag;
            let wait = deadline.saturating_duration_since(self.now());
            self.sleeps.lock().unwrap().push(wait);
            *self.passed.lock().unwrap() += wait;
        }

        fn now(&self) -> Instant {
            self.start + *self.passed.lock().unwrap()
        }
    }

    /// A response whose drop lets `takes` pass on the clock, as dropping a
    /// large body takes time.
    struct Heavy {
        passed: Arc<Mutex<Duration>>,
        takes: Duration,
    }

    impl Drop for Heavy {
        fn drop(&mut self) {
            *self.passed.lock().unwrap() += self.takes;
        }
    }

    /// Every attempt ends with a `503` response, which is retried, whose drop
    /// lets `takes` pass.
    struct Slow {
        passed: Arc<Mutex<Duration>>,
        takes: Duration,
        made: usize,
    }

    impl Attempt for Slow {
        type Response = Heavy;

        async fn attempt(&mut self, _deadline: Instant) -> (AttemptRecord, Option<Heavy>) {
            self.made += 1;
            let response = Heavy {
                passed: self.passed.clone(),
                takes: self.takes,
            };
            (answered(503), Some(response))
        }
    }

    /// Runs up to 3 attempts, each a `503` whose drop lets `takes` pass, with
    /// a 2 ms backoff and a deadline 3 ms after the start. Gives how many
    /// attempts were made, each wait, whether a response was left, and
    /// whether the step was cut short.
    fn slow_drops(takes: Duration) -> (usize, Vec<Duration>, bool, bool) {
        let (made, sleeps, response, cut_short, _) = slow_drops_late(takes, Duration::ZERO);
        (made, sleeps, response, cut_short)
    }

    /// The same, where each wait is armed `lag` after it is asked for. Also
    /// gives the time passed on the clock as the step ends.
    fn slow_drops_late(
        takes: Duration,
        lag: Duration,
    ) -> (usize, Vec<Duration>, bool, bool, Duration) {
        let passed = Arc::new(Mutex::new(Duration::ZERO));
        let timer = Moved {
            start: Instant::now(),
            passed: passed.clone(),
            sleeps: Mutex::new(Vec::new()),
            lag,
        };
        let mut slow = Slow {
            passed: passed.clone(),
            takes,
            made: 0,
        };
        let deadline = Some(timer.start + Duration::from_millis(3));
        let (_, response, cut_short) = block_on(repeat(
            3,
            Duration::from_millis(2),
            Duration::from_secs(30),
            deadline,
            &timer,
            &mut slow,
        ));
        let sleeps = timer.sleeps.lock().unwrap().clone();
        let passed = *passed.lock().unwrap();
        (slow.made, sleeps, response.is_some(), cut_short, passed)
    }

    /// The time left is read again once the response is dropped. A drop
    /// that uses it all up ends the step at once, with no wait.
    #[test]
    fn a_drop_past_the_deadline_ends_the_step_without_a_wait() {
        assert_eq!(
            slow_drops(Duration::from_millis(4)),
            (1, vec![], false, true)
        );
    }

    /// A drop that leaves less time than the backoff shortens the wait to
    /// the time left, and the step then ends with no response.
    #[test]
    fn a_drop_that_leaves_less_than_the_backoff_shortens_the_wait() {
        assert_eq!(
            slow_drops(Duration::from_millis(2)),
            (1, vec![Duration::from_millis(1)], false, true)
        );
    }

    /// A wait cut to the time left wakes at the deadline, even when it is
    /// armed late: here the drop leaves 1 ms, and the wait is armed 0.5 ms
    /// later, yet the step still ends at the 3 ms deadline.
    #[test]
    fn a_shortened_wait_armed_late_wakes_at_the_deadline() {
        let (made, _, left, cut_short, passed) =
            slow_drops_late(Duration::from_millis(2), Duration::from_micros(500));
        assert_eq!(
            (made, left, cut_short, passed),
            (1, false, true, Duration::from_millis(3))
        );
    }
}
