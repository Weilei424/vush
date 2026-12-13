//! The walk: one iteration of a scenario's steps, in order, with a stack of
//! its own.
//!
//! The walk keeps one frame per open step list in a list of its own, sized
//! when the runner was built, instead of calling itself. So nesting costs no
//! boxed future, and a poll goes no deeper as the plan nests. Each frame also
//! holds the limit its steps keep to.

use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use crate::plan::{MAX_DURATION, Step};
use crate::protocol::http::HttpExecutor;

use super::build::StepTable;
use super::failure::StepFailure;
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
    /// The `repeat`'s own deadline. `None` for the scenario's `steps`, and
    /// for a `repeat` whose deadline would overflow the clock.
    own: Option<Instant>,
    /// The limit the list's steps keep to: the earlier of `own` and the
    /// limit of the list below, or the walk's outer limit for the scenario's
    /// `steps`. `None` for no limit.
    limit: Option<Instant>,
}

impl Frame<'_> {
    /// Moves on from the step running, which ended, to the step after it.
    fn advance(&mut self, table: &StepTable) {
        self.next += 1;
        self.id = table.after(self.id);
    }
}

/// Runs one iteration of `runner`'s scenario on `executor`, `timer` and
/// `session`, and reports each request step to `sink` as it is judged.
///
/// - Each step starts once the one before it has ended, after a yield when
///   the steps started so far are a positive multiple of 16.
/// - A request step is built, sent and judged, then reported. A failure of a
///   `required` one ends the iteration there, wherever it is.
/// - A `wait` sleeps its duration through `timer`, `0s` included.
/// - A `repeat` runs its `steps` `count` times. Every round reuses the same
///   numbers.
/// - A list that ends starts its next round, or else closes. When the
///   scenario's own list closes, the iteration is `Completed`.
///
/// Limits are instants on `timer`'s clock:
///
/// - A `repeat`'s own deadline is its `deadline`, lowered to
///   [`MAX_DURATION`], after the time it starts, or none if that would
///   overflow. Its steps keep to its limit: the earlier of its own deadline
///   and the limit around it. The scenario's `steps` keep to `outer`, which
///   is `None` for no limit.
/// - A step doesn't start when its list's limit has no time left. At exactly
///   the limit, none is. A list that ends at its limit still finishes
///   normally, and the step due next is checked in turn.
/// - A request step's attempts and retry delays keep to the limit. A failure
///   the limit cut short is `deadline`, and ends the iteration whether the
///   step is `required` or not. A step that passed stays passed.
/// - A `wait` sleeps no longer than the time left. When that cuts it short,
///   it ends the iteration once it wakes.
/// - A limit ends the iteration as `Failed` with `deadline`, naming the
///   outermost `repeat` whose own deadline has passed. When none has, which
///   only `outer` can cause, it names the step of the scenario's `steps`
///   that was running or due to start.
pub(super) async fn walk<E: HttpExecutor, T: Timer, S: StepSink>(
    runner: &ScenarioRunner,
    executor: &E,
    timer: &T,
    session: &mut E::Session,
    sink: &mut S,
    outer: Option<Instant>,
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
        own: None,
        limit: outer,
    });
    let mut started: u64 = 0;
    while let Some(frame) = frames.last_mut() {
        let steps = frame.steps;
        let Some(step) = steps.get(frame.next) else {
            // A list that ends finishes normally, even at its limit.
            if frame.rounds > 0 {
                frame.rounds -= 1;
                frame.next = 0;
                frame.id = frame.first;
            } else {
                // A list closes. The step running in the list below it was
                // its `repeat`, so the step after that one is due.
                frames.pop();
                if let Some(below) = frames.last_mut() {
                    below.advance(table);
                }
            }
            continue;
        };
        if started > 0 && started.is_multiple_of(STEPS_PER_YIELD) {
            Yield::default().await;
        }
        let limit = frame.limit;
        let left = time_left(limit, timer);
        if left == Some(Duration::ZERO) {
            return limit_ended(&frames, timer.now());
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
                    limit,
                )
                .await;
                sink.report(StepReport {
                    step: StepId::new(id),
                    record: Some(record),
                    failure,
                });
                match failure {
                    Some(StepFailure::Deadline) => return limit_ended(&frames, timer.now()),
                    Some(failure) if request.required => {
                        return IterationEnd::Failed {
                            step: StepId::new(id),
                            failure,
                        };
                    }
                    _ => {}
                }
            }
            Step::Wait(duration) => {
                let sleep = left.map_or(*duration, |left| left.min(*duration));
                timer.sleep(sleep).await;
                if sleep < *duration {
                    return limit_ended(&frames, timer.now());
                }
            }
            Step::Repeat(block) => {
                // The `repeat` stays the running step of this list until its
                // own list closes.
                let own = timer.now().checked_add(block.deadline.min(MAX_DURATION));
                frames.push(Frame {
                    steps: &block.steps,
                    first: id + 1,
                    next: 0,
                    id: id + 1,
                    rounds: block.count.get() - 1,
                    own,
                    limit: [own, limit].into_iter().flatten().min(),
                });
                continue;
            }
            Step::If(_) => unreachable!("building a runner refuses every `if` step"),
        }
        frame.advance(table);
    }
    IterationEnd::Completed
}

/// The time left until `limit` on `timer`'s clock, zero once it has passed,
/// or `None` for no limit.
fn time_left<T: Timer>(limit: Option<Instant>, timer: &T) -> Option<Duration> {
    limit.map(|limit| limit.saturating_duration_since(timer.now()))
}

/// How a limit ends the walk at `now`: `Failed` with `deadline`, naming the
/// outermost `repeat` whose own deadline has passed. A `repeat` is the
/// running step of the list below its own. When none has passed, it names
/// the running or due step of the bottom list, the scenario's `steps`, which
/// `frames` always holds.
fn limit_ended(frames: &[Frame<'_>], now: Instant) -> IterationEnd {
    let step = frames
        .windows(2)
        .find_map(|pair| match pair {
            [below, frame] if frame.own.is_some_and(|own| own <= now) => Some(below.id),
            _ => None,
        })
        .unwrap_or(frames[0].id);
    IterationEnd::Failed {
        step: StepId::new(step),
        failure: StepFailure::Deadline,
    }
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

#[cfg(test)]
mod tests {
    use std::num::{NonZeroU32, NonZeroU64};
    use std::pin::pin;
    use std::sync::{Arc, Mutex};
    use std::task::Waker;
    use std::time::{Duration, Instant};

    use super::*;
    use crate::plan::{
        ClosedStop, ClosedVusLoad, HttpSettings, LoadModel, PlanDraft, RepeatStep, ResourceLimits,
        Scenario, StatePolicy, WorkloadPlan,
    };
    use crate::protocol::Failure;
    use crate::protocol::http::{HttpHop, HttpRequest, HttpResponse};

    /// Polls a future once. These plans start too few steps to yield, and
    /// the timer never waits, so one poll finishes it.
    fn block_on<F: Future>(future: F) -> F::Output {
        let mut future = pin!(future);
        let mut context = Context::from_waker(Waker::noop());
        match future.as_mut().poll(&mut context) {
            Poll::Ready(output) => output,
            Poll::Pending => panic!("the walk finishes in one poll"),
        }
    }

    /// An executor for plans of `wait`s only, which never call it.
    struct Unused;

    impl HttpExecutor for Unused {
        type Session = ();

        fn new_session(&self) {}

        async fn send(&self, _: &mut (), _: &HttpRequest, _: Duration) -> HttpHop {
            panic!("a plan of waits sends nothing")
        }

        fn follow(
            &self,
            _: &HttpRequest,
            _: &HttpResponse,
        ) -> Result<Option<HttpRequest>, Failure> {
            panic!("a plan of waits follows nothing")
        }
    }

    /// A clock that moves only by its sleeps, which it records.
    struct Sleeps {
        start: Instant,
        sleeps: Mutex<Vec<Duration>>,
    }

    impl Timer for Sleeps {
        async fn sleep(&self, duration: Duration) {
            self.sleeps.lock().unwrap().push(duration);
        }

        fn now(&self) -> Instant {
            self.start + self.sleeps.lock().unwrap().iter().sum::<Duration>()
        }
    }

    fn runner(steps: Vec<Step>) -> ScenarioRunner {
        let scenario = Scenario {
            name: "s0".to_owned(),
            load: LoadModel::ClosedVus(ClosedVusLoad::Fixed {
                vus: NonZeroU32::MIN,
                stop: ClosedStop::IterationsPerVu(NonZeroU64::MIN),
            }),
            http: HttpSettings::default(),
            limits: ResourceLimits::default(),
            max_request_rate: None,
            state: StatePolicy::Persist,
            setup: vec![],
            teardown: vec![],
            vu_setup: vec![],
            vu_teardown: vec![],
            steps,
        };
        let draft = PlanDraft {
            name: "p".to_owned(),
            base_url: None,
            http: HttpSettings::default(),
            limits: ResourceLimits::default(),
            max_request_rate: None,
            setup: vec![],
            teardown: vec![],
            thresholds: vec![],
            scenarios: vec![scenario],
        };
        ScenarioRunner::new(Arc::new(WorkloadPlan::new(draft).unwrap()), 0).unwrap()
    }

    /// Walks `steps` with an outer limit `ahead` of the clock's start, and
    /// gives how the walk ended and each sleep.
    fn walk_within(steps: Vec<Step>, ahead: Duration) -> (IterationEnd, Vec<Duration>) {
        let timer = Sleeps {
            start: Instant::now(),
            sleeps: Mutex::new(Vec::new()),
        };
        let outer = Some(timer.start + ahead);
        let mut sink = |_: StepReport| panic!("a plan of waits reports nothing");
        let end = block_on(walk(
            &runner(steps),
            &Unused,
            &timer,
            &mut (),
            &mut sink,
            outer,
        ));
        (end, timer.sleeps.into_inner().unwrap())
    }

    fn deadline_at(index: usize) -> IterationEnd {
        IterationEnd::Failed {
            step: StepId::new(index),
            failure: StepFailure::Deadline,
        }
    }

    #[test]
    fn an_outer_limit_names_the_step_of_the_outer_list() {
        let s = Duration::from_secs;
        let looped = Step::Repeat(RepeatStep {
            count: NonZeroU32::MIN,
            deadline: s(60),
            steps: vec![Step::Wait(s(5))],
        });
        assert_eq!(
            walk_within(vec![Step::Wait(s(1)), looped], s(3)),
            (deadline_at(1), vec![s(1), s(2)])
        );
        let half = Duration::from_millis(500);
        assert_eq!(
            walk_within(vec![Step::Wait(s(1))], half),
            (deadline_at(0), vec![half])
        );
    }
}
