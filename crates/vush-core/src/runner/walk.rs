//! The walk: one iteration of a scenario's steps, in order, with a stack of
//! its own.
//!
//! The walk keeps one frame per open step list in a list of its own, sized
//! when the runner was built, instead of calling itself. So nesting costs no
//! boxed future, and a poll goes no deeper as the plan nests. Each frame also
//! holds the limit its steps keep to.

use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Instant;

use crate::plan::{MAX_DURATION, Step};
use crate::protocol::http::HttpExecutor;

use super::build::StepTable;
use super::condition::decide;
use super::failure::StepFailure;
use super::inputs::Iteration;
use super::render::Values;
use super::report::{IterationEnd, StepId, StepReport, StepSink};
use super::request::run_request;
use super::scenario::ScenarioRunner;
use super::step::Timer;

/// The walk yields before starting a step when the steps it started so far,
/// blocks included, are a positive multiple of this.
const STEPS_PER_YIELD: u64 = 16;

/// One open step list: the scenario's `steps`, a `repeat`'s, or the branch
/// an `if` chose.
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
    /// The `repeat`'s own deadline. `None` for the scenario's `steps`, for
    /// a branch, and for a `repeat` whose deadline would overflow the clock.
    own: Option<Instant>,
    /// The limit the list's steps keep to: the earlier of `own` and the
    /// limit of the list below, the limit of the list below for a branch, or
    /// the walk's outer limit for the scenario's `steps`. `None` for no
    /// limit.
    limit: Option<Instant>,
}

impl Frame<'_> {
    /// Moves on from the step running, which ended, to the step after it.
    fn advance(&mut self, table: &StepTable) {
        self.next += 1;
        self.id = table.after(self.id);
    }
}

/// Runs `iteration` of `runner`'s scenario on `executor` and `timer`, and
/// reports each request step to `sink` as it is judged.
///
/// - Each step starts once the one before it has ended, after a yield when
///   the steps started so far are a positive multiple of 16.
/// - A request step is built from `iteration`'s values, sent and judged,
///   then reported. One that reads a name with no value fails without being
///   sent. A failure of a `required` one ends the iteration there, wherever
///   it is.
/// - A `wait` sleeps its duration through `timer`, `0s` included.
/// - A `repeat` runs its `steps` `count` times. Every round reuses the same
///   numbers.
/// - An `if` judges its `when` once, as it starts, against `iteration`'s
///   values as they are then. Under a limit, that comes after the one
///   reading as it is due, so a passed limit ends the iteration first.
///   Judging reads no clock and sends nothing. When `when` holds, its
///   `then` steps run, and otherwise its `else` steps. The chosen branch
///   runs as a list of its own, with one round, no deadline of its own and
///   the limit of the list around the `if`, which stays the running step of
///   that list until the branch closes. An empty branch moves on to the step
///   after the `if`, which under a limit takes one reading as it ends. An
///   `if` isn't reported.
/// - An `if` whose `when` can't be judged ends the iteration at once as
///   `Failed`, naming the `if`, with `unset_variable`: no branch step runs
///   and no variable changes.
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
/// - Under a limit, the walk reads the clock once as a step is due. The step
///   doesn't start when that reading is at or past the limit.
/// - Under a limit, the walk also reads the clock once as a request, `wait`
///   or `if` step whose chosen branch is empty ends: for a request step,
///   before it is reported, for a `wait`, as it wakes, and for an `if`, once
///   `when` is judged. That one reading decides whether the step ended
///   past its limit, and names a limit's ending. So the time a sink takes
///   can't make the step it reports end past its limit, but it counts
///   against the step due next.
/// - A request, `wait` or empty-branch `if` step that ends after its list's
///   limit ends the iteration, a request step once it is reported, unless a `required`
///   failure of its own ended it first. One that ends exactly at the limit
///   doesn't, so a list whose last step ends there still finishes normally,
///   and the step due next is checked in turn.
/// - A request step's attempts and retry delays keep to the limit. A failure
///   the limit cut short is `deadline`, and ends the iteration whether the
///   step is `required` or not. A step that passed stays passed.
/// - A `wait` under a limit ends `duration` after the reading as it is due,
///   or at the limit if that is earlier, and is armed at that instant with
///   [`Timer::sleep_until`], so it ends by the limit even when armed late.
///   When the limit cuts it short, it ends the iteration once it wakes.
/// - A limit ends the iteration as `Failed` with `deadline`, naming the
///   outermost `repeat` whose own deadline has passed by the reading that
///   ended it. An `if` has no deadline of its own, so it is never the
///   `repeat` named. When none has passed, which only `outer` can cause, it
///   names the step of the scenario's `steps` that was running, even one
///   that just ended past the limit, or was due to start, which may be an
///   `if`.
pub(super) async fn walk<E: HttpExecutor, T: Timer, S: StepSink>(
    runner: &ScenarioRunner,
    executor: &E,
    timer: &T,
    iteration: &mut Iteration<'_, E::Session>,
    sink: &mut S,
    outer: Option<Instant>,
) -> IterationEnd {
    let table = runner.table();
    let mut frames = Vec::with_capacity(table.depth());
    frames.push(Frame {
        steps: &runner.scenario().steps,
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
            // A list that ends finishes normally: its last step ended by its
            // limit, or the walk would have ended there.
            if frame.rounds > 0 {
                frame.rounds -= 1;
                frame.next = 0;
                frame.id = frame.first;
            } else {
                // A list closes. The step running in the list below it was
                // its `repeat` or `if`, so the step after that one is due.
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
        // Under a limit, one reading as the step is due: whether it may
        // start, and when a `wait` starts.
        let due = limit.map(|limit| (limit, timer.now()));
        if let Some((limit, now)) = due
            && now >= limit
        {
            return limit_ended(&frames, now);
        }
        started += 1;
        let id = frame.id;
        // The one reading as the step ended, under a limit.
        let ended = match step {
            Step::Request(request) => {
                let (record, failure) =
                    run_request(runner, executor, timer, iteration, request, limit).await;
                // Read before the report, so the time the sink takes
                // doesn't count.
                let now = timer.now();
                sink.report(StepReport {
                    step: StepId::new(id),
                    record,
                    failure,
                });
                match failure {
                    Some(StepFailure::Deadline) => return limit_ended(&frames, now),
                    Some(failure) if request.required => {
                        return IterationEnd::Failed {
                            step: StepId::new(id),
                            failure,
                        };
                    }
                    _ => {}
                }
                Some(now)
            }
            Step::Wait(duration) => match due {
                Some((limit, start)) => {
                    // An end that overflows the clock is past the limit.
                    let end = start.checked_add(*duration);
                    timer
                        .sleep_until(end.map_or(limit, |end| end.min(limit)))
                        .await;
                    let now = timer.now();
                    if end.is_none_or(|end| limit < end) {
                        return limit_ended(&frames, now);
                    }
                    Some(now)
                }
                None => {
                    timer.sleep(*duration).await;
                    None
                }
            },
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
            Step::If(block) => {
                let values = Values {
                    vu: iteration.vu,
                    user: &iteration.user.variables,
                    scopes: iteration.scopes,
                };
                let Ok(holds) = decide(&block.when, &values) else {
                    return IterationEnd::Failed {
                        step: StepId::new(id),
                        failure: StepFailure::UnsetVariable,
                    };
                };
                let (steps, first) = if holds {
                    (&block.then, id + 1)
                } else {
                    (&block.otherwise, table.else_first(id))
                };
                if steps.is_empty() {
                    // Judging took time, and nothing else reads the clock
                    // as this `if` ends.
                    limit.map(|_| timer.now())
                } else {
                    // The `if` stays the running step of this list until
                    // its branch closes.
                    frames.push(Frame {
                        steps,
                        first,
                        next: 0,
                        id: first,
                        rounds: 0,
                        own: None,
                        limit,
                    });
                    continue;
                }
            }
        };
        // A step that ended past its list's limit ends the walk through the
        // limit. One that ended exactly at it doesn't.
        if let (Some(limit), Some(now)) = (limit, ended)
            && now > limit
        {
            return limit_ended(&frames, now);
        }
        frame.advance(table);
    }
    IterationEnd::Completed
}

/// How a limit ends the walk at `now`: `Failed` with `deadline`, naming the
/// outermost `repeat` whose own deadline has passed. A `repeat` is the
/// running step of the list below its own. When none has passed, it names
/// the running or due step of the bottom list, the scenario's `steps`, which
/// `frames` always holds. A step that ended past its limit hasn't moved its
/// list on, so it is still that list's running step.
fn limit_ended(frames: &[Frame<'_>], now: Instant) -> IterationEnd {
    let step = frames
        .windows(2)
        .find_map(|pair| match pair {
            [below, frame] if frame.own.is_some_and(|own| own <= now) => Some(below.id),
            _ => None,
        })
        .unwrap_or_else(|| {
            frames
                .first()
                .expect("the scenario's own frame is never popped before the walk returns")
                .id
        });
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
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::sync::{Arc, Mutex};
    use std::task::Waker;
    use std::time::Duration;

    use super::*;
    use crate::plan::{
        ClosedStop, ClosedVusLoad, Comparison, Condition, HttpSettings, IfStep, LoadModel,
        PlanDraft, RepeatStep, ResourceLimits, Scenario, StatePolicy, WorkloadPlan,
    };
    use crate::protocol::Failure;
    use crate::protocol::http::{HttpHop, HttpRequest, HttpResponse};
    use crate::runner::{Scopes, UserState, Variables, Vu};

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

        async fn send(&self, _: &mut (), _: &HttpRequest, _: Instant) -> HttpHop {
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

    /// A clock that moves only by its sleeps, which it records. Each sleep
    /// takes `cost` more than it was asked for.
    struct Sleeps {
        start: Instant,
        sleeps: Mutex<Vec<Duration>>,
        cost: Duration,
    }

    impl Timer for Sleeps {
        async fn sleep(&self, duration: Duration) {
            self.sleeps.lock().unwrap().push(duration);
        }

        async fn sleep_until(&self, deadline: Instant) {
            let wait = deadline.saturating_duration_since(self.now());
            self.sleeps.lock().unwrap().push(wait);
        }

        fn now(&self) -> Instant {
            let sleeps = self.sleeps.lock().unwrap();
            let late: u32 = sleeps.len().try_into().unwrap();
            self.start + sleeps.iter().sum::<Duration>() + self.cost * late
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
        walk_late(steps, ahead, Duration::ZERO)
    }

    /// The same, where each sleep takes `cost` more than it was asked for.
    fn walk_late(
        steps: Vec<Step>,
        ahead: Duration,
        cost: Duration,
    ) -> (IterationEnd, Vec<Duration>) {
        let timer = Sleeps {
            start: Instant::now(),
            sleeps: Mutex::new(Vec::new()),
            cost,
        };
        let outer = Some(timer.start + ahead);
        let empty = Variables::new();
        let mut iteration = Iteration {
            vu: Vu {
                id: NonZeroU32::MIN,
                iteration: 0,
            },
            user: &mut UserState::new(()),
            scopes: Scopes {
                env: &empty,
                global: &empty,
                scenario: &empty,
            },
        };
        let mut sink = |_: StepReport| panic!("a plan of waits reports nothing");
        let end = block_on(walk(
            &runner(steps),
            &Unused,
            &timer,
            &mut iteration,
            &mut sink,
            outer,
        ));
        (end, timer.sleeps.into_inner().unwrap())
    }

    /// A clock that moves `tick` each time it is read, and counts the
    /// readings. The plans it walks never sleep.
    struct Ticks {
        start: Instant,
        tick: Duration,
        readings: AtomicU32,
    }

    impl Timer for Ticks {
        async fn sleep(&self, _: Duration) {
            panic!("these plans never sleep")
        }

        async fn sleep_until(&self, _: Instant) {
            panic!("these plans never sleep")
        }

        fn now(&self) -> Instant {
            let reading = self.readings.fetch_add(1, Ordering::Relaxed) + 1;
            self.start + self.tick * reading
        }
    }

    /// Walks `steps` on a clock that moves 1 ms a reading, with an outer
    /// limit `ahead` of its start if given, and gives how the walk ended and
    /// how many readings it took.
    fn walk_ticking(steps: Vec<Step>, ahead: Option<Duration>) -> (IterationEnd, u32) {
        let timer = Ticks {
            start: Instant::now(),
            tick: Duration::from_millis(1),
            readings: AtomicU32::new(0),
        };
        let outer = ahead.map(|ahead| timer.start + ahead);
        let empty = Variables::new();
        let mut iteration = Iteration {
            vu: Vu {
                id: NonZeroU32::MIN,
                iteration: 0,
            },
            user: &mut UserState::new(()),
            scopes: Scopes {
                env: &empty,
                global: &empty,
                scenario: &empty,
            },
        };
        let mut sink = |_: StepReport| panic!("a plan of waits reports nothing");
        let end = block_on(walk(
            &runner(steps),
            &Unused,
            &timer,
            &mut iteration,
            &mut sink,
            outer,
        ));
        (end, timer.readings.into_inner())
    }

    /// An `if` whose `when` is false, with a `then` and an empty `else`.
    fn if_with_empty_else() -> Step {
        Step::If(IfStep {
            when: Condition::Compare {
                var: "vu.id".parse().unwrap(),
                op: Comparison::Exists(false),
            },
            then: vec![Step::Wait(Duration::ZERO)],
            otherwise: vec![],
        })
    }

    /// The `if` takes a reading as it is due and one as it ends, so a loop
    /// that started at 1 ms sees it end at 3 ms.
    #[test]
    fn an_empty_branch_keeps_to_a_loop_limit() {
        let ms = Duration::from_millis;
        let looped = |deadline| {
            Step::Repeat(RepeatStep {
                count: NonZeroU32::MIN,
                deadline,
                steps: vec![if_with_empty_else()],
            })
        };
        assert_eq!(
            walk_ticking(vec![looped(ms(2) - Duration::from_nanos(1))], None),
            (deadline_at(0), 3)
        );
        assert_eq!(
            walk_ticking(vec![looped(ms(2))], None),
            (IterationEnd::Completed, 3)
        );
    }

    #[test]
    fn an_empty_branch_keeps_to_the_outer_limit() {
        let ms = Duration::from_millis;
        assert_eq!(
            walk_ticking(
                vec![if_with_empty_else()],
                Some(ms(2) - Duration::from_nanos(1))
            ),
            (deadline_at(0), 2)
        );
        assert_eq!(
            walk_ticking(vec![if_with_empty_else()], Some(ms(2))),
            (IterationEnd::Completed, 2)
        );
    }

    #[test]
    fn an_empty_branch_reads_no_clock_without_a_limit() {
        assert_eq!(
            walk_ticking(vec![if_with_empty_else()], None),
            (IterationEnd::Completed, 0)
        );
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

    /// An `if` has no deadline of its own, but it stays the running step of
    /// the scenario's `steps` while its branch runs, so the outer limit alone
    /// names the `if`, not the branch's step.
    #[test]
    fn an_outer_limit_in_a_branch_names_the_if() {
        let s = Duration::from_secs;
        let branch = Step::If(IfStep {
            when: Condition::Compare {
                var: "vu.id".parse().unwrap(),
                op: Comparison::Exists(true),
            },
            then: vec![Step::Wait(s(1)), Step::Wait(s(5))],
            otherwise: vec![],
        });
        assert_eq!(
            walk_within(vec![Step::Wait(s(1)), branch], s(3)),
            (deadline_at(1), vec![s(1), s(1), s(1)])
        );
    }

    /// Under `outer` alone, a step of the scenario's `steps` that ends past
    /// the limit ends the walk naming that step, since the list hasn't moved
    /// on yet, and not the step due after it. A step inside a `repeat` whose
    /// own deadline hasn't passed names that `repeat`. Each sleep here takes
    /// 1 s more than asked, so a 1 s `wait` ends at 2 s, past a 1.5 s limit.
    #[test]
    fn a_step_that_ends_past_an_outer_limit_is_named() {
        let s = Duration::from_secs;
        let limit = Duration::from_millis(1500);
        assert_eq!(
            walk_late(vec![Step::Wait(s(1)), Step::Wait(s(1))], limit, s(1)),
            (deadline_at(0), vec![s(1)])
        );
        let looped = Step::Repeat(RepeatStep {
            count: NonZeroU32::MIN,
            deadline: s(60),
            steps: vec![Step::Wait(s(1))],
        });
        assert_eq!(
            walk_late(vec![looped, Step::Wait(s(1))], limit, s(1)),
            (deadline_at(0), vec![s(1)])
        );
    }
}
