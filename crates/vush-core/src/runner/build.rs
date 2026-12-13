//! Building a runner: numbering a scenario's steps and refusing what can't
//! run yet.

use std::fmt;

use crate::plan::{
    Body, JsonTemplate, PathSegment, PlanPath, RequestStep, RequestTarget, Scenario, Step,
    Template, TemplatePart,
};

/// What a runner can't run yet. Each later item of Phase 3 lifts one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unsupported {
    /// A `${...}` reference.
    Reference,
    /// `extract`.
    Extract,
    /// `expect.body_contains`.
    BodyContains,
    /// `expect.json`.
    JsonChecks,
    /// An `if` step.
    If,
}

/// Why a runner could not be built.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunnerError {
    /// The plan has no scenario at the index.
    NoScenario,
    /// The scenario holds something that can't run yet. `path` is a plan
    /// path, so it holds no value from the file.
    Unsupported {
        feature: Unsupported,
        path: PlanPath,
    },
}

impl fmt::Display for RunnerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoScenario => f.write_str("the plan has no scenario at that index"),
            Self::Unsupported { feature, path } => {
                let what = match feature {
                    Unsupported::Reference => "a `${...}` reference",
                    Unsupported::Extract => "`extract`",
                    Unsupported::BodyContains => "`expect.body_contains`",
                    Unsupported::JsonChecks => "`expect.json`",
                    Unsupported::If => "an `if` step",
                };
                write!(f, "{path}: {what} can't run yet")
            }
        }
    }
}

impl std::error::Error for RunnerError {}

/// The numbered steps of one scenario. Steps are numbered from 0 in
/// pre-order, and entry `i` is how many steps sit inside step `i`, at any
/// depth.
#[derive(Debug)]
pub(super) struct StepTable {
    sizes: Vec<usize>,
}

impl StepTable {
    /// How many steps were numbered.
    pub(super) fn len(&self) -> usize {
        self.sizes.len()
    }
}

/// Numbers the steps of `scenario`, which is at `index` in its plan, and
/// refuses the first thing that can't run, in plan order.
pub(super) fn build(
    scenario: &Scenario,
    index: usize,
    base_url: Option<&Template>,
) -> Result<StepTable, RunnerError> {
    if base_url.is_some_and(has_reference) && uses_path(&scenario.steps) {
        return Err(RunnerError::Unsupported {
            feature: Unsupported::Reference,
            path: PlanPath::new(vec![PathSegment::Key("base_url".to_owned())]),
        });
    }
    let mut table = StepTable { sizes: Vec::new() };
    let mut path = vec![
        PathSegment::Key("scenarios".to_owned()),
        PathSegment::Index(index),
        PathSegment::Key("steps".to_owned()),
    ];
    number(&scenario.steps, &mut path, &mut table)?;
    Ok(table)
}

/// Whether a template holds a reference.
fn has_reference(template: &Template) -> bool {
    template
        .parts()
        .iter()
        .any(|part| matches!(part, TemplatePart::Var(_)))
}

/// Whether a request anywhere in `steps` joins its target to `base_url`.
fn uses_path(steps: &[Step]) -> bool {
    steps.iter().any(|step| match step {
        Step::Request(request) => matches!(request.target, RequestTarget::Path(_)),
        Step::Wait(_) => false,
        Step::If(block) => uses_path(&block.then) || uses_path(&block.otherwise),
        Step::Repeat(block) => uses_path(&block.steps),
    })
}

fn refuse(feature: Unsupported, path: &[PathSegment], tail: &[&str]) -> RunnerError {
    let mut segments = path.to_vec();
    segments.extend(tail.iter().map(|key| PathSegment::for_key(key)));
    RunnerError::Unsupported {
        feature,
        path: PlanPath::new(segments),
    }
}

/// Numbers a step list whose own place is `path`.
fn number(
    steps: &[Step],
    path: &mut Vec<PathSegment>,
    table: &mut StepTable,
) -> Result<(), RunnerError> {
    for (position, step) in steps.iter().enumerate() {
        path.push(PathSegment::Index(position));
        let own = table.sizes.len();
        table.sizes.push(0);
        match step {
            Step::Request(request) => check_request(request, path)?,
            Step::Wait(_) => {}
            Step::If(_) => return Err(refuse(Unsupported::If, path, &["if"])),
            Step::Repeat(block) => {
                path.push(PathSegment::Key("repeat".to_owned()));
                path.push(PathSegment::Key("steps".to_owned()));
                number(&block.steps, path, table)?;
                path.pop();
                path.pop();
            }
        }
        table.sizes[own] = table.sizes.len() - own - 1;
        path.pop();
    }
    Ok(())
}

/// Checks a request step whose own place is `path`.
fn check_request(request: &RequestStep, path: &[PathSegment]) -> Result<(), RunnerError> {
    let reference = |tail: &[&str]| refuse(Unsupported::Reference, path, tail);
    match &request.target {
        RequestTarget::Url(url) if has_reference(url) => {
            return Err(reference(&["request", "url"]));
        }
        RequestTarget::Path(target) if has_reference(target) => {
            return Err(reference(&["request", "path"]));
        }
        _ => {}
    }
    for (name, value) in &request.query {
        if has_reference(value) {
            return Err(reference(&["request", "query", name]));
        }
    }
    for (name, value) in &request.headers {
        if has_reference(value) {
            return Err(reference(&["request", "headers", name]));
        }
    }
    match &request.body {
        Some(Body::Text(text)) if has_reference(text) => {
            return Err(reference(&["request", "body"]));
        }
        Some(Body::Form(fields)) => {
            for (name, value) in fields {
                if has_reference(value) {
                    return Err(reference(&["request", "form", name]));
                }
            }
        }
        Some(Body::Json(json)) => {
            let mut at = path.to_vec();
            at.push(PathSegment::Key("request".to_owned()));
            at.push(PathSegment::Key("json".to_owned()));
            check_json(json, &mut at)?;
        }
        _ => {}
    }
    if request.expect.body_contains.is_some() {
        return Err(refuse(
            Unsupported::BodyContains,
            path,
            &["request", "expect", "body_contains"],
        ));
    }
    if !request.expect.json.is_empty() {
        return Err(refuse(
            Unsupported::JsonChecks,
            path,
            &["request", "expect", "json"],
        ));
    }
    if !request.extract.is_empty() {
        return Err(refuse(Unsupported::Extract, path, &["request", "extract"]));
    }
    Ok(())
}

/// Checks a JSON body, depth first, whose own place is `at`.
fn check_json(json: &JsonTemplate, at: &mut Vec<PathSegment>) -> Result<(), RunnerError> {
    match json {
        JsonTemplate::String(text) if has_reference(text) => Err(RunnerError::Unsupported {
            feature: Unsupported::Reference,
            path: PlanPath::new(at.clone()),
        }),
        JsonTemplate::Array(items) => {
            for (position, item) in items.iter().enumerate() {
                at.push(PathSegment::Index(position));
                check_json(item, at)?;
                at.pop();
            }
            Ok(())
        }
        JsonTemplate::Object(members) => {
            for (key, value) in members {
                at.push(PathSegment::for_key(key));
                check_json(value, at)?;
                at.pop();
            }
            Ok(())
        }
        _ => Ok(()),
    }
}
