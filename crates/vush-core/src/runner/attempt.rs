//! One attempt at a request: the hop loop.

use std::time::{Duration, Instant};

use crate::plan::{MAX_DURATION, MAX_REDIRECTS};
use crate::protocol::http::{HttpExecutor, HttpRequest, HttpResponse};
use crate::protocol::{AttemptRecord, FailureKind, FailureStage};

use super::step::{Timer, is_requests_own};

/// What [`run_attempt`] leaves behind.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttemptResult {
    /// Every hop of the attempt, and its ending if it has one.
    pub record: AttemptRecord,
    /// The final response, present only when `record.outcome()` is a response.
    pub response: Option<HttpResponse>,
}

/// Runs one attempt: sends `request`, and follows redirects while the
/// executor's `follow` asks for them. `request` is sent as it is, never
/// copied, so a large body costs the attempt no time before its clock
/// starts.
///
/// - A limit of N `redirects` allows at most N + 1 hops. With 0, nothing is
///   followed and a `3xx` is the response. A limit over [`MAX_REDIRECTS`] is
///   lowered to it, so the attempt follows at most 20 redirects and records
///   at most 21 hops, whoever calls it.
/// - The caller's clock, `timer`, times the whole attempt. The attempt reads
///   [`Timer::now`] once, as it starts, and takes one deadline, `timeout`
///   after that reading. Every `send` gets that deadline as it is, an
///   instant on `timer`'s clock, which the executor reads too. So the time
///   between hops counts as well as the hops' own: `follow`, and dropping
///   the last hop's response and request. A hop the time runs out in fails
///   in the stage it reached, as the executor reports it. Time that runs out
///   after a hop's response arrived ends the attempt with `timeout` in
///   `prepare`: after a `follow` that asks for another hop, that hop isn't
///   sent, and the response that ends the attempt, after its `follow` or,
///   with no redirects, as soon as it arrives, is the attempt's only while
///   `timer`'s clock hasn't reached the deadline. At exactly the deadline,
///   no time is left. A hop that fails once the time has run out ends the
///   attempt with `timeout` in the stage the hop failed in, and the hop's
///   record keeps its own failure.
/// - The request's own errors win over `timeout`: a hop that fails with
///   `invalid_request`, a `follow` that fails with `invalid_redirect`, and a
///   redirect past the limit (`too_many_redirects`) end the attempt with that
///   error even when the time ran out first, so a step doesn't retry them.
/// - A `timeout` over [`MAX_DURATION`] is lowered to it. Should even that be
///   too long to add to the clock's [`Instant`], the deadline is the latest
///   instant found by halving the timeout until the addition fits: at
///   least half the way to the latest instant the clock can hold. So every
///   attempt has a finite deadline, never before its start, whoever calls
///   it.
/// - Intermediate responses are dropped once `follow` has read them. Only
///   their hop records stay.
///
/// The future is `Send` whenever the executor's futures are.
pub async fn run_attempt<E: HttpExecutor, T: Timer>(
    executor: &E,
    timer: &T,
    session: &mut E::Session,
    request: &HttpRequest,
    timeout: Duration,
    redirects: u32,
) -> AttemptResult {
    let deadline = deadline_after(timer.now(), timeout.min(MAX_DURATION));
    run_attempt_until(executor, timer, session, request, deadline, redirects).await
}

/// [`run_attempt`] with the attempt's `deadline` already set by its caller:
/// an instant on `timer`'s clock. Every `send` gets it as it is, and a
/// response the attempt takes at or past it is a `timeout`, as in
/// [`run_attempt`]. So a caller that sets the deadline at one reading of the
/// clock, as a step does, decides the attempt at that same reading.
pub(super) async fn run_attempt_until<E: HttpExecutor, T: Timer>(
    executor: &E,
    timer: &T,
    session: &mut E::Session,
    request: &HttpRequest,
    deadline: Instant,
    redirects: u32,
) -> AttemptResult {
    let redirects = redirects.min(MAX_REDIRECTS);
    // The request a redirect asked for, once there is one. Until then the
    // caller's own request is sent, uncopied.
    let mut redirected: Option<HttpRequest> = None;
    let mut followed: u32 = 0;
    let mut record: Option<AttemptRecord> = None;
    loop {
        let request = redirected.as_ref().unwrap_or(request);
        let hop = executor.send(session, request, deadline).await;
        let hop_record = hop.record();
        match record.as_mut() {
            Some(record) => record.push(hop_record),
            None => record = Some(AttemptRecord::new(hop_record)),
        }
        let mut record_now = record.take().expect("the record was just set");
        let response = match hop.outcome {
            Ok(response) => response,
            Err(failure) => {
                if !wins_over_timeout(failure.kind) && reached(deadline, timer) {
                    record_now.end_with(FailureKind::Timeout, failure.stage);
                }
                return AttemptResult {
                    record: record_now,
                    response: None,
                };
            }
        };
        if redirects == 0 {
            return accept(record_now, response, deadline, timer);
        }
        match executor.follow(request, &response) {
            Ok(None) => return accept(record_now, response, deadline, timer),
            Err(failure) => {
                record_now.end_with(failure.kind, failure.stage);
                return AttemptResult {
                    record: record_now,
                    response: None,
                };
            }
            Ok(Some(next)) => {
                if followed == redirects {
                    record_now.end_with(FailureKind::TooManyRedirects, FailureStage::Prepare);
                    return AttemptResult {
                        record: record_now,
                        response: None,
                    };
                }
                // The last hop's response and request go before the clock
                // is read, so the time dropping them takes counts too.
                drop(response);
                redirected = Some(next);
                if reached(deadline, timer) {
                    record_now.end_with(FailureKind::Timeout, FailureStage::Prepare);
                    return AttemptResult {
                        record: record_now,
                        response: None,
                    };
                }
                followed += 1;
                record = Some(record_now);
            }
        }
    }
}

/// Whether a failure of `kind` stays the attempt's even once its time has
/// run out: a timeout already, or one of the request's own errors, which no
/// retry could fix and which a step never retries.
fn wins_over_timeout(kind: FailureKind) -> bool {
    kind == FailureKind::Timeout || is_requests_own(kind)
}

/// Ends the attempt with `response`, the last hop's, unless the attempt's
/// time ran out first on `timer`'s clock. Then it ends with `timeout` in
/// `prepare`, as between hops, and gives no response.
fn accept<T: Timer>(
    mut record: AttemptRecord,
    response: HttpResponse,
    deadline: Instant,
    timer: &T,
) -> AttemptResult {
    if reached(deadline, timer) {
        record.end_with(FailureKind::Timeout, FailureStage::Prepare);
        return AttemptResult {
            record,
            response: None,
        };
    }
    AttemptResult {
        record,
        response: Some(response),
    }
}

/// Whether `timer`'s clock has reached `deadline`: no time is left at
/// exactly the deadline.
fn reached<T: Timer>(deadline: Instant, timer: &T) -> bool {
    timer.now() >= deadline
}

/// The instant `wait` after `now`, or, when that would overflow the clock's
/// [`Instant`], the latest instant found by halving `wait` until the
/// addition fits. Halving ends, because `now` plus zero always fits. When
/// it overflows, the result is at least half the way from `now` to the
/// latest instant the clock can hold, so the deadline it gives is finite
/// and never before `now`.
pub(crate) fn deadline_after(now: Instant, wait: Duration) -> Instant {
    let mut wait = wait;
    loop {
        if let Some(deadline) = now.checked_add(wait) {
            return deadline;
        }
        wait /= 2;
    }
}

#[cfg(test)]
mod tests {
    use std::pin::pin;
    use std::sync::Mutex;
    use std::task::{Context, Poll, Waker};

    use super::*;
    use crate::protocol::http::HttpHop;
    use crate::protocol::http::{RequestUrl, WireVersion};
    use crate::protocol::{BodySizes, Failure, HopTiming, Outcome};

    /// Polls a future once. The fakes never wait, so one poll finishes it.
    fn block_on<F: Future>(future: F) -> F::Output {
        let mut future = pin!(future);
        let mut context = Context::from_waker(Waker::noop());
        match future.as_mut().poll(&mut context) {
            Poll::Ready(output) => output,
            Poll::Pending => panic!("the fakes never wait"),
        }
    }

    /// The latest instant the clock can hold, found with [`deadline_after`]
    /// itself: each call gets at least half the way there, so the calls
    /// reach it.
    fn latest() -> Instant {
        let mut latest = Instant::now();
        loop {
            let next = deadline_after(latest, Duration::MAX);
            if next == latest {
                return latest;
            }
            latest = next;
        }
    }

    /// An executor that answers every `send` with a `200` at once and
    /// records the deadline it got.
    struct Answers {
        deadlines: Mutex<Vec<Instant>>,
    }

    impl HttpExecutor for Answers {
        type Session = ();

        fn new_session(&self) {}

        async fn send(&self, _: &mut (), _: &HttpRequest, deadline: Instant) -> HttpHop {
            self.deadlines.lock().unwrap().push(deadline);
            HttpHop {
                timing: HopTiming {
                    to_headers: None,
                    total: Duration::ZERO,
                    setup: None,
                },
                connection: None,
                sizes: BodySizes::default(),
                outcome: Ok(HttpResponse {
                    status: 200,
                    version: WireVersion::Http11,
                    headers: Vec::new(),
                    body: Vec::new(),
                    truncated: false,
                    encoded: false,
                }),
            }
        }

        fn follow(
            &self,
            _: &HttpRequest,
            _: &HttpResponse,
        ) -> Result<Option<HttpRequest>, Failure> {
            Ok(None)
        }
    }

    /// A clock that stands still at `now`.
    struct Still {
        now: Instant,
    }

    impl Timer for Still {
        async fn sleep(&self, _: Duration) {
            unreachable!("an attempt never waits")
        }

        async fn sleep_until(&self, _: Instant) {
            unreachable!("an attempt never waits")
        }

        fn now(&self) -> Instant {
            self.now
        }
    }

    fn request() -> HttpRequest {
        HttpRequest {
            method: "GET".parse().expect("GET is a method"),
            url: RequestUrl::Absolute("http://127.0.0.1/".to_owned()),
            query: Vec::new(),
            headers: Vec::new(),
            body: None,
        }
    }

    #[test]
    fn a_wait_that_fits_is_added_as_it_is() {
        let now = Instant::now();
        assert_eq!(deadline_after(now, Duration::ZERO), now);
        assert_eq!(
            deadline_after(now, Duration::from_secs(5)),
            now + Duration::from_secs(5)
        );
        assert_eq!(deadline_after(now, MAX_DURATION), now + MAX_DURATION);
    }

    /// A wait that overflows gives an instant at least half the way to the
    /// latest one: twice the time it adds, and a nanosecond, would overflow.
    #[test]
    fn a_wait_that_overflows_gets_at_least_half_the_way() {
        let now = Instant::now();
        let deadline = deadline_after(now, Duration::MAX);
        assert!(deadline > now);
        let added = deadline - now;
        let doubled = added
            .checked_mul(2)
            .and_then(|doubled| doubled.checked_add(Duration::from_nanos(1)))
            .expect("the time added is below half of `Duration::MAX`");
        assert_eq!(now.checked_add(doubled), None);
        // At the latest instant, nothing more fits.
        let latest = latest();
        assert_eq!(latest.checked_add(Duration::from_nanos(1)), None);
        assert_eq!(deadline_after(latest, Duration::from_secs(30)), latest);
    }

    /// An attempt on a clock 10 s before its latest instant, with a 30 s
    /// timeout, hands `send` a finite deadline, at least half the way to the
    /// latest instant, and still ends with its response.
    #[test]
    fn an_attempt_near_the_clocks_end_has_a_finite_deadline() {
        let latest = latest();
        let now = latest - Duration::from_secs(10);
        let executor = Answers {
            deadlines: Mutex::new(Vec::new()),
        };
        let timer = Still { now };
        let result = block_on(run_attempt(
            &executor,
            &timer,
            &mut (),
            &request(),
            Duration::from_secs(30),
            0,
        ));
        let deadlines = executor.deadlines.lock().unwrap().clone();
        let [deadline] = deadlines[..] else {
            panic!("`send` was called {} times", deadlines.len());
        };
        assert!(deadline >= now + Duration::from_secs(5), "{deadline:?}");
        assert!(deadline <= latest);
        assert_eq!(
            result.record.outcome(),
            Outcome::Response {
                status: 200,
                truncated: false,
            }
        );
        assert_eq!(result.response.map(|response| response.status), Some(200));
    }
}
