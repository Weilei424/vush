//! One request step: building its request, sending it with [`run_step`] and
//! judging the result.

use std::time::Instant;

use crate::plan::{Body, JsonTemplate, RequestStep, RequestTarget, StatusMatch, Template};
use crate::protocol::http::{HttpBody, HttpExecutor, HttpRequest, RequestUrl};
use crate::protocol::{JsonValue, Outcome, StepRecord};

use super::build::text;
use super::failure::StepFailure;
use super::step::{StepPolicy, StepResult, Timer, run_step};

/// Runs request step `step`: builds its request, sends it with [`run_step`]
/// on `executor`, `timer` and `session`, and judges its last attempt. It
/// gives the step's record and why it failed, if it did. The response is
/// dropped before it returns.
///
/// `base` is the plan's `base_url`, which a `path` joins to, `redirects` is
/// the scenario's `http.redirects`, and `deadline` is the limit the whole
/// step keeps to, or `None` for no limit. A failure of a step the limit cut
/// short is `deadline`, whatever the judging found. A step that passed stays
/// passed.
pub(super) async fn run_request<E: HttpExecutor, T: Timer>(
    executor: &E,
    timer: &T,
    session: &mut E::Session,
    step: &RequestStep,
    base: Option<&Template>,
    redirects: u32,
    deadline: Option<Instant>,
) -> (StepRecord, Option<StepFailure>) {
    let policy = StepPolicy {
        timeout: step.timeout,
        redirects,
        retry: step.retry.clone(),
        deadline,
    };
    let request = build(step, base);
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
    (record, failure)
}

/// The request `step` sends. Building a runner refused every reference, so
/// each template's text is used as written. A `path` always has a `base`:
/// the plan requires a `base_url` for a `path`, and building a runner
/// refuses a `base_url` with a reference when a request uses `path`.
fn build(step: &RequestStep, base: Option<&Template>) -> HttpRequest {
    let url = match &step.target {
        RequestTarget::Url(url) => RequestUrl::Absolute(text(url)),
        RequestTarget::Path(path) => RequestUrl::Joined {
            base: base.map(text).unwrap_or_default(),
            path: text(path),
        },
    };
    HttpRequest {
        method: step.method.clone(),
        url,
        query: pairs(&step.query),
        headers: pairs(&step.headers),
        body: step.body.as_ref().map(|body| match body {
            Body::Json(json) => HttpBody::Json(json_value(json)),
            Body::Text(body) => HttpBody::Text(text(body)),
            Body::Form(fields) => HttpBody::Form(pairs(fields)),
        }),
    }
}

fn pairs(pairs: &[(String, Template)]) -> Vec<(String, String)> {
    pairs
        .iter()
        .map(|(name, value)| (name.clone(), text(value)))
        .collect()
}

/// A `json` body as a value. It recurses as deep as the plan's own checks
/// did, so the plan's nesting bound covers it.
fn json_value(json: &JsonTemplate) -> JsonValue {
    match json {
        JsonTemplate::Null => JsonValue::Null,
        JsonTemplate::Bool(value) => JsonValue::Bool(*value),
        JsonTemplate::Number(number) => JsonValue::Number(*number),
        JsonTemplate::String(value) => JsonValue::String(text(value)),
        JsonTemplate::Array(items) => JsonValue::Array(items.iter().map(json_value).collect()),
        JsonTemplate::Object(members) => JsonValue::Object(
            members
                .iter()
                .map(|(key, value)| (key.clone(), json_value(value)))
                .collect(),
        ),
    }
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
