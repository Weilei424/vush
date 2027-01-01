//! Building a runner: numbering its step lists so the walk can find them.

use std::fmt;

use crate::plan::{PathSegment, Step};

/// Why a runner could not be built. It holds no value from the plan.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunnerError {
    /// The plan has no scenario at the index.
    NoScenario,
    /// The scenario's load isn't `closed_vus`, so a closed load can't run it.
    NotClosed,
    /// The scenario's load isn't `iteration_rate`, so an arrival load can't
    /// run it.
    NotArrivals,
    /// A `max_request_rate` applies to the scenario, at file level or its
    /// own, and no budget keeps to one until Phase 5, so a closed or an
    /// arrival load refuses to run it rather than run past it.
    RequestRate,
}

impl fmt::Display for RunnerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoScenario => f.write_str("the plan has no scenario at that index"),
            Self::NotClosed => f.write_str("the scenario's load isn't closed_vus"),
            Self::NotArrivals => f.write_str("the scenario's load isn't iteration_rate"),
            Self::RequestRate => f.write_str(
                "a max_request_rate applies to the scenario, and no budget can keep to it yet",
            ),
        }
    }
}

impl std::error::Error for RunnerError {}

/// The numbered steps of one runner's top-level lists. Steps are numbered
/// from 0 in pre-order, the order the file has them: a `repeat`, then its
/// steps; an `if`, then its `then` steps, then its `else` steps. The lists
/// follow one another, the second starting after the first's last step.
pub(super) struct StepTable {
    /// Entry `r` is the number of the first step of list `r`, or the number
    /// after the list before it when it is empty.
    starts: Vec<usize>,
    /// Entry `i` is how many steps sit inside step `i`, at any depth.
    sizes: Vec<usize>,
    /// Entry `i` is the number of the first `else` step of step `i`, or the
    /// number after it when it has none: always for a step that isn't an
    /// `if`.
    else_starts: Vec<usize>,
    /// How many step lists can be open at once: 1, plus the deepest nesting
    /// of `repeat` steps and `if` branches.
    depth: usize,
}

/// The list [`StepTable::find`] enters on its way down to a step.
#[derive(Clone, Copy)]
pub(super) enum Within {
    /// The top-level list at this index of the lists the table was built
    /// from.
    Root(usize),
    /// A `repeat`'s steps.
    Repeat,
    /// An `if`'s `then` steps.
    Then,
    /// An `if`'s `else` steps.
    Else,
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

    /// The number of the first `else` step of the `if` numbered `id`, which
    /// is [`after`](Self::after)`(id)` when its `else` is empty.
    pub(super) fn else_first(&self, id: usize) -> usize {
        self.else_starts[id]
    }

    /// The number of the first step of top-level list `root`, which is the
    /// number after the list before it, even when a list is empty.
    pub(super) fn start(&self, root: usize) -> usize {
        self.starts[root]
    }

    /// How many step lists can be open at once: 1, plus the deepest nesting
    /// of `repeat` steps and `if` branches, in any top-level list.
    pub(super) fn depth(&self) -> usize {
        self.depth
    }

    /// Finds step `id` in `roots`, the lists the table was built from, by
    /// picking the list that holds the number and descending through the
    /// sizes, into a `repeat`'s steps or the branch of an `if` that holds the
    /// number. It calls `at` with each list it enters and the step's
    /// position there, outermost first; the first is `Within::Root` with the
    /// list's index. A number past the last gives `None`.
    pub(super) fn find<'s>(
        &self,
        roots: &[&'s [Step]],
        id: usize,
        mut at: impl FnMut(Within, usize),
    ) -> Option<&'s Step> {
        if id >= self.sizes.len() {
            return None;
        }
        // The last list that starts at or before `id`: an empty list shares
        // its start with the one after it, which holds the step.
        let root = self.starts.partition_point(|&start| start <= id) - 1;
        let mut steps = *roots.get(root)?;
        let mut within = Within::Root(root);
        // The number of `steps[0]`.
        let mut first = self.start(root);
        loop {
            let mut number = first;
            let mut position = 0;
            while id > number + self.sizes.get(number)? {
                number = self.after(number);
                position += 1;
            }
            at(within, position);
            let step = steps.get(position)?;
            if number == id {
                return Some(step);
            }
            (within, steps, first) = match step {
                Step::Repeat(block) => (Within::Repeat, block.steps.as_slice(), number + 1),
                Step::If(block) if id < self.else_first(number) => {
                    (Within::Then, block.then.as_slice(), number + 1)
                }
                Step::If(block) => (
                    Within::Else,
                    block.otherwise.as_slice(),
                    self.else_first(number),
                ),
                Step::Request(_) | Step::Wait(_) => return None,
            };
        }
    }
}

/// The path of a scenario's `steps`, `setup` or `teardown` (`key`), for the
/// scenario at `index`.
pub(super) fn scenario_path(index: usize, key: &str) -> Vec<PathSegment> {
    vec![
        PathSegment::Key("scenarios".to_owned()),
        PathSegment::Index(index),
        PathSegment::Key(key.to_owned()),
    ]
}

/// Numbers each list of `roots` in turn, the second starting after the
/// first's last step. Every step a plan holds can run, so it can't fail.
pub(super) fn build(roots: &[&[Step]]) -> StepTable {
    let mut table = StepTable {
        starts: Vec::with_capacity(roots.len()),
        sizes: Vec::new(),
        else_starts: Vec::new(),
        depth: 1,
    };
    for steps in roots {
        table.starts.push(table.sizes.len());
        number(steps, &mut table, 1);
    }
    table
}

/// Numbers a step list that sits `level` lists deep: 1 for a top-level list.
fn number(steps: &[Step], table: &mut StepTable, level: usize) {
    table.depth = table.depth.max(level);
    for step in steps {
        let own = table.sizes.len();
        table.sizes.push(0);
        table.else_starts.push(0);
        let mut else_start = None;
        match step {
            Step::Request(_) | Step::Wait(_) => {}
            Step::If(block) => {
                number(&block.then, table, level + 1);
                else_start = Some(table.sizes.len());
                number(&block.otherwise, table, level + 1);
            }
            Step::Repeat(block) => number(&block.steps, table, level + 1),
        }
        let end = table.sizes.len();
        table.sizes[own] = end - own - 1;
        table.else_starts[own] = else_start.unwrap_or(end);
    }
}
