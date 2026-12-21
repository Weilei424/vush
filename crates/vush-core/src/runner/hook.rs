//! One hook run: a file-level or scenario `setup` or `teardown`, walked once
//! with a session of its own and `hook_timeout` as its limit.

use crate::plan::MAX_DURATION;
use crate::protocol::http::HttpExecutor;

use super::inputs::{Scopes, Variables};
use super::report::{HookEnd, IterationEnd, StepSink};
use super::step::Timer;
use super::walk::{List, Own, State, walk};

/// Runs the hook `list` once, as `own`, with `store` as the scope it writes
/// and `scopes` for the rest, on `executor` and `timer`, and reports each
/// request step to `sink`.
///
/// An empty list completes at once: it makes no session, reads no clock,
/// reports nothing and leaves `store` as it was. Otherwise the run reads
/// the clock once, as it starts, and keeps to a limit `hook_timeout` after
/// that reading, lowered to [`MAX_DURATION`], or to none if that would
/// overflow the clock, as a `repeat`'s deadline is set. It then makes one
/// session with `executor.new_session()`, walks the list on it, and drops it
/// as the run ends. The walk's ending is the run's, with the same step and
/// failure.
pub(super) async fn run_hook<E: HttpExecutor, T: Timer, S: StepSink>(
    list: &List<'_>,
    executor: &E,
    timer: &T,
    own: Own,
    store: &mut Variables,
    scopes: Scopes<'_>,
    sink: &mut S,
) -> HookEnd {
    if list.steps.is_empty() {
        return HookEnd::Completed;
    }
    let limit = list.settings.hook_timeout.min(MAX_DURATION);
    let outer = timer.now().checked_add(limit);
    let mut session = executor.new_session();
    let mut state = State {
        session: &mut session,
        own,
        store,
        scopes,
    };
    match walk(list, executor, timer, &mut state, sink, outer).await {
        IterationEnd::Completed => HookEnd::Completed,
        IterationEnd::Failed { step, failure } => HookEnd::Failed { step, failure },
    }
}
