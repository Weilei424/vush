//! One hook run, walked once with `hook_timeout` as its limit: a file-level
//! or scenario `setup` or `teardown`, with a session of its own, or a user's
//! `vu_setup` or `vu_teardown`, on the user's session.

use std::time::Instant;

use crate::plan::MAX_DURATION;
use crate::protocol::http::HttpExecutor;

use super::attempt::deadline_after;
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
/// that reading, lowered to [`MAX_DURATION`]. When even that is too long to
/// add to the clock's `Instant`, the limit is the instant found by halving
/// it until the addition fits, as for a request's timeout. That is at least
/// half the way to the latest instant the clock can hold, so every hook run
/// has a finite limit, never before its start. It then makes one session
/// with `executor.new_session()`, walks the list on it, and drops it as the
/// run ends. The walk's ending is the run's, with the same step and failure.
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
    let outer = hook_limit(list, timer);
    let mut session = executor.new_session();
    let mut state = State {
        session: &mut session,
        own,
        store,
        scopes,
    };
    walk_hook(list, executor, timer, &mut state, sink, outer).await
}

/// Runs the hook `list` once on a user's `state`, by [`run_hook`]'s rules for
/// an empty list and for the limit. It makes no session: the walk uses, and
/// leaves, the one in `state`.
pub(super) async fn run_user_hook<E: HttpExecutor, T: Timer, S: StepSink>(
    list: &List<'_>,
    executor: &E,
    timer: &T,
    state: &mut State<'_, E::Session>,
    sink: &mut S,
) -> HookEnd {
    if list.steps.is_empty() {
        return HookEnd::Completed;
    }
    let outer = hook_limit(list, timer);
    walk_hook(list, executor, timer, state, sink, outer).await
}

/// The limit of a hook run of `list` that starts now: reads `timer` once.
fn hook_limit<T: Timer>(list: &List<'_>, timer: &T) -> Option<Instant> {
    let limit = list.settings.hook_timeout.min(MAX_DURATION);
    Some(deadline_after(timer.now(), limit))
}

/// Walks the hook `list` on `state` until `outer`, and gives the walk's ending
/// as the hook's.
async fn walk_hook<E: HttpExecutor, T: Timer, S: StepSink>(
    list: &List<'_>,
    executor: &E,
    timer: &T,
    state: &mut State<'_, E::Session>,
    sink: &mut S,
    outer: Option<Instant>,
) -> HookEnd {
    match walk(list, executor, timer, state, sink, outer).await {
        IterationEnd::Completed => HookEnd::Completed,
        IterationEnd::Failed { step, failure } => HookEnd::Failed { step, failure },
    }
}
