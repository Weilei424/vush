//! Building a runner: numbering a scenario's steps and refusing what can't
//! run yet.

use std::fmt;

use crate::plan::{ExtractSource, PathSegment, PlanPath, RequestStep, Scenario, Step};

/// What a runner can't run yet. Each later item of Phase 3 lifts one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unsupported {
    /// `extract` with a `json_path` source.
    Extract,
    /// `expect.body_contains`.
    BodyContains,
    /// `expect.json`.
    JsonChecks,
    /// An `if` step.
    If,
}

/// Why a runner could not be built.
///
/// `Display` writes the path as [`PlanPath`] does: keys as written, apart
/// from the cut at the key length limit. Code that shows an error to people
/// must escape the path's keys, as `vush-config`'s `render_path` does.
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
/// pre-order, and entry `i` of `sizes` is how many steps sit inside step
/// `i`, at any depth.
pub(super) struct StepTable {
    sizes: Vec<usize>,
    /// How many step lists can be open at once: 1, plus the deepest
    /// `repeat` nesting.
    depth: usize,
}

impl StepTable {
    /// How many steps were numbered.
    pub(super) fn len(&self) -> usize {
        self.sizes.len()
    }

    /// The number of the step after step `id` in its own list.
    pub(super) fn after(&self, id: usize) -> usize {
        id + 1 + self.sizes[id]
    }

    /// How many step lists can be open at once: 1, plus the deepest
    /// `repeat` nesting.
    pub(super) fn depth(&self) -> usize {
        self.depth
    }

    /// Finds step `id` in `steps`, the scenario's own list, by descending
    /// through the sizes. It calls `at` with the step's position in each
    /// list on the way down, outermost first. A number past the last gives
    /// `None`.
    pub(super) fn find<'s>(
        &self,
        steps: &'s [Step],
        id: usize,
        mut at: impl FnMut(usize),
    ) -> Option<&'s Step> {
        if id >= self.sizes.len() {
            return None;
        }
        let mut steps = steps;
        // The number of `steps[0]`.
        let mut first = 0;
        loop {
            let mut number = first;
            let mut position = 0;
            while id > number + self.sizes.get(number)? {
                number = self.after(number);
                position += 1;
            }
            at(position);
            let step = steps.get(position)?;
            if number == id {
                return Some(step);
            }
            let Step::Repeat(block) = step else {
                return None;
            };
            steps = &block.steps;
            first = number + 1;
        }
    }
}

/// The path of a scenario's `steps`, for the scenario at `index`.
pub(super) fn steps_path(index: usize) -> Vec<PathSegment> {
    vec![
        PathSegment::Key("scenarios".to_owned()),
        PathSegment::Index(index),
        PathSegment::Key("steps".to_owned()),
    ]
}

/// Numbers the steps of `scenario`, which is at `index` in its plan, and
/// refuses the first thing that can't run, in plan order.
pub(super) fn build(scenario: &Scenario, index: usize) -> Result<StepTable, RunnerError> {
    let mut table = StepTable {
        sizes: Vec::new(),
        depth: 1,
    };
    let mut path = steps_path(index);
    number(&scenario.steps, &mut path, &mut table, 1)?;
    Ok(table)
}

fn refuse(feature: Unsupported, path: &[PathSegment], tail: &[&str]) -> RunnerError {
    let mut segments = path.to_vec();
    segments.extend(tail.iter().map(|key| PathSegment::for_key(key)));
    RunnerError::Unsupported {
        feature,
        path: PlanPath::new(segments),
    }
}

/// Numbers a step list whose own place is `path`, and which sits `level`
/// lists deep: 1 for the scenario's `steps`.
fn number(
    steps: &[Step],
    path: &mut Vec<PathSegment>,
    table: &mut StepTable,
    level: usize,
) -> Result<(), RunnerError> {
    table.depth = table.depth.max(level);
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
                number(&block.steps, path, table, level + 1)?;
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
    if request
        .extract
        .iter()
        .any(|extraction| matches!(extraction.source, ExtractSource::JsonPath(_)))
    {
        return Err(refuse(Unsupported::Extract, path, &["request", "extract"]));
    }
    Ok(())
}
