//! One request step: building its request, sending it with [`run_step`] and
//! judging the result.

use std::time::Instant;

use crate::plan::{Body, RequestStep, RequestTarget, StatusMatch, Template};
use crate::protocol::http::{HttpBody, HttpExecutor, HttpRequest, RequestUrl};
use crate::protocol::{Outcome, StepRecord};

use super::failure::StepFailure;
use super::inputs::Iteration;
use super::render::{self, Unset, Values};
use super::scenario::ScenarioRunner;
use super::step::{StepPolicy, StepResult, Timer, run_step};

/// Runs request step `step` of `runner`'s scenario: builds its request from
/// `iteration`'s values, sends it with [`run_step`] on `executor`, `timer`
/// and the user's session, and judges its last attempt. It gives the step's
/// record and why it failed, if it did. The response is dropped before it
/// returns.
///
/// The whole request is built before the first attempt, and every retry
/// sends that same request. When a reference in it has no value, the step
/// fails as `unset_variable`: nothing is sent, and there is no record.
///
/// `deadline` is the limit the whole step keeps to, or `None` for no limit.
/// A failure of a step the limit cut short is `deadline`, whatever the
/// judging found. A step that passed stays passed.
pub(super) async fn run_request<E: HttpExecutor, T: Timer>(
    runner: &ScenarioRunner,
    executor: &E,
    timer: &T,
    iteration: &mut Iteration<'_, E::Session>,
    step: &RequestStep,
    deadline: Option<Instant>,
) -> (Option<StepRecord>, Option<StepFailure>) {
    let values = Values {
        vu: iteration.vu,
        user: &iteration.user.variables,
        scopes: iteration.scopes,
    };
    let Ok(request) = build(step, runner.plan().base_url(), &values) else {
        return (None, Some(StepFailure::UnsetVariable));
    };
    let policy = StepPolicy {
        timeout: step.timeout,
        redirects: runner.scenario().http.redirects,
        retry: step.retry.clone(),
        deadline,
    };
    let session = &mut iteration.user.session;
    let StepResult {
        record,
        response,
        cut_short,
    } = run_step(executor, timer, session, request, &policy).await;
    drop(response);
    let failure = judge(&record, &step.expect.status).map(|failure| {
        if cut_short {
            StepFailure::Deadline
        } else {
            failure
        }
    });
    (Some(record), failure)
}

/// The request `step` sends, with every reference filled in from `values`.
/// `base` is the plan's `base_url`, which only a `path` joins to, so a
/// missing value in it fails no other step. A `path` always has a `base`:
/// the plan requires a `base_url` for one.
fn build(
    step: &RequestStep,
    base: Option<&Template>,
    values: &Values<'_>,
) -> Result<HttpRequest, Unset> {
    let url = match &step.target {
        RequestTarget::Url(url) => RequestUrl::Absolute(render::url(url, values)?),
        RequestTarget::Path(path) => RequestUrl::Joined {
            base: base
                .map(|base| render::url(base, values))
                .transpose()?
                .unwrap_or_default(),
            path: render::path(path, values)?,
        },
    };
    let body = match &step.body {
        Some(Body::Json(json)) => Some(HttpBody::Json(render::json(json, values)?)),
        Some(Body::Text(text)) => Some(HttpBody::Text(render::text(text, values)?)),
        Some(Body::Form(fields)) => Some(HttpBody::Form(pairs(fields, values)?)),
        None => None,
    };
    Ok(HttpRequest {
        method: step.method.clone(),
        url,
        query: pairs(&step.query, values)?,
        headers: pairs(&step.headers, values)?,
        body,
    })
}

fn pairs(
    pairs: &[(String, Template)],
    values: &Values<'_>,
) -> Result<Vec<(String, String)>, Unset> {
    pairs
        .iter()
        .map(|(name, value)| Ok((name.clone(), render::text(value, values)?)))
        .collect()
}

/// Judges a step by its last attempt's outcome: a response whose status
/// `expect` allows passes, one it doesn't allow is `status`, and anything
/// else is `no_response`. A record with no attempt is `no_response` too,
/// though [`run_step`] never makes one.
fn judge(record: &StepRecord, expect: &StatusMatch) -> Option<StepFailure> {
    match record.attempts().last().map(|attempt| attempt.outcome()) {
        Some(Outcome::Response { status, .. }) if allows(expect, status) => None,
        Some(Outcome::Response { .. }) => Some(StepFailure::Status),
        _ => Some(StepFailure::NoResponse),
    }
}

/// Whether `expect` allows `status`: `AnySuccess` allows 200 to 399, and
/// `OneOf` only its codes.
fn allows(expect: &StatusMatch, status: u16) -> bool {
    match expect {
        StatusMatch::AnySuccess => (200..=399).contains(&status),
        StatusMatch::OneOf(codes) => codes.contains(&status),
    }
}
