//! One logical request step: up to N physical attempts.

use std::time::{Duration, Instant};

use crate::plan::{MAX_DURATION, MAX_RETRY_ATTEMPTS, RetryPolicy};
use crate::protocol::http::{HttpExecutor, HttpRequest, HttpResponse};
use crate::protocol::{AttemptRecord, FailureKind, Outcome, StepRecord};

use super::attempt::run_attempt_until;

/// The caller's clock: core reads the time and waits only through it, so a
/// test can give core a simulated clock.
///
/// [`run_attempt`] times each attempt's deadline by [`Timer::now`], and
/// [`run_step`] waits its backoff with [`Timer::sleep`]. Both are required,
/// so a fake clock never reads the real one by accident.
///
/// [`run_attempt`]: super::run_attempt
pub trait Timer: Send + Sync {
    /// Completes after `duration`. A zero `duration` may complete at once.
    fn sleep(&self, duration: Duration) -> impl Future<Output = ()> + Send;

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
    /// dropped it for a retry, then found no time left, either once the drop
    /// was done or when its delay woke.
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
///   [`MAX_DURATION`] is lowered to it, the `timeout` by [`run_attempt`]. It
///   takes at most `attempts × timeout + (attempts − 1) × backoff`, with
///   each so capped, on the caller's clock.
///
/// With a `deadline`, "left" is the time from `timer.now()` to it, zero once
/// it has passed:
///
/// - Each attempt gets the smaller of `timeout` and the time left as it
///   starts, and keeps to the deadline itself, not only to a timeout worked
///   out from it: its hops get no time past the deadline, and a response it
///   takes at or past the deadline is a `timeout`. So a step that starts
///   with no time left makes its first attempt with no time.
/// - An attempt that would be retried but ends with no time left ends the
///   step at once, with its response and no wait.
/// - When `backoff` is at least the time left, the step keeps the response,
///   waits the time left, and ends. Otherwise it drops the response and
///   reads the time left again, since the drop takes time too. With none
///   left, it ends at once, with no response and no wait. Otherwise it waits
///   the smaller of `backoff` and the time left, then attempts again, or ends
///   with no response if the timer woke with no time left.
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
        deadline: policy.deadline,
    };
    let (record, response, cut_short) = repeat(
        attempts,
        backoff,
        policy.timeout,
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

    /// Makes the next attempt within `timeout`, and gives its record and its
    /// response.
    fn attempt(
        &mut self,
        timeout: Duration,
    ) -> impl Future<Output = (AttemptRecord, Option<Self::Response>)>;
}

/// The attempts [`run_step`] makes: each one a [`run_attempt`] of the
/// original request, timed on `timer`'s clock, that keeps to the step's
/// `deadline` itself.
///
/// [`run_attempt`]: super::run_attempt
struct Driver<'a, E: HttpExecutor, T: Timer> {
    executor: &'a E,
    timer: &'a T,
    session: &'a mut E::Session,
    request: HttpRequest,
    redirects: u32,
    deadline: Option<Instant>,
}

impl<E: HttpExecutor, T: Timer> Attempt for Driver<'_, E, T> {
    type Response = HttpResponse;

    async fn attempt(&mut self, timeout: Duration) -> (AttemptRecord, Option<HttpResponse>) {
        let result = run_attempt_until(
            self.executor,
            self.timer,
            self.session,
            &self.request,
            timeout,
            self.redirects,
            self.deadline,
        )
        .await;
        (result.record, result.response)
    }
}

/// The attempt loop of [`run_step`]: makes up to `attempts` attempts through
/// `attempt`, each within `timeout` or the time left to `deadline` if that is
/// less, and waits `backoff`, or the time left if that is less, through
/// `timer` before each retry. It also says whether the deadline cut the step
/// short.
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
    let capped = |left: Option<Duration>| left.map_or(timeout, |left| timeout.min(left));
    let (first, mut response) = attempt.attempt(capped(time_left(deadline, timer))).await;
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
        match remaining {
            Some(Duration::ZERO) => return (record, response, true),
            Some(left) if backoff >= left => {
                timer.sleep(left).await;
                return (record, response, true);
            }
            _ => {}
        }
        // The time left is read again once the response is gone, so the
        // time dropping it takes counts too.
        drop(response.take());
        let wait = match time_left(deadline, timer) {
            Some(Duration::ZERO) => return (record, None, true),
            Some(left) => backoff.min(left),
            None => backoff,
        };
        timer.sleep(wait).await;
        let remaining = time_left(deadline, timer);
        if remaining == Some(Duration::ZERO) {
            return (record, None, true);
        }
        let (next, next_response) = attempt.attempt(capped(remaining)).await;
        record.push(next);
        response = next_response;
        made += 1;
    }
}

/// The time left until `limit` on `timer`'s clock, zero once it has passed,
/// or `None` for no limit.
pub(super) fn time_left<T: Timer>(limit: Option<Instant>, timer: &T) -> Option<Duration> {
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

        async fn attempt(&mut self, _timeout: Duration) -> (AttemptRecord, Option<Counted>) {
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

        async fn attempt(&mut self, _timeout: Duration) -> (AttemptRecord, Option<u16>) {
            let status = self.statuses[self.made];
            self.made += 1;
            (answered(status), Some(status))
        }
    }

    /// A clock that stands still and never waits.
    struct Still(Instant);

    impl Timer for Still {
        async fn sleep(&self, _duration: Duration) {}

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
    struct Moved {
        start: Instant,
        passed: Arc<Mutex<Duration>>,
        sleeps: Mutex<Vec<Duration>>,
    }

    impl Timer for Moved {
        async fn sleep(&self, duration: Duration) {
            self.sleeps.lock().unwrap().push(duration);
            *self.passed.lock().unwrap() += duration;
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

        async fn attempt(&mut self, _timeout: Duration) -> (AttemptRecord, Option<Heavy>) {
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
        let passed = Arc::new(Mutex::new(Duration::ZERO));
        let timer = Moved {
            start: Instant::now(),
            passed: passed.clone(),
            sleeps: Mutex::new(Vec::new()),
        };
        let mut slow = Slow {
            passed,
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
        (slow.made, sleeps, response.is_some(), cut_short)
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
}
