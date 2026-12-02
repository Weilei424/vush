//! One attempt at a request: the hop loop.

use std::time::{Duration, Instant};

use crate::plan::{MAX_DURATION, MAX_REDIRECTS};
use crate::protocol::http::{HttpExecutor, HttpRequest, HttpResponse};
use crate::protocol::{AttemptRecord, FailureKind, FailureStage};

use super::step::Timer;

/// What [`run_attempt`] leaves behind.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttemptResult {
    /// Every hop of the attempt, and its ending if it has one.
    pub record: AttemptRecord,
    /// The final response, present only when `record.outcome()` is a response.
    pub response: Option<HttpResponse>,
}

/// Runs one attempt: sends `request`, and follows redirects while the
/// executor's `follow` asks for them.
///
/// - A limit of N `redirects` allows at most N + 1 hops. With 0, nothing is
///   followed and a `3xx` is the response. A limit over [`MAX_REDIRECTS`] is
///   lowered to it, so the attempt follows at most 20 redirects and records
///   at most 21 hops, whoever calls it.
/// - The caller's clock, `timer`, times the whole attempt. The attempt takes
///   one deadline, `timeout` after [`Timer::now`] at its start, and each
///   `send` gets the time left until it on that clock. So the time between
///   hops counts as well as the hops' own: `follow`, and dropping the last
///   hop's response and request. After a `follow` that asks for another
///   hop, an attempt with no time left ends with `timeout` in `prepare`, and
///   that hop isn't sent. A `timeout` over [`MAX_DURATION`] is lowered to
///   it, so every attempt has a deadline, whoever calls it. Should even that
///   be too long to add to the clock's [`Instant`], each `send` gets the
///   whole `timeout`.
/// - Intermediate responses are dropped once `follow` has read them. Only
///   their hop records stay.
///
/// The future is `Send` whenever the executor's futures are.
pub async fn run_attempt<E: HttpExecutor, T: Timer>(
    executor: &E,
    timer: &T,
    session: &mut E::Session,
    request: HttpRequest,
    timeout: Duration,
    redirects: u32,
) -> AttemptResult {
    let redirects = redirects.min(MAX_REDIRECTS);
    let timeout = timeout.min(MAX_DURATION);
    let deadline = timer.now().checked_add(timeout);
    let mut request = request;
    let mut followed: u32 = 0;
    let mut left = time_left(deadline, timer, timeout);
    let mut record: Option<AttemptRecord> = None;
    loop {
        let hop = executor.send(session, &request, left).await;
        let hop_record = hop.record();
        match record.as_mut() {
            Some(record) => record.push(hop_record),
            None => record = Some(AttemptRecord::new(hop_record)),
        }
        let mut record_now = record.take().expect("the record was just set");
        let response = match hop.outcome {
            Ok(response) => response,
            Err(_) => {
                return AttemptResult {
                    record: record_now,
                    response: None,
                };
            }
        };
        if redirects == 0 {
            return AttemptResult {
                record: record_now,
                response: Some(response),
            };
        }
        match executor.follow(&request, &response) {
            Ok(None) => {
                return AttemptResult {
                    record: record_now,
                    response: Some(response),
                };
            }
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
                // The last hop's response and request go before the time
                // left is read, so the time dropping them takes counts too.
                drop(response);
                request = next;
                left = time_left(deadline, timer, timeout);
                if left.is_zero() {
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

/// The time from `timer`'s now until `deadline`, zero once it has passed, or
/// the whole `timeout` when there is no deadline.
fn time_left<T: Timer>(deadline: Option<Instant>, timer: &T, timeout: Duration) -> Duration {
    match deadline {
        Some(deadline) => deadline.saturating_duration_since(timer.now()),
        None => timeout,
    }
}
