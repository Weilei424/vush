//! The structural checks that run when a draft becomes a plan.
//!
//! The walk visits a draft in plan order and passes down a borrowed [`At`]
//! path, so nothing is allocated until a problem is recorded. Every problem
//! is recorded through [`push`], which keeps at most [`MAX_PLAN_ERRORS`].

use std::cmp::Ordering;
use std::collections::HashSet;
use std::time::Duration;

use super::error::{MAX_PLAN_ERRORS, PathSegment, PlanError, PlanErrorKind, PlanPath};
use super::step::{
    Body, Comparison, Condition, Extraction, JsonTemplate, RequestStep, RequestTarget, Scalar, Step,
};
use super::template::Template;
use super::threshold::{BoundOp, Threshold, ThresholdCheck};
use super::workload::PlanDraft;
use crate::protocol::MAX_JSON_DEPTH;

use vars::{Place, Writers};

mod values;
mod vars;

/// A place in a draft, as a chain of borrowed links back to the root.
#[derive(Clone, Copy)]
pub(super) enum At<'a> {
    Root,
    Key(&'a At<'a>, &'a str),
    Index(&'a At<'a>, usize),
}

impl<'a> At<'a> {
    /// The place under this one at a map key.
    pub(super) fn key(&'a self, key: &'a str) -> At<'a> {
        At::Key(self, key)
    }

    /// The place under this one at a list position.
    pub(super) fn index(&'a self, index: usize) -> At<'a> {
        At::Index(self, index)
    }

    /// Builds the owned path. Only called when a problem is recorded.
    /// [`PathSegment::for_key`] cuts a long key, so a huge key can't be
    /// copied into every error under it.
    pub(super) fn path(&self) -> PlanPath {
        let mut segments = Vec::new();
        let mut at = self;
        loop {
            match at {
                At::Root => break,
                At::Key(parent, key) => {
                    segments.push(PathSegment::for_key(key));
                    at = parent;
                }
                At::Index(parent, index) => {
                    segments.push(PathSegment::Index(*index));
                    at = parent;
                }
            }
        }
        segments.reverse();
        PlanPath::new(segments)
    }
}

/// Records a problem at a place, keeping at most [`MAX_PLAN_ERRORS`] in the
/// order they are found. The first problem past that is recorded as one
/// [`PlanErrorKind::TooManyErrors`] with an empty path, which ends the list.
/// Later problems are dropped without building their paths.
pub(super) fn push(errors: &mut Vec<PlanError>, at: &At<'_>, kind: PlanErrorKind) {
    let error = match errors.len().cmp(&MAX_PLAN_ERRORS) {
        Ordering::Less => PlanError {
            path: at.path(),
            kind,
        },
        Ordering::Equal => PlanError {
            path: PlanPath::default(),
            kind: PlanErrorKind::TooManyErrors,
        },
        Ordering::Greater => return,
    };
    errors.push(error);
}

/// What the walk carries down: the `http.timeout` that requests inherit,
/// whether there is a `base_url`, where references are read, the names each
/// list's `extract`s set, and the scenario's `extract` entry that goes past
/// its `max_variables`.
#[derive(Clone, Copy)]
struct Scope<'w> {
    request_timeout: Duration,
    has_base_url: bool,
    place: Place,
    writers: &'w Writers<'w>,
    past_max: Option<&'w Extraction>,
}

/// Finds the problems in a draft, in plan order: `base_url`, file-level
/// `http`, `limits`, `setup` and `teardown`, then `thresholds`, then
/// `scenarios`. It keeps the first [`MAX_PLAN_ERRORS`], and ends a list that
/// was cut with one [`PlanErrorKind::TooManyErrors`].
pub(super) fn check(draft: &PlanDraft) -> Vec<PlanError> {
    let mut errors = Vec::new();
    let root = At::Root;
    let writers = Writers::collect(draft);
    let scope = Scope {
        request_timeout: draft.http.timeout,
        has_base_url: draft.base_url.is_some(),
        place: Place::FileSetup,
        writers: &writers,
        past_max: None,
    };
    if let Some(base_url) = &draft.base_url {
        values::url(base_url, true, &root.key("base_url"), &mut errors);
        vars::template(
            base_url,
            Place::BaseUrl,
            &writers,
            &root.key("base_url"),
            &mut errors,
        );
    }
    let names: HashSet<&str> = draft.scenarios.iter().map(|s| s.name.as_str()).collect();
    values::duration(
        draft.http.timeout,
        true,
        &root.key("http").key("timeout"),
        &mut errors,
    );
    values::redirects(
        draft.http.redirects,
        &root.key("http").key("redirects"),
        &mut errors,
    );
    values::max_response_size(
        draft.http.max_response_size,
        &root.key("http").key("max_response_size"),
        &mut errors,
    );
    let limits = root.key("limits");
    values::max_cookies(
        draft.limits.max_cookies,
        &limits.key("max_cookies"),
        &mut errors,
    );
    values::duration(
        draft.limits.hook_timeout,
        true,
        &limits.key("hook_timeout"),
        &mut errors,
    );
    values::rate_budget(
        draft.max_request_rate,
        &limits.key("max_request_rate"),
        &mut errors,
    );
    check_steps(&draft.setup, &root.key("setup"), scope, &mut errors);
    let teardown = Scope {
        place: Place::FileTeardown,
        ..scope
    };
    check_steps(
        &draft.teardown,
        &root.key("teardown"),
        teardown,
        &mut errors,
    );
    let thresholds = root.key("thresholds");
    for (index, threshold) in draft.thresholds.iter().enumerate() {
        check_threshold(threshold, &names, &thresholds.index(index), &mut errors);
    }
    let scenarios = root.key("scenarios");
    if draft.scenarios.is_empty() {
        push(&mut errors, &scenarios, PlanErrorKind::NoScenarios);
    }
    let mut seen_names = HashSet::new();
    let users_past = values::first_past_user_limit(&draft.scenarios);
    for index in 0..draft.scenarios.len() {
        check_scenario(
            draft,
            index,
            users_past == Some(index),
            &scenarios.index(index),
            &mut seen_names,
            &writers,
            &mut errors,
        );
    }
    errors
}

/// Checks one threshold, whose own place is `at`.
fn check_threshold(
    threshold: &Threshold,
    names: &HashSet<&str>,
    at: &At<'_>,
    errors: &mut Vec<PlanError>,
) {
    if let ThresholdCheck::HttpRequestDuration { bound, .. } = &threshold.check {
        let key = match bound.op {
            BoundOp::Lt => "lt",
            BoundOp::Lte => "lte",
            BoundOp::Gt => "gt",
            BoundOp::Gte => "gte",
        };
        values::duration(bound.value, false, &at.key(key), errors);
    }
    values::threshold_scenario(threshold.scenario.as_deref(), names, at, errors);
}

/// Checks scenario number `index`, whose own place is `at`. `users_past` says
/// that this scenario takes the users past the most numbers there are.
fn check_scenario<'a>(
    draft: &'a PlanDraft,
    index: usize,
    users_past: bool,
    at: &At<'_>,
    seen_names: &mut HashSet<&'a str>,
    writers: &Writers<'_>,
    errors: &mut Vec<PlanError>,
) {
    let scenario = &draft.scenarios[index];
    let scope = Scope {
        request_timeout: scenario.http.timeout,
        has_base_url: draft.base_url.is_some(),
        place: Place::User(index),
        writers,
        past_max: vars::first_past_max_variables(scenario),
    };
    if !seen_names.insert(scenario.name.as_str()) {
        push(
            errors,
            &at.key("name"),
            PlanErrorKind::DuplicateScenarioName,
        );
    }
    values::load(&scenario.load, &at.key("load"), errors);
    if users_past {
        push(errors, &at.key("load"), PlanErrorKind::TooManyUsers);
    }
    values::inherited(
        scenario.http.timeout,
        draft.http.timeout,
        &at.key("http").key("timeout"),
        errors,
    );
    if scenario.http.redirects != draft.http.redirects {
        values::redirects(
            scenario.http.redirects,
            &at.key("http").key("redirects"),
            errors,
        );
    }
    if scenario.http.max_response_size != draft.http.max_response_size {
        values::max_response_size(
            scenario.http.max_response_size,
            &at.key("http").key("max_response_size"),
            errors,
        );
    }
    let limits = at.key("limits");
    if scenario.limits.max_cookies != draft.limits.max_cookies {
        values::max_cookies(
            scenario.limits.max_cookies,
            &limits.key("max_cookies"),
            errors,
        );
    }
    values::inherited(
        scenario.limits.hook_timeout,
        draft.limits.hook_timeout,
        &limits.key("hook_timeout"),
        errors,
    );
    values::rate_budget(
        scenario.max_request_rate,
        &limits.key("max_request_rate"),
        errors,
    );
    let setup = Scope {
        place: Place::ScenarioSetup(index),
        ..scope
    };
    check_steps(&scenario.setup, &at.key("setup"), setup, errors);
    let teardown = Scope {
        place: Place::ScenarioTeardown(index),
        ..scope
    };
    check_steps(&scenario.teardown, &at.key("teardown"), teardown, errors);
    check_steps(&scenario.vu_setup, &at.key("vu_setup"), scope, errors);
    check_steps(&scenario.vu_teardown, &at.key("vu_teardown"), scope, errors);
    let steps = at.key("steps");
    if scenario.steps.is_empty() {
        push(errors, &steps, PlanErrorKind::NoSteps);
    }
    check_steps(&scenario.steps, &steps, scope, errors);
}

/// Checks a condition, whose own place is `at`.
fn check_condition(
    condition: &Condition,
    at: &At<'_>,
    scope: Scope<'_>,
    errors: &mut Vec<PlanError>,
) {
    match condition {
        Condition::Compare { var, op } => {
            vars::reference(
                var,
                scope.place,
                scope.writers,
                None,
                &at.key("var"),
                errors,
            );
            check_comparison(op, at, scope, errors);
        }
        Condition::All(list) => check_conditions(list, &at.key("all"), scope, errors),
        Condition::Any(list) => check_conditions(list, &at.key("any"), scope, errors),
        Condition::Not(inner) => check_condition(inner, &at.key("not"), scope, errors),
    }
}

fn check_conditions(
    list: &[Condition],
    at: &At<'_>,
    scope: Scope<'_>,
    errors: &mut Vec<PlanError>,
) {
    values::condition_list(list, at, errors);
    for (index, item) in list.iter().enumerate() {
        check_condition(item, &at.index(index), scope, errors);
    }
}

/// Checks the template in a comparison, if it has one, at its op key under
/// `at`: `equals`, `not_equals` or `contains`.
fn check_comparison(op: &Comparison, at: &At<'_>, scope: Scope<'_>, errors: &mut Vec<PlanError>) {
    // Every variant is named, so a new one that holds a template or a number
    // can't be skipped without a compile error here.
    match op {
        Comparison::Equals(scalar) => check_scalar(scalar, &at.key("equals"), scope, errors),
        Comparison::NotEquals(scalar) => {
            check_scalar(scalar, &at.key("not_equals"), scope, errors);
        }
        Comparison::Contains(template) => {
            check_template(template, &at.key("contains"), scope, errors);
        }
        Comparison::Gt(number) => values::number(*number, &at.key("gt"), errors),
        Comparison::Gte(number) => values::number(*number, &at.key("gte"), errors),
        Comparison::Lt(number) => values::number(*number, &at.key("lt"), errors),
        Comparison::Lte(number) => values::number(*number, &at.key("lte"), errors),
        Comparison::Exists(_) => {}
    }
}

/// Checks the value of an `equals` or `not_equals`, whose own place is `at`.
fn check_scalar(scalar: &Scalar, at: &At<'_>, scope: Scope<'_>, errors: &mut Vec<PlanError>) {
    match scalar {
        Scalar::String(template) => check_template(template, at, scope, errors),
        Scalar::Number(number) => values::number(*number, at, errors),
        Scalar::Null | Scalar::Bool(_) => {}
    }
}

fn check_template(template: &Template, at: &At<'_>, scope: Scope<'_>, errors: &mut Vec<PlanError>) {
    vars::template(template, scope.place, scope.writers, at, errors);
}

/// Checks the values of a `query`, `headers` or `form` map, whose own place is
/// `at`.
fn check_pairs(
    pairs: &[(String, Template)],
    at: &At<'_>,
    scope: Scope<'_>,
    errors: &mut Vec<PlanError>,
) {
    for (name, template) in pairs {
        check_template(template, &at.key(name), scope, errors);
    }
}

/// Checks every string and number in a `json` body, whose own place is `at`.
fn check_json(json: &JsonTemplate, at: &At<'_>, scope: Scope<'_>, errors: &mut Vec<PlanError>) {
    match json {
        JsonTemplate::String(template) => check_template(template, at, scope, errors),
        JsonTemplate::Number(number) => values::number(*number, at, errors),
        JsonTemplate::Array(items) => {
            for (index, item) in items.iter().enumerate() {
                check_json(item, &at.index(index), scope, errors);
            }
        }
        JsonTemplate::Object(members) => {
            for (key, value) in members {
                check_json(value, &at.key(key), scope, errors);
            }
        }
        JsonTemplate::Null | JsonTemplate::Bool(_) => {}
    }
}

/// Whether `json` nests more than `levels` lists and objects. It recurses
/// once for each it enters, and enters none past `levels`.
fn nests_past(json: &JsonTemplate, levels: usize) -> bool {
    match (json, levels.checked_sub(1)) {
        (JsonTemplate::Array(_) | JsonTemplate::Object(_), None) => true,
        (JsonTemplate::Array(items), Some(left)) => items.iter().any(|item| nests_past(item, left)),
        (JsonTemplate::Object(members), Some(left)) => {
            members.iter().any(|(_, value)| nests_past(value, left))
        }
        _ => false,
    }
}

/// Checks one request, whose own place is `at`, in plan order.
fn check_request(
    request: &RequestStep,
    at: &At<'_>,
    scope: Scope<'_>,
    errors: &mut Vec<PlanError>,
) {
    values::request_name(request.name.as_deref(), at, errors);
    values::method(&request.method, &at.key("method"), errors);
    values::target(&request.target, scope.has_base_url, at, errors);
    let (key, target) = match &request.target {
        RequestTarget::Path(template) => ("path", template),
        RequestTarget::Url(template) => ("url", template),
    };
    if let RequestTarget::Url(template) = &request.target {
        values::url(template, false, &at.key("url"), errors);
    }
    check_template(target, &at.key(key), scope, errors);
    check_pairs(&request.query, &at.key("query"), scope, errors);
    let headers = at.key("headers");
    values::request_headers(&request.headers, &headers, errors);
    let mut host_seen = false;
    for (name, value) in &request.headers {
        values::repeated_host(name, &mut host_seen, &headers.key(name), errors);
        values::trace_credentials(&request.method, name, &headers.key(name), errors);
        values::header(name, value, &headers.key(name), errors);
        values::expect_without_body(
            name,
            value,
            request.body.as_ref(),
            &headers.key(name),
            errors,
        );
        check_template(value, &headers.key(name), scope, errors);
    }
    if let Some(body) = &request.body {
        let key = match body {
            Body::Json(_) => "json",
            Body::Text(_) => "body",
            Body::Form(_) => "form",
        };
        let body_at = at.key(key);
        values::trace_body(&request.method, &body_at, errors);
        match body {
            Body::Json(json) => {
                if nests_past(json, MAX_JSON_DEPTH) {
                    push(errors, &body_at, PlanErrorKind::JsonBodyTooDeep);
                }
                check_json(json, &body_at, scope, errors);
            }
            Body::Text(template) => check_template(template, &body_at, scope, errors),
            Body::Form(pairs) => check_pairs(pairs, &body_at, scope, errors),
        }
    }
    values::inherited(
        request.timeout,
        scope.request_timeout,
        &at.key("timeout"),
        errors,
    );
    if let Some(retry) = &request.retry {
        values::retry(retry, &request.method, &at.key("retry"), errors);
    }
    let expect = at.key("expect");
    values::status(&request.expect.status, &expect.key("status"), errors);
    if let Some(template) = &request.expect.body_contains {
        check_template(template, &expect.key("body_contains"), scope, errors);
    }
    let json = expect.key("json");
    for (index, assertion) in request.expect.json.iter().enumerate() {
        check_comparison(&assertion.op, &json.index(index), scope, errors);
    }
    let extract = at.key("extract");
    vars::extract_names(&request.extract, scope.past_max, &extract, errors);
}

/// Checks every step in a list, and the lists nested inside them.
///
/// `at` is the list's own place, such as `scenarios[0].steps`. This does not
/// check that the list itself is non-empty: the caller knows whether it may be
/// empty, and reports [`PlanErrorKind::NoSteps`] when it may not.
fn check_steps(steps: &[Step], at: &At<'_>, scope: Scope<'_>, errors: &mut Vec<PlanError>) {
    for (index, step) in steps.iter().enumerate() {
        let step_at = at.index(index);
        match step {
            Step::Request(request) => {
                check_request(request, &step_at.key("request"), scope, errors);
            }
            Step::Wait(value) => values::duration(*value, false, &step_at.key("wait"), errors),
            Step::If(step) => {
                let if_at = step_at.key("if");
                check_condition(&step.when, &if_at.key("when"), scope, errors);
                let then = if_at.key("then");
                if step.then.is_empty() {
                    push(errors, &then, PlanErrorKind::NoSteps);
                }
                check_steps(&step.then, &then, scope, errors);
                check_steps(&step.otherwise, &if_at.key("else"), scope, errors);
            }
            Step::Repeat(step) => {
                let repeat_at = step_at.key("repeat");
                values::duration(step.deadline, true, &repeat_at.key("deadline"), errors);
                let inner = repeat_at.key("steps");
                if step.steps.is_empty() {
                    push(errors, &inner, PlanErrorKind::NoSteps);
                }
                check_steps(&step.steps, &inner, scope, errors);
            }
        }
    }
}

#[cfg(test)]
pub(super) mod testing {
    use std::num::NonZeroU32;
    use std::time::Duration;

    use super::super::load::{ClosedStop, ClosedVusLoad, LoadModel};
    use super::super::settings::{HttpSettings, ResourceLimits};
    use super::super::step::{Expect, RequestStep, RequestTarget, Step};
    use super::super::template::Template;
    use super::super::workload::{PlanDraft, Scenario, StatePolicy};
    use super::{PlanErrorKind, check};

    pub(in super::super) fn wait() -> Step {
        Step::Wait(Duration::from_secs(1))
    }

    pub(in super::super) fn tpl(text: &str) -> Template {
        text.parse().unwrap()
    }

    pub(in super::super) fn request(method: &str, target: RequestTarget) -> RequestStep {
        RequestStep {
            name: None,
            method: method.parse().unwrap(),
            target,
            query: vec![],
            headers: vec![],
            body: None,
            timeout: HttpSettings::default().timeout,
            required: true,
            retry: None,
            expect: Expect::default(),
            extract: vec![],
        }
    }

    pub(in super::super) fn scenario(name: &str) -> Scenario {
        Scenario {
            name: name.to_string(),
            load: LoadModel::ClosedVus(ClosedVusLoad::Fixed {
                vus: NonZeroU32::new(1).unwrap(),
                stop: ClosedStop::Duration(Duration::from_secs(1)),
            }),
            http: HttpSettings::default(),
            limits: ResourceLimits::default(),
            max_request_rate: None,
            state: StatePolicy::Persist,
            setup: vec![],
            teardown: vec![],
            vu_setup: vec![],
            vu_teardown: vec![],
            steps: vec![wait()],
        }
    }

    pub(in super::super) fn draft(scenarios: Vec<Scenario>) -> PlanDraft {
        PlanDraft {
            name: "test".to_string(),
            base_url: None,
            http: HttpSettings::default(),
            limits: ResourceLimits::default(),
            max_request_rate: None,
            setup: vec![],
            teardown: vec![],
            thresholds: vec![],
            scenarios,
        }
    }

    /// Runs the checks and returns each error's path as text with its kind.
    pub(in super::super) fn errors(draft: &PlanDraft) -> Vec<(String, PlanErrorKind)> {
        check(draft)
            .into_iter()
            .map(|e| (e.path.to_string(), e.kind))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroU32;
    use std::time::Duration;

    use super::super::error::MAX_PATH_KEY_BYTES;
    use super::super::load::{
        ClosedStop, ClosedVusLoad, LoadModel, QueuePolicy, RateSchedule, Stage,
    };
    use super::super::settings::{HttpSettings, ResourceLimits};
    use super::super::step::{
        Comparison, Condition, Expect, ExtractSource, Extraction, IfStep, RepeatStep, StatusMatch,
        Step,
    };
    use super::super::step::{MAX_HEADER_NAME_BYTES, RequestStep, RequestTarget, RetryPolicy};
    use super::super::template::VarRef;
    use super::super::threshold::{Bound, PercentileStat};
    use super::super::value::{ByteSize, MAX_DURATION, Rate};
    use super::super::workload::Scenario;
    use super::testing::{draft, errors, request, scenario, tpl, wait};
    use super::*;

    #[test]
    fn at_builds_its_path_on_request() {
        let root = At::Root;
        let a = root.key("a");
        let a2 = a.index(2);
        let b = a2.key("b");
        assert_eq!(b.path().to_string(), "a[2].b");
    }

    fn repeat(steps: Vec<Step>) -> Step {
        Step::Repeat(RepeatStep {
            count: NonZeroU32::new(1).unwrap(),
            deadline: Duration::from_secs(60),
            steps,
        })
    }

    fn if_then(then: Vec<Step>, otherwise: Vec<Step>) -> Step {
        Step::If(IfStep {
            when: Condition::Compare {
                var: VarRef::VuId,
                op: Comparison::Exists(true),
            },
            then,
            otherwise,
        })
    }

    #[test]
    fn no_scenarios_is_reported() {
        assert_eq!(
            errors(&draft(vec![])),
            [("scenarios".to_string(), PlanErrorKind::NoScenarios)]
        );
    }

    #[test]
    fn duplicate_scenario_name_is_reported_at_later_occurrence() {
        let d = draft(vec![scenario("a"), scenario("b"), scenario("a")]);
        assert_eq!(
            errors(&d),
            [(
                "scenarios[2].name".to_string(),
                PlanErrorKind::DuplicateScenarioName
            )]
        );
    }

    #[test]
    fn empty_scenario_steps_are_reported() {
        let mut s = scenario("a");
        s.steps.clear();
        assert_eq!(
            errors(&draft(vec![s])),
            [("scenarios[0].steps".to_string(), PlanErrorKind::NoSteps)]
        );
    }

    #[test]
    fn empty_nested_step_lists_are_found_with_full_paths() {
        let mut s = scenario("a");
        s.steps = vec![
            repeat(vec![]),
            if_then(vec![], vec![]),
            if_then(vec![wait()], vec![repeat(vec![])]),
        ];
        assert_eq!(
            errors(&draft(vec![s])),
            [
                (
                    "scenarios[0].steps[0].repeat.steps".to_string(),
                    PlanErrorKind::NoSteps
                ),
                (
                    "scenarios[0].steps[1].if.then".to_string(),
                    PlanErrorKind::NoSteps
                ),
                (
                    "scenarios[0].steps[2].if.else[0].repeat.steps".to_string(),
                    PlanErrorKind::NoSteps
                ),
            ]
        );
    }

    #[test]
    fn nested_empty_lists_inside_hooks_are_found() {
        let mut s = scenario("a");
        s.vu_teardown = vec![repeat(vec![])];
        let mut d = draft(vec![s]);
        // `vu.id` can't be read outside a user, so this `if` reads `env.`.
        d.setup = vec![Step::If(IfStep {
            when: Condition::Compare {
                var: VarRef::Env("X".to_string()),
                op: Comparison::Exists(true),
            },
            then: vec![],
            otherwise: vec![],
        })];
        assert_eq!(
            errors(&d),
            [
                ("setup[0].if.then".to_string(), PlanErrorKind::NoSteps),
                (
                    "scenarios[0].vu_teardown[0].repeat.steps".to_string(),
                    PlanErrorKind::NoSteps
                ),
            ]
        );
    }

    #[test]
    fn empty_stages_are_reported_for_every_ramping_model() {
        let ramping_rate = RateSchedule::Ramping {
            start: "0/s".parse().unwrap(),
            stages: vec![],
        };
        let vus = NonZeroU32::new(1).unwrap();
        for load in [
            LoadModel::ClosedVus(ClosedVusLoad::Ramping {
                start: 0,
                stages: vec![],
            }),
            LoadModel::IterationRate {
                schedule: ramping_rate.clone(),
                max_vus: vus,
                queue: QueuePolicy::default(),
            },
            LoadModel::RequestRate {
                schedule: ramping_rate.clone(),
                vus,
            },
        ] {
            let mut s = scenario("a");
            s.load = load;
            assert_eq!(
                errors(&draft(vec![s])),
                [(
                    "scenarios[0].load.stages".to_string(),
                    PlanErrorKind::NoStages
                )]
            );
        }
    }

    #[test]
    fn empty_hooks_and_empty_else_are_allowed() {
        let mut s = scenario("a");
        s.setup = vec![];
        s.steps = vec![if_then(vec![wait()], vec![])];
        assert!(check(&draft(vec![s])).is_empty());
    }

    #[test]
    fn several_problems_are_reported_together_in_document_order() {
        let mut first = scenario("a");
        first.load = LoadModel::ClosedVus(ClosedVusLoad::Ramping {
            start: 0,
            stages: vec![],
        });
        first.steps.clear();
        let mut d = draft(vec![first, scenario("a")]);
        d.setup = vec![repeat(vec![])];
        assert_eq!(
            errors(&d),
            [
                ("setup[0].repeat.steps".to_string(), PlanErrorKind::NoSteps),
                (
                    "scenarios[0].load.stages".to_string(),
                    PlanErrorKind::NoStages
                ),
                ("scenarios[0].steps".to_string(), PlanErrorKind::NoSteps),
                (
                    "scenarios[1].name".to_string(),
                    PlanErrorKind::DuplicateScenarioName
                ),
            ]
        );
    }

    #[test]
    fn every_list_is_walked_in_document_order() {
        let mut first = scenario("a");
        first.setup = vec![repeat(vec![])];
        first.teardown = vec![repeat(vec![])];
        first.vu_setup = vec![repeat(vec![])];
        first.vu_teardown = vec![repeat(vec![])];
        first.steps = vec![if_then(vec![repeat(vec![])], vec![repeat(vec![])])];
        let mut second = scenario("a");
        second.load = LoadModel::ClosedVus(ClosedVusLoad::Ramping {
            start: 0,
            stages: vec![],
        });
        second.setup = vec![repeat(vec![])];
        second.steps.clear();
        let mut d = draft(vec![first, second, scenario("a")]);
        d.setup = vec![repeat(vec![])];
        d.teardown = vec![repeat(vec![])];
        let paths: Vec<String> = errors(&d).into_iter().map(|(path, _)| path).collect();
        assert_eq!(
            paths,
            [
                "setup[0].repeat.steps",
                "teardown[0].repeat.steps",
                "scenarios[0].setup[0].repeat.steps",
                "scenarios[0].teardown[0].repeat.steps",
                "scenarios[0].vu_setup[0].repeat.steps",
                "scenarios[0].vu_teardown[0].repeat.steps",
                "scenarios[0].steps[0].if.then[0].repeat.steps",
                "scenarios[0].steps[0].if.else[0].repeat.steps",
                "scenarios[1].name",
                "scenarios[1].load.stages",
                "scenarios[1].setup[0].repeat.steps",
                "scenarios[1].steps",
                "scenarios[2].name",
            ]
        );
    }

    #[test]
    fn empty_list_is_found_64_levels_deep() {
        let mut inner = vec![];
        for _ in 0..64 {
            inner = vec![repeat(inner)];
        }
        let mut s = scenario("a");
        s.steps = inner;
        let want = format!("scenarios[0].steps{}", "[0].repeat.steps".repeat(64));
        assert_eq!(errors(&draft(vec![s])), [(want, PlanErrorKind::NoSteps)]);
    }

    const MS: Duration = Duration::from_millis(1);

    fn req(timeout: Duration) -> RequestStep {
        let mut r = request("GET", RequestTarget::Url(tpl("http://localhost/")));
        r.timeout = timeout;
        r
    }

    fn req_step(timeout: Duration) -> Step {
        Step::Request(Box::new(req(timeout)))
    }

    fn rate(text: &str) -> Rate {
        text.parse().unwrap()
    }

    #[test]
    fn every_duration_is_checked_at_its_path() {
        let long = MAX_DURATION + MS;
        let mut teardown = req(MAX_DURATION + MS * 2);
        teardown.retry = Some(RetryPolicy {
            attempts: 2,
            backoff: long,
            allow_non_idempotent: false,
        });
        let mut s = scenario("a");
        s.load = LoadModel::IterationRate {
            schedule: RateSchedule::Ramping {
                start: rate("0/s"),
                stages: vec![super::super::load::Stage {
                    to: rate("1/s"),
                    over: long,
                }],
            },
            max_vus: NonZeroU32::new(1).unwrap(),
            queue: QueuePolicy {
                max_wait: long,
                ..QueuePolicy::default()
            },
        };
        s.http = HttpSettings {
            timeout: MAX_DURATION + MS * 3,
            ..HttpSettings::default()
        };
        s.limits = ResourceLimits {
            hook_timeout: MAX_DURATION + MS * 4,
            ..ResourceLimits::default()
        };
        s.steps = vec![Step::Repeat(RepeatStep {
            count: NonZeroU32::new(1).unwrap(),
            deadline: long,
            steps: vec![Step::Wait(long)],
        })];
        let mut d = draft(vec![s]);
        d.http.timeout = long;
        d.limits.hook_timeout = long;
        d.setup = vec![Step::Wait(long)];
        d.teardown = vec![Step::Request(Box::new(teardown))];
        d.thresholds = vec![Threshold {
            scenario: None,
            check: ThresholdCheck::HttpRequestDuration {
                stat: PercentileStat::P95,
                bound: Bound {
                    op: BoundOp::Lt,
                    value: long,
                },
            },
        }];
        let got = errors(&d);
        let paths: Vec<&str> = got.iter().map(|(p, _)| p.as_str()).collect();
        assert_eq!(
            paths,
            [
                "http.timeout",
                "limits.hook_timeout",
                "setup[0].wait",
                "teardown[0].request.timeout",
                "teardown[0].request.retry.backoff",
                "thresholds[0].lt",
                "scenarios[0].load.stages[0].over",
                "scenarios[0].load.queue.max_wait",
                "scenarios[0].http.timeout",
                "scenarios[0].limits.hook_timeout",
                "scenarios[0].steps[0].repeat.deadline",
                "scenarios[0].steps[0].repeat.steps[0].wait",
            ]
        );
        assert!(
            got.iter()
                .all(|(_, k)| *k == PlanErrorKind::DurationTooLong)
        );
    }

    #[test]
    fn inherited_timeouts_are_reported_once() {
        let nested = || {
            let mut s = scenario("x");
            s.steps = vec![if_then(vec![req_step(Duration::ZERO)], vec![])];
            s
        };
        let mut a = nested();
        a.name = "a".into();
        a.http.timeout = Duration::ZERO;
        a.limits.hook_timeout = Duration::ZERO;
        let mut b = nested();
        b.name = "b".into();
        b.http.timeout = Duration::ZERO;
        b.limits.hook_timeout = Duration::ZERO;
        let mut d = draft(vec![a, b]);
        d.http.timeout = Duration::ZERO;
        d.limits.hook_timeout = Duration::ZERO;
        assert_eq!(
            errors(&d),
            [
                ("http.timeout".to_string(), PlanErrorKind::ZeroDuration),
                (
                    "limits.hook_timeout".to_string(),
                    PlanErrorKind::ZeroDuration
                ),
            ]
        );

        let mut s = scenario("a");
        s.http.timeout = MAX_DURATION + MS;
        s.limits.hook_timeout = Duration::ZERO;
        s.steps = vec![req_step(Duration::ZERO)];
        let d = draft(vec![scenario("z"), s]);
        assert_eq!(
            errors(&d),
            [
                (
                    "scenarios[1].http.timeout".to_string(),
                    PlanErrorKind::DurationTooLong
                ),
                (
                    "scenarios[1].limits.hook_timeout".to_string(),
                    PlanErrorKind::ZeroDuration
                ),
                (
                    "scenarios[1].steps[0].request.timeout".to_string(),
                    PlanErrorKind::ZeroDuration
                ),
            ]
        );
    }

    #[test]
    fn max_request_rate_must_be_above_zero() {
        let mut s = scenario("a");
        s.max_request_rate = Some(rate("0/s"));
        let mut d = draft(vec![s]);
        d.max_request_rate = Some(rate("0/s"));
        assert_eq!(
            errors(&d),
            [
                (
                    "limits.max_request_rate".to_string(),
                    PlanErrorKind::ZeroRate
                ),
                (
                    "scenarios[0].limits.max_request_rate".to_string(),
                    PlanErrorKind::ZeroRate
                ),
            ]
        );
    }

    #[test]
    fn zero_waits_and_backoffs_are_allowed() {
        let mut r = req(Duration::from_secs(1));
        r.retry = Some(RetryPolicy {
            attempts: 2,
            backoff: Duration::ZERO,
            allow_non_idempotent: false,
        });
        let mut s = scenario("a");
        s.steps = vec![Step::Wait(Duration::ZERO), Step::Request(Box::new(r))];
        assert!(check(&draft(vec![s])).is_empty());
    }

    fn url() -> RequestTarget {
        RequestTarget::Url(tpl("http://localhost/"))
    }

    fn one_request(r: RequestStep) -> PlanDraft {
        let mut s = scenario("a");
        s.steps = vec![Step::Request(Box::new(r))];
        draft(vec![s])
    }

    fn at(path: &str, kind: PlanErrorKind) -> (String, PlanErrorKind) {
        (path.to_string(), kind)
    }

    const REQ: &str = "scenarios[0].steps[0].request";

    fn retrying(method: &str, attempts: u32, allow: bool) -> PlanDraft {
        let mut r = request(method, url());
        r.retry = Some(RetryPolicy {
            attempts,
            backoff: Duration::ZERO,
            allow_non_idempotent: allow,
        });
        one_request(r)
    }

    #[test]
    fn attempts_must_be_two_or_more() {
        assert!(errors(&retrying("GET", 2, false)).is_empty());
        for attempts in [1, 0] {
            assert_eq!(
                errors(&retrying("GET", attempts, false)),
                [at(
                    &format!("{REQ}.retry.attempts"),
                    PlanErrorKind::TooFewAttempts
                )]
            );
        }
    }

    #[test]
    fn retrying_a_non_idempotent_method_needs_the_opt_in() {
        for method in ["POST", "PATCH", "PURGE", "M-SEARCH"] {
            assert_eq!(
                errors(&retrying(method, 2, false)),
                [at(&format!("{REQ}.retry"), PlanErrorKind::RetryNeedsOptIn)],
                "{method}"
            );
            assert!(errors(&retrying(method, 2, true)).is_empty(), "{method}");
        }
        for method in ["GET", "HEAD", "PUT", "DELETE", "OPTIONS", "TRACE"] {
            assert!(errors(&retrying(method, 2, false)).is_empty(), "{method}");
        }
    }

    #[test]
    fn attempts_are_capped_at_ten() {
        assert!(errors(&retrying("GET", 10, false)).is_empty());
        for attempts in [11, u32::MAX] {
            assert_eq!(
                errors(&retrying("GET", attempts, false)),
                [at(
                    &format!("{REQ}.retry.attempts"),
                    PlanErrorKind::TooManyAttempts
                )]
            );
        }
    }

    fn with_redirects(file: u32, scenarios: &[u32]) -> PlanDraft {
        let mut d = draft(
            scenarios
                .iter()
                .enumerate()
                .map(|(i, &redirects)| {
                    let mut s = scenario(&format!("s{i}"));
                    s.http.redirects = redirects;
                    s
                })
                .collect(),
        );
        d.http.redirects = file;
        d
    }

    #[test]
    fn redirects_are_capped_at_twenty() {
        assert!(errors(&with_redirects(20, &[20])).is_empty());
        assert_eq!(
            errors(&with_redirects(21, &[21])),
            [at("http.redirects", PlanErrorKind::RedirectsTooHigh)]
        );
        assert_eq!(
            errors(&with_redirects(5, &[21])),
            [at(
                "scenarios[0].http.redirects",
                PlanErrorKind::RedirectsTooHigh
            )]
        );
    }

    #[test]
    fn an_inherited_redirect_cap_is_reported_once() {
        assert_eq!(
            errors(&with_redirects(21, &[21, 21])),
            [at("http.redirects", PlanErrorKind::RedirectsTooHigh)]
        );
        assert_eq!(
            errors(&with_redirects(21, &[21, 22])),
            [
                at("http.redirects", PlanErrorKind::RedirectsTooHigh),
                at(
                    "scenarios[1].http.redirects",
                    PlanErrorKind::RedirectsTooHigh
                ),
            ]
        );
    }

    fn with_response_size(file: u64, scenarios: &[u64]) -> PlanDraft {
        let mut d = draft(
            scenarios
                .iter()
                .enumerate()
                .map(|(i, &size)| {
                    let mut s = scenario(&format!("s{i}"));
                    s.http.max_response_size = ByteSize(size);
                    s
                })
                .collect(),
        );
        d.http.max_response_size = ByteSize(file);
        d
    }

    const MIB: u64 = 1 << 20;

    #[test]
    fn response_size_is_capped_at_64_mib() {
        assert!(errors(&with_response_size(64 * MIB, &[64 * MIB])).is_empty());
        assert!(errors(&with_response_size(0, &[0])).is_empty());
        assert_eq!(
            errors(&with_response_size(64 * MIB + 1, &[64 * MIB + 1])),
            [at(
                "http.max_response_size",
                PlanErrorKind::ResponseSizeTooLarge
            )]
        );
        assert_eq!(
            errors(&with_response_size(MIB, &[64 * MIB + 1])),
            [at(
                "scenarios[0].http.max_response_size",
                PlanErrorKind::ResponseSizeTooLarge
            )]
        );
    }

    #[test]
    fn an_inherited_response_size_cap_is_reported_once() {
        let big = 64 * MIB + 1;
        assert_eq!(
            errors(&with_response_size(big, &[big, big])),
            [at(
                "http.max_response_size",
                PlanErrorKind::ResponseSizeTooLarge
            )]
        );
        assert_eq!(
            errors(&with_response_size(big, &[big, big + 1])),
            [
                at(
                    "http.max_response_size",
                    PlanErrorKind::ResponseSizeTooLarge
                ),
                at(
                    "scenarios[1].http.max_response_size",
                    PlanErrorKind::ResponseSizeTooLarge
                ),
            ]
        );
    }

    fn with_headers(names: &[String]) -> RequestStep {
        let mut r = request("GET", url());
        r.headers = names.iter().map(|n| (n.clone(), tpl("v"))).collect();
        r
    }

    fn names(count: usize) -> Vec<String> {
        (0..count).map(|i| format!("x-{i}")).collect()
    }

    #[test]
    fn request_headers_are_capped_at_256() {
        assert!(errors(&one_request(with_headers(&names(256)))).is_empty());
        assert_eq!(
            errors(&one_request(with_headers(&names(257)))),
            [at(&format!("{REQ}.headers"), PlanErrorKind::TooManyHeaders)]
        );
        let mut folded = names(256);
        folded.push("X-0".to_string());
        assert!(errors(&one_request(with_headers(&folded))).is_empty());

        let mut s = scenario("a");
        s.steps = vec![
            if_then(
                vec![Step::Request(Box::new(with_headers(&names(257))))],
                vec![],
            ),
            repeat(vec![Step::Request(Box::new(with_headers(&names(257))))]),
        ];
        assert_eq!(
            errors(&draft(vec![s])),
            [
                at(
                    "scenarios[0].steps[0].if.then[0].request.headers",
                    PlanErrorKind::TooManyHeaders
                ),
                at(
                    "scenarios[0].steps[1].repeat.steps[0].request.headers",
                    PlanErrorKind::TooManyHeaders
                ),
            ]
        );
    }

    fn with_max_cookies(file: u32, scenarios: &[u32]) -> PlanDraft {
        let mut d = draft(
            scenarios
                .iter()
                .enumerate()
                .map(|(i, &max_cookies)| {
                    let mut s = scenario(&format!("s{i}"));
                    s.limits.max_cookies = max_cookies;
                    s
                })
                .collect(),
        );
        d.limits.max_cookies = file;
        d
    }

    #[test]
    fn max_cookies_are_capped_at_3000() {
        assert!(errors(&with_max_cookies(3000, &[3000])).is_empty());
        assert!(errors(&with_max_cookies(0, &[0])).is_empty());
        assert_eq!(
            errors(&with_max_cookies(3001, &[3001])),
            [at("limits.max_cookies", PlanErrorKind::TooManyCookies)]
        );
        assert_eq!(
            errors(&with_max_cookies(64, &[3001])),
            [at(
                "scenarios[0].limits.max_cookies",
                PlanErrorKind::TooManyCookies
            )]
        );
        assert_eq!(
            errors(&with_max_cookies(u32::MAX, &[u32::MAX])),
            [at("limits.max_cookies", PlanErrorKind::TooManyCookies)]
        );
    }

    #[test]
    fn an_inherited_cookie_cap_is_reported_once() {
        assert_eq!(
            errors(&with_max_cookies(3001, &[3001, 3001])),
            [at("limits.max_cookies", PlanErrorKind::TooManyCookies)]
        );
        assert_eq!(
            errors(&with_max_cookies(3001, &[3001, 3002])),
            [
                at("limits.max_cookies", PlanErrorKind::TooManyCookies),
                at(
                    "scenarios[1].limits.max_cookies",
                    PlanErrorKind::TooManyCookies
                ),
            ]
        );
    }

    #[test]
    fn cap_texts_state_the_constants() {
        use super::super::{
            MAX_COOKIES, MAX_REDIRECTS, MAX_REQUEST_HEADERS, MAX_RESPONSE_SIZE, MAX_RETRY_ATTEMPTS,
        };
        assert_eq!(MAX_RESPONSE_SIZE, ByteSize(64 << 20));
        assert_eq!(
            PlanErrorKind::ResponseSizeTooLarge.to_string(),
            "`max_response_size` must be at most 64MiB"
        );
        assert_eq!(
            PlanErrorKind::TooManyHeaders.to_string(),
            format!("a request can set at most {MAX_REQUEST_HEADERS} headers")
        );
        assert_eq!(
            PlanErrorKind::TooManyAttempts.to_string(),
            format!("`attempts` must be at most {MAX_RETRY_ATTEMPTS}")
        );
        assert_eq!(
            PlanErrorKind::RedirectsTooHigh.to_string(),
            format!("`redirects` must be at most {MAX_REDIRECTS}")
        );
        assert_eq!(
            PlanErrorKind::TooManyCookies.to_string(),
            format!("`max_cookies` must be at most {MAX_COOKIES}")
        );
        assert_eq!(
            PlanErrorKind::HeaderNameTooLong.to_string(),
            format!("a header name can be at most {MAX_HEADER_NAME_BYTES} bytes")
        );
        assert_eq!(
            PlanErrorKind::HeaderNameTooLong.to_string(),
            "a header name can be at most 65535 bytes"
        );
    }

    fn with_status(status: StatusMatch) -> PlanDraft {
        let mut r = request("GET", url());
        r.expect = Expect {
            status,
            ..Expect::default()
        };
        one_request(r)
    }

    #[test]
    fn status_codes_must_be_from_100_to_599() {
        for ok in [
            StatusMatch::OneOf(vec![100]),
            StatusMatch::OneOf(vec![599]),
            StatusMatch::OneOf(vec![200, 304]),
            StatusMatch::AnySuccess,
        ] {
            assert!(errors(&with_status(ok)).is_empty());
        }
        let path = format!("{REQ}.expect.status");
        for bad in [vec![99], vec![600], vec![200, 0, 700]] {
            assert_eq!(
                errors(&with_status(StatusMatch::OneOf(bad))),
                [at(&path, PlanErrorKind::StatusOutOfRange)]
            );
        }
        assert_eq!(
            errors(&with_status(StatusMatch::OneOf(vec![]))),
            [at(&path, PlanErrorKind::EmptyStatus)]
        );
    }

    fn exists() -> Condition {
        Condition::Compare {
            var: VarRef::VuId,
            op: Comparison::Exists(true),
        }
    }

    fn when(condition: Condition) -> PlanDraft {
        let mut s = scenario("a");
        s.steps = vec![Step::If(IfStep {
            when: condition,
            then: vec![wait()],
            otherwise: vec![],
        })];
        draft(vec![s])
    }

    #[test]
    fn all_and_any_need_a_condition() {
        let base = "scenarios[0].steps[0].if.when";
        assert_eq!(
            errors(&when(Condition::All(vec![]))),
            [at(&format!("{base}.all"), PlanErrorKind::NoConditions)]
        );
        assert_eq!(
            errors(&when(Condition::Not(Box::new(Condition::Any(vec![]))))),
            [at(&format!("{base}.not.any"), PlanErrorKind::NoConditions)]
        );
        assert_eq!(
            errors(&when(Condition::All(vec![Condition::Any(vec![])]))),
            [at(
                &format!("{base}.all[0].any"),
                PlanErrorKind::NoConditions
            )]
        );
        assert!(errors(&when(Condition::All(vec![exists(), exists()]))).is_empty());
        assert!(errors(&when(Condition::Any(vec![exists()]))).is_empty());
    }

    #[test]
    fn request_names_cannot_hold_template_syntax() {
        let named = |name: Option<&str>| {
            let mut r = request("GET", url());
            r.name = name.map(str::to_string);
            one_request(r)
        };
        for bad in ["a${b}", "$${b}"] {
            assert_eq!(
                errors(&named(Some(bad))),
                [at(&format!("{REQ}.name"), PlanErrorKind::TemplateInName)]
            );
        }
        for ok in [Some("a$b"), Some("a{b}"), Some("price $5"), None] {
            assert!(errors(&named(ok)).is_empty());
        }
    }

    #[test]
    fn a_path_needs_a_base_url() {
        let path = || RequestTarget::Path(tpl("/x"));
        let mut s = scenario("a");
        s.steps = vec![Step::Request(Box::new(request("GET", path())))];
        let mut d = draft(vec![s]);
        d.setup = vec![Step::Request(Box::new(request("GET", path())))];
        assert_eq!(
            errors(&d),
            [
                at("setup[0].request.path", PlanErrorKind::PathNeedsBaseUrl),
                at(
                    "scenarios[0].steps[0].request.path",
                    PlanErrorKind::PathNeedsBaseUrl
                ),
            ]
        );
        d.base_url = Some(tpl("http://localhost"));
        assert!(errors(&d).is_empty());
        assert!(errors(&one_request(request("GET", url()))).is_empty());
    }

    #[test]
    fn thresholds_must_name_a_scenario_in_the_file() {
        let with = |scenario_name: Option<&str>| {
            let mut d = draft(vec![scenario("checkout")]);
            d.thresholds = vec![Threshold {
                scenario: scenario_name.map(str::to_string),
                check: ThresholdCheck::HttpRequestDuration {
                    stat: PercentileStat::P95,
                    bound: Bound {
                        op: BoundOp::Lt,
                        value: Duration::from_secs(1),
                    },
                },
            }];
            d
        };
        assert!(errors(&with(Some("checkout"))).is_empty());
        assert!(errors(&with(None)).is_empty());
        for bad in ["Checkout", "missing"] {
            assert_eq!(
                errors(&with(Some(bad))),
                [at("thresholds[0].scenario", PlanErrorKind::UnknownScenario)]
            );
        }
    }

    #[test]
    fn request_errors_come_in_plan_order() {
        let mut r = request("POST", RequestTarget::Path(tpl("/x")));
        r.name = Some("${x}".to_string());
        r.timeout = Duration::ZERO;
        r.retry = Some(RetryPolicy {
            attempts: 1,
            backoff: MAX_DURATION + MS,
            allow_non_idempotent: false,
        });
        r.expect.status = StatusMatch::OneOf(vec![]);
        let found: Vec<String> = errors(&one_request(r)).into_iter().map(|e| e.0).collect();
        let want: Vec<String> = [
            "name",
            "path",
            "timeout",
            "retry.attempts",
            "retry.backoff",
            "retry",
            "expect.status",
        ]
        .iter()
        .map(|k| format!("{REQ}.{k}"))
        .collect();
        assert_eq!(found, want);
    }

    #[test]
    fn errors_stop_at_the_cap() {
        let empty_repeats = |count: usize| {
            let mut s = scenario("a");
            s.steps = (0..count).map(|_| repeat(vec![])).collect();
            draft(vec![s])
        };
        let found = check(&empty_repeats(150));
        assert_eq!(found.len(), MAX_PLAN_ERRORS + 1);
        for (index, error) in found.iter().take(MAX_PLAN_ERRORS).enumerate() {
            assert_eq!(
                error.path.to_string(),
                format!("scenarios[0].steps[{index}].repeat.steps")
            );
            assert_eq!(error.kind, PlanErrorKind::NoSteps);
        }
        assert_eq!(
            found.last(),
            Some(&PlanError {
                path: PlanPath::default(),
                kind: PlanErrorKind::TooManyErrors,
            })
        );

        let found = check(&empty_repeats(MAX_PLAN_ERRORS));
        assert_eq!(found.len(), MAX_PLAN_ERRORS);
        assert!(found.iter().all(|e| e.kind == PlanErrorKind::NoSteps));
    }

    #[test]
    fn long_keys_are_cut_in_paths() {
        // The last path segment of the one error a JSON-body key over an unset
        // `${nope}` gives.
        let last_segment = |key: &str| {
            let mut r = request("POST", url());
            r.body = Some(Body::Json(JsonTemplate::Object(vec![(
                key.to_string(),
                JsonTemplate::String(tpl("${nope}")),
            )])));
            let found = check(&one_request(r));
            assert_eq!(found.len(), 1, "{found:?}");
            let path = &found[0].path;
            (path.segments().last().cloned(), path.to_string())
        };

        let cut_prefix = |segment: Option<PathSegment>| match segment {
            Some(PathSegment::TruncatedKey { prefix, .. }) => prefix,
            other => panic!("expected a cut key, found {other:?}"),
        };

        let key = "é".repeat(1000);
        let (segment, text) = last_segment(&key);
        assert_eq!(segment, Some(PathSegment::for_key(&key)));
        let prefix = cut_prefix(segment);
        assert_eq!(prefix, "é".repeat(128));
        assert_eq!(prefix.len(), MAX_PATH_KEY_BYTES);
        assert_eq!(text, format!("{REQ}.json.{prefix}…"));

        // Byte 256 falls inside an `é`, so the cut ends one byte earlier.
        let (segment, _) = last_segment(&format!("a{}", "é".repeat(500)));
        let prefix = cut_prefix(segment);
        assert_eq!(prefix, format!("a{}", "é".repeat(127)));
        assert_eq!(prefix.len(), MAX_PATH_KEY_BYTES - 1);

        let fits = "k".repeat(MAX_PATH_KEY_BYTES);
        assert_eq!(last_segment(&fits).0, Some(PathSegment::Key(fits)));
        let (segment, _) = last_segment(&"k".repeat(MAX_PATH_KEY_BYTES + 1));
        assert_eq!(cut_prefix(segment), "k".repeat(MAX_PATH_KEY_BYTES));
    }

    #[test]
    fn numbers_must_be_finite() {
        use super::super::step::JsonAssertion;
        use super::super::value::JsonNumber::{Float, Int};

        // Readers never produce NaN or infinity, but an adapter can build them.
        let nan = Float(f64::NAN);
        let mut r = request("POST", url());
        r.body = Some(Body::Json(JsonTemplate::Object(vec![
            (
                "a".to_string(),
                JsonTemplate::Array(vec![JsonTemplate::Number(nan)]),
            ),
            ("b".to_string(), JsonTemplate::Number(Float(1.5))),
            ("c".to_string(), JsonTemplate::Number(Float(-0.0))),
            ("d".to_string(), JsonTemplate::Number(Int(-3))),
        ])));
        let assert_that = |op| JsonAssertion {
            path: "$.x".parse().unwrap(),
            op,
        };
        r.expect.json = vec![
            assert_that(Comparison::Equals(Scalar::Number(Float(f64::INFINITY)))),
            assert_that(Comparison::NotEquals(Scalar::Number(Float(
                f64::NEG_INFINITY,
            )))),
            assert_that(Comparison::Gt(nan)),
            assert_that(Comparison::Gte(Float(f64::INFINITY))),
            assert_that(Comparison::Lt(nan)),
            assert_that(Comparison::Lte(nan)),
            assert_that(Comparison::Equals(Scalar::Number(Float(2.5)))),
            assert_that(Comparison::Gt(Int(0))),
        ];
        let mut d = one_request(r);
        d.scenarios[0].steps.push(Step::If(IfStep {
            when: Condition::Compare {
                var: VarRef::VuId,
                op: Comparison::Lte(nan),
            },
            then: vec![wait()],
            otherwise: vec![],
        }));
        let bad = PlanErrorKind::NonFiniteNumber;
        assert_eq!(
            errors(&d),
            [
                at(&format!("{REQ}.json.a[0]"), bad.clone()),
                at(&format!("{REQ}.expect.json[0].equals"), bad.clone()),
                at(&format!("{REQ}.expect.json[1].not_equals"), bad.clone()),
                at(&format!("{REQ}.expect.json[2].gt"), bad.clone()),
                at(&format!("{REQ}.expect.json[3].gte"), bad.clone()),
                at(&format!("{REQ}.expect.json[4].lt"), bad.clone()),
                at(&format!("{REQ}.expect.json[5].lte"), bad.clone()),
                at("scenarios[0].steps[1].if.when.lte", bad),
            ]
        );
    }

    /// The nesting `WorkloadPlan::new` documents as tested on a 2 MiB stack.
    const TESTED_NESTING: usize = 1_000;

    /// Builds the draft and checks it on a 2 MiB thread, as small as a
    /// default spawned thread, so the result and the drop both run there.
    fn check_on_a_small_stack(build: fn() -> PlanDraft) -> usize {
        std::thread::Builder::new()
            .stack_size(2 * 1024 * 1024)
            .spawn(move || check(&build()).len())
            .unwrap()
            .join()
            .unwrap()
    }

    #[test]
    fn a_json_body_template_nested_past_128_levels_is_refused() {
        let with_levels = |levels| {
            let mut value = JsonTemplate::Number(super::super::value::JsonNumber::Int(1));
            for _ in 0..levels {
                value = JsonTemplate::Array(vec![value]);
            }
            let mut r = request("POST", url());
            r.body = Some(Body::Json(value));
            errors(&one_request(r))
        };
        assert_eq!(
            with_levels(129),
            [(
                "scenarios[0].steps[0].request.json".to_string(),
                PlanErrorKind::JsonBodyTooDeep
            )]
        );
        assert_eq!(with_levels(128), []);
    }

    #[test]
    fn drafts_nested_to_the_tested_bound_validate_on_a_small_stack() {
        // Each shape ends in a mistake, so the error path runs at full depth.
        fn ifs() -> PlanDraft {
            let mut steps = vec![req_step(Duration::ZERO)];
            for _ in 0..TESTED_NESTING {
                steps = vec![if_then(steps, vec![])];
            }
            let mut s = scenario("a");
            s.steps = steps;
            draft(vec![s])
        }
        fn repeats() -> PlanDraft {
            let mut steps = vec![req_step(Duration::ZERO)];
            for _ in 0..TESTED_NESTING {
                steps = vec![repeat(steps)];
            }
            let mut s = scenario("a");
            s.steps = steps;
            draft(vec![s])
        }
        fn nots() -> PlanDraft {
            let mut when = Condition::Compare {
                var: VarRef::Vu("nope".to_string()),
                op: Comparison::Exists(true),
            };
            for _ in 0..TESTED_NESTING {
                when = Condition::Not(Box::new(when));
            }
            let mut s = scenario("a");
            s.steps = vec![Step::If(IfStep {
                when,
                then: vec![wait()],
                otherwise: vec![],
            })];
            draft(vec![s])
        }
        fn json() -> PlanDraft {
            let mut value = JsonTemplate::String(tpl("${nope}"));
            for _ in 0..TESTED_NESTING {
                value = JsonTemplate::Array(vec![value]);
            }
            let mut r = request("POST", url());
            r.body = Some(Body::Json(value));
            one_request(r)
        }
        // A `json` body this deep is also too deep a body.
        for (name, build, count) in [
            ("if", ifs as fn() -> PlanDraft, 1),
            ("repeat", repeats, 1),
            ("not", nots, 1),
            ("json", json, 2),
        ] {
            assert_eq!(check_on_a_small_stack(build), count, "{name}");
        }
    }

    const TOKEN_CHARS: &str =
        "!#$%&'*+-.^_`|~0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz";

    fn with_header(name: &str, value: &str) -> PlanDraft {
        let mut r = request("GET", url());
        r.headers = vec![(name.to_string(), tpl(value))];
        one_request(r)
    }

    fn with_url(text: &str) -> PlanDraft {
        one_request(request("GET", RequestTarget::Url(tpl(text))))
    }

    fn with_base_url(text: &str) -> PlanDraft {
        let mut d = draft(vec![scenario("a")]);
        d.base_url = Some(tpl(text));
        d
    }

    #[test]
    fn header_names_must_be_tokens() {
        for byte in 0x21u8..=0x7e {
            let name = char::from(byte).to_string();
            let result = errors(&with_header(&name, "v"));
            if TOKEN_CHARS.contains(char::from(byte)) {
                assert!(result.is_empty(), "{name}: {result:?}");
            } else {
                assert_eq!(
                    result,
                    [at(
                        &format!("{REQ}.headers.{name}"),
                        PlanErrorKind::InvalidHeaderName
                    )],
                    "{name}"
                );
            }
        }
        assert_eq!(
            errors(&with_header("bad name", "v")),
            [at(
                &format!("{REQ}.headers.bad name"),
                PlanErrorKind::InvalidHeaderName
            )]
        );
        assert_eq!(
            errors(&with_header("", "v")),
            [at(
                &format!("{REQ}.headers."),
                PlanErrorKind::InvalidHeaderName
            )]
        );
    }

    #[test]
    fn header_names_can_be_at_most_65535_bytes() {
        assert_eq!(MAX_HEADER_NAME_BYTES, 65_535);
        let longest = "x".repeat(MAX_HEADER_NAME_BYTES);
        assert!(errors(&with_header(&longest, "v")).is_empty());

        // The path keeps the key's first `MAX_PATH_KEY_BYTES` bytes.
        let shown = format!("{REQ}.headers.{}…", "x".repeat(MAX_PATH_KEY_BYTES));
        let over = "x".repeat(MAX_HEADER_NAME_BYTES + 1);
        assert_eq!(
            errors(&with_header(&over, "v")),
            [at(&shown, PlanErrorKind::HeaderNameTooLong)]
        );
        // A bad byte is reported first, and only that.
        let bad = format!("{over} ");
        assert_eq!(
            errors(&with_header(&bad, "v")),
            [at(&shown, PlanErrorKind::InvalidHeaderName)]
        );
    }

    #[test]
    fn framing_and_connection_headers_are_forbidden() {
        for name in [
            "Content-Length",
            "content-length",
            "Transfer-Encoding",
            "CONNECTION",
            "Keep-Alive",
            "Proxy-Connection",
            "Upgrade",
            "TE",
            "te",
        ] {
            assert_eq!(
                errors(&with_header(name, "v")),
                [at(
                    &format!("{REQ}.headers.{name}"),
                    PlanErrorKind::ForbiddenHeader
                )],
                "{name}"
            );
        }
        for name in ["Host", "Authorization", "Cookie", "X-Any"] {
            assert!(errors(&with_header(name, "v")).is_empty(), "{name}");
        }
    }

    #[test]
    fn literal_header_values_reject_control_characters() {
        for bad in ["a\r\nb", "a\0", "a\x7f"] {
            assert_eq!(
                errors(&with_header("X-A", bad)),
                [at(
                    &format!("{REQ}.headers.X-A"),
                    PlanErrorKind::ControlCharacterInHeader
                )],
                "{bad:?}"
            );
        }
        for ok in ["a\tb", "é", "${vu.id}"] {
            assert!(errors(&with_header("X-A", ok)).is_empty(), "{ok:?}");
        }
    }

    fn with_header_pairs(pairs: &[(&str, &str)]) -> PlanDraft {
        let mut r = request("GET", url());
        r.headers = pairs
            .iter()
            .map(|(name, value)| (name.to_string(), tpl(value)))
            .collect();
        one_request(r)
    }

    #[test]
    fn host_texts_are_fixed() {
        assert_eq!(
            PlanErrorKind::InvalidHostHeader.to_string(),
            "the Host header must be a host with an optional port"
        );
        assert_eq!(
            PlanErrorKind::RepeatedHostHeader.to_string(),
            "a request can set Host only once"
        );
    }

    #[test]
    fn a_literal_host_must_be_a_host_with_an_optional_port() {
        for bad in [
            "example.test:abc",
            "[]",
            "[example.test]",
            "a[bc]",
            "[fe80::1%25eth0]",
            "a%2Fb",
            "a b",
            "user@host",
            "a/b",
            ":80",
            "h:65536",
            "",
            // `$${` is a literal `${`, and `{` is no host byte.
            "a$${b}",
        ] {
            for name in ["Host", "host", "HOST"] {
                assert_eq!(
                    errors(&with_header(name, bad)),
                    [at(
                        &format!("{REQ}.headers.{name}"),
                        PlanErrorKind::InvalidHostHeader
                    )],
                    "{name}: {bad:?}"
                );
            }
        }
        for ok in [
            "example.test",
            "example.test:8443",
            "[::1]:8080",
            "[::ffff:1.2.3.4]",
            "127.0.0.1:80",
            "*",
            "a,b",
            "h:0",
            "h:65535",
        ] {
            assert!(errors(&with_header("Host", ok)).is_empty(), "{ok:?}");
        }
        // Only `Host` is checked as a host.
        for name in ["X-Host", "Hosts", "Authorization"] {
            assert!(errors(&with_header(name, "a b")).is_empty(), "{name}");
        }
    }

    /// The HTTP client drops leading and trailing spaces and tabs before it
    /// checks a `Host`, so validation does too. Inner ones stay.
    #[test]
    fn a_literal_host_is_checked_without_outer_spaces_and_tabs() {
        for ok in [" example.test ", "\texample.test:80\t", " \t[::1] \t"] {
            assert!(errors(&with_header("Host", ok)).is_empty(), "{ok:?}");
        }
        for bad in [" ", "\t \t", " example .test ", "example.test :80"] {
            assert_eq!(
                errors(&with_header("Host", bad)),
                [at(
                    &format!("{REQ}.headers.Host"),
                    PlanErrorKind::InvalidHostHeader
                )],
                "{bad:?}"
            );
        }
    }

    /// A `Host` holding a reference is checked when the request is sent,
    /// even when its literal text could never be a host.
    #[test]
    fn a_host_holding_a_reference_is_left_to_the_send_time_check() {
        for value in ["${vu.id}", "${vu.id}:abc", "a b ${vu.id}", "[${vu.id}]"] {
            assert!(errors(&with_header("Host", value)).is_empty(), "{value:?}");
        }
    }

    /// A control character is the one problem reported for a `Host` value.
    #[test]
    fn a_host_with_a_control_character_reports_only_that() {
        assert_eq!(
            errors(&with_header("Host", "a\r\nb")),
            [at(
                &format!("{REQ}.headers.Host"),
                PlanErrorKind::ControlCharacterInHeader
            )]
        );
    }

    #[test]
    fn a_request_sets_host_once() {
        // Whatever the values, each `Host` after the first is reported at
        // its own key, in any letter case.
        for values in [
            ["a.test", "a.test"],
            ["a.test", "b.test"],
            ["${vu.id}", "${vu.id}"],
        ] {
            assert_eq!(
                errors(&with_header_pairs(&[
                    ("Host", values[0]),
                    ("host", values[1])
                ])),
                [at(
                    &format!("{REQ}.headers.host"),
                    PlanErrorKind::RepeatedHostHeader
                )],
                "{values:?}"
            );
        }
        assert_eq!(
            errors(&with_header_pairs(&[
                ("HOST", "a.test"),
                ("X-A", "v"),
                ("Host", "a.test"),
                ("host", "a.test"),
            ])),
            [
                at(
                    &format!("{REQ}.headers.Host"),
                    PlanErrorKind::RepeatedHostHeader
                ),
                at(
                    &format!("{REQ}.headers.host"),
                    PlanErrorKind::RepeatedHostHeader
                ),
            ]
        );
        // A bad value on the second `Host` is reported too.
        assert_eq!(
            errors(&with_header_pairs(&[
                ("Host", "a.test"),
                ("host", "example.test:abc")
            ])),
            [
                at(
                    &format!("{REQ}.headers.host"),
                    PlanErrorKind::RepeatedHostHeader
                ),
                at(
                    &format!("{REQ}.headers.host"),
                    PlanErrorKind::InvalidHostHeader
                ),
            ]
        );
        // One `Host`, among other headers, is fine.
        assert!(
            errors(&with_header_pairs(&[
                ("X-A", "v"),
                ("Host", "a.test"),
                ("X-B", "v")
            ]))
            .is_empty()
        );
    }

    /// Hooks run requests too, so their `Host` headers are checked alike.
    #[test]
    fn hosts_in_hooks_are_checked() {
        let mut r = request("GET", url());
        r.headers = vec![
            ("Host".to_string(), tpl("[]")),
            ("host".to_string(), tpl("a.test")),
        ];
        let mut d = draft(vec![scenario("a")]);
        d.setup = vec![Step::Request(Box::new(r))];
        assert_eq!(
            errors(&d),
            [
                at(
                    "setup[0].request.headers.Host",
                    PlanErrorKind::InvalidHostHeader
                ),
                at(
                    "setup[0].request.headers.host",
                    PlanErrorKind::RepeatedHostHeader
                ),
            ]
        );
    }

    /// A repeated `Host` is reported where it stands among the other
    /// headers' problems, so the plan's first problems are the ones kept.
    #[test]
    fn a_repeated_host_keeps_plan_order() {
        assert_eq!(
            errors(&with_header_pairs(&[
                ("Host", "a.test"),
                ("a b", "v"),
                ("host", "a.test"),
            ])),
            [
                at(
                    &format!("{REQ}.headers.a b"),
                    PlanErrorKind::InvalidHeaderName
                ),
                at(
                    &format!("{REQ}.headers.host"),
                    PlanErrorKind::RepeatedHostHeader
                ),
            ]
        );

        // With as many bad names before it as are kept, the repeat is past
        // the limit and pushes none of them out.
        let bad: Vec<String> = (0..MAX_PLAN_ERRORS).map(|i| format!("a b{i}")).collect();
        let mut pairs = vec![("Host", "a.test")];
        pairs.extend(bad.iter().map(|name| (name.as_str(), "v")));
        pairs.push(("host", "a.test"));
        let found = errors(&with_header_pairs(&pairs));
        assert_eq!(found.len(), MAX_PLAN_ERRORS + 1);
        for (error, name) in found.iter().zip(&bad) {
            assert_eq!(
                error,
                &at(
                    &format!("{REQ}.headers.{name}"),
                    PlanErrorKind::InvalidHeaderName
                )
            );
        }
        assert_eq!(found[MAX_PLAN_ERRORS].1, PlanErrorKind::TooManyErrors);
    }

    /// The header names a `TRACE` request can't set, each in several letter
    /// cases.
    const CREDENTIAL_NAMES: [&str; 9] = [
        "Authorization",
        "authorization",
        "AUTHORIZATION",
        "Proxy-Authorization",
        "proxy-authorization",
        "PROXY-Authorization",
        "Cookie",
        "cookie",
        "cOOKIE",
    ];

    /// A `method` request with each of `pairs` as a header and `body`.
    fn with_method(method: &str, pairs: &[(&str, &str)], body: Option<Body>) -> PlanDraft {
        let mut r = request(method, url());
        r.headers = pairs
            .iter()
            .map(|(name, value)| (name.to_string(), tpl(value)))
            .collect();
        r.body = body;
        one_request(r)
    }

    /// One body of each kind, with the key it sits at.
    fn bodies() -> [(&'static str, Body); 3] {
        [
            ("json", Body::Json(JsonTemplate::Bool(true))),
            ("body", Body::Text(tpl("x"))),
            ("form", Body::Form(vec![("a".to_string(), tpl("1"))])),
        ]
    }

    #[test]
    fn trace_texts_are_fixed() {
        assert_eq!(
            PlanErrorKind::TraceCredentials.to_string(),
            "a TRACE request can't send credentials or cookies"
        );
        assert_eq!(
            PlanErrorKind::TraceBody.to_string(),
            "a TRACE request can't have a body"
        );
    }

    /// RFC 9110 §9.3.8: a `TRACE` request carries no credentials or
    /// cookies, whatever their values, so each such header is reported at
    /// its own key.
    #[test]
    fn a_trace_request_sends_no_credentials() {
        for name in CREDENTIAL_NAMES {
            for value in ["x", "", "${vu.id}"] {
                assert_eq!(
                    errors(&with_method("TRACE", &[(name, value)], None)),
                    [at(
                        &format!("{REQ}.headers.{name}"),
                        PlanErrorKind::TraceCredentials
                    )],
                    "{name}: {value:?}"
                );
            }
        }
        // Other headers are fine.
        for name in [
            "X-Authorization",
            "Cookies",
            "Set-Cookie",
            "WWW-Authenticate",
        ] {
            assert!(
                errors(&with_method("TRACE", &[(name, "x")], None)).is_empty(),
                "{name}"
            );
        }
    }

    /// RFC 9110 §9.3.8: a `TRACE` request has no content, so each kind of
    /// body is reported at its key.
    #[test]
    fn a_trace_request_has_no_body() {
        for (key, body) in bodies() {
            assert_eq!(
                errors(&with_method("TRACE", &[], Some(body))),
                [at(&format!("{REQ}.{key}"), PlanErrorKind::TraceBody)],
                "{key}"
            );
        }
        // An empty body is a body all the same.
        assert_eq!(
            errors(&with_method("TRACE", &[], Some(Body::Text(tpl(""))))),
            [at(&format!("{REQ}.body"), PlanErrorKind::TraceBody)]
        );
        assert!(errors(&with_method("TRACE", &[("X-A", "v")], None)).is_empty());
    }

    /// The same headers and bodies pass on any other method.
    #[test]
    fn other_methods_may_send_credentials_and_a_body() {
        let pairs: Vec<(&str, &str)> = CREDENTIAL_NAMES
            .iter()
            .filter(|name| name.starts_with(char::is_uppercase))
            .map(|name| (*name, "x"))
            .collect();
        for method in ["GET", "POST", "OPTIONS", "TRACES"] {
            for (key, body) in bodies() {
                assert!(
                    errors(&with_method(method, &pairs, Some(body))).is_empty(),
                    "{method}: {key}"
                );
            }
        }
    }

    /// The TRACE errors are reported where they stand among the request's
    /// other problems: each header in its order, then the body at its key
    /// before what is inside it.
    #[test]
    fn trace_errors_keep_plan_order() {
        use super::super::value::JsonNumber::Float;

        let body = Body::Json(JsonTemplate::Object(vec![(
            "a".to_string(),
            JsonTemplate::Number(Float(f64::NAN)),
        )]));
        assert_eq!(
            errors(&with_method(
                "TRACE",
                &[("Cookie", "c"), ("a b", "v"), ("Authorization", "x")],
                Some(body),
            )),
            [
                at(
                    &format!("{REQ}.headers.Cookie"),
                    PlanErrorKind::TraceCredentials
                ),
                at(
                    &format!("{REQ}.headers.a b"),
                    PlanErrorKind::InvalidHeaderName
                ),
                at(
                    &format!("{REQ}.headers.Authorization"),
                    PlanErrorKind::TraceCredentials
                ),
                at(&format!("{REQ}.json"), PlanErrorKind::TraceBody),
                at(&format!("{REQ}.json.a"), PlanErrorKind::NonFiniteNumber),
            ]
        );

        // With as many bad names before it as are kept, the `Cookie` is past
        // the limit and pushes none of them out.
        let bad: Vec<String> = (0..MAX_PLAN_ERRORS).map(|i| format!("a b{i}")).collect();
        let mut pairs: Vec<(&str, &str)> = bad.iter().map(|name| (name.as_str(), "v")).collect();
        pairs.push(("Cookie", "c"));
        let found = errors(&with_method("TRACE", &pairs, None));
        assert_eq!(found.len(), MAX_PLAN_ERRORS + 1);
        for (error, name) in found.iter().zip(&bad) {
            assert_eq!(
                error,
                &at(
                    &format!("{REQ}.headers.{name}"),
                    PlanErrorKind::InvalidHeaderName
                )
            );
        }
        assert_eq!(found[MAX_PLAN_ERRORS].1, PlanErrorKind::TooManyErrors);
    }

    /// Hooks run requests too, so their `TRACE` requests are checked alike.
    #[test]
    fn trace_requests_in_hooks_are_checked() {
        let mut r = request("TRACE", url());
        r.headers = vec![("proxy-authorization".to_string(), tpl("x"))];
        r.body = Some(Body::Form(vec![]));
        let mut d = draft(vec![scenario("a")]);
        d.teardown = vec![Step::Request(Box::new(r))];
        assert_eq!(
            errors(&d),
            [
                at(
                    "teardown[0].request.headers.proxy-authorization",
                    PlanErrorKind::TraceCredentials
                ),
                at("teardown[0].request.form", PlanErrorKind::TraceBody),
            ]
        );
    }

    /// The bodies with no content: none, an empty `body` and a `form` with
    /// no fields.
    fn no_content() -> [Option<Body>; 3] {
        [None, Some(Body::Text(tpl(""))), Some(Body::Form(vec![]))]
    }

    #[test]
    fn the_expect_text_is_fixed() {
        assert_eq!(
            PlanErrorKind::ExpectWithoutBody.to_string(),
            "a request without a body can't expect 100-continue"
        );
    }

    /// RFC 9110 §10.1.1: a request without content can't send a
    /// 100-continue expectation. A literal `Expect` that holds one, in any
    /// letter case of name and value and in any place in its list, is
    /// reported at the header, with no body, an empty `body` or an empty
    /// `form`.
    #[test]
    fn a_request_without_content_cant_expect_100_continue() {
        for name in ["Expect", "expect", "EXPECT"] {
            for value in [
                "100-continue",
                "100-Continue",
                "foo, 100-continue",
                " 100-CONTINUE ; a=b",
            ] {
                for body in no_content() {
                    assert_eq!(
                        errors(&with_method(
                            "POST",
                            &[("X-A", "v"), (name, value)],
                            body.clone()
                        )),
                        [at(
                            &format!("{REQ}.headers.{name}"),
                            PlanErrorKind::ExpectWithoutBody
                        )],
                        "{name}: {value:?}, {body:?}"
                    );
                }
            }
        }
    }

    /// What isn't reported: a body with content, including a `json` string
    /// that is empty, a `form` field with an empty value and a template
    /// `body`; another expectation; an `Expect` whose value holds `${...}`;
    /// and the same value under another name.
    #[test]
    fn an_expect_with_content_or_without_100_continue_passes() {
        let expect = [("Expect", "100-continue")];
        let mut with_content: Vec<Body> = bodies().into_iter().map(|(_, body)| body).collect();
        with_content.extend([
            Body::Json(JsonTemplate::String(tpl(""))),
            Body::Json(JsonTemplate::Null),
            Body::Text(tpl(" ")),
            Body::Text(tpl("${vu.id}")),
            Body::Form(vec![("a".to_string(), tpl(""))]),
        ]);
        for body in with_content {
            assert!(
                errors(&with_method("POST", &expect, Some(body.clone()))).is_empty(),
                "{body:?}"
            );
        }
        for body in no_content() {
            for value in [
                "foo",
                "foo=100-continue",
                "",
                "${vu.id}",
                "100-continue${vu.id}",
            ] {
                assert!(
                    errors(&with_method("POST", &[("Expect", value)], body.clone())).is_empty(),
                    "{value:?}, {body:?}"
                );
            }
            assert!(errors(&with_method("POST", &[("X-Expect", "100-continue")], body)).is_empty());
        }
    }

    /// The `Expect` error is reported where the header stands among the
    /// request's other problems, after the header's own name and value
    /// checks.
    #[test]
    fn expect_errors_keep_plan_order() {
        assert_eq!(
            errors(&with_method(
                "GET",
                &[
                    ("a b", "v"),
                    ("Expect", "100-continue"),
                    ("X-C", "a\r\nb"),
                    ("expect", "foo, 100-continue"),
                ],
                None,
            )),
            [
                at(
                    &format!("{REQ}.headers.a b"),
                    PlanErrorKind::InvalidHeaderName
                ),
                at(
                    &format!("{REQ}.headers.Expect"),
                    PlanErrorKind::ExpectWithoutBody
                ),
                at(
                    &format!("{REQ}.headers.X-C"),
                    PlanErrorKind::ControlCharacterInHeader
                ),
                at(
                    &format!("{REQ}.headers.expect"),
                    PlanErrorKind::ExpectWithoutBody
                ),
            ]
        );
    }

    /// Hooks run requests too, so their `Expect` headers are checked alike.
    #[test]
    fn expect_in_hooks_is_checked() {
        let mut r = request("POST", url());
        r.headers = vec![("Expect".to_string(), tpl("100-continue"))];
        let mut d = draft(vec![scenario("a")]);
        d.setup = vec![Step::Request(Box::new(r))];
        assert_eq!(
            errors(&d),
            [at(
                "setup[0].request.headers.Expect",
                PlanErrorKind::ExpectWithoutBody
            )]
        );
    }

    /// A template's literal start must still be able to become `http://` or
    /// `https://`, as the URL sent must. So a broken `://` before a
    /// reference is refused, even one the parser would read as `http://`
    /// with a user name and password in it.
    #[test]
    fn urls_must_be_http_or_https() {
        for bad in [
            "ftp://h/x",
            "localhost:8080/x",
            "example.com/x",
            "example.com/${env.X}",
            " http://${env.H}",
            "http:/\t/u:p@h/${env.X}",
            "http:\t//u:p@h/${env.X}",
            r"http:\\u:p@h/${env.X}",
        ] {
            assert_eq!(
                errors(&with_url(bad)),
                [at(&format!("{REQ}.url"), PlanErrorKind::UnsupportedScheme)],
                "{bad}"
            );
            assert_eq!(
                errors(&with_base_url(bad)),
                [at("base_url", PlanErrorKind::UnsupportedScheme)],
                "{bad}"
            );
        }
        for ok in [
            "HTTPS://h/x",
            "http://h",
            "${env.BASE}/x",
            "http${env.S}://h",
            "htt${env.S}",
            "http:${env.S}",
            "HTTPS:/${env.S}",
            "HTTP://${env.H}/x",
        ] {
            assert!(errors(&with_url(ok)).is_empty(), "{ok}");
            assert!(errors(&with_base_url(ok)).is_empty(), "{ok}");
        }
    }

    /// An empty template has no parts at all, and is still a literal.
    #[test]
    fn empty_urls_are_not_http_or_https() {
        assert!(tpl("").parts().is_empty());
        assert_eq!(
            errors(&with_url("")),
            [at(&format!("{REQ}.url"), PlanErrorKind::UnsupportedScheme)]
        );
        assert_eq!(
            errors(&with_base_url("")),
            [at("base_url", PlanErrorKind::UnsupportedScheme)]
        );
    }

    #[test]
    fn urls_cannot_carry_credentials() {
        for bad in ["https://u:p@h/x", "https://u@h"] {
            assert_eq!(
                errors(&with_url(bad)),
                [at(&format!("{REQ}.url"), PlanErrorKind::CredentialsInUrl)],
                "{bad}"
            );
            assert_eq!(
                errors(&with_base_url(bad)),
                [at("base_url", PlanErrorKind::CredentialsInUrl)],
                "{bad}"
            );
        }
        for ok in ["https://h/@x", "https://h?a=@", "https://${env.U}@h"] {
            assert!(errors(&with_url(ok)).is_empty(), "{ok}");
        }
    }

    /// Codex's third review of P3.2. The URL parser ends the authority at a
    /// `\` too, so an `@` after one is in the path, not a user name. Before
    /// the authority, it skips every `/` and `\` after the `://`, so an `@`
    /// after those is still a user name. It drops every tab, LF and CR
    /// first, so one between the slashes changes nothing.
    #[test]
    fn a_backslash_ends_the_authority_for_credentials() {
        for ok in [r"http://api.test\a@b", "http://api.test\t\\a@b"] {
            assert_eq!(errors(&with_url(ok)), [], "{ok:?}");
            assert_eq!(errors(&with_base_url(ok)), [], "{ok:?}");
        }
        for bad in [r"http://u@api.test\x", "http://u@api.test/x"] {
            assert_eq!(
                errors(&with_url(bad)),
                [at(&format!("{REQ}.url"), PlanErrorKind::CredentialsInUrl)],
                "{bad:?}"
            );
            assert_eq!(
                errors(&with_base_url(bad)),
                [at("base_url", PlanErrorKind::CredentialsInUrl)],
                "{bad:?}"
            );
        }
        // Nothing but slashes and backslashes comes before these user names,
        // so the URLs have no host either.
        for bad in [
            "http:///u:p@h/x",
            r"http://\u:p@h/x",
            r"http://\/u@h",
            // Codex's fourth review of P3.2: the parser drops every tab, LF
            // and CR before it skips the slashes.
            "http://\t/u:p@h/x",
            "http://\n\\u@h",
            "http://\r\n//u@h",
        ] {
            let url = format!("{REQ}.url");
            assert_eq!(
                errors(&with_url(bad)),
                [
                    at(&url, PlanErrorKind::UrlNoHost),
                    at(&url, PlanErrorKind::CredentialsInUrl),
                ],
                "{bad:?}"
            );
            assert_eq!(
                errors(&with_base_url(bad)),
                [
                    at("base_url", PlanErrorKind::UrlNoHost),
                    at("base_url", PlanErrorKind::CredentialsInUrl),
                ],
                "{bad:?}"
            );
        }
    }

    #[test]
    fn a_url_needs_a_host() {
        for bad in [
            "http:///x",
            "http://",
            "https://?q",
            "http://#f",
            "http:///${env.H}",
            r"http://\${env.H}",
            "http://\t/x",
        ] {
            assert_eq!(
                errors(&with_url(bad)),
                [at(&format!("{REQ}.url"), PlanErrorKind::UrlNoHost)],
                "{bad:?}"
            );
            let mut want = vec![at("base_url", PlanErrorKind::UrlNoHost)];
            if bad.contains(['?', '#']) {
                want.push(at("base_url", PlanErrorKind::QueryInBaseUrl));
            }
            assert_eq!(errors(&with_base_url(bad)), want, "{bad:?}");
        }
        for ok in ["http://${env.H}/x", "http://\t${env.H}/x", "http://h"] {
            assert_eq!(errors(&with_url(ok)), [], "{ok:?}");
            assert_eq!(errors(&with_base_url(ok)), [], "{ok:?}");
        }
    }

    #[test]
    fn a_url_with_no_host_and_credentials_gets_both_errors() {
        let url = format!("{REQ}.url");
        assert_eq!(
            errors(&with_url("http:///u:p@h/x")),
            [
                at(&url, PlanErrorKind::UrlNoHost),
                at(&url, PlanErrorKind::CredentialsInUrl),
            ]
        );
    }

    /// A request step that extracts each of `names`.
    fn extracting(names: &[&str]) -> Step {
        let mut r = request("GET", url());
        r.extract = names
            .iter()
            .map(|name| Extraction {
                var: name.to_string(),
                source: ExtractSource::Header("X".to_string()),
            })
            .collect();
        Step::Request(Box::new(r))
    }

    /// A draft of one scenario, with the file's and the scenario's
    /// `max_variables` at `max`.
    fn with_max_variables(max: u32, s: Scenario) -> PlanDraft {
        let mut d = draft(vec![s]);
        d.limits.max_variables = max;
        d.scenarios[0].limits.max_variables = max;
        d
    }

    #[test]
    fn max_variables_counts_a_users_distinct_names() {
        let too_many = |path: &str| [at(path, PlanErrorKind::TooManyVariables)];
        let mut s = scenario("a");
        s.steps = vec![extracting(&["a", "b"])];
        assert_eq!(errors(&with_max_variables(2, s.clone())), []);

        let mut over = s.clone();
        over.vu_teardown = vec![extracting(&["c"])];
        assert_eq!(
            errors(&with_max_variables(2, over.clone())),
            too_many("scenarios[0].vu_teardown[0].request.extract.c")
        );

        // A name counts once, wherever it repeats.
        let mut repeated = s.clone();
        repeated.vu_setup = vec![extracting(&["a"])];
        repeated.steps.push(repeat(vec![extracting(&["a"])]));
        repeated
            .steps
            .push(if_then(vec![extracting(&["a"])], vec![extracting(&["b"])]));
        assert_eq!(errors(&with_max_variables(2, repeated)), []);

        // The scenario's own value overrides the file's.
        let mut own = with_max_variables(2, over);
        own.scenarios[0].limits.max_variables = 3;
        assert_eq!(errors(&own), []);

        assert_eq!(
            errors(&with_max_variables(0, s.clone())),
            too_many("scenarios[0].steps[0].request.extract.a")
        );

        // Hooks don't extract a user's names.
        let mut hooks = s;
        hooks.setup = vec![extracting(&["c"])];
        let mut d = with_max_variables(2, hooks);
        d.setup = vec![extracting(&["d"])];
        assert_eq!(errors(&d), []);
    }

    /// The first name past the limit is found in plan order, through
    /// `repeat`, `then` and `else`, and only it is reported.
    #[test]
    fn max_variables_reports_the_first_name_past_it() {
        let mut s = scenario("a");
        s.vu_setup = vec![extracting(&["a"])];
        s.steps = vec![
            repeat(vec![if_then(vec![wait()], vec![extracting(&["b", "c"])])]),
            extracting(&["d"]),
        ];
        assert_eq!(
            errors(&with_max_variables(1, s)),
            [at(
                "scenarios[0].steps[0].repeat.steps[0].if.else[0].request.extract.b",
                PlanErrorKind::TooManyVariables
            )]
        );
    }

    /// A request step whose URL has no host.
    fn no_host() -> Step {
        Step::Request(Box::new(request("GET", RequestTarget::Url(tpl("http://")))))
    }

    /// The limit's error comes where the walk reaches its name, among the
    /// scenario's other errors: the walk reads `vu_setup`, `vu_teardown` and
    /// then `steps`, though the names count in `vu_teardown` last.
    #[test]
    fn max_variables_keeps_plan_order_with_other_errors() {
        let too_many = PlanErrorKind::TooManyVariables;
        let mut s = scenario("a");
        s.vu_setup = vec![extracting(&["a"])];
        s.steps = vec![no_host()];
        assert_eq!(
            errors(&with_max_variables(0, s)),
            [
                at(
                    "scenarios[0].vu_setup[0].request.extract.a",
                    too_many.clone()
                ),
                at(
                    "scenarios[0].steps[0].request.url",
                    PlanErrorKind::UrlNoHost
                ),
            ]
        );

        let mut s = scenario("a");
        s.steps = vec![extracting(&["a"])];
        s.vu_teardown = vec![no_host()];
        assert_eq!(
            errors(&with_max_variables(0, s)),
            [
                at(
                    "scenarios[0].vu_teardown[0].request.url",
                    PlanErrorKind::UrlNoHost
                ),
                at("scenarios[0].steps[0].request.extract.a", too_many),
            ]
        );
    }

    #[test]
    fn max_variables_survives_the_error_cap() {
        let mut s = scenario("a");
        s.vu_setup = vec![extracting(&["a"])];
        s.steps = (0..=MAX_PLAN_ERRORS).map(|_| no_host()).collect();
        let found = errors(&with_max_variables(0, s));
        assert_eq!(found.len(), MAX_PLAN_ERRORS + 1);
        assert_eq!(
            found[0],
            at(
                "scenarios[0].vu_setup[0].request.extract.a",
                PlanErrorKind::TooManyVariables
            )
        );
        assert_eq!(found[MAX_PLAN_ERRORS].1, PlanErrorKind::TooManyErrors);
    }

    /// A request step that extracts `a` from a header with an invalid name.
    fn bad_header() -> Step {
        let mut r = request("GET", url());
        r.extract = vec![Extraction {
            var: "a".to_string(),
            source: ExtractSource::Header("a b".to_string()),
        }];
        Step::Request(Box::new(r))
    }

    /// The name's own key comes before its `header`, so the limit's error
    /// does too.
    #[test]
    fn max_variables_comes_before_the_extractions_header() {
        let mut s = scenario("a");
        s.steps = vec![bad_header()];
        let name = "scenarios[0].steps[0].request.extract.a";
        assert_eq!(
            errors(&with_max_variables(0, s)),
            [
                at(name, PlanErrorKind::TooManyVariables),
                at(&format!("{name}.header"), PlanErrorKind::InvalidHeaderName),
            ]
        );
    }

    #[test]
    fn max_variables_takes_the_last_slot_before_the_header() {
        let mut s = scenario("a");
        // `vu_setup` is walked before `steps`, so these errors come first.
        s.vu_setup = (1..MAX_PLAN_ERRORS).map(|_| no_host()).collect();
        s.steps = vec![bad_header()];
        let found = errors(&with_max_variables(0, s));
        assert_eq!(found.len(), MAX_PLAN_ERRORS + 1);
        assert!(
            found[..MAX_PLAN_ERRORS - 1]
                .iter()
                .all(|(_, kind)| *kind == PlanErrorKind::UrlNoHost)
        );
        assert_eq!(
            found[MAX_PLAN_ERRORS - 1],
            at(
                "scenarios[0].steps[0].request.extract.a",
                PlanErrorKind::TooManyVariables
            )
        );
        assert_eq!(found[MAX_PLAN_ERRORS].1, PlanErrorKind::TooManyErrors);
    }

    #[test]
    fn an_invalid_or_reserved_name_doesnt_count_toward_max_variables() {
        let mut s = scenario("a");
        s.steps = vec![extracting(&["a", "1bad", "env"])];
        assert_eq!(
            errors(&with_max_variables(1, s)),
            [
                at(
                    "scenarios[0].steps[0].request.extract.1bad",
                    PlanErrorKind::InvalidVariableName
                ),
                at(
                    "scenarios[0].steps[0].request.extract.env",
                    PlanErrorKind::ReservedVariableName
                ),
            ]
        );
    }

    #[test]
    fn base_url_cannot_have_a_query_or_fragment() {
        for bad in ["https://h/?x=1", "https://h/#f"] {
            assert_eq!(
                errors(&with_base_url(bad)),
                [at("base_url", PlanErrorKind::QueryInBaseUrl)],
                "{bad}"
            );
            assert!(errors(&with_url(bad)).is_empty(), "{bad}");
        }
    }

    #[test]
    fn connect_is_rejected() {
        let with_method = |method: &str| one_request(request(method, url()));
        assert_eq!(
            errors(&with_method("CONNECT")),
            [at(
                &format!("{REQ}.method"),
                PlanErrorKind::UnsupportedMethod
            )]
        );
        for ok in ["GET", "PATCH", "PURGE"] {
            assert!(errors(&with_method(ok)).is_empty(), "{ok}");
        }
    }

    fn with_vus(name: &str, vus: u32) -> Scenario {
        let mut s = scenario(name);
        s.load = LoadModel::ClosedVus(ClosedVusLoad::Fixed {
            vus: NonZeroU32::new(vus).unwrap(),
            stop: ClosedStop::Duration(Duration::from_secs(1)),
        });
        s
    }

    fn ramp_to_u32_max(name: &str) -> Scenario {
        let mut s = scenario(name);
        let over = Duration::from_secs(1);
        s.load = LoadModel::ClosedVus(ClosedVusLoad::Ramping {
            start: 0,
            stages: vec![Stage { to: u32::MAX, over }, Stage { to: 0, over }],
        });
        s
    }

    fn past_at_second() -> Vec<(String, PlanErrorKind)> {
        vec![("scenarios[1].load".to_string(), PlanErrorKind::TooManyUsers)]
    }

    #[test]
    fn user_peaks_may_add_up_to_u32_max() {
        let d = draft(vec![with_vus("a", u32::MAX - 1), with_vus("b", 1)]);
        assert_eq!(errors(&d), Vec::<(String, PlanErrorKind)>::new());
    }

    #[test]
    fn user_peaks_past_u32_max_fail_at_that_load() {
        let d = draft(vec![with_vus("a", u32::MAX), with_vus("b", 1)]);
        assert_eq!(errors(&d), past_at_second());
    }

    #[test]
    fn only_the_first_scenario_past_the_limit_is_reported() {
        let d = draft(vec![
            with_vus("a", u32::MAX),
            with_vus("b", 1),
            with_vus("c", 1),
        ]);
        assert_eq!(errors(&d), past_at_second());
    }

    #[test]
    fn a_ramps_peak_counts_toward_the_total() {
        let d = draft(vec![ramp_to_u32_max("a"), with_vus("b", 1)]);
        assert_eq!(errors(&d), past_at_second());
    }
}
