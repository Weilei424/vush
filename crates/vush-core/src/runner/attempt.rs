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
/// - A `timeout` over [`MAX_DURATION`] is lowered to it, so every attempt
///   has a deadline, whoever calls it. Should even that be too long to add
///   to the clock's [`Instant`], the attempt has none, and each `send` gets
///   `None`.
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
    let deadline = timer.now().checked_add(timeout.min(MAX_DURATION));
    run_attempt_until(executor, timer, session, request, deadline, redirects).await
}

/// [`run_attempt`] with the attempt's `deadline` already set by its caller:
/// an instant on `timer`'s clock, or `None` for no deadline. Every `send`
/// gets it as it is, and a response the attempt takes at or past it is a
/// `timeout`, as in [`run_attempt`]. So a caller that sets the deadline at
/// one reading of the clock, as a step does, decides the attempt at that
/// same reading.
pub(super) async fn run_attempt_until<E: HttpExecutor, T: Timer>(
    executor: &E,
    timer: &T,
    session: &mut E::Session,
    request: &HttpRequest,
    deadline: Option<Instant>,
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
    deadline: Option<Instant>,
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
/// exactly the deadline. Never with no deadline.
fn reached<T: Timer>(deadline: Option<Instant>, timer: &T) -> bool {
    deadline.is_some_and(|deadline| timer.now() >= deadline)
}
