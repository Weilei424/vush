//! One logical request step: up to N physical attempts.

use std::time::{Duration, Instant};

use crate::plan::{MAX_DURATION, MAX_RETRY_ATTEMPTS, RetryPolicy};
use crate::protocol::http::{HttpExecutor, HttpRequest, HttpResponse};
use crate::protocol::{AttemptRecord, FailureKind, Outcome, StepRecord};

use super::attempt::run_attempt;

/// The caller's clock: core reads the time and waits only through it, so a
/// test can give core a simulated clock.
///
/// [`run_attempt`] times each attempt's deadline by [`Timer::now`], and
/// [`run_step`] waits its backoff with [`Timer::sleep`]. Both are required,
/// so a fake clock never reads the real one by accident.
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
}

/// What [`run_step`] leaves behind.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StepResult {
    /// Every attempt, in order.
    pub record: StepRecord,
    /// The last attempt's response, present only when it ended in one.
    pub response: Option<HttpResponse>,
}

/// Runs one request step as one or more attempts, each one a
/// [`run_attempt`] redirect loop.
///
/// - The step makes `retry.attempts` attempts when `retry` is set, `attempts`
///   is at least 2, and the original request's method is idempotent or
///   `allow_non_idempotent` is set. Otherwise it makes one. A redirect that
///   changes the method doesn't change this.
/// - After an attempt that isn't the last, the step retries when the attempt
///   ended with a `5xx` response, or failed with any kind except
///   `invalid_request`, `invalid_redirect` and `too_many_redirects`.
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
/// The future is `Send` whenever the executor's and the timer's futures are.
///
/// [`MAX_REDIRECTS`]: crate::plan::MAX_REDIRECTS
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
        timeout: policy.timeout,
        redirects: policy.redirects,
    };
    let (record, response) = repeat(attempts, backoff, timer, &mut driver).await;
    StepResult { record, response }
}

/// Where a step's attempts come from: [`Driver`] for [`run_step`], and a fake
/// whose responses can be watched as they drop for a test.
trait Attempt {
    /// The response an attempt can end with.
    type Response;

    /// Makes the next attempt, and gives its record and its response.
    fn attempt(&mut self) -> impl Future<Output = (AttemptRecord, Option<Self::Response>)>;
}

/// The attempts [`run_step`] makes: each one a [`run_attempt`] of the
/// original request, timed on `timer`'s clock.
struct Driver<'a, E: HttpExecutor, T: Timer> {
    executor: &'a E,
    timer: &'a T,
    session: &'a mut E::Session,
    request: HttpRequest,
    timeout: Duration,
    redirects: u32,
}

impl<E: HttpExecutor, T: Timer> Attempt for Driver<'_, E, T> {
    type Response = HttpResponse;

    async fn attempt(&mut self) -> (AttemptRecord, Option<HttpResponse>) {
        let result = run_attempt(
            self.executor,
            self.timer,
            self.session,
            &self.request,
            self.timeout,
            self.redirects,
        )
        .await;
        (result.record, result.response)
    }
}

/// The attempt loop of [`run_step`]: makes up to `attempts` attempts through
/// `attempt`, and waits `backoff` through `timer` before each retry.
///
/// The response of an attempt that is retried is dropped before the wait
/// starts, so a retrying step never holds two responses, each up to the
/// response-size limit, at once. It is generic over the attempts so a test
/// can see when a response drops.
async fn repeat<A: Attempt, T: Timer>(
    attempts: u32,
    backoff: Duration,
    timer: &T,
    attempt: &mut A,
) -> (StepRecord, Option<A::Response>) {
    let (first, mut response) = attempt.attempt().await;
    let mut record = StepRecord::new(first);
    let mut made = 1;
    while made < attempts && is_retryable(record.attempts().last().map(|a| a.outcome())) {
        drop(response.take());
        timer.sleep(backoff).await;
        let (next, next_response) = attempt.attempt().await;
        record.push(next);
        response = next_response;
        made += 1;
    }
    (record, response)
}

fn is_retryable(outcome: Option<Outcome>) -> bool {
    match outcome {
        Some(Outcome::Response { status, .. }) => (500..=599).contains(&status),
        Some(Outcome::Failed { kind, .. }) => !is_requests_own(kind),
        None => false,
    }
}

/// Whether a failure of `kind` is the request's own error, which no retry
/// could fix. A step never retries one, and [`run_attempt`] lets one win
/// over the attempt's timeout, so the two rules can't drift apart.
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

        async fn attempt(&mut self) -> (AttemptRecord, Option<Counted>) {
            self.made += 1;
            self.live.fetch_add(1, Ordering::SeqCst);
            let hop = HopRecord {
                timing: HopTiming {
                    to_headers: None,
                    total: Duration::ZERO,
                    setup: None,
                },
                connection: None,
                sizes: BodySizes::default(),
                outcome: Outcome::Response {
                    status: 503,
                    truncated: false,
                },
            };
            let response = Counted {
                live: self.live.clone(),
                attempt: self.made,
            };
            (AttemptRecord::new(hop), Some(response))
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
        let (record, response) = block_on(repeat(3, backoff, &timer, &mut busy));
        assert_eq!(record.attempts().len(), 3);
        assert_eq!(*timer.seen.lock().unwrap(), [0, 0]);
        let response = response.expect("the last attempt's response");
        assert_eq!(response.attempt, 3);
        assert_eq!(live.load(Ordering::SeqCst), 1);
        drop(response);
        assert_eq!(live.load(Ordering::SeqCst), 0);
    }
}
