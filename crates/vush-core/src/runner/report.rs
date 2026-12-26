//! What an iteration or a hook run hands back: a report for each request
//! step, as the step is judged, and how the run ended.
//!
//! Reports and endings hold step numbers, records and labels only, never
//! request or response text.

use crate::protocol::StepRecord;

use super::failure::StepFailure;

/// A step's number in its runner.
///
/// Building a runner numbers every step of its lists, at any depth, from 0
/// in pre-order: a block, then the steps inside it, then the step after the
/// block. An `if`'s `then` steps come before its `else` steps. A scenario's
/// `steps` come first, then its `setup`, its `teardown`, its `vu_setup` and
/// its `vu_teardown`, and the file's `setup` comes before its `teardown`.
/// Every round of a `repeat` uses the same numbers. Numbers belong to one
/// runner: they aren't stable across plans or versions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct StepId(usize);

impl StepId {
    /// The number `index`. Only the runner makes numbers.
    pub(super) fn new(index: usize) -> StepId {
        StepId(index)
    }

    /// The number, from 0, so per-step tables can be indexed by it.
    pub fn index(self) -> usize {
        self.0
    }
}

/// The report of one request step, of an iteration or of a hook run. It
/// doesn't say which. A caller that runs one kind of run knows by the run it
/// called, and one whose sink gets several kinds, as `ClosedLoad`'s user
/// sinks will, tells them apart by the step number
/// ([`ScenarioRunner::path`](super::ScenarioRunner::path)).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StepReport {
    /// The step's number.
    pub step: StepId,
    /// The step's attempts. `None` when it made none, because a `${...}` of its
    /// request or checks can't be filled, or they would fill in more than
    /// `MAX_FILLED_SIZE` together. It then failed as `unset_variable`.
    pub record: Option<StepRecord>,
    /// Why the step failed. `None` when it passed.
    pub failure: Option<StepFailure>,
}

/// How an iteration ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IterationEnd {
    /// The iteration's `steps` ran to the end. Optional steps may have
    /// failed.
    Completed,
    /// A step's failure, or a limit, ended the iteration early.
    Failed {
        /// The step that ended it.
        step: StepId,
        /// Why.
        failure: StepFailure,
    },
}

/// How one hook run ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HookEnd {
    /// The hook's steps ran to the end. Optional steps may have failed.
    Completed,
    /// A step's failure, or a limit, ended the hook early.
    Failed {
        /// The step that ended it.
        step: StepId,
        /// Why.
        failure: StepFailure,
    },
}

/// Where the reports of an iteration or a hook run go.
///
/// The runner calls it synchronously, once for each request step that
/// started, as soon as the step is judged and before the next step starts,
/// in a hook run as in an iteration. A sink must not wait or block: it
/// aggregates in memory, or hands reports on without waiting. It returns
/// nothing, so it can't change the run.
pub trait StepSink {
    /// Takes the report of one request step, as soon as the step is judged.
    fn report(&mut self, report: StepReport);
}

/// A closure is a sink.
impl<F: FnMut(StepReport)> StepSink for F {
    fn report(&mut self, report: StepReport) {
        self(report);
    }
}
