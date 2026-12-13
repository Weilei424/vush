//! The walk: one iteration of a scenario's steps, in order, with a stack of
//! its own.
//!
//! The walk keeps one frame per open step list in a list of its own, sized
//! when the runner was built, instead of calling itself. So nesting costs no
//! boxed future, and a poll goes no deeper as the plan nests.

use std::pin::Pin;
use std::task::{Context, Poll};

use crate::plan::Step;
use crate::protocol::http::HttpExecutor;

use super::report::{IterationEnd, StepId, StepReport, StepSink};
use super::request::run_request;
use super::scenario::ScenarioRunner;
use super::step::Timer;

/// The walk yields before starting a step when the steps it started so far,
/// blocks included, are a positive multiple of this.
const STEPS_PER_YIELD: u64 = 16;

/// One open step list: the scenario's `steps`, or a `repeat`'s.
struct Frame<'p> {
    /// The list's steps.
    steps: &'p [Step],
    /// The number of the list's first step, where each round starts.
    first: usize,
    /// The index in `steps` of the step running or due to start.
    next: usize,
    /// That step's number.
    id: usize,
    /// How many rounds are left after this one.
    rounds: u32,
}

/// Runs one iteration of `runner`'s scenario on `executor`, `timer` and
/// `session`, and reports each request step to `sink` as it is judged.
///
/// - Each step starts once the one before it has ended, after a yield when
///   the steps started so far are a positive multiple of 16.
/// - A request step is built, sent and judged, then reported. A failure of a
///   `required` one ends the iteration there, wherever it is.
/// - A `wait` sleeps its whole duration through `timer`, `0s` included.
/// - A `repeat` runs its `steps` `count` times. Every round reuses the same
///   numbers.
/// - A list that ends starts its next round, or else closes. When the
///   scenario's own list closes, the iteration is `Completed`.
pub(super) async fn walk<E: HttpExecutor, T: Timer, S: StepSink>(
    runner: &ScenarioRunner,
    executor: &E,
    timer: &T,
    session: &mut E::Session,
    sink: &mut S,
) -> IterationEnd {
    let table = runner.table();
    let scenario = runner.scenario();
    let mut frames = Vec::with_capacity(table.depth());
    frames.push(Frame {
        steps: &scenario.steps,
        first: 0,
        next: 0,
        id: 0,
        rounds: 0,
    });
    let mut started: u64 = 0;
    while let Some(frame) = frames.last_mut() {
        let steps = frame.steps;
        let Some(step) = steps.get(frame.next) else {
            if frame.rounds > 0 {
                frame.rounds -= 1;
                frame.next = 0;
                frame.id = frame.first;
            } else {
                // A list closes. The step running in the list below it was
                // its `repeat`, so the step after that one is due.
                frames.pop();
                if let Some(below) = frames.last_mut() {
                    below.next += 1;
                    below.id = table.after(below.id);
                }
            }
            continue;
        };
        if started > 0 && started.is_multiple_of(STEPS_PER_YIELD) {
            Yield::default().await;
        }
        started += 1;
        let id = frame.id;
        match step {
            Step::Request(request) => {
                let (record, failure) = run_request(
                    executor,
                    timer,
                    session,
                    request,
                    table.base(),
                    scenario.http.redirects,
                )
                .await;
                sink.report(StepReport {
                    step: StepId::new(id),
                    record: Some(record),
                    failure,
                });
                if let Some(failure) = failure
                    && request.required
                {
                    return IterationEnd::Failed {
                        step: StepId::new(id),
                        failure,
                    };
                }
            }
            Step::Wait(duration) => timer.sleep(*duration).await,
            Step::Repeat(block) => {
                // The `repeat` stays the running step of this list until its
                // own list closes.
                frames.push(Frame {
                    steps: &block.steps,
                    first: id + 1,
                    next: 0,
                    id: id + 1,
                    rounds: block.count.get() - 1,
                });
                continue;
            }
            Step::If(_) => unreachable!("building a runner refuses every `if` step"),
        }
        frame.next += 1;
        frame.id = table.after(id);
    }
    IterationEnd::Completed
}

/// A future that wakes its own waker and returns `Pending` once, so the
/// runtime can run other tasks before the walk goes on. Core has no Tokio,
/// so it is written with std only.
#[derive(Default)]
struct Yield {
    yielded: bool,
}

impl Future for Yield {
    type Output = ();

    fn poll(mut self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<()> {
        if self.yielded {
            return Poll::Ready(());
        }
        self.yielded = true;
        context.waker().wake_by_ref();
        Poll::Pending
    }
}
