//! One request step: building its request, sending it with [`run_step`],
//! judging the result, and writing or clearing the variables it extracts.

use std::time::Instant;

use crate::plan::{Body, Extraction, RequestStep, RequestTarget, StatusMatch, Template};
use crate::protocol::http::{HttpBody, HttpExecutor, HttpRequest, RequestUrl};
use crate::protocol::{JsonValue, Outcome, StepRecord};

use super::check::{Checks, judge};
use super::compare::Expected;
use super::failure::StepFailure;
use super::inputs::{Iteration, Variables};
use super::render::{self, Unset, Values};
use super::scenario::ScenarioRunner;
use super::step::{StepPolicy, StepResult, Timer, run_step};

/// Runs request step `step` of `runner`'s scenario: builds its request from
/// `iteration`'s values, sends it with [`run_step`] on `executor`, `timer`
/// and the user's session, and judges its last attempt. It gives the step's
/// record and why it failed, if it did. The response is dropped before it
/// returns.
///
/// The whole request, and the values its checks expect, are built once,
/// before the first attempt, so a check reads the variables as they were
/// before the step. Every retry sends that same request, and the step is
/// judged once, on its last attempt's response. A whole `"${x}"` in
/// `equals` or `not_equals` borrows the stored value until then, so it is
/// never copied. When a reference in either can't be filled, the step
/// fails as `unset_variable`: nothing is sent, and there is no record. A
/// reference can't be filled when its name has no value, when text is
/// wanted and its value has none (a `null`, or a value that can't be
/// written as JSON), when it would nest a `json` body past 128 levels, or
/// when it is a whole `"${x}"` in `equals` or `not_equals` whose value nests
/// past 128 levels or holds a number that isn't finite.
///
/// A step whose status passed is then judged by its body checks, and takes
/// its `extract` values from the last attempt's response once they pass.
///
/// `deadline` is the limit the whole step keeps to, or `None` for no limit.
/// A failure of a step the limit cut short is `deadline`, whatever the
/// judging found. A step that passed stays passed.
///
/// A step that passes writes every variable it extracts, and one that fails,
/// for any reason, clears them all. Both happen after the step's last wait,
/// so a future dropped before it ends changes no variable.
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
    let Ok((request, checks)) = build(step, runner.plan().base_url(), &values) else {
        let failed = Err(StepFailure::UnsetVariable);
        let variables = &mut iteration.user.variables;
        return (None, write_or_clear(variables, &step.extract, failed));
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
    let taken = match (judge_status(&record, &step.expect.status), &response) {
        (Some(failure), _) => Err(failure),
        (None, _) if checks.is_empty() && step.extract.is_empty() => Ok(Vec::new()),
        (None, Some(response)) => {
            let limit = runner.scenario().limits.max_variable_size.0;
            judge(response, &checks, &step.extract, limit)
        }
        // A passed status with no response kept means the step dropped the
        // response for a retry and then found no time left, which only a
        // step cut short does (see `StepResult::response`). Its checks have
        // no body to judge.
        (None, None) => Err(StepFailure::Deadline),
    };
    let taken = taken.map_err(|failure| {
        if cut_short {
            StepFailure::Deadline
        } else {
            failure
        }
    });
    let failure = write_or_clear(&mut iteration.user.variables, &step.extract, taken);
    (Some(record), failure)
}

/// Ends a step that extracts `extractions`: writes the value `taken` holds
/// for each, in their order, or clears all of them when the step failed. It
/// gives why the step failed, if it did.
fn write_or_clear(
    variables: &mut Variables,
    extractions: &[Extraction],
    taken: Result<Vec<JsonValue>, StepFailure>,
) -> Option<StepFailure> {
    match taken {
        Ok(values) => {
            for (extraction, value) in extractions.iter().zip(values) {
                variables.set(extraction.var.as_str(), value);
            }
            None
        }
        Err(failure) => {
            for extraction in extractions {
                variables.remove(&extraction.var);
            }
            Some(failure)
        }
    }
}

/// The request `step` sends and the checks its response must pass, with
/// every reference filled in from `values`. The checks borrow `step`'s
/// paths and the stored values they compare with. `base` is the plan's
/// `base_url`, which only a `path` joins to, so a missing value in it fails
/// no other step. A `path` always has a `base`: the plan requires a
/// `base_url` for one.
fn build<'a>(
    step: &'a RequestStep,
    base: Option<&Template>,
    values: &Values<'a>,
) -> Result<(HttpRequest, Checks<'a>), Unset> {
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
    let request = HttpRequest {
        method: step.method.clone(),
        url,
        query: pairs(&step.query, values)?,
        headers: pairs(&step.headers, values)?,
        body,
    };
    let checks = Checks {
        body_contains: step
            .expect
            .body_contains
            .as_ref()
            .map(|text| render::text(text, values))
            .transpose()?,
        json: step
            .expect
            .json
            .iter()
            .map(|check| Ok((&check.path, Expected::fill(&check.op, values)?)))
            .collect::<Result<_, Unset>>()?,
    };
    Ok((request, checks))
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
fn judge_status(record: &StepRecord, expect: &StatusMatch) -> Option<StepFailure> {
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
