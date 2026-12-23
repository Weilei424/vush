//! Checks on durations, rates and load models.

use std::collections::HashSet;
use std::time::Duration;

use super::super::error::{PlanError, PlanErrorKind};
use super::super::load::{ClosedStop, ClosedVusLoad, LoadModel, RateSchedule, Stage};
use super::super::settings::{MAX_COOKIES, MAX_REDIRECTS, MAX_RESPONSE_SIZE};
use super::super::step::{
    Body, Condition, HttpMethod, MAX_HEADER_NAME_BYTES, MAX_REQUEST_HEADERS, MAX_RETRY_ATTEMPTS,
    RequestTarget, RetryPolicy, StatusMatch, expects_100_continue, has_http_scheme_prefix,
    is_host_and_port,
};
use super::super::template::{Template, TemplatePart};
use super::super::value::{ByteSize, JsonNumber, MAX_DURATION, Rate};
use super::super::workload::Scenario;
use super::{At, push};

/// Checks a duration at `at`: it may not be above [`MAX_DURATION`], and when
/// `positive` it may not be zero.
pub(super) fn duration(value: Duration, positive: bool, at: &At<'_>, errors: &mut Vec<PlanError>) {
    if positive && value.is_zero() {
        push(errors, at, PlanErrorKind::ZeroDuration);
    } else if value > MAX_DURATION {
        push(errors, at, PlanErrorKind::DurationTooLong);
    }
}

/// Checks a positive duration that was copied from `parent` unless the file
/// set it, so a bad inherited value is reported once, where it was set.
pub(super) fn inherited(
    value: Duration,
    parent: Duration,
    at: &At<'_>,
    errors: &mut Vec<PlanError>,
) {
    if value != parent {
        duration(value, true, at, errors);
    }
}

/// Checks a redirect limit. `at` is the `redirects` place.
pub(super) fn redirects(value: u32, at: &At<'_>, errors: &mut Vec<PlanError>) {
    if value > MAX_REDIRECTS {
        push(errors, at, PlanErrorKind::RedirectsTooHigh);
    }
}

/// Checks a cookie limit. `at` is the `max_cookies` place.
pub(super) fn max_cookies(value: u32, at: &At<'_>, errors: &mut Vec<PlanError>) {
    if value > MAX_COOKIES {
        push(errors, at, PlanErrorKind::TooManyCookies);
    }
}

/// Checks a response size limit. `at` is the `max_response_size` place.
pub(super) fn max_response_size(value: ByteSize, at: &At<'_>, errors: &mut Vec<PlanError>) {
    if value.0 > MAX_RESPONSE_SIZE.0 {
        push(errors, at, PlanErrorKind::ResponseSizeTooLarge);
    }
}

/// Checks how many distinct header names, ignoring ASCII case, a request
/// sets. `at` is the `headers` place.
pub(super) fn request_headers(
    names: &[(String, Template)],
    at: &At<'_>,
    errors: &mut Vec<PlanError>,
) {
    let distinct: HashSet<String> = names
        .iter()
        .map(|(name, _)| name.to_ascii_lowercase())
        .collect();
    if distinct.len() > MAX_REQUEST_HEADERS {
        push(errors, at, PlanErrorKind::TooManyHeaders);
    }
}

/// Reports a `Host` key after the first, in any letter case and whatever
/// its value, at its own place, `...headers.<name>`. `seen` says whether an
/// earlier key of the request was `Host`. The caller checks a request's
/// headers in order with one `seen`, so a repeat is reported where it
/// stands among the other headers' problems, and the first
/// [`MAX_PLAN_ERRORS`](crate::plan::MAX_PLAN_ERRORS) kept are the plan's first.
pub(super) fn repeated_host(name: &str, seen: &mut bool, at: &At<'_>, errors: &mut Vec<PlanError>) {
    if is_host(name) {
        if *seen {
            push(errors, at, PlanErrorKind::RepeatedHostHeader);
        }
        *seen = true;
    }
}

/// Whether a header name is `Host`, in any letter case.
fn is_host(name: &str) -> bool {
    name.eq_ignore_ascii_case("host")
}

/// The header names that carry credentials or cookies, in lowercase.
const CREDENTIAL_HEADERS: [&str; 3] = ["authorization", "proxy-authorization", "cookie"];

/// Whether `method` is `TRACE`.
fn is_trace(method: &HttpMethod) -> bool {
    method.as_str() == "TRACE"
}

/// Reports a header of a `TRACE` request that carries credentials or
/// cookies: `Authorization`, `Proxy-Authorization` or `Cookie`, in any
/// letter case, whatever its value, at its own place, `...headers.<name>`.
/// RFC 9110 §9.3.8 says a client must not send one in a `TRACE` request,
/// since the response echoes the request.
pub(super) fn trace_credentials(
    method: &HttpMethod,
    name: &str,
    at: &At<'_>,
    errors: &mut Vec<PlanError>,
) {
    if is_trace(method)
        && CREDENTIAL_HEADERS
            .iter()
            .any(|credential| name.eq_ignore_ascii_case(credential))
    {
        push(errors, at, PlanErrorKind::TraceCredentials);
    }
}

/// Reports the body of a `TRACE` request, at its key: `json`, `body` or
/// `form`. RFC 9110 §9.3.8 says a client must not send content in one.
pub(super) fn trace_body(method: &HttpMethod, at: &At<'_>, errors: &mut Vec<PlanError>) {
    if is_trace(method) {
        push(errors, at, PlanErrorKind::TraceBody);
    }
}

/// Reports an `Expect` header, in any letter case, whose value is wholly
/// literal and holds a `100-continue` expectation, when the request's
/// `body` is known to be empty: there is none, a `body` that is literally
/// empty, or a `form` with no fields. A `json` body always has content. RFC
/// 9110 §10.1.1 says a client must not send a `100-continue` expectation in
/// a request without content. It is reported at the header's own place,
/// `...headers.<name>`. A value or body that holds `${...}` is checked when
/// the request is sent.
pub(super) fn expect_without_body(
    name: &str,
    value: &Template,
    body: Option<&Body>,
    at: &At<'_>,
    errors: &mut Vec<PlanError>,
) {
    let empty = match body {
        None => true,
        Some(Body::Text(text)) => whole_literal(text) == Some(""),
        Some(Body::Form(fields)) => fields.is_empty(),
        Some(Body::Json(_)) => false,
    };
    if empty
        && name.eq_ignore_ascii_case("expect")
        && whole_literal(value).is_some_and(expects_100_continue)
    {
        push(errors, at, PlanErrorKind::ExpectWithoutBody);
    }
}

/// The text of a template with no `${...}`, or `None` when it holds one. An
/// empty template has no parts, and is the empty text.
fn whole_literal(template: &Template) -> Option<&str> {
    match template.parts() {
        [] => Some(""),
        [TemplatePart::Text(text)] => Some(text),
        _ => None,
    }
}

/// Checks a request-rate budget, if there is one.
pub(super) fn rate_budget(rate: Option<Rate>, at: &At<'_>, errors: &mut Vec<PlanError>) {
    if let Some(rate) = rate {
        fixed_rate(rate, at, errors);
    }
}

fn fixed_rate(rate: Rate, at: &At<'_>, errors: &mut Vec<PlanError>) {
    if rate.count == 0 {
        push(errors, at, PlanErrorKind::ZeroRate);
    }
}

/// The index of the first scenario where the peak user counts, added up in
/// order, pass the most user numbers there are.
pub(super) fn first_past_user_limit(scenarios: &[Scenario]) -> Option<usize> {
    let mut total = 0_u64;
    scenarios.iter().position(|scenario| {
        // Saturating, so no list of scenarios can overflow the total.
        total = total.saturating_add(u64::from(scenario.load.peak_users()));
        total > u64::from(u32::MAX)
    })
}

/// Checks a load model, whose own place is `at`.
pub(super) fn load(load: &LoadModel, at: &At<'_>, errors: &mut Vec<PlanError>) {
    match load {
        LoadModel::ClosedVus(ClosedVusLoad::Fixed { stop, .. }) => {
            if let ClosedStop::Duration(value) = stop {
                duration(*value, true, &at.key("duration"), errors);
            }
        }
        LoadModel::ClosedVus(ClosedVusLoad::Ramping { start, stages }) => {
            ramp(*start > 0, stages, |to| *to > 0, at, errors);
        }
        LoadModel::IterationRate {
            schedule, queue, ..
        } => {
            rate_schedule(schedule, at, errors);
            duration(
                queue.max_wait,
                false,
                &at.key("queue").key("max_wait"),
                errors,
            );
        }
        LoadModel::RequestRate { schedule, .. } => rate_schedule(schedule, at, errors),
    }
}

fn rate_schedule(schedule: &RateSchedule, at: &At<'_>, errors: &mut Vec<PlanError>) {
    match schedule {
        RateSchedule::Fixed {
            rate,
            duration: length,
        } => {
            fixed_rate(*rate, &at.key("rate"), errors);
            duration(*length, true, &at.key("duration"), errors);
        }
        RateSchedule::Ramping { start, stages } => {
            ramp(start.count > 0, stages, |to| to.count > 0, at, errors);
        }
    }
}

/// Checks the stages of a ramp. `start_above_zero` says whether the start is
/// above zero.
fn ramp<T>(
    start_above_zero: bool,
    stages: &[Stage<T>],
    above_zero: impl Fn(&T) -> bool,
    at: &At<'_>,
    errors: &mut Vec<PlanError>,
) {
    let stages_at = at.key("stages");
    if stages.is_empty() {
        push(errors, &stages_at, PlanErrorKind::NoStages);
        return;
    }
    let mut total = Duration::ZERO;
    for (index, stage) in stages.iter().enumerate() {
        duration(
            stage.over,
            false,
            &stages_at.index(index).key("over"),
            errors,
        );
        total = total.saturating_add(stage.over);
    }
    if !start_above_zero && !stages.iter().any(|stage| above_zero(&stage.to)) {
        push(errors, &stages_at, PlanErrorKind::IdleRamp);
    }
    if total.is_zero() {
        push(errors, &stages_at, PlanErrorKind::ZeroLengthRamp);
    }
}

/// Checks a request name. `at` is the request; problems are reported at `name`.
pub(super) fn request_name(name: Option<&str>, at: &At<'_>, errors: &mut Vec<PlanError>) {
    if name.is_some_and(|name| name.contains("${")) {
        push(errors, &at.key("name"), PlanErrorKind::TemplateInName);
    }
}

/// Checks a request target. `at` is the request; problems are reported at `path`.
pub(super) fn target(
    target: &RequestTarget,
    has_base_url: bool,
    at: &At<'_>,
    errors: &mut Vec<PlanError>,
) {
    if matches!(target, RequestTarget::Path(_)) && !has_base_url {
        push(errors, &at.key("path"), PlanErrorKind::PathNeedsBaseUrl);
    }
}

/// Header names the HTTP client sets itself, compared case-insensitively.
const FORBIDDEN_HEADERS: [&str; 7] = [
    "content-length",
    "transfer-encoding",
    "connection",
    "keep-alive",
    "proxy-connection",
    "upgrade",
    "te",
];

/// Whether a byte may appear in an HTTP token, such as a header name.
fn is_token_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&byte)
}

/// What is wrong with a header name, if anything: it must be an HTTP token,
/// then be at most [`MAX_HEADER_NAME_BYTES`] long. Only the first problem is
/// given. Whether the client sets the header itself isn't asked here.
pub(super) fn header_name_problem(name: &str) -> Option<PlanErrorKind> {
    if name.is_empty() || !name.bytes().all(is_token_byte) {
        Some(PlanErrorKind::InvalidHeaderName)
    } else if name.len() > MAX_HEADER_NAME_BYTES {
        Some(PlanErrorKind::HeaderNameTooLong)
    } else {
        None
    }
}

/// Checks one header. `at` is the header's own place, `...headers.<name>`:
/// a bad name is reported there and so is a bad literal value. A name is
/// checked for its bytes, then its length, then whether the client sets it,
/// and only the first problem is reported. A value is checked for control
/// characters in its literal text. Then a `Host` value with no `${...}`,
/// trimmed of leading and trailing spaces and tabs as the HTTP client trims
/// it, must pass [`is_host_and_port`]. A `Host` value holding `${...}` is
/// checked when the request is sent. Only the first problem of a value is
/// reported.
pub(super) fn header(name: &str, value: &Template, at: &At<'_>, errors: &mut Vec<PlanError>) {
    if let Some(kind) = header_name_problem(name) {
        push(errors, at, kind);
    } else if FORBIDDEN_HEADERS
        .iter()
        .any(|forbidden| name.eq_ignore_ascii_case(forbidden))
    {
        push(errors, at, PlanErrorKind::ForbiddenHeader);
    }
    let control = value.parts().iter().any(|part| match part {
        TemplatePart::Text(text) => text
            .bytes()
            .any(|byte| (byte < 0x20 && byte != b'\t') || byte == 0x7f),
        TemplatePart::Var(_) => false,
    });
    if control {
        push(errors, at, PlanErrorKind::ControlCharacterInHeader);
    } else if is_host(name)
        && let Some(text) = whole_literal(value)
        && !is_host_and_port(text.trim_matches([' ', '\t']))
    {
        push(errors, at, PlanErrorKind::InvalidHostHeader);
    }
}

/// The text of a template's first part when that is literal, else empty.
fn literal_prefix(template: &Template) -> &str {
    match template.parts().first() {
        Some(TemplatePart::Text(text)) => text,
        _ => "",
    }
}

/// Whether `text` is shaped like a URL scheme: a letter, then letters,
/// digits, `+`, `-` or `.`.
fn is_scheme(text: &str) -> bool {
    let mut bytes = text.bytes();
    bytes.next().is_some_and(|b| b.is_ascii_alphabetic())
        && bytes.all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'))
}

/// Checks a URL, the `url` of a request or the `base_url` when `is_base`.
/// Only the literal text before the first `${` is read, and the whole value
/// when it has no reference. An empty value has no parts and is literal too,
/// so it fails the scheme check. A value with a reference fails it when its
/// literal start can no longer become `http://` or `https://`, which the URL
/// sent must start with, so a broken `://`, such as `http:\\` or one with a
/// tab inside, is refused here and not only when it is sent. The authority,
/// where a user name or
/// password would be, is read as the URL parser reads it in `http` and
/// `https` URLs: every tab, LF and CR after the `://` is dropped, every `/`
/// and `\` right after the `://` is then skipped, and it ends at the next
/// `/`, `\`, `?` or `#`. So an `@` after a `\` that follows a host is in the
/// path, and one in `http:///u@h`, or with a tab between the slashes, is a
/// user name. A URL with no host is one where the literal text after the
/// `://`, tabs, LFs and CRs dropped, starts with `/`, `\`, `?` or `#`, or is
/// empty with no reference to fill it: the executor's rule, applied here
/// where the text is literal. `at` is the URL's own place.
pub(super) fn url(template: &Template, is_base: bool, at: &At<'_>, errors: &mut Vec<PlanError>) {
    let prefix = literal_prefix(template);
    let whole_literal = matches!(template.parts(), [] | [TemplatePart::Text(_)]);
    let other_scheme = prefix.split_once(':').is_some_and(|(scheme, _)| {
        is_scheme(scheme)
            && !scheme.eq_ignore_ascii_case("http")
            && !scheme.eq_ignore_ascii_case("https")
    });
    let can_still_be_http = || {
        ["http://", "https://"].iter().any(|scheme| {
            scheme
                .as_bytes()
                .get(..prefix.len())
                .is_some_and(|head| head.eq_ignore_ascii_case(prefix.as_bytes()))
        })
    };
    let not_http = !has_http_scheme_prefix(prefix) && (whole_literal || !can_still_be_http());
    if other_scheme || not_http {
        push(errors, at, PlanErrorKind::UnsupportedScheme);
    }
    if let Some((_, rest)) = prefix.split_once("://") {
        let rest: String = rest
            .chars()
            .filter(|c| !matches!(c, '\t' | '\n' | '\r'))
            .collect();
        if rest.starts_with(['/', '\\', '?', '#']) || (rest.is_empty() && whole_literal) {
            push(errors, at, PlanErrorKind::UrlNoHost);
        }
        let rest = rest.trim_start_matches(['/', '\\']);
        let authority = rest.split(['/', '\\', '?', '#']).next().unwrap_or(rest);
        if authority.contains('@') {
            push(errors, at, PlanErrorKind::CredentialsInUrl);
        }
    }
    if is_base && prefix.contains(['?', '#']) {
        push(errors, at, PlanErrorKind::QueryInBaseUrl);
    }
}

/// Checks a method. `at` is the `method` place.
pub(super) fn method(method: &HttpMethod, at: &At<'_>, errors: &mut Vec<PlanError>) {
    if method.as_str() == "CONNECT" {
        push(errors, at, PlanErrorKind::UnsupportedMethod);
    }
}

/// Checks a retry policy. `at` is the `retry` place.
pub(super) fn retry(
    retry: &RetryPolicy,
    method: &HttpMethod,
    at: &At<'_>,
    errors: &mut Vec<PlanError>,
) {
    if retry.attempts < 2 {
        push(errors, &at.key("attempts"), PlanErrorKind::TooFewAttempts);
    }
    if retry.attempts > MAX_RETRY_ATTEMPTS {
        push(errors, &at.key("attempts"), PlanErrorKind::TooManyAttempts);
    }
    duration(retry.backoff, false, &at.key("backoff"), errors);
    if !retry.allow_non_idempotent && !method.is_idempotent() {
        push(errors, at, PlanErrorKind::RetryNeedsOptIn);
    }
}

/// Checks a status match. `at` is the `expect.status` place.
pub(super) fn status(status: &StatusMatch, at: &At<'_>, errors: &mut Vec<PlanError>) {
    if let StatusMatch::OneOf(codes) = status {
        if codes.is_empty() {
            push(errors, at, PlanErrorKind::EmptyStatus);
        } else if codes.iter().any(|code| !(100..=599).contains(code)) {
            push(errors, at, PlanErrorKind::StatusOutOfRange);
        }
    }
}

/// Checks the list of an `all` or `any`. `at` is that key.
pub(super) fn condition_list(conditions: &[Condition], at: &At<'_>, errors: &mut Vec<PlanError>) {
    if conditions.is_empty() {
        push(errors, at, PlanErrorKind::NoConditions);
    }
}

/// Checks that a threshold's scenario exists. `at` is the threshold.
pub(super) fn threshold_scenario(
    scenario: Option<&str>,
    names: &HashSet<&str>,
    at: &At<'_>,
    errors: &mut Vec<PlanError>,
) {
    if scenario.is_some_and(|name| !names.contains(name)) {
        push(errors, &at.key("scenario"), PlanErrorKind::UnknownScenario);
    }
}

/// Checks that a number in a `json` body or a comparison is finite. `at` is
/// the number's own place.
pub(super) fn number(number: JsonNumber, at: &At<'_>, errors: &mut Vec<PlanError>) {
    if let JsonNumber::Float(value) = number
        && !value.is_finite()
    {
        push(errors, at, PlanErrorKind::NonFiniteNumber);
    }
}

#[cfg(test)]
mod tests {
    use std::num::{NonZeroU32, NonZeroU64};

    use super::super::super::load::QueuePolicy;
    use super::*;

    const MS: Duration = Duration::from_millis(1);

    fn run(check: impl FnOnce(&At<'_>, &mut Vec<PlanError>)) -> Vec<(String, PlanErrorKind)> {
        let mut errors = Vec::new();
        check(&At::Root.key("x"), &mut errors);
        errors
            .into_iter()
            .map(|e| (e.path.to_string(), e.kind))
            .collect()
    }

    fn rate(text: &str) -> Rate {
        text.parse().unwrap()
    }

    fn vus() -> NonZeroU32 {
        NonZeroU32::new(1).unwrap()
    }

    fn rate_loads(schedule: RateSchedule) -> [LoadModel; 2] {
        [
            LoadModel::IterationRate {
                schedule: schedule.clone(),
                max_vus: vus(),
                queue: QueuePolicy::default(),
            },
            LoadModel::RequestRate {
                schedule,
                vus: vus(),
            },
        ]
    }

    fn at_x(kind: PlanErrorKind, sub: &str) -> Vec<(String, PlanErrorKind)> {
        vec![(format!("x.{sub}"), kind)]
    }

    #[test]
    fn durations_at_the_ceiling_pass_and_one_millisecond_more_fails() {
        assert!(run(|at, e| duration(MAX_DURATION, true, at, e)).is_empty());
        assert_eq!(
            run(|at, e| duration(MAX_DURATION + MS, true, at, e)),
            [("x".to_string(), PlanErrorKind::DurationTooLong)]
        );
        assert_eq!(
            run(|at, e| duration(Duration::ZERO, true, at, e)),
            [("x".to_string(), PlanErrorKind::ZeroDuration)]
        );
        assert!(run(|at, e| duration(Duration::ZERO, false, at, e)).is_empty());
        assert_eq!(
            run(|at, e| duration(Duration::from_millis(u64::MAX), false, at, e)),
            [("x".to_string(), PlanErrorKind::DurationTooLong)]
        );
    }

    #[test]
    fn inherited_values_are_checked_only_where_they_differ() {
        assert!(run(|at, e| inherited(Duration::ZERO, Duration::ZERO, at, e)).is_empty());
        assert_eq!(
            run(|at, e| inherited(Duration::ZERO, Duration::from_secs(1), at, e)),
            [("x".to_string(), PlanErrorKind::ZeroDuration)]
        );
    }

    #[test]
    fn fixed_rates_must_be_above_zero() {
        for zero in ["0/s", "0/m"] {
            let schedule = RateSchedule::Fixed {
                rate: rate(zero),
                duration: Duration::from_secs(1),
            };
            for model in rate_loads(schedule) {
                assert_eq!(
                    run(|at, e| load(&model, at, e)),
                    at_x(PlanErrorKind::ZeroRate, "rate")
                );
            }
        }
        let schedule = RateSchedule::Fixed {
            rate: rate("1/h"),
            duration: Duration::from_secs(1),
        };
        for model in rate_loads(schedule) {
            assert!(run(|at, e| load(&model, at, e)).is_empty());
        }
        assert_eq!(
            run(|at, e| rate_budget(Some(rate("0/s")), at, e)),
            [("x".to_string(), PlanErrorKind::ZeroRate)]
        );
        assert!(run(|at, e| rate_budget(None, at, e)).is_empty());
    }

    #[test]
    fn fixed_load_durations_must_be_above_zero() {
        let closed = LoadModel::ClosedVus(ClosedVusLoad::Fixed {
            vus: vus(),
            stop: ClosedStop::Duration(Duration::ZERO),
        });
        assert_eq!(
            run(|at, e| load(&closed, at, e)),
            at_x(PlanErrorKind::ZeroDuration, "duration")
        );
        let schedule = RateSchedule::Fixed {
            rate: rate("1/s"),
            duration: Duration::ZERO,
        };
        for model in rate_loads(schedule) {
            assert_eq!(
                run(|at, e| load(&model, at, e)),
                at_x(PlanErrorKind::ZeroDuration, "duration")
            );
        }
        let iterations = LoadModel::ClosedVus(ClosedVusLoad::Fixed {
            vus: vus(),
            stop: ClosedStop::IterationsPerVu(NonZeroU64::new(1).unwrap()),
        });
        assert!(run(|at, e| load(&iterations, at, e)).is_empty());
    }

    fn stage<T>(to: T, over: Duration) -> Stage<T> {
        Stage { to, over }
    }

    fn closed_ramp(start: u32, stages: Vec<Stage<u32>>) -> LoadModel {
        LoadModel::ClosedVus(ClosedVusLoad::Ramping { start, stages })
    }

    #[test]
    fn ramps_must_rise_above_zero() {
        let s = Duration::from_secs(1);
        let idle = [
            closed_ramp(0, vec![stage(0, s), stage(0, s)]),
            rate_loads(RateSchedule::Ramping {
                start: rate("0/s"),
                stages: vec![stage(rate("0/m"), s)],
            })[0]
                .clone(),
        ];
        for model in idle {
            assert_eq!(
                run(|at, e| load(&model, at, e)),
                at_x(PlanErrorKind::IdleRamp, "stages")
            );
        }
        for model in [
            closed_ramp(5, vec![stage(0, s)]),
            closed_ramp(0, vec![stage(0, s), stage(3, s)]),
        ] {
            assert!(run(|at, e| load(&model, at, e)).is_empty());
        }
    }

    #[test]
    fn ramps_must_last_longer_than_zero() {
        let zero = closed_ramp(1, vec![stage(1, Duration::ZERO)]);
        assert_eq!(
            run(|at, e| load(&zero, at, e)),
            at_x(PlanErrorKind::ZeroLengthRamp, "stages")
        );
        let short = closed_ramp(1, vec![stage(1, Duration::ZERO), stage(1, MS)]);
        assert!(run(|at, e| load(&short, at, e)).is_empty());
        let huge = Duration::from_millis(u64::MAX);
        let long = closed_ramp(1, vec![stage(1, huge), stage(1, huge)]);
        assert_eq!(
            run(|at, e| load(&long, at, e)),
            [
                (
                    "x.stages[0].over".to_string(),
                    PlanErrorKind::DurationTooLong
                ),
                (
                    "x.stages[1].over".to_string(),
                    PlanErrorKind::DurationTooLong
                ),
            ]
        );
    }

    #[test]
    fn empty_ramps_report_only_no_stages() {
        let mut models = vec![closed_ramp(0, vec![])];
        models.extend(rate_loads(RateSchedule::Ramping {
            start: rate("0/s"),
            stages: vec![],
        }));
        for model in models {
            assert_eq!(
                run(|at, e| load(&model, at, e)),
                at_x(PlanErrorKind::NoStages, "stages")
            );
        }
    }

    #[test]
    fn queue_max_wait_may_be_zero_but_not_too_long() {
        let schedule = RateSchedule::Fixed {
            rate: rate("1/s"),
            duration: Duration::from_secs(1),
        };
        let with_wait = |max_wait| LoadModel::IterationRate {
            schedule: schedule.clone(),
            max_vus: vus(),
            queue: QueuePolicy {
                max_wait,
                ..QueuePolicy::default()
            },
        };
        assert!(run(|at, e| load(&with_wait(Duration::ZERO), at, e)).is_empty());
        assert_eq!(
            run(|at, e| load(&with_wait(MAX_DURATION + MS), at, e)),
            at_x(PlanErrorKind::DurationTooLong, "queue.max_wait")
        );
    }
}
